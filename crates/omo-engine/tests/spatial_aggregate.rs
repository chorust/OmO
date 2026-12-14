use omo_engine::{
    snapshot::{parquet_path, publish_snapshot},
    spatial::aggregate::aggregate_polygons,
    test_support::{connection, new_unbootstrapped_conn},
};
use omo_protocol::{
    export::SNAPSHOT_SIDECAR_SCHEMA,
    snapshot::{
        CanonicalSnapshotKey, SnapshotColumn, SnapshotData, SnapshotKind, SnapshotLineage,
        SnapshotSidecarV1,
    },
    spatial::{InvalidGeometryPolicy, PolygonBoundarySpec, SmallPolygonPolicy},
};
use serde_json::json;
use std::{collections::BTreeMap, fs};
use tempfile::tempdir;

#[test]
fn polygons_cover_boundary_and_fallback_emit_exact_local_aggregates() {
    let temp = tempdir().unwrap();
    let mut conn = new_unbootstrapped_conn().unwrap();
    let raw = temp.path().join("grid.parquet");
    connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM (VALUES ('t'::VARCHAR,0.0::DOUBLE,0.0::DOUBLE,'2020-01-01 00:00:00'::TIMESTAMP,2.0::DOUBLE),('t',1.0,0.0,'2020-01-01 00:00:00'::TIMESTAMP,4.0),('t',0.0,1.0,'2020-01-01 00:00:00'::TIMESTAMP,6.0)) t(variable,lat,lon,valid_time,value)) TO '{}' (FORMAT PARQUET)",raw.display())).unwrap();
    let key = CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::ArchiveGridHourly,
        values: BTreeMap::from([("fixture".into(), json!("spatial"))]),
    };
    let side = SnapshotSidecarV1 {
        schema: SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::ArchiveGridHourly,
        canonical_request_hash: String::new(),
        created_at: "2026-01-01T00:00:00Z".into(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes: 0,
            rows: 3,
            columns: [
                ("variable", "VARCHAR"),
                ("lat", "DOUBLE"),
                ("lon", "DOUBLE"),
                ("valid_time", "TIMESTAMP"),
                ("value", "DOUBLE"),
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
        parameters: BTreeMap::new(),
        diagnostics: vec![],
        engine: None,
        attribution: vec!["test".into()],
    };
    let source = publish_snapshot(&conn, temp.path(), &key, side, &raw)
        .unwrap()
        .snapshot_id;
    // All three cells fall inside this triangle's bounding box, but only (0,0) is covered.
    let boundary = temp.path().join("boundary.geojson");
    fs::write(&boundary,r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":"covers","name":"Cover"},"geometry":{"type":"Polygon","coordinates":[[[-1.0,-1.0],[1.0,-1.0],[-1.0,1.0],[-1.0,-1.0]]]}},{"type":"Feature","properties":{"id":"tiny","name":"Tiny"},"geometry":{"type":"Polygon","coordinates":[[[1.9,1.9],[2.1,1.9],[2.1,2.1],[1.9,2.1],[1.9,1.9]]]}}]}"#).unwrap();
    let request = PolygonBoundarySpec {
        path: boundary.to_string_lossy().into_owned(),
        id_column: "id".into(),
        name_column: Some("name".into()),
        invalid_geometry_policy: InvalidGeometryPolicy::Reject,
    };
    let oracle_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/feature004-spatial-oracle");
    fs::create_dir_all(&oracle_dir).unwrap();
    let source_csv = oracle_dir.join("source.csv");
    let boundary_copy = oracle_dir.join("miniature.geojson");
    let actual_csv = oracle_dir.join("actual.csv");
    let _ = fs::remove_file(&source_csv);
    let _ = fs::remove_file(&actual_csv);
    let source_sql = raw.to_string_lossy().replace('\'', "''");
    let source_csv_sql = source_csv.to_string_lossy().replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM read_parquet('{source_sql}')) TO '{source_csv_sql}' (HEADER, DELIMITER ',')")).unwrap();
    fs::copy(&boundary, &boundary_copy).unwrap();
    let result = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap();
    assert_eq!(result.snapshot.rows, 2);
    let parquet = parquet_path(temp.path(), &result.snapshot.snapshot_id);
    let rows=connection(&conn).unwrap().prepare(&format!("SELECT feature_id,cell_count,area_weighted_mean,match_method FROM read_parquet('{}') ORDER BY feature_id",parquet.display())).unwrap().query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,f64>(2)?,r.get::<_,String>(3)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
    let parquet_sql = parquet.to_string_lossy().replace('\'', "''");
    let actual_csv_sql = actual_csv.to_string_lossy().replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM read_parquet('{parquet_sql}')) TO '{actual_csv_sql}' (HEADER, DELIMITER ',')")).unwrap();
    assert_eq!(rows[0].0, "covers");
    assert_eq!(rows[0].1, 1);
    assert_eq!(rows[0].2, 2.0);
    assert_eq!(rows[0].3, "covers");
    assert_eq!(rows[1].0, "tiny");
    assert_eq!(rows[1].1, 1);
    assert_eq!(rows[1].3, "nearest_centroid");
    let aggregate_side =
        omo_engine::snapshot::inspect_snapshot(temp.path(), &result.snapshot.snapshot_id).unwrap();
    assert!(aggregate_side.lineage.boundary.is_some());
    assert_eq!(
        aggregate_side.scan_metrics.as_ref().unwrap()["remote_requests"],
        0
    );
    assert_eq!(
        aggregate_side.scan_metrics.as_ref().unwrap()["remote_bytes"],
        0
    );
    let refreshed = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &request,
        SmallPolygonPolicy::NearestCentroid,
        true,
    )
    .unwrap();
    assert_eq!(refreshed.snapshot.rows, 2);
    let edge_boundary = temp.path().join("boundary-edge.geojson");
    fs::write(&edge_boundary,r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":"edge"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]]]}}]}"#).unwrap();
    let edge_request = PolygonBoundarySpec {
        path: edge_boundary.to_string_lossy().into_owned(),
        id_column: "id".into(),
        name_column: None,
        invalid_geometry_policy: InvalidGeometryPolicy::Reject,
    };
    let edge_result = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &edge_request,
        SmallPolygonPolicy::StrictEmpty,
        false,
    )
    .unwrap();
    let edge_path = parquet_path(temp.path(), &edge_result.snapshot.snapshot_id);
    let edge_count = connection(&conn)
        .unwrap()
        .query_row(
            &format!(
                "SELECT cell_count FROM read_parquet('{}') WHERE feature_id='edge'",
                edge_path.display()
            ),
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(
        edge_count, 3,
        "ST_Covers includes grid points on polygon boundaries"
    );
    let tie_boundary = temp.path().join("boundary-tie.geojson");
    fs::write(&tie_boundary,r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":"tie"},"geometry":{"type":"Polygon","coordinates":[[[0.49,-0.01],[0.51,-0.01],[0.51,0.01],[0.49,0.01],[0.49,-0.01]]]}}]}"#).unwrap();
    let tie_request = PolygonBoundarySpec {
        path: tie_boundary.to_string_lossy().into_owned(),
        id_column: "id".into(),
        name_column: None,
        invalid_geometry_policy: InvalidGeometryPolicy::Reject,
    };
    let tie_result = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &tie_request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap();
    let tie_path = parquet_path(temp.path(), &tie_result.snapshot.snapshot_id);
    let tie_value = connection(&conn)
        .unwrap()
        .query_row(
            &format!(
                "SELECT area_weighted_mean FROM read_parquet('{}') WHERE feature_id='tie'",
                tie_path.display()
            ),
            [],
            |r| r.get::<_, f64>(0),
        )
        .unwrap();
    assert_eq!(
        tie_value, 2.0,
        "equidistant nearest-centroid candidates resolve by latitude then longitude"
    );
    let strict = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &request,
        SmallPolygonPolicy::StrictEmpty,
        false,
    )
    .unwrap();
    let strict_path = parquet_path(temp.path(), &strict.snapshot.snapshot_id);
    let strict_row=connection(&conn).unwrap().query_row(&format!("SELECT cell_count,area_weighted_mean,match_method FROM read_parquet('{}') WHERE feature_id='tiny'",strict_path.display()),[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Option<f64>>(1)?,r.get::<_,String>(2)?))).unwrap();
    assert_eq!(strict_row, (0, None, "strict_empty".into()));
    let invalid_path = temp.path().join("invalid.geojson");
    fs::write(&invalid_path,r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":"bowtie"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,1],[0,1],[1,0],[0,0]]]}}]}"#).unwrap();
    let invalid_request = PolygonBoundarySpec {
        path: invalid_path.to_string_lossy().into_owned(),
        id_column: "id".into(),
        name_column: None,
        invalid_geometry_policy: InvalidGeometryPolicy::Reject,
    };
    let error = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &invalid_request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid polygon geometries rejected"),
        "{error}"
    );
    let boundary_parquet = temp.path().join("boundary.parquet");
    let geojson_sql = boundary.to_string_lossy().replace('\'', "''");
    let boundary_parquet_sql = boundary_parquet.to_string_lossy().replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM ST_Read('{geojson_sql}')) TO '{boundary_parquet_sql}' (FORMAT PARQUET)")).unwrap();
    let parquet_request = PolygonBoundarySpec {
        path: boundary_parquet.to_string_lossy().into_owned(),
        ..request.clone()
    };
    let parquet_aggregate = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &parquet_request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap();
    assert_eq!(parquet_aggregate.snapshot.rows, 2);
    let repair_request = PolygonBoundarySpec {
        invalid_geometry_policy: InvalidGeometryPolicy::MakeValid,
        ..invalid_request
    };
    let repaired = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &repair_request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap();
    let repaired_side =
        omo_engine::snapshot::inspect_snapshot(temp.path(), &repaired.snapshot.snapshot_id)
            .unwrap();
    assert!(
        repaired
            .diagnostics
            .iter()
            .any(|msg| msg.contains("bowtie"))
    );
    let repaired_cached = aggregate_polygons(
        &mut conn,
        temp.path(),
        &source,
        &repair_request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap();
    assert!(repaired_cached.cache_hit);
    assert_eq!(repaired_cached.diagnostics, repaired.diagnostics);
    assert!(
        repaired_side.lineage.boundary.unwrap()["repaired_features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "bowtie")
    );
    let fixture_boundary = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/era5/polygons/miniatures.geojson");
    let fixture_request = PolygonBoundarySpec {
        path: fixture_boundary.to_string_lossy().into_owned(),
        id_column: "feature_id".into(),
        name_column: Some("feature_name".into()),
        invalid_geometry_policy: InvalidGeometryPolicy::MakeValid,
    };
    let fixture_grid = temp.path().join("province-basin-grid.parquet");
    connection(&conn).unwrap().execute_batch(&format!(
        "COPY (SELECT * FROM (VALUES ('t'::VARCHAR,20.0::DOUBLE,100.0::DOUBLE,'2020-01-01 00:00:00'::TIMESTAMP,2.0::DOUBLE),('t',20.0,101.0,'2020-01-01 00:00:00',3.0),('t',20.0,102.0,'2020-01-01 00:00:00',4.0),('t',22.0,104.0,'2020-01-01 00:00:00',5.0),('t',24.0,104.0,'2020-01-01 00:00:00',6.0),('t',25.25,105.25,'2020-01-01 00:00:00',7.0)) t(variable,lat,lon,valid_time,value)) TO '{}' (FORMAT PARQUET)",
        fixture_grid.display()
    )).unwrap();
    let mut fixture_side = omo_engine::snapshot::inspect_snapshot(temp.path(), &source).unwrap();
    fixture_side.data.rows = 6;
    let fixture_source = publish_snapshot(
        &conn,
        temp.path(),
        &CanonicalSnapshotKey {
            key_version: 1,
            kind: SnapshotKind::ArchiveGridHourly,
            values: BTreeMap::from([("fixture".into(), json!("province-basin-oracle"))]),
        },
        fixture_side,
        &fixture_grid,
    )
    .unwrap()
    .snapshot_id;
    let fixture_result = aggregate_polygons(
        &mut conn,
        temp.path(),
        &fixture_source,
        &fixture_request,
        SmallPolygonPolicy::NearestCentroid,
        false,
    )
    .unwrap();
    assert_eq!(fixture_result.snapshot.rows, 4);
    let fixture_source_csv = oracle_dir.join("fixture-source.csv");
    let fixture_boundary_copy = oracle_dir.join("province-basin-miniatures.geojson");
    let fixture_actual_csv = oracle_dir.join("fixture-actual.csv");
    let fixture_source_csv_sql = fixture_source_csv.to_string_lossy().replace('\'', "''");
    let fixture_actual_csv_sql = fixture_actual_csv.to_string_lossy().replace('\'', "''");
    let fixture_source_parquet = parquet_path(temp.path(), &fixture_source);
    let fixture_source_sql = fixture_source_parquet.to_string_lossy().replace('\'', "''");
    let fixture_actual_parquet = parquet_path(temp.path(), &fixture_result.snapshot.snapshot_id)
        .to_string_lossy()
        .replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!(
        "COPY (SELECT * FROM read_parquet('{fixture_source_sql}')) TO '{fixture_source_csv_sql}' (HEADER, DELIMITER ','); COPY (SELECT * FROM read_parquet('{fixture_actual_parquet}')) TO '{fixture_actual_csv_sql}' (HEADER, DELIMITER ',')"
    )).unwrap();
    fs::copy(&fixture_boundary, &fixture_boundary_copy).unwrap();
    let fixture_side =
        omo_engine::snapshot::inspect_snapshot(temp.path(), &fixture_result.snapshot.snapshot_id)
            .unwrap();
    assert!(
        fixture_side.lineage.boundary.unwrap()["repaired_features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "repair_d")
    );
    drop(conn);
}
