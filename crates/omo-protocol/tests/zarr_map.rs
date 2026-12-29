use omo_protocol::{
    data_source::DataSourceSpec,
    map::{
        LoadFieldRequest, LoadFieldResult, MapBbox, MapRunSelector, ZarrMapIdentity, ZarrMapRequest,
    },
    series::CatalogDocument,
    zarr::{
        RunRef, SelectionId, ZARR_STATISTICS_ROOT, ZarrCacheAction, ZarrCacheRequest, ZarrGroup,
        ZarrLeadWindow, ZarrMetric, ZarrStatistic,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T) -> T {
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}

fn entry() -> omo_protocol::series::CatalogEntry {
    let catalog = CatalogDocument::parse(include_str!("../../../catalog/products.json")).unwrap();
    catalog
        .entries
        .into_iter()
        .find(|entry| entry.id == "wn3_zarr.res_0p1")
        .unwrap()
}

fn metric() -> ZarrMetric {
    ZarrMetric {
        group: ZarrGroup::Res0p1,
        array_name: "temperature_2m_mean".into(),
        variable: "temperature_2m".into(),
        statistic: ZarrStatistic::Mean,
    }
}

fn request(zarr: Option<ZarrMapRequest>) -> LoadFieldRequest {
    LoadFieldRequest {
        field_id: "field-1".into(),
        catalog_entry: entry(),
        catalog_version: "catalog-v1".into(),
        run: MapRunSelector::Explicit("2026-12-22T00:00:00Z".into()),
        valid_time_utc: Some("2026-12-22T06:00:00Z".into()),
        bbox: MapBbox {
            lat_min: 10.0,
            lat_max: 20.0,
            lon_spans: vec![[170.0, 180.0], [-180.0, -170.0]],
        },
        force_data_run: false,
        zarr,
    }
}

#[test]
fn native_load_request_and_result_round_trip_and_legacy_request_omits_zarr() {
    let native = ZarrMapRequest {
        active_array: "temperature_2m_mean".into(),
        metrics: vec![metric()],
        run_ref: Some(RunRef("opaque-run".into())),
        window: ZarrLeadWindow {
            start_h: 1,
            end_h: 48,
        },
    };
    let req = request(Some(native));
    assert!(req.validate_zarr(ZarrGroup::Res0p1, 48).is_ok());
    assert_eq!(round_trip(&req), req);
    let wire = serde_json::to_value(&req).unwrap();
    assert_eq!(wire["zarr"]["active_array"], "temperature_2m_mean");
    assert_eq!(wire["zarr"]["run_ref"], "opaque-run");

    let identity = ZarrMapIdentity {
        active_array: "temperature_2m_mean".into(),
        run_ref: RunRef("opaque-run".into()),
        selection_id: SelectionId("selection-1".into()),
        region_version: "coords-v1".into(),
    };
    assert_eq!(round_trip(&identity), identity);
    let result: LoadFieldResult = serde_json::from_value(json!({
        "field_id":"field-1", "run":{"reference_time_utc":"2026-12-22T00:00:00Z","cycle":"00","horizon_h":48,"valid_times":["2026-12-22T06:00:00Z"],"object_url":"gs://fixed" ,"meta_etag":null},
        "valid_time_utc":"2026-12-22T06:00:00Z", "source_layout":"zarr_statistics", "fallback_notice":null,"source_object":"gs://fixed", "object_version":null,
        "stats":{"valid_count":1,"min":1.0,"max":1.0,"unit":"K"}, "coverage_bbox":{"lat_min":10.0,"lat_max":20.0,"lon_spans":[[170.0,180.0],[-180.0,-170.0]]}, "scan_metrics":{},"readout_path":null,"zarr":identity
    })).unwrap();
    assert_eq!(round_trip(&result), result);

    let legacy = request(None);
    let mut legacy_wire = serde_json::to_value(&legacy).unwrap();
    legacy_wire.as_object_mut().unwrap().remove("zarr");
    assert_eq!(
        serde_json::from_value::<LoadFieldRequest>(legacy_wire)
            .unwrap()
            .zarr,
        None
    );
}

#[test]
fn native_map_rejects_conflicting_metric_run_and_window() {
    let base = ZarrMapRequest {
        active_array: "temperature_2m_mean".into(),
        metrics: vec![metric()],
        run_ref: Some(RunRef("opaque".into())),
        window: ZarrLeadWindow {
            start_h: 1,
            end_h: 48,
        },
    };
    let mut conflicting = request(Some(base.clone()));
    conflicting.run = MapRunSelector::LatestComplete;
    assert!(conflicting.validate_zarr(ZarrGroup::Res0p1, 48).is_err());
    assert!(
        ZarrMapRequest {
            active_array: "wind_speed_mean".into(),
            ..base.clone()
        }
        .validate(ZarrGroup::Res0p1, 48)
        .is_err()
    );
    assert!(
        ZarrMapRequest {
            window: ZarrLeadWindow {
                start_h: 0,
                end_h: 49
            },
            ..base
        }
        .validate(ZarrGroup::Res0p1, 48)
        .is_err()
    );
    let mut outside = request(Some(ZarrMapRequest {
        active_array: "temperature_2m_mean".into(),
        metrics: vec![metric()],
        run_ref: None,
        window: ZarrLeadWindow {
            start_h: 1,
            end_h: 6,
        },
    }));
    outside.valid_time_utc = Some("2026-12-22T07:00:00Z".into());
    assert!(outside.validate_zarr(ZarrGroup::Res0p1, 48).is_err());
}

#[test]
fn bbox_accepts_dateline_and_rejects_conflicting_spans() {
    assert!(request(None).bbox.is_valid());
    for lon_spans in [
        vec![],
        vec![[10.0, 20.0], [30.0, 40.0]],
        vec![[170.0, 179.0], [-180.0, -170.0]],
        vec![[170.0, 180.0], [-170.0, -160.0]],
    ] {
        assert!(
            !MapBbox {
                lat_min: -10.0,
                lat_max: 10.0,
                lon_spans
            }
            .is_valid()
        );
    }
}

#[test]
fn cache_controls_validate_action_shapes() {
    for action in [ZarrCacheAction::Status, ZarrCacheAction::Clear] {
        assert!(
            ZarrCacheRequest {
                action,
                enabled: None,
                capacity_bytes: None
            }
            .validate()
            .is_ok()
        );
        assert!(
            ZarrCacheRequest {
                action,
                enabled: Some(true),
                capacity_bytes: Some(1024)
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        ZarrCacheRequest {
            action: ZarrCacheAction::Configure,
            enabled: Some(true),
            capacity_bytes: Some(1024)
        }
        .validate()
        .is_ok()
    );
    assert!(
        ZarrCacheRequest {
            action: ZarrCacheAction::Configure,
            enabled: None,
            capacity_bytes: Some(1024)
        }
        .validate()
        .is_err()
    );
    assert!(
        ZarrCacheRequest {
            action: ZarrCacheAction::Configure,
            enabled: Some(true),
            capacity_bytes: Some(0)
        }
        .validate()
        .is_err()
    );
}

#[test]
fn zarr_chunk_keeps_icechunk_and_rejects_arbitrary_native_root_address_and_auth() {
    let icechunk = DataSourceSpec::ZarrChunk {
        store_url: "https://storage.example.test/weather.zarr".into(),
        variable: "temperature_2m".into(),
        selector: json!({"init_time_utc":"2026-12-22T00:00:00Z","lead_hours":24,"snapshot_id":"snapshot"}),
    };
    assert!(icechunk.validate().is_ok());
    assert_eq!(round_trip(&icechunk), icechunk);
    let native = DataSourceSpec::ZarrChunk {
        store_url: ZARR_STATISTICS_ROOT.into(),
        variable: "temperature_2m_mean".into(),
        selector: json!({"kind":"wn3_statistics","group":"res_0p1","reference_time_utc":"2026-12-22T00:00:00Z","lead_h":24,"run_ref":"run"}),
    };
    assert!(native.validate().is_ok());
    let mut wrong_root = native.clone();
    if let DataSourceSpec::ZarrChunk { store_url, .. } = &mut wrong_root {
        *store_url = "gs://other/arbitrary.zarr".into();
    }
    assert!(wrong_root.validate().is_err());
    let mut arbitrary_address = native.clone();
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut arbitrary_address {
        selector["address"] = json!("https://other.test/zarr");
    }
    assert!(arbitrary_address.validate().is_err());
    let mut authenticated = native;
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut authenticated {
        selector["auth_profile"] = json!("user-profile");
    }
    assert!(authenticated.validate().is_err());
}
