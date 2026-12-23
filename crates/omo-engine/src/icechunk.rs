//! Read-only Icechunk v2 discovery, run resolution, and station-series reading via `duckice`.
//!
//! All Icechunk network access executes strictly inside the verified `duckice` DuckDB extension
//! loaded on a [`BootstrappedConn`]. This module never adds HTTP/Tokio dependencies to
//! `omo-engine`.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use omo_protocol::{
    map::{MapBbox, SourceLayout},
    mercator::normalize_lon,
    series::{
        CatalogEntry, EffectiveWindow, ForecastRun, ICECHUNK_LAYOUT_KIND, IcechunkCatalogItem,
        IcechunkCatalogListResult, IcechunkLayout, IcechunkVariableItem,
        IcechunkVariablesListResult, LeadStepSpec, NotReadyReason, Readiness,
        validate_anonymous_https_url,
    },
    utc::{format_utc_rfc3339, parse_utc_rfc3339},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    catalog::run::{RunError, RunRef, canonicalize_utc, parse_utc},
    conn::BootstrappedConn,
    grid::{MEAN_EARTH_RADIUS_M, sphere_haversine_f64_v1},
    map::{
        fetch::{FetchError, LoadedField, ScanMetrics, clip_bbox},
        field::{CachedField, GridValues, compute_stats},
        raster::RegularGrid,
    },
    series::{
        SeriesCancel, SeriesError, deduplicate_rows, normalize_longitude,
        plan_g::{MatchStatus, NoMatchReason, PlanGOutput, SeriesStation, StationMatch},
        quote_sql_literal,
        schema::StationSeriesRow,
    },
};

/// Maximum points accepted per `read_icechunk(..., points := [...])` call by DuckIce.
pub const MAX_POINTS_PER_BATCH: usize = 4096;
const MAX_CANDIDATE_CYCLES: usize = 8;

#[derive(Debug, Error)]
pub enum IcechunkError {
    #[error("icechunk capability is unavailable: {0}")]
    CapabilityUnavailable(String),
    #[error("invalid icechunk request or catalog layout: {0}")]
    Invalid(String),
    #[error("DuckDB failed during {stage}: {reason}")]
    DuckDb { stage: &'static str, reason: String },
}

pub fn list_stac_catalog(
    conn: &BootstrappedConn,
    catalog_url: &str,
) -> Result<IcechunkCatalogListResult, IcechunkError> {
    conn.require_icechunk()
        .map_err(|error| IcechunkError::CapabilityUnavailable(error.to_string()))?;
    let catalog_url = catalog_url.trim();
    validate_anonymous_https_url(catalog_url, "catalog_url").map_err(IcechunkError::Invalid)?;
    let db = conn
        .connection()
        .map_err(|error| IcechunkError::CapabilityUnavailable(error.to_string()))?;
    let sql = format!(
        "SELECT catalog_url, collection_id, version, title, repo_uri, license, \
                grid_hint, to_json(time_axes) AS time_axes_json, status, reason \
         FROM icechunk_catalog({})",
        quote_sql_literal(catalog_url)
    );
    let mut stmt = db.prepare(&sql).map_err(|error| IcechunkError::DuckDb {
        stage: "icechunk_catalog_prepare",
        reason: error.to_string(),
    })?;
    let rows = stmt
        .query_map([], |row| {
            let axes_json: Option<String> = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                axes_json,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })
        .map_err(|error| IcechunkError::DuckDb {
            stage: "icechunk_catalog_query",
            reason: error.to_string(),
        })?;
    let mut entries = Vec::new();
    for row in rows {
        let (
            row_catalog_url,
            collection_id,
            version,
            title,
            repo_uri,
            license,
            grid_hint,
            axes_json,
            status,
            reason,
        ) = row.map_err(|error| IcechunkError::DuckDb {
            stage: "icechunk_catalog_read",
            reason: error.to_string(),
        })?;
        let time_axes = parse_string_list_json(axes_json.as_deref());
        entries.push(IcechunkCatalogItem {
            catalog_url: row_catalog_url,
            collection_id,
            version,
            title,
            repo_uri,
            license,
            grid_hint,
            time_axes,
            status,
            reason,
        });
    }
    Ok(IcechunkCatalogListResult {
        catalog_url: catalog_url.to_owned(),
        entries,
    })
}

pub fn list_stac_variables(
    conn: &BootstrappedConn,
    catalog_url: &str,
    collection_id: &str,
) -> Result<IcechunkVariablesListResult, IcechunkError> {
    conn.require_icechunk()
        .map_err(|error| IcechunkError::CapabilityUnavailable(error.to_string()))?;
    let catalog_url = catalog_url.trim();
    let collection_id = collection_id.trim();
    validate_anonymous_https_url(catalog_url, "catalog_url").map_err(IcechunkError::Invalid)?;
    if collection_id.is_empty() {
        return Err(IcechunkError::Invalid(
            "collection_id must not be empty".to_owned(),
        ));
    }
    let db = conn
        .connection()
        .map_err(|error| IcechunkError::CapabilityUnavailable(error.to_string()))?;
    let sql = format!(
        "SELECT variable, to_json(dimensions) AS dimensions_json, units, status, reason \
         FROM icechunk_variables({}, catalog_url := {})",
        quote_sql_literal(collection_id),
        quote_sql_literal(catalog_url)
    );
    let mut stmt = db.prepare(&sql).map_err(|error| IcechunkError::DuckDb {
        stage: "icechunk_variables_prepare",
        reason: error.to_string(),
    })?;
    let rows = stmt
        .query_map([], |row| {
            let dims_json: Option<String> = row.get(1)?;
            Ok((
                row.get::<_, Option<String>>(0)?,
                dims_json,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|error| IcechunkError::DuckDb {
            stage: "icechunk_variables_query",
            reason: error.to_string(),
        })?;
    let mut variables = Vec::new();
    for row in rows {
        let (variable, dims_json, units, status, reason) =
            row.map_err(|error| IcechunkError::DuckDb {
                stage: "icechunk_variables_read",
                reason: error.to_string(),
            })?;
        let dimensions = parse_string_list_json(dims_json.as_deref());
        variables.push(IcechunkVariableItem {
            variable,
            dimensions,
            units,
            status,
            reason,
        });
    }
    Ok(IcechunkVariablesListResult {
        catalog_url: catalog_url.to_owned(),
        collection_id: collection_id.to_owned(),
        variables,
    })
}

fn parse_string_list_json(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        .unwrap_or_default()
}

pub fn require_icechunk_layout(entry: &CatalogEntry) -> Result<&IcechunkLayout, IcechunkError> {
    if entry.layout.kind != ICECHUNK_LAYOUT_KIND {
        return Err(IcechunkError::Invalid(format!(
            "catalog entry `{}` has layout kind `{}` (expected `{ICECHUNK_LAYOUT_KIND}`)",
            entry.id, entry.layout.kind
        )));
    }
    entry.icechunk_layout.as_ref().ok_or_else(|| {
        IcechunkError::Invalid(format!(
            "catalog entry `{}` is missing icechunk_layout",
            entry.id
        ))
    })
}

/// Format the leading source arguments for `read_icechunk(...)` or `read_icechunk_regions(...)`.
pub fn source_args_sql(
    layout: &IcechunkLayout,
    snapshot_override: Option<&str>,
    repo_uri_override: Option<&str>,
) -> Result<String, IcechunkError> {
    let mut parts = Vec::new();
    if let Some(repo_uri) = repo_uri_override.or(layout.repo_uri.as_deref()) {
        validate_anonymous_https_url(repo_uri, "repo_uri").map_err(IcechunkError::Invalid)?;
        parts.push(quote_sql_literal(repo_uri));
    } else if let (Some(collection_id), Some(catalog_url)) = (
        layout.collection_id.as_deref(),
        layout.catalog_url.as_deref(),
    ) {
        validate_anonymous_https_url(catalog_url, "catalog_url").map_err(IcechunkError::Invalid)?;
        if collection_id.trim().is_empty() {
            return Err(IcechunkError::Invalid(
                "collection_id must not be empty".to_owned(),
            ));
        }
        parts.push(quote_sql_literal(collection_id));
        parts.push(format!("catalog_url := {}", quote_sql_literal(catalog_url)));
    } else {
        return Err(IcechunkError::Invalid(
            "icechunk_layout must declare repo_uri or both catalog_url and collection_id"
                .to_owned(),
        ));
    }
    if let Some(snapshot_id) = snapshot_override.or(layout.snapshot_id.as_deref()) {
        parts.push(format!("snapshot_id := {}", quote_sql_literal(snapshot_id)));
    }
    if let Some(statistic) = layout.statistic.as_deref() {
        parts.push(format!("statistic := {}", quote_sql_literal(statistic)));
    }
    Ok(parts.join(", "))
}

/// Parse and validate an explicit whole-hour UTC `init_time`, returning
/// `(canonical_utc, cycle_hh, horizon_h)`.
pub fn parse_explicit_init_time(
    entry: &CatalogEntry,
    reference_time_utc: &str,
) -> Result<(String, String, u32), RunError> {
    let canonical = canonicalize_utc(reference_time_utc)?;
    let unix = parse_utc(&canonical)?;
    let (_, _, _, hour, minute, second) = omo_protocol::utc::unix_to_civil(unix);
    if minute != 0 || second != 0 {
        return Err(RunError::Invalid(format!(
            "icechunk init_time must be on a whole hour: {canonical}"
        )));
    }
    let cycle = format!("{hour:02}");
    let horizon_h = entry
        .cycles
        .get(&cycle)
        .copied()
        .or_else(|| entry.cycles.values().copied().max())
        .ok_or_else(|| RunError::Invalid(format!("catalog has no horizon for cycle {cycle}")))?;
    Ok((canonical, cycle, horizon_h))
}

/// Convert an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`) to a DuckDB `TIMESTAMPTZ` literal.
pub fn utc_to_timestamptz_sql(utc: &str) -> Result<String, IcechunkError> {
    let canonical = canonicalize_utc(utc)
        .map_err(|error| IcechunkError::Invalid(format!("invalid UTC init_time: {error}")))?;
    let body = canonical.trim_end_matches('Z').replace('T', " ");
    Ok(format!("TIMESTAMPTZ '{body}+00'"))
}

/// Generate up to `max_candidates` recent cycle timestamps stepping backwards from `now_unix`.
pub fn candidate_init_times(
    entry: &CatalogEntry,
    now_unix: i64,
    max_candidates: usize,
) -> Result<Vec<(String, String, u32)>, RunError> {
    let mut cycle_hours = Vec::new();
    for (cycle, &horizon) in &entry.cycles {
        let hour = cycle
            .parse::<u32>()
            .map_err(|_| RunError::Invalid(format!("invalid cycle key `{cycle}`")))?;
        if hour >= 24 {
            return Err(RunError::Invalid(format!("cycle hour out of range: {hour}")));
        }
        cycle_hours.push((hour, cycle.clone(), horizon));
    }
    if cycle_hours.is_empty() {
        return Err(RunError::Invalid(
            "icechunk catalog entry declares no forecast cycles".to_owned(),
        ));
    }
    cycle_hours.sort_by_key(|(hour, _, _)| *hour);

    let mut cursor_unix = now_unix.div_euclid(3600) * 3600;
    let mut out = Vec::with_capacity(max_candidates);
    // Search up to 72 hours back so sparse cycles (e.g. 00/12Z or daily 00Z) yield 8 candidates.
    for _ in 0..(24 * 10) {
        if out.len() >= max_candidates {
            break;
        }
        let (_, _, _, hour, _, _) = omo_protocol::utc::unix_to_civil(cursor_unix);
        if let Some((_, cycle, horizon)) = cycle_hours.iter().find(|(h, _, _)| *h == hour) {
            out.push((format_utc_rfc3339(cursor_unix), cycle.clone(), *horizon));
        }
        cursor_unix -= 3600;
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbedIcechunkRun {
    repo_uri: String,
    snapshot_id: String,
    valid_time_utc: String,
    units: Option<String>,
}

fn probe_init_time(
    conn: &BootstrappedConn,
    entry: &CatalogEntry,
    layout: &IcechunkLayout,
    reference_time_utc: &str,
    probe_lead: u32,
    snapshot_override: Option<&str>,
    repo_uri_override: Option<&str>,
) -> Result<ProbedIcechunkRun, RunError> {
    let db = conn
        .connection()
        .map_err(|error| RunError::CapabilityUnavailable(error.to_string()))?;
    let source_args = source_args_sql(layout, snapshot_override, repo_uri_override)
        .map_err(|error| RunError::Invalid(error.to_string()))?;
    let init_sql = utc_to_timestamptz_sql(reference_time_utc)
        .map_err(|error| RunError::Invalid(error.to_string()))?;
    let sql = format!(
        "SELECT repo_uri, snapshot_id, epoch_us(valid_time)::BIGINT, units \
         FROM read_icechunk({source_args}, variable := {}, init_time := {init_sql}, \
                            min_lead_hours := {probe_lead}, lead_hours := {probe_lead}, \
                            latitude := 0.0, longitude := 0.0, match := 'nearest') \
         LIMIT 1",
        quote_sql_literal(&entry.variable.name)
    );
    let result = db.query_row(&sql, [], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    });
    match result {
        Ok((repo_uri, snapshot_id, valid_us, units)) => Ok(ProbedIcechunkRun {
            repo_uri,
            snapshot_id,
            valid_time_utc: format_utc_rfc3339(valid_us.div_euclid(1_000_000)),
            units,
        }),
        Err(duckdb::Error::QueryReturnedNoRows) => Err(RunError::RunIncomplete {
            reference_time_utc: reference_time_utc.to_owned(),
        }),
        Err(error) => Err(classify_probe_error(
            &error.to_string(),
            &entry.variable.name,
            reference_time_utc,
        )),
    }
}

fn classify_probe_error(message: &str, variable: &str, reference_time_utc: &str) -> RunError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("init_time")
        || lower.contains("initialization time")
        || lower.contains("lead_time")
        || lower.contains("lead_hours")
        || lower.contains("selection")
    {
        return RunError::RunIncomplete {
            reference_time_utc: reference_time_utc.to_owned(),
        };
    }
    if lower.contains("variable") && (lower.contains("not found") || lower.contains("missing")) {
        return RunError::VariableMissing {
            variable: variable.to_owned(),
            reference_time_utc: reference_time_utc.to_owned(),
        };
    }
    RunError::Io(message.to_owned())
}

/// Build a deterministic valid-time schedule for an Icechunk run (`first_lead_h..=horizon_h`).
///
/// Uses `lead_steps` when declared in the catalog layout; otherwise emits uniform 1-hour steps
/// instead of assuming a model-specific cutover.
pub fn synthetic_icechunk_valid_times(
    reference_time_utc: &str,
    first_lead_h: u32,
    horizon_h: u32,
    lead_steps: &[LeadStepSpec],
    observed_valid_time: Option<&str>,
) -> Vec<String> {
    let Some(ref_unix) = parse_utc_rfc3339(reference_time_utc) else {
        return observed_valid_time
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default();
    };
    let mut times = BTreeSet::new();
    if let Some(observed) = observed_valid_time {
        times.insert(observed.to_owned());
    }
    let mut lead = first_lead_h;
    while lead <= horizon_h {
        times.insert(format_utc_rfc3339(ref_unix + i64::from(lead) * 3600));
        let step = if lead_steps.is_empty() {
            1
        } else {
            lead_steps
                .iter()
                .find(|segment| lead < segment.until_h)
                .or_else(|| lead_steps.last())
                .map_or(1, |segment| segment.step_h.max(1))
        };
        let next = lead.saturating_add(step);
        if next == lead {
            break;
        }
        lead = next;
    }
    times.into_iter().collect()
}

/// Resolve an Icechunk forecast run (`Explicit` or `LatestComplete`) through `duckice`.
pub fn resolve_icechunk_run(
    conn: &BootstrappedConn,
    entry: &CatalogEntry,
    run: RunRef,
) -> Result<ForecastRun, RunError> {
    conn.require_icechunk()
        .map_err(|error| RunError::CapabilityUnavailable(error.to_string()))?;
    let layout =
        require_icechunk_layout(entry).map_err(|error| RunError::Invalid(error.to_string()))?;

    let resolve_explicit = |reference_time_utc: &str| -> Result<ForecastRun, RunError> {
        let (canonical, cycle, horizon_h) = parse_explicit_init_time(entry, reference_time_utc)?;
        let probed = probe_init_time(
            conn,
            entry,
            layout,
            &canonical,
            layout.first_lead_h,
            None,
            None,
        )?;
        let valid_times = synthetic_icechunk_valid_times(
            &canonical,
            layout.first_lead_h,
            horizon_h,
            &layout.lead_steps,
            Some(&probed.valid_time_utc),
        );
        Ok(ForecastRun {
            reference_time_utc: canonical,
            cycle,
            horizon_h,
            valid_times,
            object_url: probed.repo_uri,
            meta_etag: Some(probed.snapshot_id),
        })
    };

    let probe_complete_candidate =
        |reference_time_utc: &str,
         cycle: String,
         horizon_h: u32,
         require_horizon: bool|
         -> Result<ForecastRun, RunError> {
            let lead = if require_horizon {
                horizon_h.max(layout.first_lead_h)
            } else {
                layout.first_lead_h
            };
            let probed = probe_init_time(conn, entry, layout, reference_time_utc, lead, None, None)?;
            let first_observed = if lead != layout.first_lead_h {
                let first = probe_init_time(
                    conn,
                    entry,
                    layout,
                    reference_time_utc,
                    layout.first_lead_h,
                    Some(&probed.snapshot_id),
                    Some(&probed.repo_uri),
                )?;
                first.valid_time_utc
            } else {
                probed.valid_time_utc.clone()
            };
            let valid_times = synthetic_icechunk_valid_times(
                reference_time_utc,
                layout.first_lead_h,
                horizon_h,
                &layout.lead_steps,
                Some(&first_observed),
            );
            Ok(ForecastRun {
                reference_time_utc: reference_time_utc.to_owned(),
                cycle,
                horizon_h,
                valid_times,
                object_url: probed.repo_uri,
                meta_etag: Some(probed.snapshot_id),
            })
        };

    match run {
        RunRef::Explicit(reference_time_utc) => resolve_explicit(&reference_time_utc),
        RunRef::LatestComplete => {
            if let Some(default_init) = layout.default_init_time_utc.as_deref() {
                return resolve_explicit(default_init);
            }
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let candidates = candidate_init_times(entry, now_unix, MAX_CANDIDATE_CYCLES)?;
            for (reference_time_utc, cycle, horizon_h) in &candidates {
                match probe_complete_candidate(reference_time_utc, cycle.clone(), *horizon_h, true) {
                    Ok(resolved) => return Ok(resolved),
                    Err(RunError::RunIncomplete { .. }) => continue,
                    Err(error) => return Err(error),
                }
            }
            // Dynamic STAC / direct Icechunk entries do not declare a verified horizon; if no
            // candidate reached the fallback cap, accept the newest cycle publishing first_lead_h.
            if entry.grid.points == 0 {
                for (reference_time_utc, cycle, horizon_h) in candidates {
                    match probe_complete_candidate(&reference_time_utc, cycle, horizon_h, false) {
                        Ok(resolved) => return Ok(resolved),
                        Err(RunError::RunIncomplete { .. }) => continue,
                        Err(error) => return Err(error),
                    }
                }
            }
            Err(RunError::NoCompleteRun)
        }
    }
}

pub fn check_icechunk_readiness(conn: &BootstrappedConn, entry: &CatalogEntry) -> Readiness {
    if !conn.capabilities().icechunk {
        let detail = conn
            .require_icechunk()
            .err()
            .map_or_else(|| "duckice capability is unavailable".into(), |e| e.to_string());
        return Readiness::NotReady {
            reason: NotReadyReason::RemoteUnavailable,
            detail,
        };
    }
    let layout = match require_icechunk_layout(entry) {
        Ok(layout) => layout,
        Err(error) => {
            return Readiness::NotReady {
                reason: NotReadyReason::GridMismatch,
                detail: error.to_string(),
            };
        }
    };
    if let (Some(catalog_url), Some(collection_id)) = (
        layout.catalog_url.as_deref(),
        layout.collection_id.as_deref(),
    ) {
        match list_stac_variables(conn, catalog_url, collection_id) {
            Ok(result) => {
                let declared = result
                    .variables
                    .iter()
                    .any(|item| item.variable.as_deref() == Some(entry.variable.name.as_str()));
                let missing_meta = result.variables.iter().all(|item| item.variable.is_none());
                if !declared && !missing_meta {
                    return Readiness::NotReady {
                        reason: NotReadyReason::VariableMissing,
                        detail: format!(
                            "variable `{}` is not declared by STAC collection `{collection_id}`",
                            entry.variable.name
                        ),
                    };
                }
            }
            Err(error) => {
                return Readiness::NotReady {
                    reason: NotReadyReason::LatestMissing,
                    detail: error.to_string(),
                };
            }
        }
    }
    match resolve_icechunk_run(conn, entry, RunRef::LatestComplete) {
        Ok(run) => Readiness::Ready { run },
        Err(RunError::CapabilityUnavailable(detail)) => Readiness::NotReady {
            reason: NotReadyReason::RemoteUnavailable,
            detail,
        },
        Err(RunError::VariableMissing {
            variable,
            reference_time_utc,
        }) => Readiness::NotReady {
            reason: NotReadyReason::VariableMissing,
            detail: format!("{variable} missing in {reference_time_utc}"),
        },
        Err(RunError::NoCompleteRun) => Readiness::NotReady {
            reason: NotReadyReason::NoCompleteRun,
            detail: format!(
                "no published Icechunk init_time found in the last {MAX_CANDIDATE_CYCLES} cycles"
            ),
        },
        Err(error) => Readiness::NotReady {
            reason: NotReadyReason::LatestMissing,
            detail: error.to_string(),
        },
    }
}

/// One raw row returned by `read_icechunk(..., points := [...], match := 'nearest')`.
#[derive(Clone, Debug, PartialEq)]
pub struct RawIcechunkPointRow {
    pub point_id: String,
    pub repo_uri: String,
    pub snapshot_id: String,
    pub variable: String,
    pub units: Option<String>,
    pub valid_time_us: i64,
    pub grid_lat: f64,
    pub grid_lon: f64,
    pub requested_lat: f64,
    pub requested_lon: f64,
    pub value: Option<f64>,
}

/// Complete output of `PlanIcechunk` station series extraction.
#[derive(Clone, Debug, PartialEq)]
pub struct IcechunkSeriesOutput {
    pub plan_output: PlanGOutput,
    pub resolved_repo_uri: String,
    pub resolved_snapshot_id: String,
    pub observed_valid_times: Vec<String>,
    pub observed_units: Option<String>,
    pub statistic: Option<String>,
    pub batches_executed: usize,
}

/// Build the `points := [...]` SQL expression for a batch of valid stations.
pub fn build_points_sql(stations: &[SeriesStation]) -> String {
    stations
        .iter()
        .map(|station| {
            let lon = normalize_longitude(station.longitude);
            format!(
                "struct_pack(id := {}, latitude := {:.12}::DOUBLE, longitude := {:.12}::DOUBLE)",
                quote_sql_literal(&station.station_id),
                station.latitude,
                lon
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build the `read_icechunk` SQL query for one batch of stations.
#[allow(clippy::too_many_arguments)]
pub fn build_batch_points_sql(
    layout: &IcechunkLayout,
    variable: &str,
    reference_time_utc: &str,
    window: &EffectiveWindow,
    stations: &[SeriesStation],
    snapshot_override: Option<&str>,
    repo_uri_override: Option<&str>,
) -> Result<String, IcechunkError> {
    if stations.is_empty() {
        return Err(IcechunkError::Invalid(
            "station batch must not be empty".to_owned(),
        ));
    }
    if stations.len() > MAX_POINTS_PER_BATCH {
        return Err(IcechunkError::Invalid(format!(
            "station batch of {} exceeds DuckIce limit {MAX_POINTS_PER_BATCH}",
            stations.len()
        )));
    }
    let source_args = source_args_sql(layout, snapshot_override, repo_uri_override)?;
    let init_sql = utc_to_timestamptz_sql(reference_time_utc)?;
    let points_sql = build_points_sql(stations);
    Ok(format!(
        "SELECT point_id, repo_uri, snapshot_id, variable, units, \
                epoch_us(valid_time)::BIGINT AS valid_time_us, \
                latitude::DOUBLE, longitude::DOUBLE, \
                requested_latitude::DOUBLE, requested_longitude::DOUBLE, \
                value::DOUBLE \
         FROM read_icechunk({source_args}, \
                            variable := {}, \
                            init_time := {init_sql}, \
                            min_lead_hours := {}, \
                            lead_hours := {}, \
                            points := [{points_sql}], \
                            match := 'nearest')",
        quote_sql_literal(variable),
        window.effective[0],
        window.effective[1],
    ))
}

/// Pure assembly from raw DuckIce batch-point rows into OmO's C-10 `station_series` schema.
pub fn assemble_icechunk_series(
    stations: &[SeriesStation],
    raw_rows: &[RawIcechunkPointRow],
    variable: &str,
    max_distance_m: f64,
    fallback_repo_uri: &str,
    fallback_snapshot_id: &str,
    statistic: Option<String>,
    batches_executed: usize,
) -> Result<IcechunkSeriesOutput, SeriesError> {
    let mut by_station: BTreeMap<&str, Vec<&RawIcechunkPointRow>> = BTreeMap::new();
    let mut resolved_repo_uri = String::new();
    let mut resolved_snapshot_id = String::new();
    let mut observed_units = None;
    let mut observed_valid_set = BTreeSet::new();

    for row in raw_rows {
        if resolved_repo_uri.is_empty() && !row.repo_uri.is_empty() {
            resolved_repo_uri = row.repo_uri.clone();
        }
        if resolved_snapshot_id.is_empty() && !row.snapshot_id.is_empty() {
            resolved_snapshot_id = row.snapshot_id.clone();
        } else if !resolved_snapshot_id.is_empty()
            && !row.snapshot_id.is_empty()
            && resolved_snapshot_id != row.snapshot_id
        {
            return Err(SeriesError::SourceChanged(format!(
                "icechunk snapshot changed mid-read: {resolved_snapshot_id} -> {}",
                row.snapshot_id
            )));
        }
        if observed_units.is_none() && row.units.is_some() {
            observed_units = row.units.clone();
        }
        observed_valid_set.insert(format_utc_rfc3339(row.valid_time_us.div_euclid(1_000_000)));
        by_station
            .entry(row.point_id.as_str())
            .or_default()
            .push(row);
    }

    if resolved_repo_uri.is_empty() {
        resolved_repo_uri = fallback_repo_uri.to_owned();
    }
    if resolved_snapshot_id.is_empty() {
        resolved_snapshot_id = fallback_snapshot_id.to_owned();
    }

    let mut matches = Vec::with_capacity(stations.len());
    let mut series_rows = Vec::new();
    for station in stations {
        if !station.latitude.is_finite()
            || !station.longitude.is_finite()
            || !(-90.0..=90.0).contains(&station.latitude)
        {
            matches.push(StationMatch {
                station_id: station.station_id.clone(),
                status: MatchStatus::NoMatch,
                flat_index: None,
                grid_lat: None,
                grid_lon: None,
                distance_m: None,
                reason: Some(NoMatchReason::InvalidCoordinate),
            });
            continue;
        }
        let Some(station_rows) = by_station.get(station.station_id.as_str()) else {
            matches.push(StationMatch {
                station_id: station.station_id.clone(),
                status: MatchStatus::NoMatch,
                flat_index: None,
                grid_lat: None,
                grid_lon: None,
                distance_m: None,
                reason: Some(NoMatchReason::MissingSourceData),
            });
            continue;
        };
        let first = station_rows[0];
        let grid_lat = first.grid_lat;
        let grid_lon = normalize_longitude(first.grid_lon);
        let distance_m = sphere_haversine_f64_v1(
            normalize_longitude(station.longitude),
            station.latitude,
            grid_lon,
            grid_lat,
            MEAN_EARTH_RADIUS_M,
        );
        if distance_m > max_distance_m {
            matches.push(StationMatch {
                station_id: station.station_id.clone(),
                status: MatchStatus::NoMatch,
                flat_index: None,
                grid_lat: Some(grid_lat),
                grid_lon: Some(grid_lon),
                distance_m: Some(distance_m),
                reason: Some(NoMatchReason::BeyondMaxDistance),
            });
            continue;
        }
        matches.push(StationMatch {
            station_id: station.station_id.clone(),
            status: MatchStatus::Matched,
            flat_index: None,
            grid_lat: Some(grid_lat),
            grid_lon: Some(grid_lon),
            distance_m: Some(distance_m),
            reason: None,
        });
        for row in station_rows {
            let valid_time_utc = format_utc_rfc3339(row.valid_time_us.div_euclid(1_000_000));
            let row_grid_lon = normalize_longitude(row.grid_lon);
            let value = row.value.filter(|v| v.is_finite());
            series_rows.push(StationSeriesRow {
                station_id: station.station_id.clone(),
                variable: variable.to_owned(),
                valid_time_utc,
                value,
                grid_lat: Some(row.grid_lat),
                grid_lon: Some(row_grid_lon),
                distance_m: Some(distance_m),
                source_object: Some(row.repo_uri.clone()),
                object_version: Some(row.snapshot_id.clone()),
            });
        }
    }

    let (mut rows, _) = deduplicate_rows(series_rows)?;
    rows.sort_by(|left, right| {
        left.station_id
            .cmp(&right.station_id)
            .then_with(|| left.valid_time_utc.cmp(&right.valid_time_utc))
    });
    for row in &rows {
        row.validate()?;
    }

    Ok(IcechunkSeriesOutput {
        plan_output: PlanGOutput { rows, matches },
        resolved_repo_uri,
        resolved_snapshot_id,
        observed_valid_times: observed_valid_set.into_iter().collect(),
        observed_units,
        statistic,
        batches_executed,
    })
}

/// Execute `PlanIcechunk` station series extraction through `duckice`.
#[allow(clippy::too_many_arguments)]
pub fn run_station_series(
    conn: &BootstrappedConn,
    entry: &CatalogEntry,
    stations: &[SeriesStation],
    reference_time_utc: &str,
    pinned_repo_uri: Option<&str>,
    pinned_snapshot_id: Option<&str>,
    window: &EffectiveWindow,
    max_distance_m: f64,
    cancel: Option<&SeriesCancel>,
) -> Result<IcechunkSeriesOutput, SeriesError> {
    conn.require_icechunk().map_err(|error| SeriesError::DuckDb {
        stage: "icechunk_capability",
        reason: error.to_string(),
    })?;
    let layout = require_icechunk_layout(entry)
        .map_err(|error| SeriesError::InvalidInput(error.to_string()))?;
    if parse_utc_rfc3339(reference_time_utc).is_none() {
        return Err(SeriesError::InvalidInput(format!(
            "invalid UTC reference_time_utc `{reference_time_utc}`"
        )));
    }
    if let Some(cancel) = cancel {
        cancel.check()?;
    }

    let valid_stations: Vec<SeriesStation> = stations
        .iter()
        .filter(|station| {
            station.latitude.is_finite()
                && station.longitude.is_finite()
                && (-90.0..=90.0).contains(&station.latitude)
        })
        .cloned()
        .collect();

    let mut active_repo_uri = pinned_repo_uri
        .map(str::to_owned)
        .or_else(|| layout.repo_uri.clone());
    let mut active_snapshot_id = pinned_snapshot_id
        .map(str::to_owned)
        .or_else(|| layout.snapshot_id.clone());
    let mut raw_rows = Vec::new();
    let mut batches_executed = 0usize;

    let db = conn.connection().map_err(|error| SeriesError::DuckDb {
        stage: "icechunk_series_conn",
        reason: error.to_string(),
    })?;

    for batch in valid_stations.chunks(MAX_POINTS_PER_BATCH) {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let sql = build_batch_points_sql(
            layout,
            &entry.variable.name,
            reference_time_utc,
            window,
            batch,
            active_snapshot_id.as_deref(),
            active_repo_uri.as_deref(),
        )
        .map_err(|error| SeriesError::InvalidInput(error.to_string()))?;

        let mut stmt = db.prepare(&sql).map_err(|error| SeriesError::DuckDb {
            stage: "icechunk_series_prepare",
            reason: error.to_string(),
        })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok(RawIcechunkPointRow {
                    point_id: row.get::<_, String>(0)?,
                    repo_uri: row.get::<_, String>(1)?,
                    snapshot_id: row.get::<_, String>(2)?,
                    variable: row.get::<_, String>(3)?,
                    units: row.get::<_, Option<String>>(4)?,
                    valid_time_us: row.get::<_, i64>(5)?,
                    grid_lat: row.get::<_, f64>(6)?,
                    grid_lon: row.get::<_, f64>(7)?,
                    requested_lat: row.get::<_, f64>(8)?,
                    requested_lon: row.get::<_, f64>(9)?,
                    value: row.get::<_, Option<f64>>(10)?,
                })
            })
            .map_err(|error| SeriesError::DuckDb {
                stage: "icechunk_series_query",
                reason: error.to_string(),
            })?;
        for item in mapped {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let row = item.map_err(|error| SeriesError::DuckDb {
                stage: "icechunk_series_read",
                reason: error.to_string(),
            })?;
            if active_repo_uri.is_none() && !row.repo_uri.is_empty() {
                active_repo_uri = Some(row.repo_uri.clone());
            }
            if active_snapshot_id.is_none() && !row.snapshot_id.is_empty() {
                active_snapshot_id = Some(row.snapshot_id.clone());
            }
            raw_rows.push(row);
        }
        batches_executed += 1;
    }

    assemble_icechunk_series(
        stations,
        &raw_rows,
        &entry.variable.name,
        max_distance_m,
        active_repo_uri.as_deref().unwrap_or_default(),
        active_snapshot_id.as_deref().unwrap_or_default(),
        layout.statistic.clone(),
        batches_executed,
    )
}

// ---- Phase C: Regional bbox field fetch & Spec 009 ZarrChunk slice selector ---------------

const MAX_GRID_CELLS: usize = 25_000_000;
const MAX_LEAD_HOURS: u64 = 2400;

/// Validated Icechunk slice derived from `DataSourceSpec::ZarrChunk`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IcechunkZarrSlice {
    pub layout: IcechunkLayout,
    pub variable: String,
    pub init_time_utc: String,
    pub lead_hours: u32,
}

fn optional_nonempty_str(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, IcechunkError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed
                    .bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            {
                Err(IcechunkError::Invalid(format!(
                    "selector.{key} must be a non-empty token without whitespace"
                )))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(IcechunkError::Invalid(format!(
            "selector.{key} must be a string"
        ))),
    }
}

impl IcechunkZarrSlice {
    /// Parse and validate an Icechunk slice from `DataSourceSpec::ZarrChunk` fields.
    pub fn parse(store_url: &str, variable: &str, selector: &Value) -> Result<Self, IcechunkError> {
        let variable = variable.trim();
        if variable.is_empty() {
            return Err(IcechunkError::Invalid(
                "ZarrChunk variable must not be empty".to_owned(),
            ));
        }
        let obj = selector.as_object().ok_or_else(|| {
            IcechunkError::Invalid(
                "ZarrChunk Icechunk selector must be a JSON object with init_time_utc and lead_hours (or valid_time_utc)"
                    .to_owned(),
            )
        })?;

        let raw_init = obj
            .get("init_time_utc")
            .or_else(|| obj.get("init_time"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                IcechunkError::Invalid("ZarrChunk selector requires string `init_time_utc`".into())
            })?;
        let init_time_utc = canonicalize_utc(raw_init).map_err(|error| {
            IcechunkError::Invalid(format!("invalid selector.init_time_utc: {error}"))
        })?;
        let init_unix = parse_utc(&init_time_utc).map_err(|error| {
            IcechunkError::Invalid(format!("invalid selector.init_time_utc: {error}"))
        })?;

        let lead_hours = if let Some(value) = obj.get("lead_hours").or_else(|| obj.get("lead_h")) {
            let raw = value.as_u64().ok_or_else(|| {
                IcechunkError::Invalid("selector.lead_hours must be a non-negative integer".into())
            })?;
            if raw > MAX_LEAD_HOURS {
                return Err(IcechunkError::Invalid(format!(
                    "selector.lead_hours {raw} exceeds maximum {MAX_LEAD_HOURS}"
                )));
            }
            raw as u32
        } else if let Some(valid_str) = obj.get("valid_time_utc").and_then(Value::as_str) {
            let canonical_valid = canonicalize_utc(valid_str).map_err(|error| {
                IcechunkError::Invalid(format!("invalid selector.valid_time_utc: {error}"))
            })?;
            let valid_unix = parse_utc(&canonical_valid).map_err(|error| {
                IcechunkError::Invalid(format!("invalid selector.valid_time_utc: {error}"))
            })?;
            let delta = valid_unix - init_unix;
            if delta < 0 || delta % 3600 != 0 {
                return Err(IcechunkError::Invalid(format!(
                    "selector.valid_time_utc ({canonical_valid}) must be a whole number of hours at or after init_time_utc ({init_time_utc})"
                )));
            }
            let hours = (delta / 3600) as u64;
            if hours > MAX_LEAD_HOURS {
                return Err(IcechunkError::Invalid(format!(
                    "derived lead_hours {hours} exceeds maximum {MAX_LEAD_HOURS}"
                )));
            }
            hours as u32
        } else {
            return Err(IcechunkError::Invalid(
                "ZarrChunk selector requires integer `lead_hours` or `valid_time_utc`".into(),
            ));
        };

        let snapshot_id = optional_nonempty_str(obj, "snapshot_id")?;
        let statistic = optional_nonempty_str(obj, "statistic")?;
        let catalog_url = optional_nonempty_str(obj, "catalog_url")?;
        let selector_collection = optional_nonempty_str(obj, "collection_id")?;

        let store_trimmed = store_url.trim();
        let (repo_uri, final_catalog_url, final_collection_id) =
            if store_trimmed.starts_with("https://") {
                validate_anonymous_https_url(store_trimmed, "ZarrChunk store_url")
                    .map_err(IcechunkError::Invalid)?;
                if let Some(ref cat) = catalog_url {
                    validate_anonymous_https_url(cat, "selector.catalog_url")
                        .map_err(IcechunkError::Invalid)?;
                }
                (Some(store_trimmed.to_owned()), catalog_url, selector_collection)
            } else if let Some(cat) = catalog_url {
                validate_anonymous_https_url(&cat, "selector.catalog_url")
                    .map_err(IcechunkError::Invalid)?;
                let col = selector_collection.unwrap_or_else(|| store_trimmed.to_owned());
                if col.is_empty()
                    || col.contains("://")
                    || col
                        .bytes()
                        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
                {
                    return Err(IcechunkError::Invalid(
                        "STAC collection_id must be a non-empty identifier without scheme or whitespace"
                            .into(),
                    ));
                }
                (None, Some(cat), Some(col))
            } else {
                return Err(IcechunkError::Invalid(
                    "ZarrChunk store_url must be an anonymous https:// Icechunk repository URI or a STAC collection_id with selector.catalog_url"
                        .into(),
                ));
            };

        let available_statistics = statistic.iter().cloned().collect();
        Ok(Self {
            layout: IcechunkLayout {
                repo_uri,
                catalog_url: final_catalog_url,
                collection_id: final_collection_id,
                snapshot_id,
                statistic,
                available_statistics,
                first_lead_h: lead_hours,
                lead_steps: Vec::new(),
                default_init_time_utc: Some(init_time_utc.clone()),
            },
            variable: variable.to_owned(),
            init_time_utc,
            lead_hours,
        })
    }
}

/// Build the `read_icechunk(..., bbox := [west, south, east, north])` SQL query for one longitude span.
#[allow(clippy::too_many_arguments)]
pub fn build_bbox_slice_sql(
    layout: &IcechunkLayout,
    variable: &str,
    reference_time_utc: &str,
    lead_hours: u32,
    lon_span: [f64; 2],
    lat_min: f64,
    lat_max: f64,
    snapshot_override: Option<&str>,
    repo_uri_override: Option<&str>,
) -> Result<String, IcechunkError> {
    if !(lat_min.is_finite()
        && lat_max.is_finite()
        && lon_span[0].is_finite()
        && lon_span[1].is_finite())
        || lat_min < -90.0
        || lat_max > 90.0
        || lat_min > lat_max
        || lon_span[0] < -180.0
        || lon_span[1] > 180.0
        || lon_span[0] > lon_span[1]
    {
        return Err(IcechunkError::Invalid(format!(
            "invalid Icechunk bbox span: lat=[{lat_min}, {lat_max}], lon=[{}, {}]",
            lon_span[0], lon_span[1]
        )));
    }
    let source_args = source_args_sql(layout, snapshot_override, repo_uri_override)?;
    let init_sql = utc_to_timestamptz_sql(reference_time_utc)?;
    Ok(format!(
        "SELECT repo_uri, snapshot_id, units, epoch_us(valid_time)::BIGINT AS valid_time_us, \
                latitude::DOUBLE, longitude::DOUBLE, value::DOUBLE \
         FROM read_icechunk({source_args}, \
                            variable := {}, \
                            init_time := {init_sql}, \
                            min_lead_hours := {lead_hours}, \
                            lead_hours := {lead_hours}, \
                            bbox := [{:.8}, {:.8}, {:.8}, {:.8}])",
        quote_sql_literal(variable),
        lon_span[0],
        lat_min,
        lon_span[1],
        lat_max,
    ))
}

/// Raw `(lon, lat, value)` rows and pinned Icechunk provenance returned by a bbox read.
#[derive(Clone, Debug)]
pub struct IcechunkBboxOutput {
    pub points: Vec<(f64, f64, f32)>,
    pub resolved_repo_uri: String,
    pub resolved_snapshot_id: String,
    pub observed_valid_time_utc: String,
    pub observed_units: Option<String>,
    pub spans_executed: usize,
    pub query_ms_sum: u64,
}

/// Pad a `MapBbox` by `pad_deg` degrees on every side while preserving valid `[-180, 180]` spans.
pub fn pad_bbox_deg(bbox: &MapBbox, pad_deg: f64) -> MapBbox {
    let pad = pad_deg.max(0.0);
    let lat_min = (bbox.lat_min - pad).clamp(-90.0, 90.0);
    let lat_max = (bbox.lat_max + pad).clamp(-90.0, 90.0);
    let lon_spans = match bbox.lon_spans.as_slice() {
        [] => vec![[-180.0, 180.0]],
        [[lo, hi]] => {
            if (*hi - *lo) + 2.0 * pad >= 360.0 - 1e-6 {
                vec![[-180.0, 180.0]]
            } else {
                let new_lo = *lo - pad;
                let new_hi = *hi + pad;
                if new_lo < -180.0 {
                    vec![[new_lo + 360.0, 180.0], [-180.0, new_hi.min(180.0)]]
                } else if new_hi > 180.0 {
                    vec![[new_lo.max(-180.0), 180.0], [-180.0, new_hi - 360.0]]
                } else {
                    vec![[new_lo, new_hi]]
                }
            }
        }
        spans => {
            // Two antimeridian-crossing spans: expand the non-±180° edges.
            let mut expanded: Vec<[f64; 2]> = spans
                .iter()
                .map(|&[lo, hi]| {
                    let nlo = if (lo - -180.0).abs() < 1e-6 {
                        -180.0
                    } else {
                        (lo - pad).max(-180.0)
                    };
                    let nhi = if (hi - 180.0).abs() < 1e-6 {
                        180.0
                    } else {
                        (hi + pad).min(180.0)
                    };
                    [nlo, nhi]
                })
                .collect();
            let total: f64 = expanded.iter().map(|[lo, hi]| (hi - lo).max(0.0)).sum();
            if total >= 360.0 - 1e-6 {
                expanded = vec![[-180.0, 180.0]];
            }
            expanded
        }
    };
    MapBbox {
        lat_min,
        lat_max,
        lon_spans,
    }
}

/// Fetch one single-timestep Icechunk bbox slice across 1 or 2 `lon_spans`, pinning `snapshot_id`.
#[allow(clippy::too_many_arguments)]
pub fn fetch_bbox_slice(
    conn: &BootstrappedConn,
    layout: &IcechunkLayout,
    variable: &str,
    reference_time_utc: &str,
    lead_hours: u32,
    bbox: &MapBbox,
    pinned_repo_uri: Option<&str>,
    pinned_snapshot_id: Option<&str>,
    cancel: Option<&SeriesCancel>,
) -> Result<IcechunkBboxOutput, FetchError> {
    conn.require_icechunk().map_err(|error| FetchError::DuckDb {
        stage: "icechunk_bbox_capability",
        reason: error.to_string(),
    })?;
    if bbox.lon_spans.is_empty() {
        return Err(FetchError::InvalidInput(
            "Icechunk bbox must contain at least one longitude span".into(),
        ));
    }
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    let db = conn.connection().map_err(|error| FetchError::DuckDb {
        stage: "icechunk_bbox_conn",
        reason: error.to_string(),
    })?;

    let mut active_repo_uri = pinned_repo_uri
        .map(str::to_owned)
        .or_else(|| layout.repo_uri.clone());
    let mut active_snapshot_id = pinned_snapshot_id
        .map(str::to_owned)
        .or_else(|| layout.snapshot_id.clone());
    let mut resolved_repo_uri = String::new();
    let mut resolved_snapshot_id = String::new();
    let mut observed_valid_time_utc = String::new();
    let mut observed_units = None;
    let mut points = Vec::new();
    let mut spans_executed = 0usize;
    let mut query_ms_sum = 0u64;

    for &lon_span in &bbox.lon_spans {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let sql = build_bbox_slice_sql(
            layout,
            variable,
            reference_time_utc,
            lead_hours,
            lon_span,
            bbox.lat_min,
            bbox.lat_max,
            active_snapshot_id.as_deref(),
            active_repo_uri.as_deref(),
        )
        .map_err(|error| FetchError::InvalidInput(error.to_string()))?;

        let started = Instant::now();
        let mut stmt = db.prepare(&sql).map_err(|error| {
            classify_bbox_duckdb_error("icechunk_bbox_prepare", error.to_string())
        })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, Option<f64>>(6)?,
                ))
            })
            .map_err(|error| {
                classify_bbox_duckdb_error("icechunk_bbox_query", error.to_string())
            })?;

        for item in mapped {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let (repo_uri, snapshot_id, units, valid_us, lat, lon, val_opt) =
                item.map_err(|error| {
                    classify_bbox_duckdb_error("icechunk_bbox_read", error.to_string())
                })?;
            if resolved_repo_uri.is_empty() && !repo_uri.is_empty() {
                resolved_repo_uri = repo_uri.clone();
            }
            if active_repo_uri.is_none() && !repo_uri.is_empty() {
                active_repo_uri = Some(repo_uri);
            }
            if resolved_snapshot_id.is_empty() && !snapshot_id.is_empty() {
                resolved_snapshot_id = snapshot_id.clone();
            } else if !resolved_snapshot_id.is_empty()
                && !snapshot_id.is_empty()
                && resolved_snapshot_id != snapshot_id
            {
                return Err(FetchError::SourceChanged(format!(
                    "icechunk snapshot changed across bbox spans: {resolved_snapshot_id} -> {snapshot_id}"
                )));
            }
            if active_snapshot_id.is_none() && !snapshot_id.is_empty() {
                active_snapshot_id = Some(snapshot_id);
            }
            if observed_units.is_none() && units.is_some() {
                observed_units = units;
            }
            if observed_valid_time_utc.is_empty() {
                observed_valid_time_utc = format_utc_rfc3339(valid_us.div_euclid(1_000_000));
            }
            let value = val_opt
                .filter(|v| v.is_finite())
                .map_or(f32::NAN, |v| v as f32);
            points.push((normalize_lon(lon), lat, value));
        }
        query_ms_sum += started.elapsed().as_millis() as u64;
        spans_executed += 1;
    }

    if points.is_empty() {
        return Err(FetchError::ValidTimeUnavailable(format!(
            "icechunk returned no rows for init_time={reference_time_utc} lead_hours={lead_hours}"
        )));
    }
    if resolved_repo_uri.is_empty() {
        resolved_repo_uri = active_repo_uri.unwrap_or_default();
    }
    if resolved_snapshot_id.is_empty() {
        resolved_snapshot_id = active_snapshot_id.unwrap_or_default();
    }
    if observed_valid_time_utc.is_empty()
        && let Some(ref_unix) = parse_utc_rfc3339(reference_time_utc)
    {
        observed_valid_time_utc = format_utc_rfc3339(ref_unix + i64::from(lead_hours) * 3600);
    }

    Ok(IcechunkBboxOutput {
        points,
        resolved_repo_uri,
        resolved_snapshot_id,
        observed_valid_time_utc,
        observed_units,
        spans_executed,
        query_ms_sum,
    })
}

fn classify_bbox_duckdb_error(stage: &'static str, reason: String) -> FetchError {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("interrupt") {
        return FetchError::Cancelled;
    }
    if lower.contains("init_time")
        || lower.contains("initialization time")
        || lower.contains("lead_time")
        || lower.contains("lead_hours")
        || lower.contains("selection")
    {
        return FetchError::ValidTimeUnavailable(reason);
    }
    FetchError::DuckDb { stage, reason }
}

/// Assemble `(lon, lat, value)` points fetched over `bbox` into a north-up cyclic [`RegularGrid`].
///
/// Correctly handles both standard single-span bboxes and antimeridian-crossing two-span bboxes
/// (`[[west, 180], [-180, east]]`) by ordering longitudes cyclically from the bbox's western edge.
pub fn regular_grid_from_bbox_points(
    points: &[(f64, f64, f32)],
    bbox: &MapBbox,
) -> Result<RegularGrid, FetchError> {
    const TOL_STEPS: f64 = 0.02;
    const DEDUP_EPS: f64 = 1e-7;

    if points.len() < 4 {
        return Err(FetchError::GridMismatch(
            "icechunk bbox slice returned fewer than 4 grid points".into(),
        ));
    }

    let anchor_west = if bbox.lon_spans.len() >= 2 {
        bbox.lon_spans
            .iter()
            .find(|span| (span[1] - 180.0).abs() < 1e-5)
            .map(|span| span[0])
            .unwrap_or(bbox.lon_spans[0][0])
    } else {
        bbox.lon_spans.first().map_or(-180.0, |span| span[0])
    };
    let base_west = anchor_west - 1e-6;

    let mut lats = Vec::with_capacity(points.len());
    let mut lon_offsets = Vec::with_capacity(points.len());
    for &(lon, lat, _) in points {
        if !lon.is_finite() || !lat.is_finite() {
            return Err(FetchError::GridMismatch(
                "icechunk grid contains non-finite coordinates".into(),
            ));
        }
        lats.push(lat);
        lon_offsets.push((normalize_lon(lon) - base_west).rem_euclid(360.0));
    }

    lats.sort_by(f64::total_cmp);
    lats.dedup_by(|a, b| (*a - *b).abs() <= DEDUP_EPS);
    lats.reverse(); // north to south

    lon_offsets.sort_by(f64::total_cmp);
    lon_offsets.dedup_by(|a, b| (*a - *b).abs() <= DEDUP_EPS);

    if lats.len() < 2 || lon_offsets.len() < 2 {
        return Err(FetchError::GridMismatch(format!(
            "icechunk bbox slice is not a 2D regular grid ({} lats x {} lons)",
            lats.len(),
            lon_offsets.len()
        )));
    }

    let min_step = |sorted: &[f64]| -> Option<f64> {
        sorted
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .filter(|&d| d > DEDUP_EPS && d.is_finite())
            .min_by(f64::total_cmp)
    };
    let dlat = min_step(&lats)
        .ok_or_else(|| FetchError::GridMismatch("icechunk latitude spacing is zero".into()))?;
    let dlon = min_step(&lon_offsets)
        .ok_or_else(|| FetchError::GridMismatch("icechunk longitude spacing is zero".into()))?;

    let lat_top = lats[0];
    let lat_bottom = *lats.last().expect("at least 2 lats");
    let ny = ((lat_top - lat_bottom) / dlat).round() as usize + 1;

    let min_offset = lon_offsets[0];
    let max_offset = *lon_offsets.last().expect("at least 2 lons");
    let lon_west = normalize_lon(base_west + min_offset);
    let nx = ((max_offset - min_offset) / dlon).round() as usize + 1;

    let total = nx
        .checked_mul(ny)
        .ok_or_else(|| FetchError::GridMismatch("icechunk grid dimensions overflow".into()))?;
    if total > MAX_GRID_CELLS {
        return Err(FetchError::GridMismatch(format!(
            "icechunk regular grid {nx}x{ny} exceeds maximum {MAX_GRID_CELLS} cells"
        )));
    }

    let is_global_lon = nx >= 2 && ((nx as f64) * dlon - 360.0).abs() <= 1e-4;
    let mut values = vec![f32::NAN; total];
    for &(lon, lat, value) in points {
        let fy = (lat_top - lat) / dlat;
        let yr = fy.round();
        if !fy.is_finite() || yr < 0.0 || yr >= ny as f64 || (fy - yr).abs() > TOL_STEPS {
            return Err(FetchError::GridMismatch(format!(
                "latitude {lat} does not align with regular grid (lat_top={lat_top}, dlat={dlat})"
            )));
        }
        let mut delta = (normalize_lon(lon) - lon_west).rem_euclid(360.0);
        if !is_global_lon && delta > 360.0 - dlon * TOL_STEPS {
            delta -= 360.0;
        }
        let fx = delta / dlon;
        let xr = fx.round();
        let x = if is_global_lon {
            if !fx.is_finite() || (fx - xr).abs() > TOL_STEPS {
                return Err(FetchError::GridMismatch(format!(
                    "longitude {lon} does not align with global regular grid"
                )));
            }
            (xr as usize) % nx
        } else {
            if !fx.is_finite() || xr < 0.0 || xr >= nx as f64 || (fx - xr).abs() > TOL_STEPS {
                return Err(FetchError::GridMismatch(format!(
                    "longitude {lon} does not align with regional regular grid (lon_west={lon_west}, dlon={dlon})"
                )));
            }
            xr as usize
        };
        values[(yr as usize) * nx + x] = value;
    }

    Ok(RegularGrid {
        lat_top,
        lon_west,
        dlat,
        dlon,
        nx,
        ny,
        values,
    })
}

/// Load a regional Icechunk field for `map_load_field`, returning a [`LoadedField`] backed by
/// [`GridValues::Regular`] and [`SourceLayout::Icechunk`].
#[allow(clippy::too_many_arguments)]
pub fn load_icechunk_field(
    conn: &BootstrappedConn,
    entry: &CatalogEntry,
    field_id: &str,
    reference_time_utc: &str,
    lead_hours: u32,
    bbox: &MapBbox,
    pinned_repo_uri: Option<&str>,
    pinned_snapshot_id: Option<&str>,
    cancel: Option<&SeriesCancel>,
) -> Result<LoadedField, FetchError> {
    let layout = require_icechunk_layout(entry)
        .map_err(|error| FetchError::InvalidInput(error.to_string()))?;
    let clipped = clip_bbox(bbox, None, 0.0);
    let fetched = fetch_bbox_slice(
        conn,
        layout,
        &entry.variable.name,
        reference_time_utc,
        lead_hours,
        &clipped,
        pinned_repo_uri,
        pinned_snapshot_id,
        cancel,
    )?;
    let grid = regular_grid_from_bbox_points(&fetched.points, &clipped)?;
    let values = GridValues::Regular(grid);
    let unit = if entry.variable.unit.trim().is_empty() || entry.variable.unit == "unknown" {
        fetched
            .observed_units
            .unwrap_or_else(|| entry.variable.unit.clone())
    } else {
        entry.variable.unit.clone()
    };
    let stats = compute_stats(values.as_slice(), &unit);
    let data_bytes = (values.as_slice().len() * std::mem::size_of::<f32>()) as u64;
    Ok(LoadedField {
        field: CachedField {
            field_id: field_id.to_owned(),
            entry_id: entry.id.clone(),
            reference_time_utc: reference_time_utc.to_owned(),
            valid_time_utc: fetched.observed_valid_time_utc,
            variable: entry.variable.name.clone(),
            unit,
            source_layout: SourceLayout::Icechunk,
            source_object: fetched.resolved_repo_uri,
            object_version: (!fetched.resolved_snapshot_id.is_empty())
                .then_some(fetched.resolved_snapshot_id),
            coverage: clipped,
            values,
            stats,
        },
        fallback_notice: None,
        metrics: ScanMetrics {
            bytes_fetched: 0,
            read_requests: fetched.spans_executed as u64,
            data_bytes,
            tasks: fetched.spans_executed,
            readers: 1,
            open_ms_max: 0,
            query_ms_sum: fetched.query_ms_sum,
        },
    })
}
