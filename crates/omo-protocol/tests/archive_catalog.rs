use omo_protocol::series::{CATALOG_SCHEMA, CatalogDocument};

const REQUIRED: &[&str] = &[
    "copernicus_era5.temperature_2m",
    "copernicus_era5.precipitation",
    "copernicus_era5.shortwave_radiation",
    "copernicus_era5.direct_radiation",
    "copernicus_era5.cloud_cover",
    "copernicus_era5.wind_u_component_100m",
    "copernicus_era5.wind_v_component_100m",
    "copernicus_era5.wind_u_component_10m",
    "copernicus_era5.wind_v_component_10m",
    "copernicus_era5.snowfall_water_equivalent",
    "copernicus_era5.pressure_msl",
    "copernicus_era5.sea_surface_temperature",
    "copernicus_era5_land.temperature_2m",
    "copernicus_era5_ocean.wave_height",
];

#[test]
fn shipped_catalog_has_all_initial_archive_entries_and_keeps_forecast_default() {
    let source = include_str!("../../../catalog/products.json");
    let catalog = CatalogDocument::parse(source).expect("archive catalog should validate");
    assert_eq!(catalog.schema, CATALOG_SCHEMA);
    assert_eq!(
        catalog
            .entries
            .iter()
            .filter(|entry| entry.layout.kind == "archive_om")
            .count(),
        14
    );
    assert_eq!(
        catalog.default_entry().unwrap().id,
        "ecmwf_ifs.temperature_2m"
    );
    for id in REQUIRED {
        let entry = catalog
            .entry_by_id(id)
            .unwrap_or_else(|| panic!("missing catalog entry {id}"));
        assert!(!entry.is_default);
        assert_eq!(entry.layout.kind, "archive_om");
        assert!(entry.archive_layout.is_some());
        assert!(entry.grid.nx.is_some());
    }
}

#[test]
fn archive_layout_validates_time_grid_and_does_not_change_data_run_defaults() {
    let source = include_str!("../../../catalog/products.json");
    let catalog = CatalogDocument::parse(source).expect("archive catalog should validate");
    let forecast = catalog.default_entry().unwrap();
    assert_eq!(forecast.cycles.get("00"), Some(&360));
    assert_eq!(forecast.default_window_h, [0, 168]);
    let era5 = catalog
        .entry_by_id("copernicus_era5.temperature_2m")
        .unwrap();
    let archive = era5.archive_layout.as_ref().unwrap();
    assert_eq!(archive.temporal_resolution_seconds, 3600);
    assert_eq!(archive.chunk_time_length, 504);
    assert_eq!(archive.dimensions, ["lat", "lon", "time"]);
}
