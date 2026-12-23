//! Phase A & B tests for DuckIce extension locking, Icechunk catalog validation,
//! SQL generation, offline station-series assembly, and live-gated GFS / WeatherNext 3 reads.

use std::path::{Path, PathBuf};

use omo_engine::{
    bootstrap::{BootstrapError, DuckiceState},
    catalog::{Catalog, CatalogError},
    config::{BootstrapConfig, DuckiceBootstrapConfig, Platform},
    conn::open_bootstrapped,
    icechunk::{
        IcechunkZarrSlice, RawIcechunkPointRow, assemble_icechunk_series, build_batch_points_sql,
        build_bbox_slice_sql, candidate_init_times, list_stac_catalog, list_stac_variables,
        load_icechunk_field, pad_bbox_deg, regular_grid_from_bbox_points, run_station_series,
        source_args_sql, utc_to_timestamptz_sql,
    },
    lock::ArtifactLock,
    map::GridValues,
    query::{QueryError, QueryPurpose, execute_query},
    series::{
        SeriesError,
        plan_g::{MatchStatus, NoMatchReason, SeriesStation},
    },
};
use omo_protocol::{
    map::{MapBbox, SourceLayout},
    result_ref::ResultLimits,
    series::{EffectiveWindow, ICECHUNK_LAYOUT_KIND, IcechunkLayout},
};
use serde_json::json;

#[test]
fn duckice_lockfile_validates_strictly_for_linux_arm64() {
    let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/duckice.lock.json");
    let bytes = std::fs::read(&lock_path).expect("read artifacts/duckice.lock.json");
    let lock = ArtifactLock::from_json(&bytes).expect("parse artifacts/duckice.lock.json");
    let entry = lock
        .lookup_extension(
            "duckice",
            "github-release-unsigned",
            "0.3.2",
            "v2.0.0",
            "linux_arm64",
        )
        .expect("duckice v0.3.2 lock entry must validate");
    assert_eq!(entry.extension, "duckice");
    assert_eq!(
        entry.sha256,
        "6d7ed730353a2b625dadacfb393a21584b38b07fec256110fb1425eb752d366e"
    );
    assert_eq!(
        entry.sha256_decompressed,
        "712ea38f327bab3f2d90e21d35a0efa0e234a3c38b0cdfdbed55eb92be0b1024"
    );
    assert_eq!(entry.golden.query_id, "describe-read-icechunk-v1");
}

#[test]
fn shipped_catalog_contains_validated_icechunk_forecast_entries() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/products.json");
    let catalog = Catalog::load(&path).expect("shipped catalog must validate");
    assert_eq!(catalog.default_entry().id, "ecmwf_ifs.temperature_2m");
    let icechunk_entries: Vec<_> = catalog
        .entries
        .iter()
        .filter(|entry| entry.layout.kind == ICECHUNK_LAYOUT_KIND)
        .collect();
    assert_eq!(icechunk_entries.len(), 4);

    let gfs = catalog
        .entries
        .iter()
        .find(|entry| entry.id == "dynamical_noaa_gfs.temperature_2m")
        .expect("GFS entry");
    let gfs_layout = gfs.icechunk_layout.as_ref().expect("GFS icechunk_layout");
    assert!(gfs_layout.statistic.is_none());
    assert_eq!(gfs_layout.first_lead_h, 0);

    let wn3 = catalog
        .entries
        .iter()
        .find(|entry| entry.id == "weathernext3_15d_010.wind_speed_100m")
        .expect("WN3 100m wind entry");
    let wn3_layout = wn3.icechunk_layout.as_ref().expect("WN3 icechunk_layout");
    assert_eq!(wn3_layout.statistic.as_deref(), Some("mean"));
    assert_eq!(wn3_layout.first_lead_h, 1);
    assert!(
        wn3_layout
            .available_statistics
            .iter()
            .any(|stat| stat == "p90")
    );
}

#[test]
fn catalog_rejects_malformed_icechunk_layouts() {
    let base_catalog = |icechunk_layout: serde_json::Value| {
        json!({
            "schema": "omo-catalog/1",
            "version": "2026-12-23.1",
            "entries": [
                {
                    "id": "ecmwf_ifs.temperature_2m",
                    "is_default": true,
                    "product": {"provider": "ECMWF", "model": "IFS HRES", "open_meteo_domain": "ecmwf_ifs"},
                    "variable": {"name": "temperature_2m", "unit": "°C", "label": "t2m"},
                    "layout": {
                        "kind": "data_run",
                        "base": "s3://openmeteo/data_run/ecmwf_ifs/",
                        "latest": "latest.json",
                        "object": "{YYYY}/{MM}/{DD}/{HH}00Z/{variable}.om",
                        "meta": "{YYYY}/{MM}/{DD}/{HH}00Z/meta.json"
                    },
                    "grid": {"kind": "reduced_gaussian_o1280", "duckomo_domain": "ecmwf_ifs", "points": 6599680},
                    "cycles": {"00": 360},
                    "default_window_h": [0, 168],
                    "max_distance_m": 7200,
                    "attribution": ["OM"]
                },
                {
                    "id": "test.icechunk",
                    "is_default": false,
                    "product": {"provider": "Test", "model": "Icechunk"},
                    "variable": {"name": "temperature_2m", "unit": "°C", "label": "t2m"},
                    "layout": {"kind": "icechunk_forecast", "base": "https://example.test/repo.icechunk"},
                    "icechunk_layout": icechunk_layout,
                    "grid": {
                        "kind": "regular_latlon",
                        "points": 1038240,
                        "nx": 1440,
                        "ny": 721,
                        "lat0": -90.0,
                        "lon0": -180.0,
                        "dlat": 0.25,
                        "dlon": 0.25
                    },
                    "cycles": {"00": 384},
                    "default_window_h": [0, 24],
                    "max_distance_m": 20000,
                    "attribution": ["Test CC BY 4.0"]
                }
            ]
        })
    };

    // Both direct repo_uri and STAC catalog_url/collection_id -> ambiguous, rejected.
    let ambiguous = base_catalog(json!({
        "repo_uri": "https://example.test/repo.icechunk",
        "catalog_url": "https://stac.example.test/catalog.json",
        "collection_id": "gfs"
    }));
    assert!(matches!(
        Catalog::parse(&ambiguous.to_string()),
        Err(CatalogError::InvalidIcechunkLayout { .. })
    ));

    // Credentials embedded in repo URI -> rejected.
    let creds = base_catalog(json!({
        "repo_uri": "https://user:pass@example.test/repo.icechunk"
    }));
    assert!(matches!(
        Catalog::parse(&creds.to_string()),
        Err(CatalogError::InvalidIcechunkLayout { .. })
    ));

    // available_statistics declared without default statistic -> rejected.
    let missing_stat = base_catalog(json!({
        "repo_uri": "https://example.test/repo.icechunk",
        "available_statistics": ["mean", "p50"]
    }));
    assert!(matches!(
        Catalog::parse(&missing_stat.to_string()),
        Err(CatalogError::InvalidIcechunkLayout { .. })
    ));

    // Valid STAC-backed entry -> accepted.
    let valid_stac = base_catalog(json!({
        "catalog_url": "https://stac.dynamical.org/catalog.json",
        "collection_id": "noaa-gfs-forecast",
        "first_lead_h": 0
    }));
    assert!(Catalog::parse(&valid_stac.to_string()).is_ok());
}

#[test]
fn sql_builders_handle_direct_repo_stac_5d_statistic_and_longitude_wrapping() {
    let gfs_layout = IcechunkLayout {
        repo_uri: Some("https://example.test/gfs.icechunk".into()),
        catalog_url: None,
        collection_id: None,
        snapshot_id: Some("SNAP123".into()),
        statistic: None,
        available_statistics: Vec::new(),
        first_lead_h: 0,
        lead_steps: Vec::new(),
        default_init_time_utc: None,
    };
    assert_eq!(
        source_args_sql(&gfs_layout, None, None).unwrap(),
        "'https://example.test/gfs.icechunk', snapshot_id := 'SNAP123'"
    );
    assert_eq!(
        utc_to_timestamptz_sql("2025-01-01T00:00:00Z").unwrap(),
        "TIMESTAMPTZ '2025-01-01 00:00:00+00'"
    );

    let wn3_stac = IcechunkLayout {
        repo_uri: None,
        catalog_url: Some("https://stac.dynamical.org/catalog.json".into()),
        collection_id: Some("google-weathernext3-forecast-15-day-0-1-degree-virtual".into()),
        snapshot_id: None,
        statistic: Some("mean".into()),
        available_statistics: vec!["mean".into(), "p50".into()],
        first_lead_h: 1,
        lead_steps: Vec::new(),
        default_init_time_utc: None,
    };
    let stations = vec![SeriesStation {
        station_id: "xian".into(),
        latitude: 34.3,
        longitude: 250.0, // wraps to -110.0
    }];
    let window = EffectiveWindow {
        requested: [1, 24],
        effective: [1, 24],
        truncated: false,
    };
    let sql = build_batch_points_sql(
        &wn3_stac,
        "wind_speed_100m",
        "2026-12-20T00:00:00Z",
        &window,
        &stations,
        Some("PINNEDSNAP"),
        None,
    )
    .unwrap();
    assert!(sql.contains("catalog_url := 'https://stac.dynamical.org/catalog.json'"));
    assert!(sql.contains("snapshot_id := 'PINNEDSNAP'"));
    assert!(sql.contains("statistic := 'mean'"));
    assert!(sql.contains("min_lead_hours := 1, lead_hours := 24"));
    assert!(sql.contains("longitude := -110.000000000000::DOUBLE"));
    assert!(sql.contains("match := 'nearest'"));
}

#[test]
fn candidate_init_times_aligns_backwards_on_declared_cycles() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/products.json");
    let catalog = Catalog::load(&path).unwrap();
    let gfs = catalog
        .entries
        .iter()
        .find(|entry| entry.id == "dynamical_noaa_gfs.temperature_2m")
        .unwrap();
    // 2026-12-23T08:30:00Z -> latest 6h cycle is 06Z, then 00Z, 18Z, 12Z...
    let now_unix = omo_protocol::utc::parse_utc_rfc3339("2026-12-23T08:30:00Z").unwrap();
    let candidates = candidate_init_times(gfs, now_unix, 4).unwrap();
    let times: Vec<_> = candidates.iter().map(|(ts, _, _)| ts.as_str()).collect();
    assert_eq!(
        times,
        vec![
            "2026-12-23T06:00:00Z",
            "2026-12-23T00:00:00Z",
            "2026-12-22T18:00:00Z",
            "2026-12-22T12:00:00Z",
        ]
    );
}

#[test]
fn offline_icechunk_series_assembly_enforces_c10_schema_distance_and_snapshot_stability() {
    let stations = vec![
        SeriesStation {
            station_id: "near".into(),
            latitude: 0.01,
            longitude: 0.01,
        },
        SeriesStation {
            station_id: "far".into(),
            latitude: 1.0,
            longitude: 1.0,
        },
        SeriesStation {
            station_id: "bad".into(),
            latitude: 95.0,
            longitude: 0.0,
        },
        SeriesStation {
            station_id: "missing".into(),
            latitude: 10.0,
            longitude: 10.0,
        },
    ];
    let raw = vec![
        RawIcechunkPointRow {
            point_id: "near".into(),
            repo_uri: "https://example.test/gfs.icechunk".into(),
            snapshot_id: "SNAP01".into(),
            variable: "temperature_2m".into(),
            units: Some("degree_Celsius".into()),
            valid_time_us: 1_735_693_200_000_000, // 01:00Z (intentionally unsorted)
            grid_lat: 0.0,
            grid_lon: 0.0,
            requested_lat: 0.01,
            requested_lon: 0.01,
            value: None, // NULL must be preserved
        },
        RawIcechunkPointRow {
            point_id: "near".into(),
            repo_uri: "https://example.test/gfs.icechunk".into(),
            snapshot_id: "SNAP01".into(),
            variable: "temperature_2m".into(),
            units: Some("degree_Celsius".into()),
            valid_time_us: 1_735_689_600_000_000, // 00:00Z
            grid_lat: 0.0,
            grid_lon: 0.0,
            requested_lat: 0.01,
            requested_lon: 0.01,
            value: Some(26.875),
        },
        RawIcechunkPointRow {
            point_id: "far".into(),
            repo_uri: "https://example.test/gfs.icechunk".into(),
            snapshot_id: "SNAP01".into(),
            variable: "temperature_2m".into(),
            units: Some("degree_Celsius".into()),
            valid_time_us: 1_735_689_600_000_000,
            grid_lat: 0.0,
            grid_lon: 0.0,
            requested_lat: 1.0,
            requested_lon: 1.0,
            value: Some(26.875),
        },
    ];

    let out = assemble_icechunk_series(
        &stations,
        &raw,
        "temperature_2m",
        20_000.0,
        "",
        "",
        None,
        1,
    )
    .unwrap();
    assert_eq!(out.resolved_repo_uri, "https://example.test/gfs.icechunk");
    assert_eq!(out.resolved_snapshot_id, "SNAP01");
    assert_eq!(
        out.observed_valid_times,
        vec!["2025-01-01T00:00:00Z", "2025-01-01T01:00:00Z"]
    );
    assert_eq!(out.plan_output.rows.len(), 2);
    assert_eq!(out.plan_output.rows[0].valid_time_utc, "2025-01-01T00:00:00Z");
    assert_eq!(out.plan_output.rows[0].value, Some(26.875));
    assert_eq!(
        out.plan_output.rows[0].object_version.as_deref(),
        Some("SNAP01")
    );
    assert_eq!(out.plan_output.rows[1].valid_time_utc, "2025-01-01T01:00:00Z");
    assert_eq!(out.plan_output.rows[1].value, None);

    let status_of = |id: &str| {
        out.plan_output
            .matches
            .iter()
            .find(|m| m.station_id == id)
            .map(|m| (m.status, m.reason))
            .unwrap()
    };
    assert_eq!(status_of("near"), (MatchStatus::Matched, None));
    assert_eq!(
        status_of("far"),
        (MatchStatus::NoMatch, Some(NoMatchReason::BeyondMaxDistance))
    );
    assert_eq!(
        status_of("bad"),
        (MatchStatus::NoMatch, Some(NoMatchReason::InvalidCoordinate))
    );
    assert_eq!(
        status_of("missing"),
        (MatchStatus::NoMatch, Some(NoMatchReason::MissingSourceData))
    );

    // Snapshot change mid-read must fail with SourceChanged.
    let mut drifted = raw.clone();
    drifted[1].snapshot_id = "SNAP02".into();
    let err = assemble_icechunk_series(
        &stations,
        &drifted,
        "temperature_2m",
        20_000.0,
        "",
        "",
        None,
        2,
    )
    .unwrap_err();
    assert!(matches!(err, SeriesError::SourceChanged(_)), "{err:?}");
}

#[cfg(feature = "test-support")]
#[test]
fn query_rejects_icechunk_sql_when_duckice_capability_is_absent() {
    let conn = omo_engine::test_support::new_unbootstrapped_conn().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let err = execute_query(
        &conn,
        "SELECT * FROM read_icechunk('https://example.invalid/repo.icechunk', variable := 't2m', init_time := TIMESTAMPTZ '2025-01-01 00:00:00+00', lead_hours := 0, latitude := 0.0, longitude := 0.0)",
        QueryPurpose::Preview,
        ResultLimits {
            rows: 10,
            bytes: 1024 * 1024,
        },
        dir.path(),
        "icechunk-unavail",
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            QueryError::Bootstrap(BootstrapError::CapabilityUnavailable {
                capability: "icechunk",
                ..
            })
        ),
        "{err:?}"
    );
}

fn live_bootstrap_config(dir: &Path, no_network: bool) -> BootstrapConfig {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let duckomo_artifact = PathBuf::from(
        std::env::var("OMO_LIVE_DUCKOMO_ARTIFACT").unwrap_or_else(|_| {
            "/tmp/omo-009-fault-bootstrap/duckomo-v0.4.0-duckdb-v2.0.0-linux_arm64.duckdb_extension.gz"
                .into()
        }),
    );
    let duckice_artifact = PathBuf::from(
        std::env::var("OMO_LIVE_DUCKICE_ARTIFACT").unwrap_or_else(|_| {
            "/tmp/omo-duckice-cache/duckice-v0.3.2-duckdb-v2.0.0-linux_arm64.duckdb_extension.gz"
                .into()
        }),
    );
    let duckomo_lock = ArtifactLock::from_json(
        &std::fs::read(repo_root.join("artifacts/duckomo.lock.json")).unwrap(),
    )
    .unwrap();
    let duckomo_entry = duckomo_lock
        .lookup("github-release-unsigned", "v0.4.0", "v2.0.0", "linux_arm64")
        .unwrap()
        .clone();
    let duckice_lock = ArtifactLock::from_json(
        &std::fs::read(repo_root.join("artifacts/duckice.lock.json")).unwrap(),
    )
    .unwrap();
    let duckice_entry = duckice_lock
        .lookup_extension(
            "duckice",
            "github-release-unsigned",
            "0.3.2",
            "v2.0.0",
            "linux_arm64",
        )
        .unwrap()
        .clone();
    let fixture_path = repo_root
        .join(&duckomo_entry.golden.fixture)
        .canonicalize()
        .unwrap();
    let ext_dir = dir.join("ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    BootstrapConfig {
        data_dir: dir.to_path_buf(),
        ext_cache_dir: ext_dir,
        artifact_path: duckomo_artifact,
        fixture_path,
        artifact: duckomo_entry,
        duckice: Some(DuckiceBootstrapConfig {
            artifact_path: duckice_artifact,
            artifact: duckice_entry,
        }),
        platform: Platform::current().unwrap(),
        threads: Some(2),
        memory_limit: None,
        httpfs_timeout_ms: 15_000,
        no_network,
        local_http_enabled: false,
        install_spatial_before_lock: false,
        database_path: None,
        duckomo_remote_max_request: None,
        duckomo_remote_merge_gap: None,
    }
}

#[test]
#[ignore = "requires local duckomo + duckice artifacts and live HTTPS"]
fn live_bootstrap_offline_guard_and_fixed_gfs_and_wn3_reads() {
    // 1. Verify no_network refuses to load duckice and blocks Icechunk SQL.
    let offline_dir = tempfile::tempdir().unwrap();
    let offline_conn = open_bootstrapped(live_bootstrap_config(offline_dir.path(), true)).unwrap();
    assert!(!offline_conn.capabilities().icechunk);
    assert!(matches!(
        offline_conn.report().duckice,
        DuckiceState::SkippedOffline(_)
    ));
    let offline_err = execute_query(
        &offline_conn,
        "SELECT * FROM icechunk_catalog('https://stac.dynamical.org/catalog.json')",
        QueryPurpose::Preview,
        ResultLimits {
            rows: 10,
            bytes: 1024 * 1024,
        },
        offline_dir.path(),
        "offline-ice",
    )
    .unwrap_err();
    assert!(matches!(
        offline_err,
        QueryError::Bootstrap(BootstrapError::CapabilityUnavailable {
            capability: "icechunk",
            ..
        })
    ));

    // 2. Verify locked online bootstrap with both duckomo + duckice loaded.
    let live_dir = tempfile::tempdir().unwrap();
    let conn = open_bootstrapped(live_bootstrap_config(live_dir.path(), false)).unwrap();
    assert!(conn.capabilities().icechunk);
    assert_eq!(conn.report().duckice, DuckiceState::Loaded);
    assert_eq!(conn.report().duckice_version.as_deref(), Some("0.3.2"));
    assert!(conn.report().duckice_golden.as_ref().unwrap().ok);

    // 3. Verify STAC catalog + variable discovery.
    let stac_vars = list_stac_variables(
        &conn,
        "https://stac.dynamical.org/catalog.json",
        "noaa-gfs-forecast",
    )
    .unwrap();
    assert!(
        stac_vars
            .variables
            .iter()
            .any(|v| v.variable.as_deref() == Some("temperature_2m"))
    );
    let stac_cat = list_stac_catalog(&conn, "https://stac.dynamical.org/catalog.json").unwrap();
    assert!(
        stac_cat
            .entries
            .iter()
            .any(|item| item.collection_id.as_deref() == Some("noaa-gfs-forecast"))
    );

    // 4. Verify fixed NOAA GFS snapshot 74SR2FAATS3DC9PB21Q0 matches Python oracle.
    let catalog =
        Catalog::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/products.json"))
            .unwrap();
    let gfs_entry = catalog
        .entries
        .iter()
        .find(|entry| entry.id == "dynamical_noaa_gfs.temperature_2m")
        .unwrap();
    let gfs_out = run_station_series(
        &conn,
        gfs_entry,
        &[SeriesStation {
            station_id: "origin".into(),
            latitude: 0.0,
            longitude: 0.0,
        }],
        "2025-01-01T00:00:00Z",
        None,
        Some("74SR2FAATS3DC9PB21Q0"),
        &EffectiveWindow {
            requested: [0, 384],
            effective: [0, 384],
            truncated: false,
        },
        20_000.0,
        None,
    )
    .unwrap();
    assert_eq!(gfs_out.resolved_snapshot_id, "74SR2FAATS3DC9PB21Q0");
    assert_eq!(gfs_out.plan_output.rows.len(), 209);
    let first_five: Vec<f64> = gfs_out.plan_output.rows[..5]
        .iter()
        .map(|row| row.value.unwrap())
        .collect();
    assert_eq!(first_five, vec![26.875, 26.75, 26.75, 26.625, 26.625]);
    let min_v = gfs_out
        .plan_output
        .rows
        .iter()
        .map(|r| r.value.unwrap())
        .fold(f64::INFINITY, f64::min);
    let max_v = gfs_out
        .plan_output
        .rows
        .iter()
        .map(|r| r.value.unwrap())
        .fold(f64::NEG_INFINITY, f64::max);
    let mean_v = gfs_out
        .plan_output
        .rows
        .iter()
        .map(|r| r.value.unwrap())
        .sum::<f64>()
        / 209.0;
    assert_eq!(min_v, 26.0);
    assert_eq!(max_v, 27.5);
    assert_eq!((mean_v * 100.0).round() / 100.0, 26.96);

    // 5. Verify Google WeatherNext 3 5D statistical forecast (wind_speed_100m, statistic='mean').
    let wn3_entry = catalog
        .entries
        .iter()
        .find(|entry| entry.id == "weathernext3_15d_010.wind_speed_100m")
        .unwrap();
    let wn3_out = run_station_series(
        &conn,
        wn3_entry,
        &[
            SeriesStation {
                station_id: "xian".into(),
                latitude: 34.3,
                longitude: 108.9,
            },
            SeriesStation {
                station_id: "beijing".into(),
                latitude: 39.9,
                longitude: 116.4,
            },
        ],
        "2026-12-20T00:00:00Z",
        None,
        Some("D3ERK9HN9P2DR69XSN00"),
        &EffectiveWindow {
            requested: [1, 1],
            effective: [1, 1],
            truncated: false,
        },
        10_000.0,
        None,
    )
    .unwrap();
    assert_eq!(wn3_out.resolved_snapshot_id, "D3ERK9HN9P2DR69XSN00");
    assert_eq!(wn3_out.statistic.as_deref(), Some("mean"));
    assert_eq!(wn3_out.plan_output.rows.len(), 2);
    assert!(
        wn3_out
            .plan_output
            .rows
            .iter()
            .all(|row| row.value.is_some_and(f64::is_finite))
    );

    // 6. Verify Phase C map field fetch on fixed NOAA GFS snapshot 74SR2FAATS3DC9PB21Q0.
    let gfs_bbox = MapBbox {
        lat_min: -1.0,
        lat_max: 1.0,
        lon_spans: vec![[-1.0, 1.0]],
    };
    let loaded = load_icechunk_field(
        &conn,
        gfs_entry,
        "live-gfs-map",
        "2025-01-01T00:00:00Z",
        0,
        &gfs_bbox,
        None,
        Some("74SR2FAATS3DC9PB21Q0"),
        None,
    )
    .unwrap();
    assert_eq!(loaded.field.source_layout, SourceLayout::Icechunk);
    assert_eq!(
        loaded.field.object_version.as_deref(),
        Some("74SR2FAATS3DC9PB21Q0")
    );
    match &loaded.field.values {
        GridValues::Regular(grid) => {
            assert_eq!(grid.nx, 9);
            assert_eq!(grid.ny, 9);
            assert_eq!(grid.sample(0.0, 0.0), 26.875);
        }
        other => panic!("expected RegularGrid, got {other:?}"),
    }
}

#[test]
fn bbox_slice_sql_and_zarr_selector_validate_4d_5d_and_url_hygiene() {
    let layout = IcechunkLayout {
        repo_uri: None,
        catalog_url: Some("https://stac.dynamical.org/catalog.json".into()),
        collection_id: Some("google-weathernext3-forecast-15-day-0-1-degree-virtual".into()),
        snapshot_id: None,
        statistic: Some("p90".into()),
        available_statistics: vec!["mean".into(), "p90".into()],
        first_lead_h: 1,
        lead_steps: Vec::new(),
        default_init_time_utc: None,
    };
    let sql = build_bbox_slice_sql(
        &layout,
        "wind_speed_100m",
        "2026-12-20T00:00:00Z",
        6,
        [100.0, 120.0],
        30.0,
        45.0,
        Some("SNAP99"),
        None,
    )
    .unwrap();
    assert!(sql.contains("catalog_url := 'https://stac.dynamical.org/catalog.json'"));
    assert!(sql.contains("snapshot_id := 'SNAP99'"));
    assert!(sql.contains("statistic := 'p90'"));
    assert!(sql.contains("min_lead_hours := 6, lead_hours := 6"));
    assert!(sql.contains("bbox := [100.00000000, 30.00000000, 120.00000000, 45.00000000]"));
    assert!(!sql.contains("match :="));

    // Inverted bbox must be rejected.
    assert!(
        build_bbox_slice_sql(
            &layout,
            "wind_speed_100m",
            "2026-12-20T00:00:00Z",
            6,
            [120.0, 100.0],
            30.0,
            45.0,
            None,
            None,
        )
        .is_err()
    );

    // Direct HTTPS ZarrChunk selector with explicit lead_hours.
    let direct = IcechunkZarrSlice::parse(
        "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk",
        "temperature_2m",
        &json!({
            "init_time_utc": "2025-01-01T00:00:00Z",
            "lead_hours": 12,
            "snapshot_id": "74SR2FAATS3DC9PB21Q0"
        }),
    )
    .unwrap();
    assert_eq!(direct.lead_hours, 12);
    assert_eq!(
        direct.layout.repo_uri.as_deref(),
        Some("https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk")
    );
    assert_eq!(
        direct.layout.snapshot_id.as_deref(),
        Some("74SR2FAATS3DC9PB21Q0")
    );

    // STAC-backed ZarrChunk selector deriving lead_hours from valid_time_utc.
    let stac = IcechunkZarrSlice::parse(
        "google-weathernext3-forecast-15-day-0-1-degree-virtual",
        "wind_speed_100m",
        &json!({
            "catalog_url": "https://stac.dynamical.org/catalog.json",
            "init_time_utc": "2026-12-20T00:00:00Z",
            "valid_time_utc": "2026-12-20T06:00:00Z",
            "statistic": "mean"
        }),
    )
    .unwrap();
    assert_eq!(stac.lead_hours, 6);
    assert_eq!(stac.layout.statistic.as_deref(), Some("mean"));
    assert_eq!(
        stac.layout.collection_id.as_deref(),
        Some("google-weathernext3-forecast-15-day-0-1-degree-virtual")
    );

    // Reject credentials, secret query params, non-HTTPS, and missing init_time.
    assert!(
        IcechunkZarrSlice::parse(
            "https://user:pass@example.test/repo.icechunk",
            "t2m",
            &json!({"init_time_utc": "2025-01-01T00:00:00Z", "lead_hours": 0}),
        )
        .is_err()
    );
    assert!(
        IcechunkZarrSlice::parse(
            "https://example.test/repo.icechunk?token=secret",
            "t2m",
            &json!({"init_time_utc": "2025-01-01T00:00:00Z", "lead_hours": 0}),
        )
        .is_err()
    );
    assert!(
        IcechunkZarrSlice::parse(
            "http://example.test/repo.icechunk",
            "t2m",
            &json!({"init_time_utc": "2025-01-01T00:00:00Z", "lead_hours": 0}),
        )
        .is_err()
    );
    assert!(
        IcechunkZarrSlice::parse(
            "https://example.test/repo.icechunk",
            "t2m",
            &json!({"lead_hours": 0}),
        )
        .is_err()
    );
}

#[test]
fn regular_grid_from_bbox_points_handles_standard_and_antimeridian_spans() {
    // 1. Standard regional grid.
    let reg_bbox = MapBbox {
        lat_min: 39.0,
        lat_max: 40.0,
        lon_spans: vec![[100.0, 101.0]],
    };
    let grid = regular_grid_from_bbox_points(
        &[
            (100.0, 40.0, 10.0),
            (101.0, 40.0, 20.0),
            (100.0, 39.0, 30.0),
            (101.0, 39.0, 40.0),
        ],
        &reg_bbox,
    )
    .unwrap();
    assert_eq!((grid.nx, grid.ny), (2, 2));
    assert_eq!(grid.sample(39.5, 100.5), 25.0);

    // 2. Antimeridian-crossing two-span bbox: [[179.0, 180.0], [-180.0, -179.0]].
    let anti_bbox = MapBbox {
        lat_min: -1.0,
        lat_max: 0.0,
        lon_spans: vec![[179.0, 180.0], [-180.0, -179.0]],
    };
    let lons = [179.0, 179.5, -180.0, -179.5, -179.0];
    let mut points = Vec::new();
    for (yi, lat) in [0.0, -1.0].into_iter().enumerate() {
        for (xi, lon) in lons.into_iter().enumerate() {
            points.push((lon, lat, (yi * 10 + xi) as f32));
        }
    }
    let anti_grid = regular_grid_from_bbox_points(&points, &anti_bbox).unwrap();
    assert_eq!(anti_grid.lon_west, 179.0);
    assert_eq!(anti_grid.dlon, 0.5);
    assert_eq!((anti_grid.nx, anti_grid.ny), (5, 2));
    // Midpoint between 179.5 (val 1.0) and -180.0 (val 2.0) at lat 0.0 => 1.5!
    assert_eq!(anti_grid.sample(0.0, 179.75), 1.5);
    // Midpoint between -180.0 (val 2.0) and -179.5 (val 3.0) at lat 0.0 => 2.5!
    assert_eq!(anti_grid.sample(0.0, -179.75), 2.5);

    // 3. pad_bbox_deg splits across the antimeridian cleanly.
    let padded = pad_bbox_deg(
        &MapBbox {
            lat_min: 10.0,
            lat_max: 20.0,
            lon_spans: vec![[179.5, 180.0]],
        },
        1.0,
    );
    assert_eq!(padded.lat_min, 9.0);
    assert_eq!(padded.lat_max, 21.0);
    assert_eq!(padded.lon_spans, vec![[178.5, 180.0], [-180.0, -179.0]]);
}

#[test]
fn synthetic_valid_times_uses_declared_lead_steps_and_defaults_to_uniform_hourly() {
    use omo_engine::icechunk::synthetic_icechunk_valid_times;
    use omo_protocol::series::LeadStepSpec;

    // NOAA GFS declared piecewise schedule produces exactly 209 valid times (0..=120@1h, 123..=384@3h).
    let gfs_steps = [
        LeadStepSpec {
            until_h: 120,
            step_h: 1,
        },
        LeadStepSpec {
            until_h: 384,
            step_h: 3,
        },
    ];
    let gfs_times = synthetic_icechunk_valid_times(
        "2025-01-01T00:00:00Z",
        0,
        384,
        &gfs_steps,
        None,
    );
    assert_eq!(gfs_times.len(), 209);
    assert_eq!(gfs_times.first().map(String::as_str), Some("2025-01-01T00:00:00Z"));
    assert_eq!(gfs_times.last().map(String::as_str), Some("2025-01-17T00:00:00Z"));

    // Without lead_steps, does NOT hardcode GFS's 120h cutover: emits uniform 1h steps.
    let uniform = synthetic_icechunk_valid_times("2025-01-01T00:00:00Z", 1, 130, &[], None);
    assert_eq!(uniform.len(), 130);
    assert!(uniform.contains(&"2025-01-06T01:00:00Z".to_owned())); // 121h
    assert!(uniform.contains(&"2025-01-06T02:00:00Z".to_owned())); // 122h
}

#[test]
fn source_args_sql_rejects_fragments_and_secret_query_params() {
    let bad_frag = IcechunkLayout {
        repo_uri: Some("https://example.test/repo.icechunk#frag".into()),
        catalog_url: None,
        collection_id: None,
        snapshot_id: None,
        statistic: None,
        available_statistics: Vec::new(),
        first_lead_h: 0,
        lead_steps: Vec::new(),
        default_init_time_utc: None,
    };
    assert!(source_args_sql(&bad_frag, None, None).is_err());

    let bad_secret = IcechunkLayout {
        repo_uri: None,
        catalog_url: Some("https://stac.example.test/catalog.json?api_key=leak".into()),
        collection_id: Some("gfs".into()),
        snapshot_id: None,
        statistic: None,
        available_statistics: Vec::new(),
        first_lead_h: 0,
        lead_steps: Vec::new(),
        default_init_time_utc: None,
    };
    assert!(source_args_sql(&bad_secret, None, None).is_err());
}

#[cfg(feature = "test-support")]
#[test]
fn export_sql_records_snapshot_id_from_staged_parquet_without_m1_sidecar() {
    let conn = omo_engine::test_support::new_unbootstrapped_conn().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("gfs.parquet");
    let sql = "SELECT '74SR2FAATS3DC9PB21Q0' AS snapshot_id, 26.875::DOUBLE AS temperature_2m";
    omo_engine::export::export_sql_with_progress(
        &conn,
        sql,
        &target,
        "parquet",
        json!({"sql": sql}),
        false,
        Some(1),
        |_| {},
    )
    .unwrap();
    let sidecar_bytes = std::fs::read(omo_engine::export::sidecar_path(&target)).unwrap();
    let sidecar: serde_json::Value = serde_json::from_slice(&sidecar_bytes).unwrap();
    assert_eq!(sidecar["duckice"]["snapshot_id"], "74SR2FAATS3DC9PB21Q0");
    assert_eq!(
        sidecar["duckice"]["snapshot_ids"],
        json!(["74SR2FAATS3DC9PB21Q0"])
    );
}

#[cfg(feature = "test-support")]
#[test]
fn icechunk_mention_cannot_bypass_remote_capability_check() {
    let mut conn = omo_engine::test_support::new_unbootstrapped_conn().unwrap();
    conn.set_capabilities_for_test(omo_engine::bootstrap::Capabilities {
        remote: false,
        spatial: false,
        icechunk: true,
    });
    let dir = tempfile::tempdir().unwrap();
    let sql = "-- read_icechunk\nSELECT * FROM read_om('https://example.invalid/a.om')";
    let err = execute_query(
        &conn,
        sql,
        QueryPurpose::Preview,
        ResultLimits {
            rows: 10,
            bytes: 1024 * 1024,
        },
        dir.path(),
        "no-bypass",
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            QueryError::Bootstrap(BootstrapError::CapabilityUnavailable {
                capability: "remote",
                ..
            })
        ),
        "{err:?}"
    );
}
