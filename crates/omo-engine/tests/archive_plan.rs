use omo_engine::{
    archive::{
        ArchiveQuerySpec,
        adapter::{ArchiveSqlAdapter, DuckomoV04Adapter},
        planner::plan_archive_query,
    },
    catalog::Catalog,
};
use omo_protocol::archive::{ArchiveSpatialScope, ArchiveVariableSpec, TemporalRollup};
use sha2::{Digest, Sha256};

fn catalog() -> Catalog {
    Catalog::parse(include_str!("../../../catalog/products.json")).unwrap()
}

fn scope() -> ArchiveSpatialScope {
    ArchiveSpatialScope::RegionalBbox {
        lat_min: 30.0,
        lat_max: 30.5,
        lon_min: 120.0,
        lon_max: 120.5,
    }
}

fn query_spec<'a>(
    c: &'a Catalog,
    entry_id: &'a str,
    variable: &'a ArchiveVariableSpec,
    scope: &'a ArchiveSpatialScope,
    start_utc: &'a str,
    end_utc: &'a str,
    rollup: &'a TemporalRollup,
) -> ArchiveQuerySpec<'a> {
    ArchiveQuerySpec {
        catalog_entry_id: entry_id,
        catalog_version: &c.version,
        variable,
        scope,
        start_utc,
        end_utc,
        rollup,
    }
}

#[test]
fn plan_partitions_year_chunk_seam_without_duplicate_slots() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &s,
        "2021-12-20T00:00:00Z",
        "2022-01-10T23:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert_eq!(plan.total_time_slots, 528);
    assert_eq!(plan.available_start_utc, "1940-01-01T00:00:00Z");
    let key = omo_engine::archive::archive_key(&spec).unwrap();
    assert_eq!(
        plan.canonical_request_hash,
        omo_engine::snapshot::canonical_request_hash(&key).unwrap()
    );
    assert_eq!(plan.segments.len(), 2);
    assert_eq!(plan.segments[0].clamped_end_utc, "2021-12-31T23:00:00Z");
    assert_eq!(
        plan.segments[1].object_url,
        "s3://openmeteo/data/copernicus_era5/temperature_2m/chunk_904.om"
    );
    assert_eq!(
        plan.segments
            .iter()
            .map(|s| u64::from(s.selected_slots))
            .sum::<u64>(),
        528
    );
}

#[test]
fn plan_rejects_sst_local_coverage_and_handles_antimeridian() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.sea_surface_temperature".into(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let sst_spec = query_spec(
        &c,
        "copernicus_era5.sea_surface_temperature",
        &variable,
        &s,
        "2020-01-01T00:00:00Z",
        "2020-01-02T00:00:00Z",
        &rollup,
    );
    let sst_error = plan_archive_query(&c, &sst_spec, None).unwrap_err();
    assert!(
        sst_error.to_string().contains("2025-04-24T00:00:00Z"),
        "{sst_error}"
    );
    let temp = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let wrapped = ArchiveSpatialScope::RegionalBbox {
        lat_min: -5.0,
        lat_max: 5.0,
        lon_min: 170.0,
        lon_max: -120.0,
    };
    let wrapped_spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &temp,
        &wrapped,
        "2022-01-01T00:00:00Z",
        "2022-01-01T01:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &wrapped_spec, None).unwrap();
    assert_eq!(
        plan.normalized_lon_spans,
        vec![[170.0, 180.0], [-180.0, -120.0]]
    );
}

#[test]
fn adapter_routes_year_and_unpadded_chunks_through_direct_reader() {
    let c = catalog();
    let entry = c
        .entries
        .iter()
        .find(|e| e.id == "copernicus_era5.temperature_2m")
        .unwrap();
    let variable = ArchiveVariableSpec::Single {
        entry_id: entry.id.clone(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        &entry.id,
        &variable,
        &s,
        "2021-12-31T23:00:00Z",
        "2022-01-01T00:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    let adapter = DuckomoV04Adapter;
    let year = adapter.select_sql(entry, &plan.segments[0], &s).unwrap();
    let chunk = adapter.select_sql(entry, &plan.segments[1], &s).unwrap();
    assert!(year.contains("read_om("));
    assert!(chunk.contains("read_om("));
    assert!(chunk.contains("chunk_904.om"));
    assert!(!chunk.contains("chunk_0904.om"));
}

#[test]
fn padded_chunks_use_strict_series_reader_and_preserve_zero_padding() {
    let mut c = catalog();
    let entry_id = "copernicus_era5.temperature_2m".to_owned();
    {
        let entry = c.entries.iter_mut().find(|e| e.id == entry_id).unwrap();
        let chunk = &mut entry.archive_layout.as_mut().unwrap().chunk_archive;
        chunk.index_pad = 4;
        chunk.object = "{variable}/chunk_{chunk_index}.om".into();
    }
    let variable = ArchiveVariableSpec::Single {
        entry_id: entry_id.clone(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        &entry_id,
        &variable,
        &s,
        "2022-01-01T00:00:00Z",
        "2022-01-01T01:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert_eq!(
        plan.segments[0].object_url,
        "s3://openmeteo/data/copernicus_era5/temperature_2m/chunk_0904.om"
    );
    assert_eq!(
        plan.segments[0].adapter_route,
        omo_protocol::archive::AdapterRoute::ReadOmSeries
    );
    let entry = c.entries.iter().find(|e| e.id == entry_id).unwrap();
    let sql = DuckomoV04Adapter
        .select_sql(entry, &plan.segments[0], &s)
        .unwrap();
    assert!(sql.contains("read_om_series("));
    assert!(sql.contains("chunk_time_length := 504"));
}

#[test]
fn chunk_only_unpadded_route_selects_chunk_905_with_partial_tail_bounds() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &s,
        "2022-01-22T03:00:00Z",
        "2022-01-22T07:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert_eq!(plan.segments.len(), 1);
    assert_eq!(
        plan.segments[0].object_url,
        "s3://openmeteo/data/copernicus_era5/temperature_2m/chunk_905.om"
    );
    assert_eq!(plan.segments[0].object_origin_utc, "2022-01-13T00:00:00Z");
    assert_eq!(plan.segments[0].selected_slots, 5);
    assert_eq!(plan.segments[0].clamped_start_utc, "2022-01-22T03:00:00Z");
    assert_eq!(plan.segments[0].clamped_end_utc, "2022-01-22T07:00:00Z");
}

#[test]
fn station_scope_uses_canonical_reader_and_verified_digest() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stations.csv");
    let bytes = b"station_id,latitude,longitude,name,elevation_m\nS1,30.0,120.0,site,5\n";
    std::fs::write(&path, bytes).unwrap();
    let scope = ArchiveSpatialScope::Stations {
        stations_ref: path.to_string_lossy().into_owned(),
        stations_sha256: format!("{:x}", Sha256::digest(bytes)),
        max_distance_m: 20_000,
    };
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &scope,
        "2022-01-01T00:00:00Z",
        "2022-01-01T01:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert_eq!(plan.spatial_cell_count, 1);
    assert_eq!(
        plan.segments[0].adapter_route,
        omo_protocol::archive::AdapterRoute::ReadOmRegions
    );
    let entry = c
        .entries
        .iter()
        .find(|e| e.id == "copernicus_era5.temperature_2m")
        .unwrap();
    let station_sql = DuckomoV04Adapter
        .select_sql(entry, &plan.segments[0], &scope)
        .unwrap();
    assert!(station_sql.contains("read_om_regions("));
    assert!(station_sql.contains("regions := [{"));
    assert!(station_sql.contains("'id':'S1'"));
    assert!(station_sql.contains("om_source.object_version::VARCHAR AS object_version"));
    assert!(!station_sql.contains("read_csv_auto"));
    let bad = ArchiveSpatialScope::Stations {
        stations_ref: path.to_string_lossy().into_owned(),
        stations_sha256: "0".repeat(64),
        max_distance_m: 20_000,
    };
    let bad_spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &bad,
        "2022-01-01T00:00:00Z",
        "2022-01-01T01:00:00Z",
        &rollup,
    );
    assert!(plan_archive_query(&c, &bad_spec, None).is_err());
}

#[test]
fn global_eighty_year_plan_rejects_budget_without_remote_work() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let global = ArchiveSpatialScope::RegionalBbox {
        lat_min: -90.0,
        lat_max: 90.0,
        lon_min: -180.0,
        lon_max: 179.75,
    };
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &global,
        "1945-01-01T00:00:00Z",
        "2024-12-31T23:00:00Z",
        &rollup,
    );
    let started = std::time::Instant::now();
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert!(matches!(
        plan.budget_check,
        omo_protocol::archive::BudgetVerdict::Exceeded { .. }
    ));
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
    assert!(plan.total_objects > 24);
    assert!(plan.diagnostics.iter().all(|d| !d.contains("payload")));
}

#[test]
fn full_world_and_zonal_bbox_preserve_latitude_filter_without_longitude_clause() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let world = ArchiveSpatialScope::RegionalBbox {
        lat_min: -90.0,
        lat_max: 90.0,
        lon_min: -180.0,
        lon_max: 180.0,
    };
    let rollup = TemporalRollup::Hourly;
    let world_spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &world,
        "2022-01-01T00:00:00Z",
        "2022-01-01T00:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &world_spec, None).unwrap();
    assert_eq!(plan.spatial_cell_count, 1440 * 721);
    let entry = c
        .entries
        .iter()
        .find(|e| e.id == "copernicus_era5.temperature_2m")
        .unwrap();
    let world_sql = DuckomoV04Adapter
        .select_sql(entry, &plan.segments[0], &world)
        .unwrap();
    assert!(world_sql.contains("AND lat BETWEEN -90 AND 90"));
    assert!(!world_sql.contains("lon BETWEEN"));

    let zonal = ArchiveSpatialScope::RegionalBbox {
        lat_min: 10.0,
        lat_max: 20.0,
        lon_min: -180.0,
        lon_max: 180.0,
    };
    let zonal_spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &zonal,
        "2022-01-01T00:00:00Z",
        "2022-01-01T00:00:00Z",
        &rollup,
    );
    let zonal_plan = plan_archive_query(&c, &zonal_spec, None).unwrap();
    let zonal_sql = DuckomoV04Adapter
        .select_sql(entry, &zonal_plan.segments[0], &zonal)
        .unwrap();
    assert!(zonal_sql.contains("AND lat BETWEEN 10 AND 20"));
    assert!(!zonal_sql.contains("AND TRUE"));
    assert!(!zonal_sql.contains("lon BETWEEN"));
}

#[test]
fn paired_wind_plan_intersects_component_coverage_and_polar_boxes_are_bounded() {
    let c = catalog();
    let variable = ArchiveVariableSpec::VectorMagnitude {
        u_entry_id: "copernicus_era5.wind_u_component_10m".into(),
        v_entry_id: "copernicus_era5.wind_v_component_10m".into(),
        output_name: "wind_speed_10m".into(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        "copernicus_era5.wind_u_component_10m",
        &variable,
        &s,
        "2022-01-01T00:00:00Z",
        "2022-01-01T02:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert_eq!(plan.segments.len(), 2);
    assert_eq!(plan.available_start_utc, "1940-01-01T00:00:00Z");
    assert_eq!(
        plan.segments[0].selected_slots,
        plan.segments[1].selected_slots
    );
    let polar = ArchiveSpatialScope::RegionalBbox {
        lat_min: 89.0,
        lat_max: 90.0,
        lon_min: -180.0,
        lon_max: 180.0,
    };
    let temp = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let polar_spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &temp,
        &polar,
        "2022-01-01T00:00:00Z",
        "2022-01-01T00:00:00Z",
        &rollup,
    );
    let polar_plan = plan_archive_query(&c, &polar_spec, None).unwrap();
    assert!(polar_plan.spatial_cell_count > 0);
}

#[test]
fn wind_components_reject_non_intersecting_annual_coverage() {
    let mut c = catalog();
    let v = c
        .entries
        .iter_mut()
        .find(|e| e.id == "copernicus_era5.wind_v_component_10m")
        .unwrap();
    v.archive_layout
        .as_mut()
        .unwrap()
        .year_archive
        .as_mut()
        .unwrap()
        .start_year = 2000;
    let variable = ArchiveVariableSpec::VectorMagnitude {
        u_entry_id: "copernicus_era5.wind_u_component_10m".into(),
        v_entry_id: "copernicus_era5.wind_v_component_10m".into(),
        output_name: "wind_speed".into(),
    };
    let s = scope();
    let rollup = TemporalRollup::Hourly;
    let spec = query_spec(
        &c,
        "copernicus_era5.wind_u_component_10m",
        &variable,
        &s,
        "1999-12-31T23:00:00Z",
        "2000-01-01T00:00:00Z",
        &rollup,
    );
    assert!(plan_archive_query(&c, &spec, None).is_err());
}

#[test]
fn planner_uses_checked_year_chunk_and_rollup_counts() {
    let c = catalog();
    let variable = ArchiveVariableSpec::Single {
        entry_id: "copernicus_era5.temperature_2m".into(),
    };
    let s = scope();
    let rollup = TemporalRollup::Daily { op: None };
    let spec = query_spec(
        &c,
        "copernicus_era5.temperature_2m",
        &variable,
        &s,
        "2024-02-28T00:00:00Z",
        "2024-03-01T23:00:00Z",
        &rollup,
    );
    let plan = plan_archive_query(&c, &spec, None).unwrap();
    assert_eq!(plan.total_time_slots, 72);
    assert_eq!(plan.estimated_output_rows, plan.spatial_cell_count * 3);
    assert_eq!(
        plan.segments[0].adapter_route,
        omo_protocol::archive::AdapterRoute::ReadOm
    );
}
