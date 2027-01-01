//! Offline SQL session test (T058): temp views `stations` and `station_series` survive
//! worker restarts and return accurate daily-max aggregates.

use omo_engine::{
    conn::BootstrappedConn,
    query::{clear_sql_series_views, setup_sql_session, setup_zarr_sql_session},
    series::quote_sql_literal,
};
use omo_protocol::{
    series::ZarrMetricUnit,
    zarr::{ZarrGroup, ZarrMetric, ZarrStatistic},
};
use tempfile::tempdir;

fn create_series_parquet(path: &std::path::Path) {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let lit = quote_sql_literal(&path.to_string_lossy());
    conn.execute_batch(&format!(
        "COPY (\
           SELECT 'A1' AS station_id, 'temperature_2m_mean' AS variable, \
                  '2026-11-23T23:00:00Z' AS valid_time, 4.5::DOUBLE AS value, \
                  39.9::DOUBLE AS grid_lat, 116.4::DOUBLE AS grid_lon, \
                  100.0::DOUBLE AS distance_m, 'obj-1' AS source_object, 'v1' AS object_version \
           UNION ALL \
           SELECT 'A1', 'temperature_2m_mean', '2026-11-24T01:00:00Z', NULL::DOUBLE, \
                  39.9, 116.4, 100.0, 'obj-1', 'v1' \
           UNION ALL \
           SELECT 'A1', 'temperature_2m_p90', '2026-11-24T03:00:00Z', 290.0::DOUBLE, \
                  39.9, 116.4, 100.0, 'obj-2', 'v1' \
           UNION ALL \
           SELECT 'B2', 'temperature_2m_mean', '2026-11-24T02:00:00Z', 280.0::DOUBLE, \
                  31.2, 121.5, 200.0, 'obj-1', 'v1' \
        ) TO {lit} (FORMAT PARQUET)"
    ))
    .unwrap();
}

fn create_stations_csv(path: &std::path::Path) {
    std::fs::write(path, "station_id\nA1\nB2\n").unwrap();
}

#[test]
fn zarr_statistics_preserve_base_schema_nulls_and_utc_days() {
    let dir = tempdir().unwrap();
    let parquet_path = dir.path().join("zarr.parquet");
    let stations_path = dir.path().join("stations.csv");
    create_series_parquet(&parquet_path);
    create_stations_csv(&stations_path);
    let conn =
        BootstrappedConn::from_test_connection(duckdb::Connection::open_in_memory().unwrap());
    let parquet_path = parquet_path.to_string_lossy();
    let stations_path = stations_path.to_string_lossy();
    setup_sql_session(&conn, &stations_path, Some(&parquet_path)).unwrap();
    let metrics = [
        ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".to_owned(),
            variable: "temperature_2m".to_owned(),
            statistic: ZarrStatistic::Mean,
        },
        ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_p90".to_owned(),
            variable: "temperature_2m".to_owned(),
            statistic: ZarrStatistic::P90,
        },
    ];
    let units = [
        ZarrMetricUnit {
            array_name: "temperature_2m_mean".to_owned(),
            source_unit: "K".to_owned(),
            display_unit: "°C".to_owned(),
            conversion: Some("K_to_C".to_owned()),
        },
        ZarrMetricUnit {
            array_name: "temperature_2m_p90".to_owned(),
            source_unit: "K".to_owned(),
            display_unit: "°C".to_owned(),
            conversion: Some("K_to_C".to_owned()),
        },
    ];
    setup_zarr_sql_session(
        &conn,
        "result-1",
        conn.generation(),
        &metrics,
        &units,
        ZarrGroup::Res0p1,
        "2026-11-23T00:00:00Z",
    )
    .unwrap();
    let db = conn.connection_for_test().unwrap();

    let columns: Vec<String> = db
        .prepare("DESCRIBE station_series")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        columns,
        vec![
            "station_id",
            "variable",
            "valid_time",
            "value",
            "grid_lat",
            "grid_lon",
            "distance_m",
            "source_object",
            "object_version",
        ]
    );

    let stats_columns: Vec<String> = db
        .prepare("DESCRIBE station_series_stats")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        stats_columns,
        vec![
            "station_id",
            "variable",
            "valid_time",
            "value",
            "grid_lat",
            "grid_lon",
            "distance_m",
            "source_object",
            "object_version",
            "physical_variable",
            "statistic",
            "source_unit",
            "resolution_group",
            "init_time_utc",
            "lead_h",
        ]
    );

    let stats: i64 = db
        .query_row("SELECT count(*) FROM station_series_stats", [], |r| {
            r.get(0)
        })
        .unwrap();
    let non_null: i64 = db
        .query_row("SELECT count(value) FROM station_series_stats", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!((stats, non_null), (4, 3));
    let dictionary: Vec<(String, String)> = db.prepare(
        "SELECT DISTINCT physical_variable, statistic FROM station_series_stats ORDER BY statistic"
    ).unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
     .unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(
        dictionary,
        vec![
            ("temperature_2m".to_owned(), "mean".to_owned()),
            ("temperature_2m".to_owned(), "p90".to_owned()),
        ]
    );

    let daily: Vec<(String, i64, i64)> = db
        .prepare(
            "SELECT CAST(CAST(valid_time AS TIMESTAMPTZ) AT TIME ZONE 'UTC' AS DATE)::VARCHAR, \
                count(*), count(value) FROM station_series_stats \
         GROUP BY 1 ORDER BY 1",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        daily,
        vec![
            ("2026-11-23".to_owned(), 1, 1),
            ("2026-11-24".to_owned(), 3, 2),
        ]
    );
}

#[test]
fn source_switch_drops_extended_and_base_series_views() {
    let dir = tempdir().unwrap();
    let parquet_path = dir.path().join("zarr.parquet");
    let stations_path = dir.path().join("stations.csv");
    create_series_parquet(&parquet_path);
    create_stations_csv(&stations_path);
    let conn =
        BootstrappedConn::from_test_connection(duckdb::Connection::open_in_memory().unwrap());
    let parquet_path = parquet_path.to_string_lossy();
    let stations_path = stations_path.to_string_lossy();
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
        "result-1",
        conn.generation(),
        &metrics,
        &units,
        ZarrGroup::Res0p1,
        "2026-11-23T00:00:00Z",
    )
    .unwrap();
    setup_sql_session(&conn, &stations_path, None).unwrap();
    let db = conn.connection_for_test().unwrap();
    let remaining: i64 = db.query_row(
        "SELECT count(*) FROM duckdb_views() WHERE view_name IN ('station_series', 'station_series_stats')",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn authorization_clear_drops_zarr_series_views() {
    let dir = tempdir().unwrap();
    let parquet_path = dir.path().join("zarr.parquet");
    let stations_path = dir.path().join("stations.csv");
    create_series_parquet(&parquet_path);
    create_stations_csv(&stations_path);
    let conn =
        BootstrappedConn::from_test_connection(duckdb::Connection::open_in_memory().unwrap());
    let parquet_path = parquet_path.to_string_lossy();
    let stations_path = stations_path.to_string_lossy();
    setup_sql_session(&conn, &stations_path, Some(&parquet_path)).unwrap();
    setup_zarr_sql_session(
        &conn,
        "result-1",
        conn.generation(),
        &[ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".to_owned(),
            variable: "temperature_2m".to_owned(),
            statistic: ZarrStatistic::Mean,
        }],
        &[ZarrMetricUnit {
            array_name: "temperature_2m_mean".to_owned(),
            source_unit: "K".to_owned(),
            display_unit: "°C".to_owned(),
            conversion: Some("K_to_C".to_owned()),
        }],
        ZarrGroup::Res0p1,
        "2026-11-23T00:00:00Z",
    )
    .unwrap();

    clear_sql_series_views(&conn).unwrap();

    let db = conn.connection_for_test().unwrap();
    let remaining: i64 = db
        .query_row(
            "SELECT count(*) FROM duckdb_views() WHERE view_name IN ('station_series', 'station_series_stats')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn sql_session_views_support_daily_max_and_survive_reattach() {
    let dir = tempdir().unwrap();
    let stations_csv = dir.path().join("stations.csv");
    std::fs::write(
        &stations_csv,
        "station_id,latitude,longitude,name,elevation_m\nA1,39.9,116.4,Beijing,\nB2,31.2,121.5,Shanghai,\n",
    )
    .unwrap();

    let parquet_path = dir.path().join("series_small.parquet");
    {
        let setup_conn = duckdb::Connection::open_in_memory().unwrap();
        let pq_lit = quote_sql_literal(&parquet_path.to_string_lossy());
        setup_conn
            .execute_batch(&format!(
                "COPY (\
                   SELECT 'A1' AS station_id, 'temperature_2m' AS variable, '2026-11-23T00:00:00Z' AS valid_time, 4.5::DOUBLE AS value UNION ALL \
                   SELECT 'A1', 'temperature_2m', '2026-11-23T12:00:00Z', 11.25::DOUBLE UNION ALL \
                   SELECT 'B2', 'temperature_2m', '2026-11-23T00:00:00Z', 14.0::DOUBLE\
                 ) TO {pq_lit} (FORMAT PARQUET)"
            ))
            .unwrap();
    }

    // Attach views on connection 1 and also simulate connection 2 (worker restart).
    for gen_idx in [1u64, 2u64] {
        let conn =
            BootstrappedConn::from_test_connection(duckdb::Connection::open_in_memory().unwrap());
        let stations_path = stations_csv.to_string_lossy();
        let parquet_path = parquet_path.to_string_lossy();
        setup_sql_session(&conn, &stations_path, Some(&parquet_path)).unwrap();
        let db = conn.connection_for_test().unwrap();

        let mut stmt = db
            .prepare(
                "SELECT s.name, MAX(ss.value) AS max_t \
                 FROM station_series ss JOIN stations s USING (station_id) \
                 GROUP BY s.name ORDER BY s.name",
            )
            .unwrap();
        let results: Vec<(String, f64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            results,
            vec![("Beijing".to_owned(), 11.25), ("Shanghai".to_owned(), 14.0)],
            "generation {gen_idx}"
        );
    }
}
