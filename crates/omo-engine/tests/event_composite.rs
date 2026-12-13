use omo_engine::{
    snapshot::{parquet_path, publish_snapshot},
    spatial::composite::event_composite,
    test_support::{connection, new_unbootstrapped_conn},
};
use omo_protocol::{
    export::SNAPSHOT_SIDECAR_SCHEMA,
    snapshot::{
        CanonicalSnapshotKey, SnapshotColumn, SnapshotData, SnapshotKind, SnapshotLineage,
        SnapshotSidecarV1,
    },
    spatial::{BaselineMode, ConsistencyThresholds, EventCompositeSpec, EventTableSelector},
};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::Path};
use tempfile::tempdir;

fn seed_source(conn: &omo_engine::conn::BootstrappedConn, data: &Path, profile: &str) -> String {
    let raw = data.join(format!("raw-{profile}.parquet"));
    let values = match profile {
        "flat" => {
            "(40.0::DOUBLE,10.0::DOUBLE,2000,'DJF',1.0::DOUBLE),(40.0,10.0,2001,'DJF',1.0),(40.0,10.0,2002,'DJF',1.0),(40.0,10.0,2003,'DJF',2.0)"
        }
        "near_zero" => {
            "(40.0::DOUBLE,10.0::DOUBLE,2000,'DJF',0.000000000001::DOUBLE),(40.0,10.0,2001,'DJF',0.000000000001),(40.0,10.0,2002,'DJF',0.000000000001),(40.0,10.0,2003,'DJF',0.000000000002)"
        }
        "duplicate" => {
            "(40.0::DOUBLE,10.0::DOUBLE,2000,'DJF',10.0::DOUBLE),(40.0,10.0,2001,'DJF',20.0),(40.0,10.0,2002,'DJF',30.0),(40.0,10.0,2003,'DJF',40.0),(40.0,10.0,2003,'DJF',40.0)"
        }
        _ => {
            "(40.0::DOUBLE,10.0::DOUBLE,2000,'DJF',10.0::DOUBLE),(40.0,10.0,2001,'DJF',20.0),(40.0,10.0,2002,'DJF',30.0),(40.0,10.0,2003,'DJF',40.0)"
        }
    };
    let rows = if profile == "duplicate" { 5 } else { 4 };
    connection(conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM (VALUES {values}) t(lat,lon,year,season,value)) TO '{}' (FORMAT PARQUET)",raw.display())).unwrap();
    let key = CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::ArchiveGridRollup,
        values: BTreeMap::from([("fixture".into(), json!(profile))]),
    };
    let sidecar = SnapshotSidecarV1 {
        schema: SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::ArchiveGridRollup,
        canonical_request_hash: String::new(),
        created_at: "2026-01-01T00:00:00Z".into(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes: 0,
            rows,
            columns: vec![
                SnapshotColumn {
                    name: "lat".into(),
                    data_type: "DOUBLE".into(),
                },
                SnapshotColumn {
                    name: "lon".into(),
                    data_type: "DOUBLE".into(),
                },
                SnapshotColumn {
                    name: "year".into(),
                    data_type: "INTEGER".into(),
                },
                SnapshotColumn {
                    name: "season".into(),
                    data_type: "VARCHAR".into(),
                },
                SnapshotColumn {
                    name: "value".into(),
                    data_type: "DOUBLE".into(),
                },
            ],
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
    publish_snapshot(conn, data, &key, sidecar, &raw)
        .unwrap()
        .snapshot_id
}

fn seed_polygon_source(conn: &omo_engine::conn::BootstrappedConn, data: &Path) -> String {
    let raw = data.join("polygon-source.parquet");
    connection(conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM (VALUES ('poly_a','A',40.0::DOUBLE,2000,'DJF',10.0::DOUBLE),('poly_a','A',40.0,2001,'DJF',20.0),('poly_a','A',40.0,2002,'DJF',30.0),('poly_a','A',40.0,2003,'DJF',40.0)) t(feature_id,feature_name,latitude,year,season,value)) TO '{}' (FORMAT PARQUET)",raw.display())).unwrap();
    let key = CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::PolygonAggregate,
        values: BTreeMap::from([("fixture".into(), json!("polygon-composite"))]),
    };
    let sidecar = SnapshotSidecarV1 {
        schema: SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::PolygonAggregate,
        canonical_request_hash: String::new(),
        created_at: "2026-01-01T00:00:00Z".into(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes: 0,
            rows: 4,
            columns: vec![
                SnapshotColumn {
                    name: "feature_id".into(),
                    data_type: "VARCHAR".into(),
                },
                SnapshotColumn {
                    name: "feature_name".into(),
                    data_type: "VARCHAR".into(),
                },
                SnapshotColumn {
                    name: "latitude".into(),
                    data_type: "DOUBLE".into(),
                },
                SnapshotColumn {
                    name: "year".into(),
                    data_type: "INTEGER".into(),
                },
                SnapshotColumn {
                    name: "season".into(),
                    data_type: "VARCHAR".into(),
                },
                SnapshotColumn {
                    name: "value".into(),
                    data_type: "DOUBLE".into(),
                },
            ],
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
    publish_snapshot(conn, data, &key, sidecar, &raw)
        .unwrap()
        .snapshot_id
}

#[test]
fn grid_composite_runs_local_fixed_baseline_and_publishes_parent_digest() {
    let temp = tempdir().unwrap();
    let conn = new_unbootstrapped_conn().unwrap();
    let source = seed_source(&conn, temp.path(), "standard");
    let events = temp.path().join("events.csv");
    fs::write(
        &events,
        "year,season,kind\n2003,DJF,storm\n2003,DJF,storm\n",
    )
    .unwrap();
    let spec = EventCompositeSpec {
        source_snapshot_id: source.clone(),
        value_column: "value".into(),
        slice_column: None,
        event_table: EventTableSelector {
            path_or_table_id: events.to_string_lossy().into_owned(),
            year_column: "year".into(),
            slice_column: Some("season".into()),
            filter: vec![],
        },
        baseline: BaselineMode::FixedPeriod {
            start_year: 2000,
            end_year: 2002,
        },
        slice_filter: None,
        compute_rel_pct: true,
        min_baseline_abs: Some(1.0),
        zero_epsilon: 0.0,
        consistency: ConsistencyThresholds {
            min_valid_events: 1,
            consistent_min_ratio: 0.5,
            leaning_min_ratio: 0.25,
            consistent_min_count: None,
        },
        force_refresh: false,
    };
    let oracle_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/feature004-composite-oracle");
    fs::create_dir_all(&oracle_dir).unwrap();
    let source_csv = oracle_dir.join("source.csv");
    let events_csv = oracle_dir.join("events.csv");
    let actual_csv = oracle_dir.join("actual.csv");
    for path in [&source_csv, &events_csv, &actual_csv] {
        let _ = fs::remove_file(path);
    }
    let raw_sql = temp
        .path()
        .join("raw-standard.parquet")
        .to_string_lossy()
        .replace('\'', "''");
    let source_csv_sql = source_csv.to_string_lossy().replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM read_parquet('{raw_sql}')) TO '{source_csv_sql}' (HEADER, DELIMITER ',')")).unwrap();
    fs::copy(&events, &events_csv).unwrap();
    let result = event_composite(&conn, temp.path(), &spec, false).unwrap();
    assert_eq!(result.snapshot.rows, 1);
    let output = parquet_path(temp.path(), &result.snapshot.snapshot_id);
    let output_sql = output.to_string_lossy().replace('\'', "''");
    let actual_csv_sql = actual_csv.to_string_lossy().replace('\'', "''");
    connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM read_parquet('{output_sql}')) TO '{actual_csv_sql}' (HEADER, DELIMITER ',')")).unwrap();
    let row=connection(&conn).unwrap().query_row(&format!("SELECT event_count,valid_count,mean_anomaly,std_anomaly,rel_pct_change,positive_count,consistency_tier FROM read_parquet('{}')",output.display()),[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,f64>(2)?,r.get::<_,Option<f64>>(3)?,r.get::<_,Option<f64>>(4)?,r.get::<_,i64>(5)?,r.get::<_,String>(6)?))).unwrap();
    assert_eq!(row.0, 1, "duplicate event rows are distinct events");
    assert_eq!(row.1, 1);
    assert!((row.2 - 20.0).abs() < 1e-10);
    assert!(row.3.unwrap() > 0.0);
    assert!((row.4.unwrap() - 100.0).abs() < 1e-10);
    assert_eq!(row.5, 1);
    assert_eq!(row.6, "consistent");
    let sidecar =
        omo_engine::snapshot::inspect_snapshot(temp.path(), &result.snapshot.snapshot_id).unwrap();
    assert_eq!(sidecar.lineage.parent_snapshots.len(), 1);
    assert_eq!(sidecar.lineage.parent_snapshots[0].snapshot_id, source);
    assert!(sidecar.lineage.auxiliary_table.is_some());
    assert_eq!(sidecar.scan_metrics.as_ref().unwrap()["remote_requests"], 0);
    assert_eq!(sidecar.scan_metrics.as_ref().unwrap()["remote_bytes"], 0);
    for exclude_event_year in [true, false] {
        let mut rolling_spec = spec.clone();
        rolling_spec.baseline = BaselineMode::CenteredRollingWindow {
            half_window_years: 1,
            exclude_event_year,
            min_baseline_years: 1,
        };
        let rolling = event_composite(&conn, temp.path(), &rolling_spec, false).unwrap();
        assert_eq!(rolling.snapshot.rows, 1);
        let path = parquet_path(temp.path(), &rolling.snapshot.snapshot_id);
        let label = if exclude_event_year {
            "rolling-exclude"
        } else {
            "rolling-include"
        };
        let csv = oracle_dir.join(format!("actual-{label}.csv"));
        let path_sql = path.to_string_lossy().replace('\'', "''");
        let csv_sql = csv.to_string_lossy().replace('\'', "''");
        connection(&conn).unwrap().execute_batch(&format!("COPY (SELECT * FROM read_parquet('{path_sql}')) TO '{csv_sql}' (HEADER, DELIMITER ',')")).unwrap();
    }
}

#[test]
fn composite_covers_missing_events_duplicate_sources_zero_variance_near_zero_and_threshold_edges() {
    let temp = tempdir().unwrap();
    let conn = new_unbootstrapped_conn().unwrap();
    let events = temp.path().join("edge-events.csv");
    fs::write(
        &events,
        "year,season,kind\n2003,DJF,storm\n2003,DJF,storm\n1999,DJF,storm\n",
    )
    .unwrap();
    let event_table = EventTableSelector {
        path_or_table_id: events.to_string_lossy().into_owned(),
        year_column: "year".into(),
        slice_column: Some("season".into()),
        filter: vec![],
    };
    let make_spec = |source: String| EventCompositeSpec {
        source_snapshot_id: source,
        value_column: "value".into(),
        slice_column: None,
        event_table: event_table.clone(),
        baseline: BaselineMode::FixedPeriod {
            start_year: 2000,
            end_year: 2002,
        },
        slice_filter: None,
        compute_rel_pct: true,
        min_baseline_abs: Some(1e-9),
        zero_epsilon: 0.0,
        consistency: ConsistencyThresholds {
            min_valid_events: 1,
            consistent_min_ratio: 1.0,
            leaning_min_ratio: 0.5,
            consistent_min_count: None,
        },
        force_refresh: false,
    };
    let duplicate = seed_source(&conn, temp.path(), "duplicate");
    let error = event_composite(&conn, temp.path(), &make_spec(duplicate), false)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("duplicate entity/year/slice keys"),
        "{error}"
    );
    let polygon_source = seed_polygon_source(&conn, temp.path());
    let polygon_result =
        event_composite(&conn, temp.path(), &make_spec(polygon_source), false).unwrap();
    let polygon_path = parquet_path(temp.path(), &polygon_result.snapshot.snapshot_id);
    let polygon_row = connection(&conn)
        .unwrap()
        .query_row(
            &format!(
                "SELECT feature_id,event_count,valid_count FROM read_parquet('{}')",
                polygon_path.display()
            ),
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        polygon_row,
        ("poly_a".into(), 2, 1),
        "polygon composites group and emit by feature ID"
    );
    for profile in ["flat", "near_zero"] {
        let source = seed_source(&conn, temp.path(), profile);
        let result = event_composite(&conn, temp.path(), &make_spec(source), false).unwrap();
        let path = parquet_path(temp.path(), &result.snapshot.snapshot_id);
        let row=connection(&conn).unwrap().query_row(&format!("SELECT event_count,valid_count,std_anomaly,rel_pct_change,consistency_tier FROM read_parquet('{}')",path.display()),[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,Option<f64>>(2)?,r.get::<_,Option<f64>>(3)?,r.get::<_,String>(4)?))).unwrap();
        assert_eq!(
            (row.0, row.1),
            (2, 1),
            "duplicate event rows collapse, missing events remain invalid counted events"
        );
        assert_eq!(row.2, None, "zero-variance baselines have no z-score");
        assert_eq!(
            row.4, "consistent",
            "the consistency threshold is inclusive at ratio 1.0"
        );
        if profile == "near_zero" {
            assert_eq!(
                row.3, None,
                "relative percentage is suppressed below min_baseline_abs"
            );
        }
    }
}
