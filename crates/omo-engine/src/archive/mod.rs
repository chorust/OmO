//! ERA5 archive planning, bounded remote reads, and immutable materialization.

pub mod adapter;
pub mod planner;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use omo_protocol::{
    archive::{
        ArchiveSpatialScope, ArchiveVariableSpec, BudgetVerdict, ReadBudget, RollupOp,
        TemporalRollup,
    },
    snapshot::{
        CanonicalSnapshotKey, MaterializedSnapshotSummary, SnapshotColumn, SnapshotData,
        SnapshotKind, SnapshotLineage, SnapshotSidecarV1,
    },
    utc::now_utc_rfc3339,
};
use serde_json::json;
use thiserror::Error;

use crate::{
    catalog::Catalog,
    conn::BootstrappedConn,
    series::{SeriesCancel, read_latest_scan_measurement},
    snapshot::{SnapshotError, SnapshotStoreLock, canonical_request_hash, find_verified_snapshot},
};
use adapter::{ArchiveSqlAdapter, DuckomoV04Adapter};
use planner::{ArchivePlanError, plan_archive_query};

struct ArchiveDeadline {
    expired: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl ArchiveDeadline {
    fn new(duration: Duration, interrupt: Arc<duckdb::InterruptHandle>) -> Self {
        let expired = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let watcher_expired = Arc::clone(&expired);
        let watcher_stopped = Arc::clone(&stopped);
        let watcher = thread::spawn(move || {
            let end = Instant::now() + duration;
            while !watcher_stopped.load(Ordering::SeqCst) {
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    watcher_expired.store(true, Ordering::SeqCst);
                    interrupt.interrupt();
                    break;
                }
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        });
        Self {
            expired,
            stopped,
            watcher: Some(watcher),
        }
    }

    fn expired(&self) -> bool {
        self.expired.load(Ordering::SeqCst)
    }
}

impl Drop for ArchiveDeadline {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error(transparent)]
    Plan(#[from] ArchivePlanError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error("archive query failed: {0}")]
    Query(String),
    #[error("archive capability unavailable: {0}")]
    Capability(String),
    #[error("archive coverage unavailable: {0}")]
    Coverage(String),
    #[error("archive read budget exceeded: {0}")]
    Budget(String),
    #[error("archive operation cancelled")]
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct ArchiveMaterialized {
    pub snapshot: MaterializedSnapshotSummary,
    pub cache_hit: bool,
    pub scan_metrics: serde_json::Value,
}

pub fn materialize_archive(
    conn: &mut BootstrappedConn,
    data_dir: &Path,
    catalog: &Catalog,
    catalog_entry_id: &str,
    catalog_version: &str,
    variable: &ArchiveVariableSpec,
    scope: &ArchiveSpatialScope,
    start_utc: &str,
    end_utc: &str,
    rollup: &TemporalRollup,
    budget: Option<&ReadBudget>,
    force_refresh: bool,
    fault_step: Option<crate::export::ExportStep>,
    cancel: &SeriesCancel,
    mut progress: impl FnMut(&'static str, serde_json::Value),
) -> Result<ArchiveMaterialized, ArchiveError> {
    let entry = catalog
        .entries
        .iter()
        .find(|e| e.id == catalog_entry_id)
        .ok_or_else(|| ArchivePlanError::CatalogEntryMissing(catalog_entry_id.into()))?;
    let budget = budget.cloned().unwrap_or_default();
    let plan = plan_archive_query(
        catalog,
        catalog_entry_id,
        catalog_version,
        variable,
        scope,
        start_utc,
        end_utc,
        rollup,
        Some(&budget),
    )?;
    let key = archive_key(
        catalog_entry_id,
        catalog_version,
        variable,
        scope,
        start_utc,
        end_utc,
        rollup,
    )?;
    let hash = canonical_request_hash(&key)?;
    progress(
        "planning",
        json!({"objects_planned":plan.total_objects,"estimated_output_rows":plan.estimated_output_rows}),
    );
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    recover_archive_staging(data_dir)?;
    {
        if !force_refresh {
            if let Some(sidecar) = find_verified_snapshot(data_dir, &hash)? {
                let snapshot = MaterializedSnapshotSummary {
                    snapshot_id: sidecar.snapshot_id,
                    revision: sidecar.revision,
                    snapshot_kind: sidecar.snapshot_kind,
                    canonical_request_hash: sidecar.canonical_request_hash,
                    created_at: sidecar.created_at,
                    rows: sidecar.data.rows,
                    bytes: sidecar.data.bytes,
                    parquet_sha256: sidecar.data.sha256,
                };
                return Ok(ArchiveMaterialized {
                    snapshot,
                    cache_hit: true,
                    scan_metrics: json!({"file_read_calls":0,"remote_bytes":0,"cache_hit":true}),
                });
            }
        }
    }
    if let BudgetVerdict::Exceeded {
        limit,
        estimated,
        allowed,
        detail,
    } = &plan.budget_check
    {
        return Err(ArchiveError::Budget(format!(
            "{limit}: estimated {estimated}, allowed {allowed}: {detail}"
        )));
    }
    conn.require_remote()
        .map_err(|e| ArchiveError::Query(format!("remote data unavailable: {e}")))?;
    if matches!(scope, ArchiveSpatialScope::Stations { .. }) {
        conn.ensure_spatial()
            .map_err(|error| ArchiveError::Capability(error.to_string()))?;
    }
    if plan.total_objects > budget.max_objects {
        return Err(ArchiveError::Budget(format!(
            "max_objects: {} > {}",
            plan.total_objects, budget.max_objects
        )));
    }
    if plan.estimated_output_rows > budget.max_output_rows {
        return Err(ArchiveError::Budget(format!(
            "max_output_rows: {} > {}",
            plan.estimated_output_rows, budget.max_output_rows
        )));
    }
    let connection = conn
        .connection()
        .map_err(|e| ArchiveError::Query(e.to_string()))?;
    let interrupt = conn
        .interrupt_handle()
        .map_err(|e| ArchiveError::Query(e.to_string()))?;
    cancel.register(interrupt.clone());
    let started = Instant::now();
    let deadline = ArchiveDeadline::new(Duration::from_secs(budget.max_duration_s), interrupt);
    let temp = tempfile::Builder::new()
        .prefix("omo-archive-")
        .tempdir_in(data_dir)
        .map_err(|e| ArchiveError::Query(e.to_string()))?;
    fs::write(temp.path().join(".omo-owner"), "omo-archive-staging/1\n")
        .map_err(|e| ArchiveError::Query(e.to_string()))?;
    let adapter = DuckomoV04Adapter;
    let mut files = Vec::new();
    let mut charged = BTreeSet::new();
    let mut bytes = 0u64;
    let mut file_calls = 0u64;
    let mut previous_scan: Option<String> = None;
    progress(
        "reading",
        json!({"objects_completed":0,"file_interface_bytes":0,"remote_bytes":0,"transport_bytes":null}),
    );
    for (index, segment) in plan.segments.iter().enumerate() {
        cancel.check().map_err(|_| ArchiveError::Cancelled)?;
        if started.elapsed() >= Duration::from_secs(budget.max_duration_s) {
            return Err(ArchiveError::Budget("max_duration_s exceeded".into()));
        }
        let sql = adapter
            .select_sql(entry, segment, scope)
            .map_err(|e| ArchiveError::Query(e.to_string()))?;
        let var = quote(&segment.variable_name);
        let source = quote(&segment.object_url);
        let read_sql = format!(
            "SELECT *, {var}::VARCHAR AS archive_variable, {source}::VARCHAR AS archive_source_object FROM ({sql}) AS archive_read"
        );
        let parquet = temp.path().join(format!("part-{index:06}.parquet"));
        let literal = quote(&parquet.to_string_lossy());
        connection
            .execute_batch(&format!("COPY ({read_sql}) TO {literal} (FORMAT PARQUET)"))
            .map_err(|e| {
                if deadline.expired() {
                    return ArchiveError::Budget(
                        "max_duration_s exceeded during DuckDB execution".into(),
                    );
                }
                if cancel.is_cancelled() {
                    return ArchiveError::Cancelled;
                }
                let detail = e.to_string();
                if detail.contains("object_not_found")
                    || detail.contains("HTTP 404")
                    || detail.contains("404 Not Found")
                {
                    ArchiveError::Coverage(format!(
                        "archive object unavailable: {}",
                        segment.object_url
                    ))
                } else {
                    ArchiveError::Query(format!("{}: {detail}", segment.object_url))
                }
            })?;
        if deadline.expired() {
            return Err(ArchiveError::Budget(
                "max_duration_s exceeded during DuckDB execution".into(),
            ));
        }
        let (actual_slots,min_time,max_time)=connection.query_row(&format!("SELECT count(DISTINCT valid_time), min(strftime(valid_time,'%Y-%m-%dT%H:%M:%SZ')), max(strftime(valid_time,'%Y-%m-%dT%H:%M:%SZ')) FROM read_parquet({literal})"),[],|row|Ok((row.get::<_,u64>(0)?,row.get::<_,Option<String>>(1)?,row.get::<_,Option<String>>(2)?))).map_err(|e| {
            if deadline.expired() { ArchiveError::Budget("max_duration_s exceeded during DuckDB execution".into()) }
            else if cancel.is_cancelled() { ArchiveError::Cancelled }
            else { ArchiveError::Query(format!("cannot validate planned slots in {}: {e}",segment.object_url)) }
        })?;
        if actual_slots != u64::from(segment.selected_slots)
            || min_time.as_deref() != Some(segment.clamped_start_utc.as_str())
            || max_time.as_deref() != Some(segment.clamped_end_utc.as_str())
        {
            return Err(ArchiveError::Coverage(format!(
                "{} returned {actual_slots} slots spanning {:?}..{:?}, planned {}..{} ({} slots)",
                segment.object_url,
                min_time,
                max_time,
                segment.clamped_start_utc,
                segment.clamped_end_utc,
                segment.selected_slots
            )));
        }
        let measurement = read_latest_scan_measurement(connection)
            .map_err(|e| ArchiveError::Query(e.to_string()))?;
        let scan_id = scan_query_id(&measurement).ok_or_else(|| {
            ArchiveError::Budget("remote scan accounting has no unique query ID".into())
        })?;
        validate_scan_id(&mut previous_scan, &scan_id)?;
        file_calls = file_calls.saturating_add(1);
        if !charged.insert(scan_id) {
            continue;
        }
        let physical = remote_physical_bytes(&measurement).ok_or_else(|| {
            ArchiveError::Budget("remote scan accounting lacks remote_io.physical_bytes".into())
        })?;
        bytes = bytes.saturating_add(physical);
        let objects_completed = files.len() as u32 + 1;
        let byte_budget_exceeded = bytes > budget.max_remote_bytes;
        progress(
            "reading",
            json!({"objects_completed":objects_completed,"objects_planned":plan.total_objects,"file_interface_bytes":bytes,"remote_bytes":bytes,"transport_bytes":null,"byte_budget_exceeded":byte_budget_exceeded}),
        );
        if byte_budget_exceeded {
            return Err(ArchiveError::Budget(format!(
                "max_remote_bytes: observed {bytes}, allowed {}",
                budget.max_remote_bytes
            )));
        }
        files.push(parquet);
    }
    cancel.check().map_err(|_| ArchiveError::Cancelled)?;
    if started.elapsed() >= Duration::from_secs(budget.max_duration_s) {
        return Err(ArchiveError::Budget(
            "max_duration_s exceeded before publication".into(),
        ));
    }
    progress(
        "writing",
        json!({"objects_completed":files.len(),"file_interface_bytes":bytes,"remote_bytes":bytes,"transport_bytes":null}),
    );
    let paths = files
        .iter()
        .map(|p| quote(&p.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(",");
    let scan = format!("read_parquet([{paths}], union_by_name := true)");
    let is_station = matches!(scope, ArchiveSpatialScope::Stations { .. });
    let vector = matches!(variable, ArchiveVariableSpec::VectorMagnitude { .. });
    let value_relation = if vector {
        let keycols = if is_station {
            "station_id, valid_time"
        } else {
            "lat, lon, valid_time"
        };
        let station_projection = if is_station {
            ", any_value(grid_lat) AS grid_lat,any_value(grid_lon) AS grid_lon,any_value(distance_m) AS distance_m"
        } else {
            ""
        };
        let output = match variable {
            ArchiveVariableSpec::VectorMagnitude { output_name, .. } => output_name.as_str(),
            _ => unreachable!(),
        };
        let (u, v) = match variable {
            ArchiveVariableSpec::VectorMagnitude {
                u_entry_id,
                v_entry_id,
                ..
            } => (
                catalog
                    .entries
                    .iter()
                    .find(|e| &e.id == u_entry_id)
                    .map(|e| e.variable.name.as_str())
                    .unwrap_or(""),
                catalog
                    .entries
                    .iter()
                    .find(|e| &e.id == v_entry_id)
                    .map(|e| e.variable.name.as_str())
                    .unwrap_or(""),
            ),
            _ => unreachable!(),
        };
        format!(
            "(SELECT {keycols}{station_projection}, sqrt(power(max(value) FILTER (WHERE archive_variable={}),2)+power(max(value) FILTER (WHERE archive_variable={}),2)) AS value, {}::VARCHAR AS variable, min(archive_source_object) AS source_object FROM {scan} GROUP BY {keycols})",
            quote(u),
            quote(v),
            quote(output)
        )
    } else {
        format!(
            "(SELECT *, archive_variable AS variable, archive_source_object AS source_object FROM {scan})"
        )
    };
    let op = selected_op(
        entry.archive_layout.as_ref().unwrap().default_rollup_op,
        rollup,
    );
    let final_sql = build_final_sql(&value_relation, is_station, rollup, op);
    let final_path = temp.path().join("materialized.parquet");
    connection
        .execute_batch(&format!(
            "COPY ({final_sql}) TO {} (FORMAT PARQUET)",
            quote(&final_path.to_string_lossy())
        ))
        .map_err(|e| ArchiveError::Query(e.to_string()))?;
    let rows: u64 = connection
        .query_row(
            &format!(
                "SELECT count(*) FROM read_parquet({})",
                quote(&final_path.to_string_lossy())
            ),
            [],
            |r| r.get(0),
        )
        .map_err(|e| ArchiveError::Query(e.to_string()))?;
    if rows > budget.max_output_rows {
        return Err(ArchiveError::Budget(format!(
            "runtime output rows {rows} exceed {}",
            budget.max_output_rows
        )));
    }
    cancel.check().map_err(|_| ArchiveError::Cancelled)?;
    if started.elapsed() >= Duration::from_secs(budget.max_duration_s) {
        return Err(ArchiveError::Budget(
            "deadline exceeded before commit".into(),
        ));
    }
    progress(
        "writing",
        json!({"objects_completed":files.len(),"output_rows":rows,"remote_bytes":bytes,"transport_bytes":null}),
    );
    let output_bytes = fs::metadata(&final_path)
        .map_err(|e| ArchiveError::Query(e.to_string()))?
        .len();
    progress(
        "committing",
        json!({"objects_completed":files.len(),"output_rows":rows,"output_bytes":output_bytes,"file_interface_bytes":bytes,"remote_bytes":bytes,"transport_bytes":null}),
    );
    cancel.check().map_err(|_| ArchiveError::Cancelled)?;
    if bytes > budget.max_remote_bytes
        || started.elapsed() >= Duration::from_secs(budget.max_duration_s)
    {
        return Err(ArchiveError::Budget(
            "budget exceeded before atomic commit".into(),
        ));
    }
    let scan_metrics = json!({"objects_completed":files.len(),"file_read_calls":file_calls,"remote_bytes":bytes,"byte_scope":"duckomo_file_interface","transport_bytes":null,"elapsed_ms":started.elapsed().as_millis()});
    let sidecar = make_sidecar(
        entry,
        catalog_version,
        variable,
        scope,
        start_utc,
        end_utc,
        rollup,
        hash.clone(),
        rows,
        fs::metadata(&final_path)
            .map_err(|e| ArchiveError::Query(e.to_string()))?
            .len(),
        scan_metrics.clone(),
        plan.segments.iter().map(|s| s.object_url.clone()).collect(),
    );
    let snapshot = crate::snapshot::publish_snapshot_locked_with(
        conn,
        data_dir,
        &key,
        sidecar,
        &final_path,
        move |step| {
            if fault_step == Some(step) {
                return Err(std::io::Error::other(format!(
                    "injected commit interruption after {step:?}"
                )));
            }
            Ok(())
        },
    )?;
    Ok(ArchiveMaterialized {
        snapshot,
        cache_hit: false,
        scan_metrics,
    })
}

pub fn archive_key(
    entry_id: &str,
    catalog_version: &str,
    variable: &ArchiveVariableSpec,
    scope: &ArchiveSpatialScope,
    start: &str,
    end: &str,
    rollup: &TemporalRollup,
) -> Result<CanonicalSnapshotKey, ArchiveError> {
    let mut values = std::collections::BTreeMap::new();
    values.insert("catalog_entry_id".into(), json!(entry_id));
    values.insert("catalog_version".into(), json!(catalog_version));
    values.insert(
        "variable".into(),
        serde_json::to_value(variable).map_err(|e| ArchiveError::Query(e.to_string()))?,
    );
    values.insert(
        "scope".into(),
        serde_json::to_value(scope).map_err(|e| ArchiveError::Query(e.to_string()))?,
    );
    values.insert("start_utc".into(), json!(start));
    values.insert("end_utc".into(), json!(end));
    values.insert(
        "rollup".into(),
        serde_json::to_value(rollup).map_err(|e| ArchiveError::Query(e.to_string()))?,
    );
    let kind = match (
        matches!(scope, ArchiveSpatialScope::Stations { .. }),
        matches!(rollup, TemporalRollup::Hourly),
    ) {
        (true, true) => SnapshotKind::ArchiveStationSeries,
        (true, false) => SnapshotKind::ArchiveStationRollup,
        (false, true) => SnapshotKind::ArchiveGridHourly,
        (false, false) => SnapshotKind::ArchiveGridRollup,
    };
    Ok(CanonicalSnapshotKey {
        key_version: 1,
        kind,
        values,
    })
}

fn build_final_sql(relation: &str, station: bool, rollup: &TemporalRollup, op: RollupOp) -> String {
    if matches!(rollup, TemporalRollup::Hourly) {
        if station {
            return format!(
                "SELECT station_id, variable, valid_time, value, grid_lat, grid_lon, distance_m, source_object FROM {relation}"
            );
        }
        return format!(
            "SELECT variable, lat, lon, valid_time, value, source_object FROM {relation}"
        );
    }
    let (year, season) = if let TemporalRollup::Seasonal {
        djf_year_convention,
        ..
    } = rollup
    {
        let year = if *djf_year_convention == omo_protocol::archive::DjfYearConvention::JanFebYear {
            "CASE WHEN month(valid_time)=12 THEN year(valid_time)+1 ELSE year(valid_time) END"
        } else {
            "year(valid_time)"
        };
        (
            year,
            "CASE WHEN month(valid_time) IN (12,1,2) THEN 'DJF' WHEN month(valid_time) BETWEEN 3 AND 5 THEN 'MAM' WHEN month(valid_time) BETWEEN 6 AND 8 THEN 'JJA' ELSE 'SON' END",
        )
    } else {
        ("year(valid_time)", "NULL::VARCHAR")
    };
    let time_expr = match rollup {
        TemporalRollup::Daily { .. } => {
            "strftime(date_trunc('day',valid_time),'%Y-%m-%d')".to_owned()
        }
        TemporalRollup::Monthly { .. } => {
            "strftime(date_trunc('month',valid_time),'%Y-%m')".to_owned()
        }
        TemporalRollup::Seasonal { .. } => format!("concat(({year})::VARCHAR,'-',({season}))"),
        TemporalRollup::Hourly => unreachable!(),
    };
    let season_filter = if let TemporalRollup::Seasonal {
        seasons: Some(seasons),
        ..
    } = rollup
    {
        if seasons.is_empty() {
            " WHERE FALSE".to_owned()
        } else {
            format!(
                " WHERE ({season}) IN ({})",
                seasons
                    .iter()
                    .map(|s| quote(match s {
                        omo_protocol::archive::Season::Djf => "DJF",
                        omo_protocol::archive::Season::Mam => "MAM",
                        omo_protocol::archive::Season::Jja => "JJA",
                        omo_protocol::archive::Season::Son => "SON",
                    }))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
    } else {
        String::new()
    };
    let aggregate = if op == RollupOp::Sum {
        "sum(value)"
    } else {
        "sum(value)/nullif(count(value),0)"
    };
    if station {
        format!(
            "SELECT station_id, variable, {time_expr} AS time_bucket, min({year})::INTEGER AS year, {season} AS season, {aggregate} AS value, count(value)::BIGINT AS sample_count, min(value) AS min_value, max(value) AS max_value, avg(grid_lat) AS grid_lat, avg(grid_lon) AS grid_lon, avg(distance_m) AS distance_m FROM {relation}{season_filter} GROUP BY station_id, variable, time_bucket, season"
        )
    } else {
        format!(
            "SELECT variable, lat, lon, {time_expr} AS time_bucket, min({year})::INTEGER AS year, {season} AS season, {aggregate} AS value, count(value)::BIGINT AS sample_count, min(value) AS min_value, max(value) AS max_value FROM {relation}{season_filter} GROUP BY variable, lat, lon, time_bucket, season"
        )
    }
}

fn selected_op(default: RollupOp, rollup: &TemporalRollup) -> RollupOp {
    match rollup {
        TemporalRollup::Daily { op }
        | TemporalRollup::Monthly { op }
        | TemporalRollup::Seasonal { op, .. } => op.unwrap_or(default),
        TemporalRollup::Hourly => default,
    }
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn recover_archive_staging(data_dir: &Path) -> Result<Vec<PathBuf>, ArchiveError> {
    let entries = fs::read_dir(data_dir).map_err(|e| ArchiveError::Query(e.to_string()))?;
    let mut recovered = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| ArchiveError::Query(e.to_string()))?;
        if !entry
            .file_type()
            .map_err(|e| ArchiveError::Query(e.to_string()))?
            .is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with("omo-archive-")
        {
            continue;
        }
        let owner = entry.path().join(".omo-owner");
        if fs::read_to_string(&owner).ok().as_deref() == Some("omo-archive-staging/1\n") {
            fs::remove_dir_all(entry.path()).map_err(|e| ArchiveError::Query(e.to_string()))?;
            recovered.push(entry.path());
        }
    }
    Ok(recovered)
}

fn validate_scan_id(previous: &mut Option<String>, current: &str) -> Result<(), ArchiveError> {
    if previous.as_deref() == Some(current) {
        return Err(ArchiveError::Budget(format!(
            "remote scan accounting is stale (repeated query ID {current})"
        )));
    }
    *previous = Some(current.to_owned());
    Ok(())
}

fn remote_physical_bytes(measurement: &crate::series::ScanMeasurement) -> Option<u64> {
    measurement
        .raw_metrics
        .pointer("/remote_io/physical_bytes")?
        .as_u64()
}

fn scan_query_id(measurement: &crate::series::ScanMeasurement) -> Option<String> {
    let metrics = &measurement.raw_metrics;
    [
        "/legacy_v3/query_id",
        "/legacy_v2/query_id",
        "/query_id",
        "/remote_io/query_id",
    ]
    .iter()
    .find_map(|path| {
        metrics
            .pointer(path)
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    })
    .or_else(|| {
        measurement
            .scan_id
            .filter(|id| *id > 0)
            .map(|id| format!("scan:{id}"))
    })
}

fn make_sidecar(
    entry: &omo_protocol::series::CatalogEntry,
    version: &str,
    variable: &ArchiveVariableSpec,
    scope: &ArchiveSpatialScope,
    start: &str,
    end: &str,
    rollup: &TemporalRollup,
    hash: String,
    rows: u64,
    bytes: u64,
    metrics: serde_json::Value,
    objects: Vec<String>,
) -> SnapshotSidecarV1 {
    let station = matches!(scope, ArchiveSpatialScope::Stations { .. });
    let hourly = matches!(rollup, TemporalRollup::Hourly);
    let kind = match (station, hourly) {
        (true, true) => SnapshotKind::ArchiveStationSeries,
        (true, false) => SnapshotKind::ArchiveStationRollup,
        (false, true) => SnapshotKind::ArchiveGridHourly,
        (false, false) => SnapshotKind::ArchiveGridRollup,
    };
    let columns = if station && hourly {
        vec![
            ("station_id", "VARCHAR"),
            ("variable", "VARCHAR"),
            ("valid_time", "TIMESTAMP"),
            ("value", "DOUBLE"),
            ("grid_lat", "DOUBLE"),
            ("grid_lon", "DOUBLE"),
            ("distance_m", "DOUBLE"),
            ("source_object", "VARCHAR"),
        ]
    } else if station {
        vec![
            ("station_id", "VARCHAR"),
            ("variable", "VARCHAR"),
            ("time_bucket", "VARCHAR"),
            ("year", "INTEGER"),
            ("season", "VARCHAR"),
            ("value", "DOUBLE"),
            ("sample_count", "BIGINT"),
            ("min_value", "DOUBLE"),
            ("max_value", "DOUBLE"),
            ("grid_lat", "DOUBLE"),
            ("grid_lon", "DOUBLE"),
            ("distance_m", "DOUBLE"),
        ]
    } else if hourly {
        vec![
            ("variable", "VARCHAR"),
            ("lat", "DOUBLE"),
            ("lon", "DOUBLE"),
            ("valid_time", "TIMESTAMP"),
            ("value", "DOUBLE"),
            ("source_object", "VARCHAR"),
        ]
    } else {
        vec![
            ("variable", "VARCHAR"),
            ("lat", "DOUBLE"),
            ("lon", "DOUBLE"),
            ("time_bucket", "VARCHAR"),
            ("year", "INTEGER"),
            ("season", "VARCHAR"),
            ("value", "DOUBLE"),
            ("sample_count", "BIGINT"),
            ("min_value", "DOUBLE"),
            ("max_value", "DOUBLE"),
        ]
    };
    let attribution = entry.attribution.clone();
    SnapshotSidecarV1 {
        schema: omo_protocol::export::SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: kind,
        canonical_request_hash: hash,
        created_at: now_utc_rfc3339(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes,
            rows,
            columns: columns
                .into_iter()
                .map(|(name, data_type)| SnapshotColumn {
                    name: name.into(),
                    data_type: data_type.into(),
                })
                .collect(),
        },
        time_coverage: Some(json!({"min_time":start,"max_time":end})),
        catalog: Some(
            json!({"entry_ids":[entry.id],"version":version,"variables":[variable],"rollup":rollup}),
        ),
        spatial_scope: Some(serde_json::to_value(scope).unwrap_or_default()),
        sources: Some(json!({"objects":objects})),
        scan_metrics: Some(metrics),
        lineage: SnapshotLineage::default(),
        parameters: serde_json::Map::new().into_iter().collect(),
        diagnostics: vec![],
        engine: None,
        attribution,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ArchiveDeadline, recover_archive_staging, remote_physical_bytes, scan_query_id,
        validate_scan_id,
    };
    use crate::series::ScanMeasurement;
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn archive_deadline_interrupts_an_inflight_duckdb_query() {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let handle = conn.interrupt_handle();
        let deadline = ArchiveDeadline::new(Duration::from_millis(100), handle);
        let started = Instant::now();
        let query = conn.execute_batch("SELECT sum(hash(i)) FROM range(1000000000000) t(i)");
        assert!(
            query.is_err(),
            "deadline must interrupt the active DuckDB query"
        );
        assert!(deadline.expired());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn accounting_uses_unique_query_id_when_duckomo_scan_id_is_zero() {
        let first = ScanMeasurement {
            scan_id: Some(0),
            operation: Some("read_om".into()),
            data_bytes: None,
            physical_read_bytes: None,
            metadata_bytes: None,
            index_bytes: None,
            scan_complete: None,
            raw_metrics: json!({"legacy_v3":{"query_id":"2-4"}}),
        };
        let second = ScanMeasurement {
            raw_metrics: json!({"legacy_v3":{"query_id":"2-5"}}),
            ..first.clone()
        };
        assert_eq!(scan_query_id(&first).as_deref(), Some("2-4"));
        assert_ne!(scan_query_id(&first), scan_query_id(&second));
        let ambiguous = ScanMeasurement {
            raw_metrics: json!({}),
            ..first
        };
        assert_eq!(scan_query_id(&ambiguous), None);
    }

    #[test]
    fn archive_recovery_removes_only_owner_marked_staging_directories() {
        let dir = tempfile::tempdir().unwrap();
        let owned = dir.path().join("omo-archive-owned");
        std::fs::create_dir(&owned).unwrap();
        std::fs::write(owned.join(".omo-owner"), "omo-archive-staging/1\n").unwrap();
        std::fs::write(owned.join("part-000.parquet"), b"partial").unwrap();
        let foreign = dir.path().join("omo-archive-foreign");
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("payload"), b"keep").unwrap();
        let recovered = recover_archive_staging(dir.path()).unwrap();
        assert_eq!(recovered, vec![owned.clone()]);
        assert!(!owned.exists());
        assert!(foreign.join("payload").exists());
    }

    #[test]
    fn stale_and_missing_remote_accounting_fail_closed() {
        let mut previous = None;
        assert!(validate_scan_id(&mut previous, "q1").is_ok());
        assert!(validate_scan_id(&mut previous, "q2").is_ok());
        assert!(
            validate_scan_id(&mut previous, "q2")
                .unwrap_err()
                .to_string()
                .contains("stale")
        );
        let missing = ScanMeasurement {
            scan_id: Some(1),
            raw_metrics: json!({}),
            operation: None,
            data_bytes: None,
            physical_read_bytes: None,
            metadata_bytes: None,
            index_bytes: None,
            scan_complete: None,
        };
        assert_eq!(remote_physical_bytes(&missing), None);
        let present = ScanMeasurement {
            raw_metrics: json!({"remote_io":{"physical_bytes":123}}),
            ..missing
        };
        assert_eq!(remote_physical_bytes(&present), Some(123));
    }
}
