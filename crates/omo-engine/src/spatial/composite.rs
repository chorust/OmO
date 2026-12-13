use std::{fs, path::Path, time::Instant};

use omo_protocol::{
    snapshot::{
        CanonicalSnapshotKey, MaterializedSnapshotSummary, SnapshotColumn, SnapshotData,
        SnapshotKind, SnapshotLineage, SnapshotParent, SnapshotSidecarV1,
    },
    spatial::{BaselineMode, ColumnFilter, EventCompositeSpec},
    utc::now_utc_rfc3339,
};
use serde_json::json;

use super::SpatialError;
use crate::{
    conn::BootstrappedConn,
    series::quote_sql_literal,
    snapshot::{
        SnapshotError, SnapshotRequestLock, SnapshotStoreLock, canonical_request_hash,
        find_verified_snapshot, inspect_snapshot, parquet_path,
    },
};

#[derive(Clone, Debug)]
pub struct CompositeResult {
    pub snapshot: MaterializedSnapshotSummary,
    pub cache_hit: bool,
}

pub fn event_composite(
    conn: &BootstrappedConn,
    data_dir: &Path,
    spec: &EventCompositeSpec,
    force_refresh: bool,
) -> Result<CompositeResult, SpatialError> {
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    let source = inspect_snapshot(data_dir, &spec.source_snapshot_id)?;
    let _source_lock = SnapshotRequestLock::acquire(data_dir, &source.canonical_request_hash)?;
    let source = inspect_snapshot(data_dir, &spec.source_snapshot_id)?;
    if !matches!(
        source.snapshot_kind,
        SnapshotKind::ArchiveGridRollup | SnapshotKind::PolygonAggregate
    ) {
        return Err(SpatialError::Invalid(
            "event composite requires an archive rollup or polygon aggregate".into(),
        ));
    }
    let source_path = parquet_path(data_dir, &source.snapshot_id);
    if crate::snapshot::file_sha256(&source_path)? != source.data.sha256 {
        return Err(SnapshotError::Corrupt {
            snapshot_id: source.snapshot_id.clone(),
            detail: "Parquet digest mismatch".into(),
        }
        .into());
    }
    if !spec.zero_epsilon.is_finite() || spec.zero_epsilon < 0.0 {
        return Err(SpatialError::Invalid(
            "zero_epsilon must be finite and nonnegative".into(),
        ));
    }
    if spec.compute_rel_pct
        && spec
            .min_baseline_abs
            .is_none_or(|v| !v.is_finite() || v <= 0.0)
    {
        return Err(SpatialError::Invalid(
            "min_baseline_abs must be finite and positive when relative change is enabled".into(),
        ));
    }
    if !spec.consistency.consistent_min_ratio.is_finite()
        || !spec.consistency.leaning_min_ratio.is_finite()
        || spec.consistency.leaning_min_ratio > spec.consistency.consistent_min_ratio
        || spec.consistency.consistent_min_ratio > 1.0
        || spec.consistency.leaning_min_ratio < 0.0
    {
        return Err(SpatialError::Invalid(
            "consistency thresholds must satisfy 0 <= leaning <= consistent <= 1".into(),
        ));
    }
    let table = resolve_auxiliary(conn, data_dir, &spec.event_table.path_or_table_id)?;
    let mut vals = std::collections::BTreeMap::new();
    vals.insert("source_snapshot_id".into(), json!(source.snapshot_id));
    vals.insert("source_sha256".into(), json!(source.data.sha256));
    vals.insert("event_table_sha256".into(), json!(table.sha256));
    let mut canonical_spec = spec.clone();
    canonical_spec.force_refresh = false;
    canonical_spec.event_table.path_or_table_id = table.sha256.clone();
    vals.insert(
        "spec".into(),
        serde_json::to_value(canonical_spec).map_err(|e| SpatialError::Invalid(e.to_string()))?,
    );
    let key = CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::EventComposite,
        values: vals,
    };
    let hash = canonical_request_hash(&key)?;
    if !force_refresh {
        if let Some(s) = find_verified_snapshot(data_dir, &hash)? {
            return Ok(CompositeResult {
                snapshot: summary(s),
                cache_hit: true,
            });
        }
    }
    let connection = conn
        .connection()
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    let src_sql = quote_sql_literal(&source_path.to_string_lossy());
    let aux_sql = read_aux_sql(&table);
    let src_cols = source
        .data
        .columns
        .iter()
        .map(|c| c.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let aux_cols = table
        .columns
        .iter()
        .map(|c| c.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for col in [&spec.value_column, &spec.event_table.year_column] {
        if col == &spec.value_column && !src_cols.contains(col.as_str()) {
            return Err(SpatialError::Invalid(format!(
                "source value column `{col}` is absent"
            )));
        }
        if col == &spec.event_table.year_column && !aux_cols.contains(col.as_str()) {
            return Err(SpatialError::Invalid(format!(
                "event year column `{col}` is absent"
            )));
        }
    }
    if !src_cols.contains("year") {
        return Err(SpatialError::Invalid(
            "source snapshot lacks integer year".into(),
        ));
    }
    let polygon = source.snapshot_kind == SnapshotKind::PolygonAggregate;
    let entity = if polygon {
        "feature_id, feature_name"
    } else {
        "lat, lon"
    };
    let entity_group = entity;
    let src_slice: Option<&str> = spec
        .slice_column
        .as_deref()
        .filter(|c| src_cols.contains(c))
        .or_else(|| src_cols.contains("season").then_some("season"));
    if spec.slice_column.is_some() && src_slice.is_none() {
        return Err(SpatialError::Invalid(
            "requested source slice column is absent".into(),
        ));
    }
    let src_slice_expr = src_slice
        .map(|c| format!("coalesce({}::VARCHAR,'')", quote_ident(c)))
        .unwrap_or_else(|| "'all'::VARCHAR".into());
    let ev_slice_expr = if let Some(c) = &spec.event_table.slice_column {
        if !aux_cols.contains(c.as_str()) {
            return Err(SpatialError::Invalid(format!(
                "event slice column `{c}` is absent"
            )));
        }
        format!("coalesce({}::VARCHAR,'')", quote_ident(c))
    } else {
        "'all'::VARCHAR".into()
    };
    let event_year = quote_ident(&spec.event_table.year_column);
    let value = quote_ident(&spec.value_column);
    let value_type = source
        .data
        .columns
        .iter()
        .find(|c| c.name == spec.value_column)
        .map(|c| c.data_type.to_ascii_uppercase())
        .unwrap_or_default();
    if ![
        "TINYINT", "SMALLINT", "INTEGER", "BIGINT", "HUGEINT", "FLOAT", "DOUBLE", "DECIMAL", "REAL",
    ]
    .iter()
    .any(|t| value_type.starts_with(t))
    {
        return Err(SpatialError::Invalid(format!(
            "source value column `{}` must be numeric",
            spec.value_column
        )));
    }
    let bad_event_years = connection
        .query_row(
            &format!(
                "SELECT count(*) FROM {} WHERE try_cast({event_year} AS INTEGER) IS NULL",
                read_aux_sql(&table)
            ),
            [],
            |r| r.get::<_, u64>(0),
        )
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    if bad_event_years > 0 {
        return Err(SpatialError::Invalid(format!(
            "{bad_event_years} event years cannot be cast to INTEGER"
        )));
    }
    let duplicate_sql = format!(
        "SELECT count(*) FROM (SELECT {entity_group},year,{src_slice_expr} FROM read_parquet({src_sql}) GROUP BY {entity_group},year,{src_slice_expr} HAVING count(*)>1)"
    );
    let duplicates = connection
        .query_row(&duplicate_sql, [], |r| r.get::<_, u64>(0))
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    if duplicates > 0 {
        return Err(SpatialError::Invalid(format!(
            "source has {duplicates} duplicate entity/year/slice keys"
        )));
    }
    let filters = compile_filters(&spec.event_table.filter, &aux_cols)?;
    let aux_where = if filters.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", filters.join(" AND "))
    };
    let events_cte = if spec.event_table.slice_column.is_some() {
        format!(
            "events AS (SELECT DISTINCT {event_year}::INTEGER event_year,{ev_slice_expr} slice_key FROM {aux_sql}{aux_where})"
        )
    } else {
        format!(
            "events AS (SELECT DISTINCT e.{event_year}::INTEGER event_year,s.slice_key FROM (SELECT * FROM {aux_sql}{aux_where}) e CROSS JOIN (SELECT DISTINCT slice_key FROM src) s)"
        )
    };
    let baseline_where = match spec.baseline {
        BaselineMode::FixedPeriod {
            start_year,
            end_year,
        } if start_year <= end_year => format!("b.year BETWEEN {start_year} AND {end_year}"),
        BaselineMode::FixedPeriod { .. } => {
            return Err(SpatialError::Invalid(
                "fixed baseline start_year must not exceed end_year".into(),
            ));
        }
        BaselineMode::CenteredRollingWindow {
            half_window_years,
            exclude_event_year,
            min_baseline_years,
        } => {
            if min_baseline_years == 0 {
                return Err(SpatialError::Invalid(
                    "min_baseline_years must be positive".into(),
                ));
            }
            format!(
                "b.year BETWEEN e.event_year::BIGINT-{half_window_years} AND e.event_year::BIGINT+{half_window_years} AND ({} OR b.year<>e.event_year)",
                !exclude_event_year
            )
        }
    };
    let min_years = match spec.baseline {
        BaselineMode::FixedPeriod { .. } => 1,
        BaselineMode::CenteredRollingWindow {
            min_baseline_years, ..
        } => min_baseline_years,
    };
    let rel = spec.compute_rel_pct;
    let min_abs = spec.min_baseline_abs.unwrap_or(0.0);
    let eps = spec.zero_epsilon;
    let min_valid = spec.consistency.min_valid_events;
    if min_valid == 0 {
        return Err(SpatialError::Invalid(
            "min_valid_events must be positive".into(),
        ));
    }
    let consistent = spec.consistency.consistent_min_ratio;
    let leaning = spec.consistency.leaning_min_ratio;
    let consistent_count = spec
        .consistency
        .consistent_min_count
        .map(|n| format!(" AND same_sign_count >= {n}"))
        .unwrap_or_default();
    let slice_filter = spec
        .slice_filter
        .as_ref()
        .map(|xs| {
            if xs.is_empty() {
                " WHERE FALSE".to_owned()
            } else {
                format!(
                    " WHERE slice_key IN ({})",
                    xs.iter()
                        .map(|x| quote_sql_literal(x))
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
        })
        .unwrap_or_default();
    let (entity_cols, entity_x, entity_e, join_baseline, join_event, order_key) = if polygon {
        (
            "feature_id,feature_name",
            "x.feature_id,x.feature_name",
            "e.feature_id,e.feature_name",
            "b.feature_id=e.feature_id AND b.feature_name=e.feature_name",
            "v.feature_id=b.feature_id AND v.feature_name=b.feature_name",
            "feature_id",
        )
    } else {
        (
            "lat,lon",
            "x.lat,x.lon",
            "e.lat,e.lon",
            "b.lat=e.lat AND b.lon=e.lon",
            "v.lat=b.lat AND v.lon=b.lon",
            "lat,lon",
        )
    };
    let sql = format!(
        "WITH src0 AS (SELECT {entity_cols},year::INTEGER AS \"year\",{src_slice_expr} slice_key,{value}::DOUBLE value FROM read_parquet({src_sql}) WHERE {value} IS NULL OR isfinite({value})), src AS (SELECT * FROM src0{slice_filter}), {events_cte}, entities AS (SELECT DISTINCT {entity_group} FROM src), ev AS (SELECT {entity_x},e.event_year,e.slice_key FROM entities x CROSS JOIN events e), baseline AS (SELECT {entity_e},e.event_year,e.slice_key,count(b.value)::BIGINT baseline_n,CASE WHEN count(b.value)>={min_years} THEN avg(b.value) END mu,CASE WHEN count(b.value)>=greatest({min_years},2) THEN stddev_samp(b.value) END sigma FROM ev e LEFT JOIN src b ON {join_baseline} AND b.slice_key=e.slice_key AND {baseline_where} GROUP BY {entity_e},e.event_year,e.slice_key), event_values AS (SELECT b.*,v.value event_value FROM baseline b LEFT JOIN src v ON {join_event} AND v.year=b.event_year AND v.slice_key=b.slice_key), anomalies AS (SELECT *,event_value-mu anomaly,CASE WHEN event_value IS NOT NULL AND mu IS NOT NULL AND sigma>0 THEN (event_value-mu)/sigma END z_score,CASE WHEN {rel} AND event_value IS NOT NULL AND mu IS NOT NULL AND abs(mu)>={min_abs} THEN (event_value-mu)/mu*100.0 END rel_pct FROM event_values), event_stats AS (SELECT {entity_cols},slice_key,count(*)::BIGINT event_count,count(anomaly)::BIGINT valid_count,avg(anomaly) mean_anomaly,avg(z_score) std_anomaly,avg(rel_pct) rel_pct_change,count(*) FILTER(WHERE anomaly>{eps})::BIGINT positive_count,count(*) FILTER(WHERE anomaly< -{eps})::BIGINT negative_count,count(*) FILTER(WHERE anomaly IS NOT NULL AND abs(anomaly)<={eps})::BIGINT zero_count FROM anomalies GROUP BY {entity_cols},slice_key), tallies AS (SELECT *,greatest(positive_count,negative_count)::BIGINT same_sign_count,CASE WHEN positive_count>negative_count THEN 1 WHEN negative_count>positive_count THEN -1 ELSE 0 END::INTEGER dominant_sign FROM event_stats), ratios AS (SELECT *,same_sign_count::DOUBLE/NULLIF(valid_count,0) consistency_ratio FROM tallies) SELECT *,CASE WHEN valid_count<{min_valid} THEN 'insufficient_data' WHEN consistency_ratio>={consistent}{consistent_count} THEN 'consistent' WHEN consistency_ratio>={leaning} THEN 'leaning' ELSE 'inconsistent' END consistency_tier FROM ratios ORDER BY slice_key,{order_key}"
    );
    let started = Instant::now();
    let temp = tempfile::Builder::new()
        .prefix("omo-composite-")
        .tempdir_in(data_dir)
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    let out = temp.path().join("composite.parquet");
    let out_sql = quote_sql_literal(&out.to_string_lossy());
    connection
        .execute_batch(&format!("COPY ({sql}) TO {out_sql} (FORMAT PARQUET)"))
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    let rows = connection
        .query_row(
            &format!("SELECT count(*) FROM read_parquet({out_sql})"),
            [],
            |r| r.get::<_, u64>(0),
        )
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    let columns = describe(connection, &out_sql)?;
    let sidecar = SnapshotSidecarV1 {
        schema: omo_protocol::export::SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::EventComposite,
        canonical_request_hash: hash,
        created_at: now_utc_rfc3339(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes: fs::metadata(&out)
                .map_err(|e| SpatialError::Invalid(e.to_string()))?
                .len(),
            rows,
            columns,
        },
        time_coverage: source.time_coverage.clone(),
        catalog: source.catalog.clone(),
        spatial_scope: source.spatial_scope.clone(),
        sources: None,
        scan_metrics: Some(
            json!({"remote_requests":0,"remote_bytes":0,"elapsed_ms":started.elapsed().as_millis()}),
        ),
        lineage: SnapshotLineage {
            parent_snapshots: vec![SnapshotParent {
                snapshot_id: source.snapshot_id,
                parquet_sha256: source.data.sha256,
                canonical_request_hash: source.canonical_request_hash,
            }],
            auxiliary_table: Some(
                json!({"table_id":table.table_id,"sha256":table.sha256,"row_count":table.row_count,"columns":table.columns}),
            ),
            ..Default::default()
        },
        parameters: std::collections::BTreeMap::new(),
        diagnostics: vec![],
        engine: None,
        attribution: source.attribution,
    };
    let snapshot = crate::snapshot::publish_snapshot_locked(conn, data_dir, &key, sidecar, &out)?;
    Ok(CompositeResult {
        snapshot,
        cache_hit: false,
    })
}

fn resolve_auxiliary(
    conn: &BootstrappedConn,
    data_dir: &Path,
    key: &str,
) -> Result<omo_protocol::spatial::AuxiliaryTableRef, SpatialError> {
    let dir = data_dir.join("inputs/tables");
    if let Ok(entries) = fs::read_dir(&dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(key) {
                let path = e.path();
                let source = Path::new(&path);
                return crate::snapshot::inputs::stage_auxiliary(conn, data_dir, source)
                    .map_err(|e| SpatialError::Invalid(e.to_string()));
            }
        }
    }
    crate::snapshot::inputs::stage_auxiliary(conn, data_dir, Path::new(key))
        .map_err(|e| SpatialError::Invalid(e.to_string()))
}
fn read_aux_sql(table: &omo_protocol::spatial::AuxiliaryTableRef) -> String {
    let path = quote_sql_literal(&table.staged_path);
    match table.format {
        omo_protocol::spatial::AuxTableFormat::Csv => format!("read_csv_auto({path},header=true)"),
        _ => format!("read_parquet({path})"),
    }
}
fn compile_filters(
    filters: &[ColumnFilter],
    columns: &std::collections::BTreeSet<&str>,
) -> Result<Vec<String>, SpatialError> {
    filters
        .iter()
        .map(|f| {
            let col = match f {
                ColumnFilter::Eq { column, .. }
                | ColumnFilter::In { column, .. }
                | ColumnFilter::Gte { column, .. }
                | ColumnFilter::Lte { column, .. } => column,
            };
            if !columns.contains(col.as_str()) {
                return Err(SpatialError::Invalid(format!(
                    "event filter column `{col}` is absent"
                )));
            }
            let q = quote_ident(col);
            Ok(match f {
                ColumnFilter::Eq { value, .. } => {
                    validate_scalar(value)?;
                    format!("{q} IS NOT DISTINCT FROM {}", literal(value))
                }
                ColumnFilter::In { values, .. } => {
                    if values.is_empty() {
                        "FALSE".into()
                    } else {
                        for value in values {
                            validate_scalar(value)?;
                        }
                        format!(
                            "{q} IN ({})",
                            values.iter().map(literal).collect::<Vec<_>>().join(",")
                        )
                    }
                }
                ColumnFilter::Gte { value, .. } => {
                    if !value.is_finite() {
                        return Err(SpatialError::Invalid(
                            "event numeric filters must be finite".into(),
                        ));
                    }
                    format!("{q} >= {value}")
                }
                ColumnFilter::Lte { value, .. } => {
                    if !value.is_finite() {
                        return Err(SpatialError::Invalid(
                            "event numeric filters must be finite".into(),
                        ));
                    }
                    format!("{q} <= {value}")
                }
            })
        })
        .collect()
}
fn validate_scalar(v: &serde_json::Value) -> Result<(), SpatialError> {
    if v.is_array() || v.is_object() {
        Err(SpatialError::Invalid(
            "event filters support only scalar values".into(),
        ))
    } else {
        Ok(())
    }
}
fn literal(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "NULL".into(),
        serde_json::Value::Bool(x) => x.to_string(),
        serde_json::Value::Number(x) => x.to_string(),
        serde_json::Value::String(x) => quote_sql_literal(x),
        _ => "NULL".into(),
    }
}
fn quote_ident(v: &str) -> String {
    format!("\"{}\"", v.replace('"', "\"\""))
}
fn describe(conn: &duckdb::Connection, path: &str) -> Result<Vec<SnapshotColumn>, SpatialError> {
    let mut q = conn
        .prepare(&format!("DESCRIBE SELECT * FROM read_parquet({path})"))
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    q.query_map([], |r| {
        Ok(SnapshotColumn {
            name: r.get(0)?,
            data_type: r.get(1)?,
        })
    })
    .map_err(|e| SpatialError::Query(e.to_string()))?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| SpatialError::Query(e.to_string()))
}
fn summary(s: omo_protocol::snapshot::SnapshotSidecarV1) -> MaterializedSnapshotSummary {
    MaterializedSnapshotSummary {
        snapshot_id: s.snapshot_id,
        revision: s.revision,
        snapshot_kind: s.snapshot_kind,
        canonical_request_hash: s.canonical_request_hash,
        created_at: s.created_at,
        rows: s.data.rows,
        bytes: s.data.bytes,
        parquet_sha256: s.data.sha256,
    }
}
