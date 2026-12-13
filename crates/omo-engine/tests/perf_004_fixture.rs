use std::{collections::BTreeMap, fs, path::Path};

use omo_engine::{
    snapshot::publish_snapshot,
    test_support::{connection, new_unbootstrapped_conn},
};
use omo_protocol::snapshot::{
    CanonicalSnapshotKey, SnapshotColumn, SnapshotData, SnapshotKind, SnapshotLineage,
    SnapshotSidecarV1,
};
use serde_json::json;

/// Generates a query-path fixture with the exact East China 2000–2020 seasonal
/// row shape. Values are synthetic and must never be used as archive evidence.
#[test]
#[ignore = "manual V4 query-path fixture generator; writes target/feature004-v4-seasonal-fixture"]
fn seed_synthetic_21_year_east_china_seasonal_snapshot() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/feature004-v4-seasonal-fixture");
    let store = root.join("data");
    fs::create_dir_all(&root).unwrap();
    if store.exists() {
        fs::remove_dir_all(&store).unwrap();
    }
    fs::create_dir_all(&store).unwrap();
    let staged = root.join("east-china-2000-2020-seasonal.parquet");
    let conn = new_unbootstrapped_conn().unwrap();
    let sql_path = staged.to_string_lossy().replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!(
        "COPY (
          WITH cells AS (
            SELECT 30.0 + lat_i * 0.25 AS lat, 115.0 + lon_i * 0.25 AS lon
            FROM range(21) lat(lat_i) CROSS JOIN range(29) lon(lon_i)
          ), seasons(season,season_i) AS (VALUES ('DJF',0),('MAM',1),('JJA',2),('SON',3)),
          years AS (SELECT 2000 + year_i AS year FROM range(21) y(year_i)),
          season_years AS (
            SELECT years.year, seasons.season, seasons.season_i FROM years CROSS JOIN seasons
            UNION ALL SELECT 2021 AS year, 'DJF'::VARCHAR AS season, 0 AS season_i
          )
          SELECT 'temperature_2m'::VARCHAR AS variable, cells.lat, cells.lon,
            concat(season_years.year::VARCHAR,'-',season_years.season) AS time_bucket,
            season_years.year::INTEGER AS year, season_years.season::VARCHAR AS season,
            285.0 + 12.0 * sin(season_years.year * 0.89 + cells.lat * 0.34 + cells.lon * 0.22 + season_years.season_i) AS value,
            CASE season_years.season
              WHEN 'DJF' THEN CASE WHEN season_years.year = 2000 THEN 1440 WHEN season_years.year = 2021 THEN 744 WHEN season_years.year % 4 = 0 THEN 2184 ELSE 2160 END
              WHEN 'MAM' THEN 2208
              WHEN 'JJA' THEN 2208
              ELSE 2184
            END::BIGINT AS sample_count,
            273.0 + 10.0 * sin(season_years.year * 0.83 + cells.lat * 0.31 + cells.lon * 0.18 + season_years.season_i) AS min_value,
            297.0 + 9.0 * sin(season_years.year * 0.97 + cells.lat * 0.29 + cells.lon * 0.24 + season_years.season_i) AS max_value
          FROM cells CROSS JOIN season_years
          ORDER BY cells.lat,cells.lon,season_years.year,season_years.season_i
        ) TO '{sql_path}' (FORMAT PARQUET)"
    )).unwrap();
    let actual_rows = connection(&conn)
        .unwrap()
        .query_row(
            &format!("SELECT count(*) FROM read_parquet('{sql_path}')"),
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(actual_rows, 609 * 85);
    let bytes = fs::metadata(&staged).unwrap().len();
    let sidecar = SnapshotSidecarV1 {
        schema: "omo-snapshot-sidecar/1".into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::ArchiveGridRollup,
        canonical_request_hash: String::new(),
        created_at: "2026-07-12T00:00:00Z".into(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes,
            rows: 609 * 85,
            columns: [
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
            .into_iter()
            .map(|(name, data_type)| SnapshotColumn {
                name: name.into(),
                data_type: data_type.into(),
            })
            .collect(),
        },
        time_coverage: None,
        catalog: None,
        spatial_scope: None,
        sources: None,
        scan_metrics: None,
        lineage: SnapshotLineage::default(),
        parameters: BTreeMap::from([
            ("synthetic_fixture".into(), json!(true)),
            ("bbox".into(), json!([30.0, 35.0, 115.0, 122.0])),
            ("start_year".into(), json!(2000)),
            ("end_year".into(), json!(2020)),
            ("seasonal_rows_per_cell".into(), json!(85)),
        ]),
        diagnostics: vec![
            "Synthetic deterministic query-path benchmark fixture; not ERA5 archive data.".into(),
        ],
        engine: None,
        attribution: vec!["Synthetic performance fixture; no source data claim.".into()],
    };
    let published = publish_snapshot(
        &conn,
        &store,
        &CanonicalSnapshotKey {
            key_version: 1,
            kind: SnapshotKind::ArchiveGridRollup,
            values: BTreeMap::from([(
                "fixture_id".into(),
                json!("east-china-seasonal-2000-2020-v1"),
            )]),
        },
        sidecar,
        &staged,
    )
    .unwrap();
    fs::write(root.join("snapshot-id.txt"), &published.snapshot_id).unwrap();
    fs::write(root.join("snapshot-bytes.txt"), format!("{bytes}\n")).unwrap();
    println!(
        "snapshot_id={} rows={} parquet_bytes={bytes}",
        published.snapshot_id, published.rows
    );
}
