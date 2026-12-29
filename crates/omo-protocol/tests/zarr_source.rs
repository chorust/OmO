use omo_protocol::{
    data_source::DataSourceSpec,
    series::{CATALOG_SCHEMA, CatalogDocument, ZARR_STATISTICS_LAYOUT_KIND},
    zarr::ZARR_STATISTICS_ROOT,
};
use serde_json::{Value, json};

fn catalog_with_zarr(base: &str, group: &str, array: &str) -> String {
    let (points, nx, ny, step) = if group == "res_0p1" {
        (6_483_600, 3600, 1801, 0.1)
    } else {
        (25_927_200, 7200, 3601, 0.05)
    };
    let default = json!({
        "id": "legacy.default",
        "is_default": true,
        "product": {"provider": "Open-Meteo", "model": "fixture"},
        "variable": {"name": "temperature_2m", "unit": "K", "label": "Temperature"},
        "layout": {"kind": "data_run", "base": "https://legacy.example/"},
        "grid": {"kind": "regular_latlon", "points": 1},
        "cycles": {"00": 48},
        "default_window_h": [1, 48],
        "max_distance_m": 1000,
        "attribution": []
    });
    let zarr = json!({
        "id": format!("wn3_zarr.{group}"),
        "is_default": false,
        "product": {"provider": "Google DeepMind", "model": "WeatherNext 3"},
        "variable": {"name": array, "unit": "K", "label": "Temperature"},
        "layout": {"kind": ZARR_STATISTICS_LAYOUT_KIND, "base": base},
        "zarr_layout": {"group": group},
        "grid": {
            "kind": "regular_latlon",
            "points": points,
            "nx": nx,
            "ny": ny,
            "lat0": -90.0,
            "lon0": -180.0,
            "dlat": step,
            "dlon": step
        },
        "cycles": {"00": 360},
        "default_window_h": [1, 360],
        "max_distance_m": 1000,
        "attribution": ["fixture"]
    });
    json!({
        "schema": CATALOG_SCHEMA,
        "version": "test",
        "entries": [default, zarr]
    })
    .to_string()
}

#[test]
fn catalog_accepts_both_fixed_zarr_groups_and_rejects_other_roots_or_arrays() {
    for (group, array) in [
        ("res_0p1", "temperature_2m_mean"),
        ("res_0p05", "station_head_temperature_2m_p90"),
    ] {
        let catalog = catalog_with_zarr(ZARR_STATISTICS_ROOT, group, array);
        let parsed = CatalogDocument::parse(&catalog).unwrap();
        assert_eq!(parsed.entries[1].layout.kind, ZARR_STATISTICS_LAYOUT_KIND);
    }

    for (base, group, array) in [
        (
            "gs://untrusted-bucket/arbitrary.zarr",
            "res_0p1",
            "temperature_2m_mean",
        ),
        (ZARR_STATISTICS_ROOT, "other_group", "temperature_2m_mean"),
        (ZARR_STATISTICS_ROOT, "res_0p1", "temperature_2m"),
    ] {
        assert!(CatalogDocument::parse(&catalog_with_zarr(base, group, array)).is_err());
    }

    let mut invalid_window: Value = serde_json::from_str(&catalog_with_zarr(
        ZARR_STATISTICS_ROOT,
        "res_0p1",
        "temperature_2m_mean",
    ))
    .unwrap();
    invalid_window["entries"][1]["default_window_h"][1] = json!(361);
    assert!(CatalogDocument::parse(&invalid_window.to_string()).is_err());

    let mut wrong_entry_id: Value = serde_json::from_str(&catalog_with_zarr(
        ZARR_STATISTICS_ROOT,
        "res_0p1",
        "temperature_2m_mean",
    ))
    .unwrap();
    wrong_entry_id["entries"][1]["id"] = json!("wn3_zarr.res_0p05");
    assert!(CatalogDocument::parse(&wrong_entry_id.to_string()).is_err());

    let mut missing_zarr_layout: Value = serde_json::from_str(&catalog_with_zarr(
        ZARR_STATISTICS_ROOT,
        "res_0p1",
        "temperature_2m_mean",
    ))
    .unwrap();
    missing_zarr_layout["entries"][1]
        .as_object_mut()
        .unwrap()
        .remove("zarr_layout");
    assert!(CatalogDocument::parse(&missing_zarr_layout.to_string()).is_err());

    let mut authenticated_layout: Value = serde_json::from_str(&catalog_with_zarr(
        ZARR_STATISTICS_ROOT,
        "res_0p1",
        "temperature_2m_mean",
    ))
    .unwrap();
    authenticated_layout["entries"][1]["layout"]["auth_profile"] = json!("user-profile");
    assert!(CatalogDocument::parse(&authenticated_layout.to_string()).is_err());
}

#[test]
fn zarr_chunk_wire_shape_preserves_icechunk_and_accepts_native_selector() {
    let source = DataSourceSpec::ZarrChunk {
        store_url: "https://storage.example.test/weather.zarr".to_owned(),
        variable: "temperature_2m".to_owned(),
        selector: json!({
            "init_time_utc": "2026-12-22T00:00:00Z",
            "lead_hours": 24,
            "snapshot_id": "published-snapshot"
        }),
    };
    assert!(source.validate().is_ok());

    let wire: Value = serde_json::to_value(&source).unwrap();
    let parsed: DataSourceSpec = serde_json::from_value(wire).unwrap();
    assert_eq!(parsed, source);

    let stac = DataSourceSpec::ZarrChunk {
        store_url: "weather-next".to_owned(),
        variable: "temperature_2m".to_owned(),
        selector: json!({
            "catalog_url": "https://catalog.example.test/stac",
            "collection_id": "weather-next",
            "init_time_utc": "2026-12-22T00:00:00Z",
            "lead_hours": 24,
            "snapshot_id": "published-snapshot"
        }),
    };
    assert!(stac.validate().is_ok());

    let mut authenticated_icechunk = source.clone();
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut authenticated_icechunk {
        selector["auth_profile"] = json!("user-profile");
    }
    assert!(authenticated_icechunk.validate().is_err());

    let native = DataSourceSpec::ZarrChunk {
        store_url: ZARR_STATISTICS_ROOT.to_owned(),
        variable: "temperature_2m_mean".to_owned(),
        selector: json!({
            "kind": "wn3_statistics",
            "group": "res_0p1",
            "reference_time_utc": "2026-12-22T00:00:00Z",
            "lead_h": 24,
            "run_ref": "resolved-run"
        }),
    };
    assert!(native.validate().is_ok());

    let mut wrong_root = native.clone();
    if let DataSourceSpec::ZarrChunk { store_url, .. } = &mut wrong_root {
        *store_url = "gs://untrusted-bucket/arbitrary.zarr".to_owned();
    }
    assert!(wrong_root.validate().is_err());

    let mut wrong_kind = native.clone();
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut wrong_kind {
        selector["kind"] = json!("icechunk");
    }
    assert!(wrong_kind.validate().is_err());

    let mut wrong_group = native.clone();
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut wrong_group {
        selector["group"] = json!("res_1p0");
    }
    assert!(wrong_group.validate().is_err());

    let mut wrong_array = native.clone();
    if let DataSourceSpec::ZarrChunk { variable, .. } = &mut wrong_array {
        *variable = "temperature_2m".to_owned();
    }
    assert!(wrong_array.validate().is_err());

    let mut noncanonical_time = native.clone();
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut noncanonical_time {
        selector["reference_time_utc"] = json!("2026-12-22T00:00:00+00:00");
    }
    assert!(noncanonical_time.validate().is_err());

    let mut auth_field = native;
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut auth_field {
        selector["auth_profile"] = json!("user-profile");
    }
    let mut nested_auth = stac.clone();
    if let DataSourceSpec::ZarrChunk { selector, .. } = &mut nested_auth {
        selector["nested"] = json!({"bearer_token":"secret"});
    }
    assert!(nested_auth.validate().is_err());

    assert!(auth_field.validate().is_err());

    let mut top_level_auth = serde_json::to_value(&source).unwrap();
    top_level_auth["auth_profile"] = json!("user-profile");
    assert!(serde_json::from_value::<DataSourceSpec>(top_level_auth).is_err());
}

#[test]
fn checked_in_zarr_catalog_entries_match_fixed_groups_and_arrays() {
    let catalog = CatalogDocument::parse(include_str!("../../../catalog/products.json")).unwrap();
    for (id, group, array_name) in [
        ("wn3_zarr.res_0p1", "res_0p1", "temperature_2m_mean"),
        (
            "wn3_zarr.res_0p05",
            "res_0p05",
            "station_head_temperature_2m_mean",
        ),
    ] {
        let entry = catalog.entry_by_id(id).unwrap();
        assert!(!entry.is_default);
        assert_eq!(entry.layout.base, ZARR_STATISTICS_ROOT);
        assert_eq!(entry.zarr_layout.as_ref().unwrap().group.as_str(), group);
        assert_eq!(entry.variable.name, array_name);
        assert_eq!(entry.variable.unit, "K");
    }
    assert_ne!(
        catalog.default_entry().unwrap().layout.kind,
        ZARR_STATISTICS_LAYOUT_KIND
    );
}
