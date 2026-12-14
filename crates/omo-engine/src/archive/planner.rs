//! Offline UTC archive planner for year/chunk object layouts.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use omo_protocol::{
    archive::{
        AdapterRoute, ArchiveObjectKind, ArchiveSpatialScope, ArchiveVariableSpec,
        ArchiveWindowPlan, BudgetVerdict, PlannedObjectSegment, ReadBudget, Season, TemporalRollup,
    },
    series::{ArchiveLayout, CatalogEntry, ChunkArchiveSpec, YearArchiveSpec},
    snapshot::{CanonicalSnapshotKey, SnapshotKind},
    utc::{format_utc_rfc3339, parse_utc_rfc3339},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{catalog::Catalog, snapshot::canonical_request_hash};

/// Shared archive query parameters bundled to eliminate repeated argument lists across planning,
/// hashing, and materialization.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveQuerySpec<'a> {
    pub catalog_entry_id: &'a str,
    pub catalog_version: &'a str,
    pub variable: &'a ArchiveVariableSpec,
    pub scope: &'a ArchiveSpatialScope,
    pub start_utc: &'a str,
    pub end_utc: &'a str,
    pub rollup: &'a TemporalRollup,
}

pub fn snapshot_kind_for(scope: &ArchiveSpatialScope, rollup: &TemporalRollup) -> SnapshotKind {
    match (
        matches!(scope, ArchiveSpatialScope::Stations { .. }),
        matches!(rollup, TemporalRollup::Hourly),
    ) {
        (true, true) => SnapshotKind::ArchiveStationSeries,
        (true, false) => SnapshotKind::ArchiveStationRollup,
        (false, true) => SnapshotKind::ArchiveGridHourly,
        (false, false) => SnapshotKind::ArchiveGridRollup,
    }
}

pub fn build_archive_snapshot_key(
    spec: &ArchiveQuerySpec<'_>,
) -> Result<CanonicalSnapshotKey, ArchivePlanError> {
    let mut values = BTreeMap::new();
    values.insert("catalog_entry_id".into(), json!(spec.catalog_entry_id));
    values.insert("catalog_version".into(), json!(spec.catalog_version));
    values.insert(
        "variable".into(),
        serde_json::to_value(spec.variable)
            .map_err(|error| ArchivePlanError::InvalidRequest(error.to_string()))?,
    );
    values.insert(
        "scope".into(),
        serde_json::to_value(spec.scope)
            .map_err(|error| ArchivePlanError::InvalidRequest(error.to_string()))?,
    );
    values.insert("start_utc".into(), json!(spec.start_utc));
    values.insert("end_utc".into(), json!(spec.end_utc));
    values.insert(
        "rollup".into(),
        serde_json::to_value(spec.rollup)
            .map_err(|error| ArchivePlanError::InvalidRequest(error.to_string()))?,
    );
    Ok(CanonicalSnapshotKey {
        key_version: 1,
        kind: snapshot_kind_for(spec.scope, spec.rollup),
        values,
    })
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ArchivePlanError {
    #[error("catalog entry `{0}` does not exist")]
    CatalogEntryMissing(String),
    #[error("catalog entry `{0}` is not an archive_om entry")]
    NotArchive(String),
    #[error("invalid archive request: {0}")]
    InvalidRequest(String),
    #[error("coverage unavailable: {0}")]
    CoverageUnavailable(String),
}

/// Plan a request using catalog-declared coverage only; it performs no DuckDB or network I/O.
pub fn plan_archive_query(
    catalog: &Catalog,
    spec: &ArchiveQuerySpec<'_>,
    budget: Option<&ReadBudget>,
) -> Result<ArchiveWindowPlan, ArchivePlanError> {
    let ArchiveQuerySpec {
        catalog_entry_id,
        variable,
        scope,
        start_utc,
        end_utc,
        rollup,
        ..
    } = *spec;
    let primary = catalog
        .entries
        .iter()
        .find(|entry| entry.id == catalog_entry_id)
        .ok_or_else(|| ArchivePlanError::CatalogEntryMissing(catalog_entry_id.to_owned()))?;
    let archive = primary
        .archive_layout
        .as_ref()
        .filter(|_| primary.layout.kind == "archive_om")
        .ok_or_else(|| ArchivePlanError::NotArchive(primary.id.clone()))?;
    let start = strict_utc(start_utc)?;
    let end = strict_utc(end_utc)?;
    let step = i64::from(archive.temporal_resolution_seconds);
    if start > end || start.rem_euclid(step) != 0 || end.rem_euclid(step) != 0 {
        return Err(ArchivePlanError::InvalidRequest(
            "start/end must be ordered UTC slots aligned to the catalog time grid".into(),
        ));
    }
    let components = resolve_components(catalog, variable, primary)?;
    for entry in &components {
        let layout = entry
            .archive_layout
            .as_ref()
            .ok_or_else(|| ArchivePlanError::NotArchive(entry.id.clone()))?;
        if layout.temporal_resolution_seconds != archive.temporal_resolution_seconds
            || layout.chunk_time_length != archive.chunk_time_length
            || layout.chunk_archive.cutover_utc != archive.chunk_archive.cutover_utc
            || layout
                .year_archive
                .as_ref()
                .map(|y| (y.start_year, y.end_year))
                != archive
                    .year_archive
                    .as_ref()
                    .map(|y| (y.start_year, y.end_year))
            || entry.grid != primary.grid
        {
            return Err(ArchivePlanError::InvalidRequest(
                "vector components must share grid, cutover, and time geometry".into(),
            ));
        }
    }
    let cutover = strict_utc(&archive.chunk_archive.cutover_utc)?;
    let mut available_start = i64::MIN;
    let mut available_end: Option<i64> = None;
    let mut segments = Vec::new();
    for entry in &components {
        let layout = entry.archive_layout.as_ref().unwrap();
        let floor = coverage_floor(layout)?;
        available_start = available_start.max(floor);
        if start < floor {
            return Err(ArchivePlanError::CoverageUnavailable(format!(
                "{} begins at {}; requested {}",
                entry.id,
                format_utc_rfc3339(floor),
                start_utc
            )));
        }
        if let Some(years) = &layout.year_archive {
            let year_floor = parse_year_start(years.start_year)?;
            let year_ceiling =
                parse_year_start(years.end_year.checked_add(1).ok_or_else(|| {
                    ArchivePlanError::InvalidRequest("year range overflow".into())
                })?)?;
            if start < cutover {
                if start < year_floor || start >= year_ceiling {
                    return Err(ArchivePlanError::CoverageUnavailable(format!(
                        "{} annual archive covers {} through {}",
                        entry.id,
                        format_utc_rfc3339(year_floor),
                        format_utc_rfc3339(year_ceiling - step)
                    )));
                }
                append_year_segments(
                    &mut segments,
                    entry,
                    years,
                    start,
                    end.min(cutover - step),
                    step,
                )?;
            }
            if start < cutover && end >= cutover && cutover > year_ceiling {
                return Err(ArchivePlanError::CoverageUnavailable(format!(
                    "{} has an archive gap before cutover",
                    entry.id
                )));
            }
        } else if start < cutover {
            return Err(ArchivePlanError::CoverageUnavailable(format!(
                "{} has no annual archive before {}",
                entry.id, archive.chunk_archive.cutover_utc
            )));
        }
        if end >= cutover {
            append_chunk_segments(
                &mut segments,
                entry,
                &layout.chunk_archive,
                archive.chunk_time_length,
                step,
                start.max(cutover),
                end,
            )?;
        }
    }
    let available_end_text = available_end.take().map(format_utc_rfc3339);
    for segment in &mut segments {
        if matches!(scope, ArchiveSpatialScope::Stations { .. }) {
            segment.adapter_route = AdapterRoute::ReadOmRegions;
        }
    }
    segments.sort_by(|a, b| {
        a.clamped_start_utc
            .cmp(&b.clamped_start_utc)
            .then_with(|| a.variable_name.cmp(&b.variable_name))
    });
    let logical_slots = slot_count(start, end, step)?;
    let lon_spans = match scope {
        ArchiveSpatialScope::RegionalBbox {
            lat_min,
            lat_max,
            lon_min,
            lon_max,
        } => {
            if !lat_min.is_finite()
                || !lat_max.is_finite()
                || !lon_min.is_finite()
                || !lon_max.is_finite()
                || *lat_min < -90.0
                || *lat_max > 90.0
                || lat_min > lat_max
            {
                return Err(ArchivePlanError::InvalidRequest(
                    "bbox coordinates must be finite and latitude ordered within [-90, 90]".into(),
                ));
            }
            normalize_lon_spans(*lon_min, *lon_max)
        }
        ArchiveSpatialScope::Stations {
            stations_ref,
            stations_sha256,
            ..
        } => {
            if !Path::new(stations_ref).is_absolute() {
                return Err(ArchivePlanError::InvalidRequest(
                    "stations_ref must be an absolute path".into(),
                ));
            }
            let station_bytes = std::fs::read(stations_ref).map_err(|e| {
                ArchivePlanError::InvalidRequest(format!("cannot read station set: {e}"))
            })?;
            if format!("{:x}", Sha256::digest(&station_bytes)) != *stations_sha256 {
                return Err(ArchivePlanError::InvalidRequest(
                    "station set SHA-256 mismatch".into(),
                ));
            }
            vec![]
        }
    };
    let cells = match scope {
        ArchiveSpatialScope::RegionalBbox {
            lat_min, lat_max, ..
        } => bbox_cell_count(primary, *lat_min, *lat_max, &lon_spans)?,
        ArchiveSpatialScope::Stations { stations_ref, .. } => station_count(stations_ref)?,
    };
    let bucket_count = count_buckets(start, end, step, rollup)?;
    let estimated_output_rows = cells
        .checked_mul(bucket_count)
        .ok_or_else(|| ArchivePlanError::InvalidRequest("output row estimate overflow".into()))?;
    let total_objects = u32::try_from(segments.len())
        .map_err(|_| ArchivePlanError::InvalidRequest("object count overflow".into()))?;
    let budget = budget.cloned().unwrap_or_default();
    let budget_check = if total_objects > budget.max_objects {
        BudgetVerdict::Exceeded {
            limit: "max_objects".into(),
            estimated: u64::from(total_objects),
            allowed: u64::from(budget.max_objects),
            detail: "planned archive object count exceeds the request limit".into(),
        }
    } else if estimated_output_rows > budget.max_output_rows {
        BudgetVerdict::Exceeded {
            limit: "max_output_rows".into(),
            estimated: estimated_output_rows,
            allowed: budget.max_output_rows,
            detail: "estimated output rows exceed the request limit".into(),
        }
    } else {
        BudgetVerdict::Pass
    };
    let selected_values_per_slot =
        if matches!(variable, ArchiveVariableSpec::VectorMagnitude { .. }) {
            2
        } else {
            1
        };
    let estimated_selected_value_bytes = cells
        .checked_mul(logical_slots)
        .and_then(|n| n.checked_mul(selected_values_per_slot * 4))
        .ok_or_else(|| {
            ArchivePlanError::InvalidRequest("selected byte estimate overflow".into())
        })?;
    let key = build_archive_snapshot_key(spec)?;
    let canonical_request_hash = canonical_request_hash(&key)
        .map_err(|error| ArchivePlanError::InvalidRequest(error.to_string()))?;
    Ok(ArchiveWindowPlan {
        canonical_request_hash,
        normalized_lon_spans: lon_spans,
        cutover_utc: archive.chunk_archive.cutover_utc.clone(),
        available_start_utc: format_utc_rfc3339(available_start),
        available_end_utc: available_end_text,
        segments,
        total_objects,
        total_time_slots: logical_slots,
        spatial_cell_count: cells,
        estimated_output_rows,
        estimated_selected_value_bytes,
        budget_check,
        cache_candidate: None,
        diagnostics: vec!["coverage_end=provisional; local catalog metadata only".into()],
    })
}

fn resolve_components<'a>(
    catalog: &'a Catalog,
    variable: &ArchiveVariableSpec,
    primary: &'a CatalogEntry,
) -> Result<Vec<&'a CatalogEntry>, ArchivePlanError> {
    let find = |id: &str| {
        catalog
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| ArchivePlanError::CatalogEntryMissing(id.to_owned()))
    };
    match variable {
        ArchiveVariableSpec::Single { entry_id } => {
            if entry_id != &primary.id {
                return Err(ArchivePlanError::InvalidRequest(
                    "single variable entry ID must match catalog_entry_id".into(),
                ));
            }
            Ok(vec![primary])
        }
        ArchiveVariableSpec::VectorMagnitude {
            u_entry_id,
            v_entry_id,
            output_name,
        } => {
            if output_name.trim().is_empty() {
                return Err(ArchivePlanError::InvalidRequest(
                    "vector output name is empty".into(),
                ));
            }
            let u = find(u_entry_id)?;
            let v = find(v_entry_id)?;
            if primary.id != u.id && primary.id != v.id {
                return Err(ArchivePlanError::InvalidRequest(
                    "catalog_entry_id must identify one vector component".into(),
                ));
            }
            Ok(vec![u, v])
        }
    }
}

fn strict_utc(value: &str) -> Result<i64, ArchivePlanError> {
    if !value.ends_with('Z') {
        return Err(ArchivePlanError::InvalidRequest(format!(
            "timestamp `{value}` must end in Z"
        )));
    }
    parse_utc_rfc3339(value)
        .ok_or_else(|| ArchivePlanError::InvalidRequest(format!("invalid UTC timestamp `{value}`")))
}

fn parse_year_start(year: i32) -> Result<i64, ArchivePlanError> {
    strict_utc(&format!("{year:04}-01-01T00:00:00Z"))
}

fn coverage_floor(layout: &ArchiveLayout) -> Result<i64, ArchivePlanError> {
    if let Some(years) = &layout.year_archive {
        return parse_year_start(years.start_year);
    }
    let chunk = &layout.chunk_archive;
    let origin = chunk
        .min_chunk_index
        .checked_mul(u64::from(layout.chunk_time_length))
        .and_then(|n| n.checked_mul(u64::from(layout.temporal_resolution_seconds)))
        .and_then(|n| i64::try_from(n).ok())
        .ok_or_else(|| ArchivePlanError::InvalidRequest("minimum chunk origin overflows".into()))?;
    Ok(origin.max(strict_utc(&chunk.cutover_utc)?))
}

fn append_year_segments(
    out: &mut Vec<PlannedObjectSegment>,
    entry: &CatalogEntry,
    years: &YearArchiveSpec,
    start: i64,
    end: i64,
    step: i64,
) -> Result<(), ArchivePlanError> {
    if start > end {
        return Ok(());
    }
    let (first_year, _, _, _, _, _) = omo_protocol::utc::unix_to_civil(start);
    let (last_year, _, _, _, _, _) = omo_protocol::utc::unix_to_civil(end);
    for year in first_year..=last_year {
        let year = i32::try_from(year)
            .map_err(|_| ArchivePlanError::InvalidRequest("year overflow".into()))?;
        if year < years.start_year || year > years.end_year {
            return Err(ArchivePlanError::CoverageUnavailable(format!(
                "{} has no annual object for {year}",
                entry.id
            )));
        }
        let origin = parse_year_start(year)?;
        let next_year = year
            .checked_add(1)
            .ok_or_else(|| ArchivePlanError::InvalidRequest("year range overflow".into()))?;
        let next = parse_year_start(next_year)?;
        let last_slot = next
            .checked_sub(step)
            .ok_or_else(|| ArchivePlanError::InvalidRequest("annual end overflow".into()))?;
        let selected_start = start.max(origin);
        let selected_end = end.min(last_slot);
        if selected_start > selected_end {
            continue;
        }
        let slots = u32::try_from(slot_count(origin, last_slot, step)?)
            .map_err(|_| ArchivePlanError::InvalidRequest("annual slot count overflow".into()))?;
        let object = years
            .object
            .replace("{variable}", &entry.variable.name)
            .replace("{YYYY}", &format!("{year:04}"));
        out.push(PlannedObjectSegment {
            kind: ArchiveObjectKind::Year,
            adapter_route: AdapterRoute::ReadOm,
            variable_name: entry.variable.name.clone(),
            object_url: format!("{}{}", entry.layout.base, object),
            object_origin_utc: format_utc_rfc3339(origin),
            object_slot_count: slots,
            clamped_start_utc: format_utc_rfc3339(selected_start),
            clamped_end_utc: format_utc_rfc3339(selected_end),
            selected_slots: u32::try_from(slot_count(selected_start, selected_end, step)?)
                .map_err(|_| {
                    ArchivePlanError::InvalidRequest("selected slot count overflow".into())
                })?,
        });
    }
    Ok(())
}

fn append_chunk_segments(
    out: &mut Vec<PlannedObjectSegment>,
    entry: &CatalogEntry,
    chunk: &ChunkArchiveSpec,
    length: u32,
    step: i64,
    start: i64,
    end: i64,
) -> Result<(), ArchivePlanError> {
    let width = i64::from(length)
        .checked_mul(step)
        .ok_or_else(|| ArchivePlanError::InvalidRequest("chunk duration overflow".into()))?;
    let mut index = u64::try_from(start.div_euclid(width))
        .map_err(|_| ArchivePlanError::CoverageUnavailable("negative chunk index".into()))?;
    let last = u64::try_from(end.div_euclid(width))
        .map_err(|_| ArchivePlanError::CoverageUnavailable("negative chunk index".into()))?;
    if index < chunk.min_chunk_index {
        return Err(ArchivePlanError::CoverageUnavailable(format!(
            "{} starts at chunk {}",
            entry.id, chunk.min_chunk_index
        )));
    }
    while index <= last {
        let width_u64 = u64::try_from(width)
            .map_err(|_| ArchivePlanError::InvalidRequest("chunk width overflow".into()))?;
        let origin = i64::try_from(
            index
                .checked_mul(width_u64)
                .ok_or_else(|| ArchivePlanError::InvalidRequest("chunk origin overflow".into()))?,
        )
        .map_err(|_| ArchivePlanError::InvalidRequest("chunk origin exceeds UTC range".into()))?;
        let last_slot = origin
            .checked_add(width)
            .and_then(|x| x.checked_sub(step))
            .ok_or_else(|| ArchivePlanError::InvalidRequest("chunk end overflow".into()))?;
        let selected_start = start.max(origin);
        let selected_end = end.min(last_slot);
        let route = if chunk.index_pad == 4 || index >= 1000 {
            AdapterRoute::ReadOmSeries
        } else {
            AdapterRoute::ReadOm
        };
        let idx = format!("{index:0width$}", width = usize::from(chunk.index_pad));
        let object = chunk
            .object
            .replace("{variable}", &entry.variable.name)
            .replace("{chunk_index}", &idx);
        out.push(PlannedObjectSegment {
            kind: ArchiveObjectKind::Chunk,
            adapter_route: route,
            variable_name: entry.variable.name.clone(),
            object_url: format!("{}{}", entry.layout.base, object),
            object_origin_utc: format_utc_rfc3339(origin),
            object_slot_count: length,
            clamped_start_utc: format_utc_rfc3339(selected_start),
            clamped_end_utc: format_utc_rfc3339(selected_end),
            selected_slots: u32::try_from(slot_count(selected_start, selected_end, step)?)
                .map_err(|_| {
                    ArchivePlanError::InvalidRequest("selected slot count overflow".into())
                })?,
        });
        if index == u64::MAX {
            break;
        }
        index += 1;
    }
    Ok(())
}

fn normalize_lon_spans(min: f64, max: f64) -> Vec<[f64; 2]> {
    if (max - min).abs() >= 360.0 {
        return vec![[-180.0, 180.0]];
    }
    let norm = |x: f64| {
        let y = (x + 180.0).rem_euclid(360.0) - 180.0;
        if y == 0.0 { 0.0 } else { y }
    };
    let min = norm(min);
    let max = norm(max);
    if min <= max {
        vec![[min, max]]
    } else {
        vec![[min, 180.0], [-180.0, max]]
    }
}

fn bbox_cell_count(
    entry: &CatalogEntry,
    lat_min: f64,
    lat_max: f64,
    spans: &[[f64; 2]],
) -> Result<u64, ArchivePlanError> {
    let (Some(nx), Some(ny), Some(lat0), Some(lon0), Some(dlat), Some(dlon)) = (
        entry.grid.nx,
        entry.grid.ny,
        entry.grid.lat0,
        entry.grid.lon0,
        entry.grid.dlat,
        entry.grid.dlon,
    ) else {
        return Err(ArchivePlanError::InvalidRequest(
            "catalog grid geometry is incomplete".into(),
        ));
    };
    let lat_last = lat0 + dlat * f64::from(ny - 1);
    let (grid_lat_min, grid_lat_max) = (lat0.min(lat_last), lat0.max(lat_last));
    let clipped_lat_min = lat_min.max(grid_lat_min);
    let clipped_lat_max = lat_max.min(grid_lat_max);
    let (imin, imax) = if clipped_lat_min <= clipped_lat_max {
        let a = ((clipped_lat_min - lat0) / dlat).ceil() as i64;
        let b = ((clipped_lat_max - lat0) / dlat).floor() as i64;
        (
            a.min(b).clamp(0, i64::from(ny) - 1),
            a.max(b).clamp(0, i64::from(ny) - 1),
        )
    } else {
        (1, 0)
    };
    let nlat = if imax >= imin {
        (imax - imin + 1) as u64
    } else {
        0
    };
    let lon_last = lon0 + dlon * f64::from(nx - 1);
    let (grid_lon_min, grid_lon_max) = (lon0.min(lon_last), lon0.max(lon_last));
    let mut nlon = 0u64;
    for [lo, hi] in spans {
        let lo = lo.max(grid_lon_min);
        let hi = hi.min(grid_lon_max);
        if lo > hi {
            continue;
        }
        let a = ((lo - lon0) / dlon).ceil() as i64;
        let b = ((hi - lon0) / dlon).floor() as i64;
        let (jmin, jmax) = (
            a.min(b).clamp(0, i64::from(nx) - 1),
            a.max(b).clamp(0, i64::from(nx) - 1),
        );
        if jmax >= jmin {
            nlon = nlon.saturating_add((jmax - jmin + 1) as u64);
        }
    }
    nlat.checked_mul(nlon)
        .ok_or_else(|| ArchivePlanError::InvalidRequest("bbox cell count overflow".into()))
}

fn station_count(path: &str) -> Result<u64, ArchivePlanError> {
    let stations = crate::series::read_canonical_stations(Path::new(path))
        .map_err(|e| ArchivePlanError::InvalidRequest(e.to_string()))?;
    if stations.is_empty() {
        return Err(ArchivePlanError::InvalidRequest(
            "station table contains no stations".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    for station in &stations {
        if station.station_id.trim().is_empty() || !ids.insert(station.station_id.as_str()) {
            return Err(ArchivePlanError::InvalidRequest(
                "station IDs must be non-empty and unique".into(),
            ));
        }
        if !station.latitude.is_finite()
            || !station.longitude.is_finite()
            || !(-90.0..=90.0).contains(&station.latitude)
        {
            return Err(ArchivePlanError::InvalidRequest(
                "station coordinates must be finite with latitude in [-90,90]".into(),
            ));
        }
    }
    u64::try_from(stations.len())
        .map_err(|_| ArchivePlanError::InvalidRequest("station count overflow".into()))
}

fn slot_count(start: i64, end: i64, step: i64) -> Result<u64, ArchivePlanError> {
    let span = end
        .checked_sub(start)
        .ok_or_else(|| ArchivePlanError::InvalidRequest("time span overflow".into()))?;
    let count = span
        .checked_div(step)
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| ArchivePlanError::InvalidRequest("slot count overflow".into()))?;
    u64::try_from(count).map_err(|_| ArchivePlanError::InvalidRequest("slot count overflow".into()))
}

fn count_buckets(
    start: i64,
    end: i64,
    step: i64,
    rollup: &TemporalRollup,
) -> Result<u64, ArchivePlanError> {
    if matches!(rollup, TemporalRollup::Hourly) {
        return slot_count(start, end, step);
    }
    let mut keys = BTreeSet::new();
    let mut t = start;
    while t <= end {
        let (year, month, day, _, _, _) = omo_protocol::utc::unix_to_civil(t);
        let key = match rollup {
            TemporalRollup::Daily { .. } => (year, day as i32, month as i32),
            TemporalRollup::Monthly { .. } => (year, month as i32, 0),
            TemporalRollup::Seasonal {
                seasons,
                djf_year_convention,
                ..
            } => {
                let season = match month {
                    12 => Season::Djf,
                    1 | 2 => Season::Djf,
                    3..=5 => Season::Mam,
                    6..=8 => Season::Jja,
                    _ => Season::Son,
                };
                if seasons.as_ref().is_some_and(|s| !s.contains(&season)) {
                    t += step;
                    continue;
                }
                let sy = if season == Season::Djf
                    && *djf_year_convention == omo_protocol::archive::DjfYearConvention::JanFebYear
                    && month == 12
                {
                    year + 1
                } else {
                    year
                };
                (sy, season as i32, 0)
            }
            TemporalRollup::Hourly => unreachable!(),
        };
        keys.insert(key);
        t = t.checked_add(step).ok_or_else(|| {
            ArchivePlanError::InvalidRequest("time bucket iteration overflow".into())
        })?;
    }
    Ok(keys.len() as u64)
}
