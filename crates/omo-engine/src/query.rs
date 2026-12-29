use std::path::Path;

use omo_protocol::{
    result_ref::{ResultLimits, ResultRef},
    series::ZarrMetricUnit,
    zarr::{ZarrGroup, ZarrMetric, ZarrStatistic},
};
use thiserror::Error;

use crate::{
    bootstrap::BootstrapError,
    conn::BootstrappedConn,
    limits::{interactive_limits, job_limits, validate_limits},
    results::{ResultWriteError, write_arrow_batches},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryPurpose {
    Preview,
    Job,
}

#[derive(Debug, Error)]
pub enum QueryError {
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error(transparent)]
    ResultWrite(#[from] ResultWriteError),
    #[error("DuckDB query failed: {0}")]
    DuckDb(String),
    #[error("invalid Zarr SQL metric dictionary: {0}")]
    InvalidZarrMetrics(String),
}

/// Execute a query using only a bootstrapped connection and stream its batches to a
/// generation-scoped Arrow IPC file.
pub fn execute_query(
    conn: &BootstrappedConn,
    sql: &str,
    purpose: QueryPurpose,
    limits: ResultLimits,
    session_tmp: &Path,
    result_id: &str,
) -> Result<ResultRef, QueryError> {
    let cap = match purpose {
        QueryPurpose::Preview => interactive_limits(),
        QueryPurpose::Job => job_limits(),
    };
    let limits = ResultLimits {
        rows: limits.rows.min(cap.rows),
        bytes: limits.bytes.min(cap.bytes),
    };
    validate_limits(limits).map_err(ResultWriteError::from)?;
    if sql_requires_icechunk(sql) {
        conn.require_icechunk()?;
    }
    if sql_requires_remote(sql) {
        conn.require_remote()?;
    }
    let connection = conn.connection()?;
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| QueryError::DuckDb(error.to_string()))?;
    let stream = statement
        .stream_arrow([])
        .map_err(|error| QueryError::DuckDb(error.to_string()))?;
    let schema = stream.get_schema();
    let result = write_arrow_batches(
        schema,
        stream,
        session_tmp,
        result_id,
        conn.generation(),
        limits,
    )?;
    Ok(result)
}

pub(crate) fn sql_requires_remote(sql: &str) -> bool {
    let normalized = sql.to_ascii_lowercase();
    ["http://", "https://", "s3://"]
        .iter()
        .any(|scheme| normalized.contains(scheme))
}

pub(crate) fn sql_requires_icechunk(sql: &str) -> bool {
    let normalized = sql.to_ascii_lowercase();
    [
        "read_icechunk",
        "read_icechunk_regions",
        "icechunk_catalog",
        "icechunk_variables",
    ]
    .iter()
    .any(|fn_name| normalized.contains(fn_name))
}

/// Bind `stations` (and optional `station_series`) temporary views on a bootstrapped connection.
pub fn setup_sql_session(
    conn: &BootstrappedConn,
    stations_csv_path: &str,
    series_parquet_path: Option<&str>,
) -> Result<Vec<String>, QueryError> {
    let db = conn.connection()?;
    let stations_lit = crate::series::quote_sql_literal(stations_csv_path);
    let create_stations = format!(
        "CREATE OR REPLACE TEMP VIEW stations AS SELECT * FROM read_csv({stations_lit}, header=true, auto_detect=true)"
    );
    db.execute_batch(&create_stations)
        .map_err(|error| QueryError::DuckDb(error.to_string()))?;
    let mut views = vec!["stations".to_owned()];
    if let Some(parquet) = series_parquet_path {
        let parquet_lit = crate::series::quote_sql_literal(parquet);
        db.execute_batch("DROP VIEW IF EXISTS station_series_stats")
            .map_err(|error| QueryError::DuckDb(error.to_string()))?;
        let create_series = format!(
            "CREATE OR REPLACE TEMP VIEW station_series AS SELECT * FROM read_parquet({parquet_lit})"
        );
        db.execute_batch(&create_series)
            .map_err(|error| QueryError::DuckDb(error.to_string()))?;
        views.push("station_series".to_owned());
    } else {
        db.execute_batch(
            "DROP VIEW IF EXISTS station_series_stats; DROP VIEW IF EXISTS station_series",
        )
        .map_err(|error| QueryError::DuckDb(error.to_string()))?;
    }
    Ok(views)
}

/// Remove result-backed views after authorization or source invalidation.
pub fn clear_sql_series_views(conn: &BootstrappedConn) -> Result<(), QueryError> {
    conn.connection()?
        .execute_batch(
            "DROP VIEW IF EXISTS station_series_stats; DROP VIEW IF EXISTS station_series",
        )
        .map_err(|error| QueryError::DuckDb(error.to_string()))
}
#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use omo_protocol::series::ZarrMetricUnit;
    use tempfile::tempdir;

    #[test]
    fn zarr_stats_view_works_with_sandboxed_extension_directory_without_icu_autoload() {
        let temp = tempdir().unwrap();
        let ext_dir = temp.path().join("empty-extensions");
        std::fs::create_dir_all(&ext_dir).unwrap();
        let stations = temp.path().join("stations.csv");
        let parquet = temp.path().join("series.parquet");
        std::fs::write(&stations, "station_id,latitude,longitude\nS1,34.3,108.9\n").unwrap();
        let fixture = duckdb::Connection::open_in_memory().unwrap();
        fixture
            .execute_batch(&format!(
                "COPY (SELECT 'S1' AS station_id, 'temperature_2m_mean' AS variable, \
                 '2026-12-22T02:00:00Z' AS valid_time, 273.5 AS value, 10.0 AS grid_lat, \
                 20.0 AS grid_lon, 100.0 AS distance_m, 'obj' AS source_object, 'v1' AS object_version) \
                 TO '{}' (FORMAT PARQUET)",
                parquet.to_string_lossy().replace('\'', "''")
            ))
            .unwrap();
        let cfg = duckdb::Config::default()
            .with("extension_directory", ext_dir.to_string_lossy().to_string())
            .unwrap()
            .with("autoinstall_known_extensions", "false")
            .unwrap()
            .with("autoload_known_extensions", "false")
            .unwrap();
        let raw = duckdb::Connection::open_in_memory_with_flags(cfg).unwrap();
        let conn = BootstrappedConn::from_test_connection(raw);
        setup_sql_session(
            &conn,
            &stations.to_string_lossy(),
            Some(&parquet.to_string_lossy()),
        )
        .unwrap();
        let metrics = [ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".to_owned(),
            variable: "temperature_2m".to_owned(),
            statistic: ZarrStatistic::Mean,
        }];
        let units = [ZarrMetricUnit {
            array_name: "temperature_2m_mean".to_owned(),
            source_unit: "K".to_owned(),
            display_unit: "°C".to_owned(),
            conversion: Some("K_to_C".to_owned()),
        }];
        setup_zarr_sql_session(
            &conn,
            "sandbox-result",
            conn.generation(),
            &metrics,
            &units,
            ZarrGroup::Res0p1,
            "2026-12-22T00:00:00Z",
        )
        .unwrap();
        let lead: i64 = conn
            .connection()
            .unwrap()
            .query_row("SELECT lead_h FROM station_series_stats", [], |r| r.get(0))
            .unwrap();
        assert_eq!(lead, 2);
    }

    #[test]
    fn zarr_stats_expand_registered_metrics_and_clear_when_source_changes() {
        let temp = tempdir().unwrap();
        let stations = temp.path().join("stations.csv");
        let parquet = temp.path().join("series.parquet");
        std::fs::write(&stations, "station_id\\nS1\\n").unwrap();

        let fixture = duckdb::Connection::open_in_memory().unwrap();
        fixture
            .execute_batch(&format!(
                "COPY (SELECT 'S1' AS station_id, 'temperature_2m_mean' AS variable, \
                 '2026-12-22T02:00:00Z' AS valid_time, 273.5 AS value, 10.0 AS grid_lat, \
                 20.0 AS grid_lon, 100.0 AS distance_m, 'obj' AS source_object, 'v1' AS object_version) \
                 TO '{}' (FORMAT PARQUET)",
                parquet.to_string_lossy().replace('\'', "''")
            ))
            .unwrap();
        let conn =
            BootstrappedConn::from_test_connection(duckdb::Connection::open_in_memory().unwrap());
        let stations_path = stations.to_string_lossy();
        let parquet_path = parquet.to_string_lossy();
        setup_sql_session(&conn, &stations_path, Some(&parquet_path)).unwrap();

        let metrics = [ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".to_owned(),
            variable: "temperature_2m".to_owned(),
            statistic: ZarrStatistic::Mean,
        }];
        let units = [ZarrMetricUnit {
            array_name: "temperature_2m_mean".to_owned(),
            source_unit: "K".to_owned(),
            display_unit: "°C".to_owned(),
            conversion: Some("K_to_C".to_owned()),
        }];
        setup_zarr_sql_session(
            &conn,
            "accepted-result",
            conn.generation(),
            &metrics,
            &units,
            ZarrGroup::Res0p1,
            "2026-12-22T00:00:00Z",
        )
        .unwrap();

        let db = conn.connection().unwrap();
        let mut statement = db
            .prepare(
                "SELECT station_id, variable, physical_variable, statistic, source_unit, \
                 resolution_group, epoch(init_time_utc), lead_h, value \
                 FROM station_series_stats",
            )
            .unwrap();
        let row = statement
            .query_row([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, f64>(8)?,
                ))
            })
            .unwrap();
        assert_eq!(row.0, "S1");
        assert_eq!(row.1, "temperature_2m_mean");
        assert_eq!(row.2, "temperature_2m");
        assert_eq!(row.3, "mean");
        assert_eq!(row.4, "K");
        assert_eq!(row.5, "res_0p1");
        assert_eq!(row.6, 1_797_897_600.0);
        assert_eq!(row.7, 2);
        assert_eq!(row.8, 273.5);

        setup_sql_session(&conn, &stations_path, None).unwrap();
        let absent: bool = db
            .query_row(
                "SELECT count(*) = 0 FROM duckdb_views() WHERE view_name = 'station_series_stats'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(absent);
    }
}

/// Register the extended station view for a received Zarr result.
///
/// `station_series` must already point at the accepted result's local Parquet data. The metric
/// dictionary is supplied by that same result; this helper performs no remote reads.
pub fn setup_zarr_sql_session(
    conn: &BootstrappedConn,
    result_id: &str,
    generation: u64,
    metrics: &[ZarrMetric],
    metric_units: &[ZarrMetricUnit],
    group: ZarrGroup,
    run_reference_time_utc: &str,
) -> Result<(), QueryError> {
    if generation != conn.generation() {
        let db = conn.connection()?;
        db.execute_batch("DROP VIEW IF EXISTS station_series_stats")
            .map_err(|error| QueryError::DuckDb(error.to_string()))?;
        return Err(QueryError::InvalidZarrMetrics(
            "result generation does not match the active SQL session".to_owned(),
        ));
    }
    if result_id.is_empty() {
        return Err(QueryError::InvalidZarrMetrics(
            "result id must not be empty".to_owned(),
        ));
    }
    if metrics.is_empty() {
        return Err(QueryError::InvalidZarrMetrics(
            "at least one metric is required".to_owned(),
        ));
    }
    if metrics.len() != metric_units.len() {
        return Err(QueryError::InvalidZarrMetrics(
            "each metric must have exactly one unit entry".to_owned(),
        ));
    }
    let mut rows = Vec::with_capacity(metrics.len());
    let mut seen_arrays = std::collections::BTreeSet::new();
    for metric in metrics {
        if !seen_arrays.insert(metric.array_name.as_str()) {
            return Err(QueryError::InvalidZarrMetrics(format!(
                "duplicate metric array `{}`",
                metric.array_name
            )));
        }
        if metric.group != group || metric.array_name.is_empty() || metric.variable.is_empty() {
            return Err(QueryError::InvalidZarrMetrics(
                "metric group and names must match the selected result".to_owned(),
            ));
        }
        let mut unit_matches = metric_units
            .iter()
            .filter(|unit| unit.array_name == metric.array_name);
        let unit = unit_matches.next().ok_or_else(|| {
            QueryError::InvalidZarrMetrics(format!(
                "no unit entry for array `{}`",
                metric.array_name
            ))
        })?;
        if unit_matches.next().is_some() || unit.source_unit.is_empty() {
            return Err(QueryError::InvalidZarrMetrics(format!(
                "array `{}` must have exactly one nonempty source unit",
                metric.array_name
            )));
        }
        rows.push(format!(
            "({}, {}, {}, {}, {})",
            crate::series::quote_sql_literal(&metric.array_name),
            crate::series::quote_sql_literal(&metric.variable),
            crate::series::quote_sql_literal(statistic_name(metric.statistic)),
            crate::series::quote_sql_literal(&unit.source_unit),
            crate::series::quote_sql_literal(group.as_str()),
        ));
    }

    let db = conn.connection()?;
    let dictionary = rows.join(", ");
    let init_time = crate::series::quote_sql_literal(run_reference_time_utc);
    let sql = format!(
        "CREATE OR REPLACE TEMP VIEW station_series_stats AS \
         WITH metric_dictionary(array_name, physical_variable, statistic, source_unit, resolution_group) AS \
         (VALUES {dictionary}) \
         SELECT series.station_id, series.variable, series.valid_time, series.value, \
                series.grid_lat, series.grid_lon, series.distance_m, series.source_object, series.object_version, \
                metric.physical_variable, metric.statistic, metric.source_unit, metric.resolution_group, \
                CAST({init_time} AS TIMESTAMP) AS init_time_utc, \
                date_diff('hour', CAST({init_time} AS TIMESTAMP), CAST(series.valid_time AS TIMESTAMP)) AS lead_h \
         FROM station_series AS series \
         INNER JOIN metric_dictionary AS metric ON series.variable = metric.array_name"
    );
    db.execute_batch(&sql)
        .map_err(|error| QueryError::DuckDb(error.to_string()))?;
    Ok(())
}

fn statistic_name(statistic: ZarrStatistic) -> &'static str {
    statistic.as_str()
}
