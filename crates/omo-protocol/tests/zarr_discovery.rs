use omo_protocol::{
    frame::{decode_frame, encode_frame},
    messages::{Envelope, MessageBody},
    series::{
        CatalogEntry, DataLayout, GridSpec, Product, RunSelector, Variable,
        ZARR_STATISTICS_LAYOUT_KIND, ZarrDiscoverRequest, ZarrDiscoverValidationError,
    },
    zarr::{
        ZARR_STATISTICS_ROOT, ZarrGroup, ZarrLeadWindow, ZarrMetric, ZarrSelection, ZarrStatistic,
        ZarrValidationError,
    },
};
use serde_json::{Value, json};
use std::io::Cursor;

const ENTRY_ID: &str = "wn3_zarr.res_0p1";

fn metric(group: ZarrGroup, variable: &str, statistic: ZarrStatistic) -> ZarrMetric {
    let suffix = match statistic {
        ZarrStatistic::Mean => "mean",
        ZarrStatistic::P10 => "p10",
        ZarrStatistic::P25 => "p25",
        ZarrStatistic::P50 => "p50",
        ZarrStatistic::P75 => "p75",
        ZarrStatistic::P90 => "p90",
    };
    ZarrMetric {
        group,
        array_name: format!("{variable}_{suffix}"),
        variable: variable.to_owned(),
        statistic,
    }
}

fn selection(metrics: Vec<ZarrMetric>, window: ZarrLeadWindow) -> ZarrSelection {
    ZarrSelection {
        group: ZarrGroup::Res0p1,
        metrics,
        window,
    }
}
fn zarr_catalog_entry() -> CatalogEntry {
    CatalogEntry {
        id: ENTRY_ID.to_owned(),
        is_default: false,
        product: Product {
            provider: "Google DeepMind".to_owned(),
            model: "WeatherNext 3".to_owned(),
            open_meteo_domain: String::new(),
        },
        variable: Variable {
            name: "temperature_2m_mean".to_owned(),
            unit: "K".to_owned(),
            label: "Temperature".to_owned(),
        },
        layout: DataLayout {
            kind: ZARR_STATISTICS_LAYOUT_KIND.to_owned(),
            base: ZARR_STATISTICS_ROOT.to_owned(),
            latest: String::new(),
            object: String::new(),
            meta: String::new(),
        },
        archive_layout: None,
        icechunk_layout: None,
        zarr_layout: Some(omo_protocol::series::ZarrLayout {
            group: ZarrGroup::Res0p1,
        }),
        spatial_layout: None,
        grid: GridSpec {
            kind: "regular_latlon".to_owned(),
            duckomo_domain: String::new(),
            points: 6_483_600,
            nx: Some(3600),
            ny: Some(1801),
            lat0: Some(-90.0),
            lon0: Some(-180.0),
            dlat: Some(0.1),
            dlon: Some(0.1),
        },
        cycles: [("00".to_owned(), 360)].into_iter().collect(),
        default_window_h: [1, 360],
        max_distance_m: 1000,
        attribution: vec!["fixture".to_owned()],
    }
}

#[test]
fn zarr_discovery_validates_first_and_cursor_pages_and_explicit_or_latest_runs() {
    let entry = zarr_catalog_entry();
    let available = vec![
        metric(ZarrGroup::Res0p1, "temperature_2m", ZarrStatistic::Mean),
        metric(ZarrGroup::Res0p1, "wind_speed_100m", ZarrStatistic::P90),
    ];
    let initial: ZarrDiscoverRequest =
        serde_json::from_value(json!({"entry_id": ENTRY_ID})).unwrap();
    assert!(
        initial
            .validate_for_entry(&entry, &available)
            .unwrap()
            .is_none()
    );

    let explicit: ZarrDiscoverRequest = serde_json::from_value(json!({
        "entry_id": ENTRY_ID,
        "run": {"reference_time_utc":"2026-12-22T00:00:00Z"},
        "window": {"start_h":1,"end_h":360},
        "metrics": [
            {"variable":"temperature_2m","statistic":"mean"},
            {"variable":"wind_speed_100m","statistic":"p90"}
        ]
    }))
    .unwrap();
    let resolved = explicit
        .validate_for_entry(&entry, &available)
        .unwrap()
        .unwrap();
    assert_eq!(resolved.run, RunSelector::explicit("2026-12-22T00:00:00Z"));
    assert_eq!(resolved.selection.metrics, available);

    let cursor_page: ZarrDiscoverRequest = serde_json::from_value(json!({
        "entry_id": ENTRY_ID,
        "run": {"reference_time_utc":"2026-12-22T00:00:00Z"},
        "window": {"start_h":1,"end_h":360},
        "metrics": [
            {"variable":"temperature_2m","statistic":"mean"},
            {"variable":"wind_speed_100m","statistic":"p90"}
        ],
        "cursor":"opaque-page-token"
    }))
    .unwrap();
    assert_eq!(
        cursor_page.validate_for_entry(&entry, &available).unwrap(),
        Some(resolved)
    );

    let latest: ZarrDiscoverRequest = serde_json::from_value(json!({
        "entry_id": ENTRY_ID,
        "run":"latest_complete",
        "window":{"start_h":1,"end_h":360},
        "metrics":[{"variable":"temperature_2m","statistic":"mean"}]
    }))
    .unwrap();
    assert!(matches!(
        latest
            .validate_for_entry(&entry, &available)
            .unwrap()
            .unwrap()
            .run,
        RunSelector::LatestComplete(_)
    ));

    let partial: ZarrDiscoverRequest =
        serde_json::from_value(json!({"entry_id": ENTRY_ID, "window":{"start_h":1,"end_h":360}}))
            .unwrap();
    assert_eq!(
        partial.validate_for_entry(&entry, &available),
        Err(ZarrDiscoverValidationError::PartialSelection)
    );
}

#[test]
fn zarr_selection_rejects_mixed_groups_duplicate_and_missing_metrics() {
    let temp = metric(ZarrGroup::Res0p1, "temperature_2m", ZarrStatistic::Mean);
    let valid_selection = selection(
        vec![
            temp.clone(),
            metric(ZarrGroup::Res0p1, "wind_speed_100m", ZarrStatistic::P90),
        ],
        ZarrLeadWindow {
            start_h: 1,
            end_h: 48,
        },
    );
    assert_eq!(valid_selection.validate(360), Ok(()));

    let duplicate = selection(
        vec![temp.clone(), temp.clone()],
        ZarrLeadWindow {
            start_h: 1,
            end_h: 48,
        },
    );
    assert!(matches!(
        duplicate.validate(360),
        Err(ZarrValidationError::DuplicateMetric(_))
    ));

    let mixed = selection(
        vec![
            temp,
            metric(ZarrGroup::Res0p05, "temperature_2m", ZarrStatistic::P10),
        ],
        ZarrLeadWindow {
            start_h: 1,
            end_h: 48,
        },
    );
    assert!(matches!(
        mixed.validate(360),
        Err(ZarrValidationError::MixedGroups { .. })
    ));

    let missing = selection(
        Vec::new(),
        ZarrLeadWindow {
            start_h: 1,
            end_h: 48,
        },
    );
    assert_eq!(
        missing.validate(360),
        Err(ZarrValidationError::EmptyMetrics)
    );
}

#[test]
fn zarr_selection_rejects_metric_name_statistic_mismatch() {
    let mut invalid = metric(ZarrGroup::Res0p1, "temperature_2m", ZarrStatistic::Mean);
    invalid.array_name = "temperature_2m_p10".into();
    assert!(matches!(
        selection(
            vec![invalid],
            ZarrLeadWindow {
                start_h: 1,
                end_h: 48
            }
        )
        .validate(360),
        Err(ZarrValidationError::InvalidMetricMapping { .. })
    ));
}

#[test]
fn zarr_discovery_rejects_noncanonical_run_and_empty_cursor() {
    let entry = zarr_catalog_entry();
    let available = vec![metric(
        ZarrGroup::Res0p1,
        "temperature_2m",
        ZarrStatistic::Mean,
    )];
    let noncanonical: ZarrDiscoverRequest = serde_json::from_value(json!({
        "entry_id": ENTRY_ID,
        "run": {"reference_time_utc":"2026-12-22T00:00:00+00:00"},
        "window":{"start_h":1,"end_h":24},
        "metrics":[{"variable":"temperature_2m","statistic":"mean"}]
    }))
    .unwrap();
    assert_eq!(
        noncanonical.validate_for_entry(&entry, &available),
        Err(ZarrDiscoverValidationError::InvalidRun)
    );
    let empty_cursor: ZarrDiscoverRequest = serde_json::from_value(json!({
        "entry_id": ENTRY_ID,
        "cursor":"  "
    }))
    .unwrap();
    assert_eq!(
        empty_cursor.validate_for_entry(&entry, &available),
        Err(ZarrDiscoverValidationError::EmptyCursor)
    );
}

#[test]
fn zarr_selection_rejects_invalid_closed_windows() {
    let metric = metric(ZarrGroup::Res0p1, "temperature_2m", ZarrStatistic::Mean);
    for window in [
        ZarrLeadWindow {
            start_h: 0,
            end_h: 1,
        },
        ZarrLeadWindow {
            start_h: 5,
            end_h: 4,
        },
        ZarrLeadWindow {
            start_h: 1,
            end_h: 361,
        },
    ] {
        assert!(matches!(
            selection(vec![metric.clone()], window).validate(360),
            Err(ZarrValidationError::InvalidWindow { .. })
        ));
    }
}

#[test]
fn zarr_discovery_frames_keep_v1_envelope_and_old_frames_readable() {
    let old_frame_body = br#"{"v":1,"worker_generation":7,"job_id":2,"request_id":9,"kind":"series","body":{"result_id":"old-result"}}"#;
    let encoded = encode_frame(old_frame_body).expect("encode old protocol frame");
    let decoded = decode_frame(&mut Cursor::new(encoded)).expect("decode old protocol frame");
    let old: Envelope<MessageBody> =
        serde_json::from_slice(&decoded).expect("old envelope remains readable");
    assert_eq!(old.kind, "series");
    assert_eq!(old.body["result_id"], "old-result");

    let discovery = Envelope::new(7, 0, 10, "zarr_discover", json!({"entry_id": ENTRY_ID}));
    let wire = serde_json::to_value(discovery).expect("serialize discovery envelope");
    assert_eq!(wire["v"], 1);
    assert_eq!(wire["kind"], "zarr_discover");
    assert_eq!(wire["body"]["entry_id"], ENTRY_ID);
    let _decoded: Envelope<Value> =
        serde_json::from_value(wire).expect("deserialize discovery envelope");
}
