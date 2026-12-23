use omo_engine::{
    BootstrapConfig, BootstrappedConn,
    catalog::{
        check_readiness,
        run::{ConnMetaSource, RunError, RunRef, effective_window, resolve, time_index_table},
    },
    limits::job_limits,
    open_bootstrapped,
    plot::create_plot_artifact,
    query::{QueryPurpose, execute_query},
    series::{
        SERIES_VARIABLE, SeriesError, plan_a, plan_b,
        plan_g::{
            self, ParallelDuckDbPointReader, ensure_stable_version, object_version_token,
            write_matches_arrow, write_series_parquet,
        },
        quote_sql_literal, read_canonical_stations, read_stations,
        schema::write_series_arrow,
    },
};
use omo_protocol::{
    result_ref::ResultLimits,
    series::{
        CatalogCheckRequest, CatalogCheckResult, ICECHUNK_LAYOUT_KIND, IcechunkCatalogListRequest,
        IcechunkVariablesListRequest, ResolveRunRequest, ResolveRunResult, RunSelector,
        SeriesRequest, SeriesResultBody, SqlSessionRequest, SqlSessionResult,
    },
    state::FailKind,
};
use omo_worker::server::{BackendError, StageReporter, WorkerBackend, run_stdio};
use serde_json::Value;
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

fn parse_fault_commit_step(
    value: Option<&str>,
) -> Result<Option<omo_engine::export::ExportStep>, BackendError> {
    let Some(value) = value else { return Ok(None) };
    #[cfg(feature = "test-fault-injection")]
    {
        return match value {
            "step1" | "old_sidecar_moved" => {
                Ok(Some(omo_engine::export::ExportStep::OldSidecarMoved))
            }
            "step2" | "data_moved" => Ok(Some(omo_engine::export::ExportStep::DataMoved)),
            "step3" | "sidecar_moved" => Ok(Some(omo_engine::export::ExportStep::SidecarMoved)),
            _ => Err(BackendError::new("unknown test commit fault step")),
        };
    }
    #[cfg(not(feature = "test-fault-injection"))]
    {
        let _ = value;
        Err(BackendError::new(
            "commit fault injection is disabled outside the gated test harness",
        ))
    }
}

fn load_archive_catalog() -> Result<omo_engine::catalog::Catalog, String> {
    if let Ok(path) = std::env::var("OMOBENCH_CATALOG_PATH") {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read catalog `{path}`: {e}"))?;
        return omo_engine::catalog::Catalog::parse(&raw).map_err(|e| e.to_string());
    }
    omo_engine::catalog::Catalog::parse(include_str!("../../../catalog/products.json"))
        .map_err(|e| e.to_string())
}

fn spatial_backend_error(error: omo_engine::spatial::SpatialError) -> BackendError {
    match error {
        omo_engine::spatial::SpatialError::Capability(detail) => {
            BackendError::typed(FailKind::Capability(detail.clone()), detail)
        }
        omo_engine::spatial::SpatialError::Invalid(detail) => {
            BackendError::typed(FailKind::InvalidGeometry(detail.clone()), detail)
        }
        omo_engine::spatial::SpatialError::Snapshot(
            omo_engine::snapshot::SnapshotError::NotFound(id),
        ) => BackendError::typed(FailKind::SnapshotNotFound(id.clone()), id),
        omo_engine::spatial::SpatialError::Snapshot(
            omo_engine::snapshot::SnapshotError::Corrupt {
                snapshot_id,
                detail,
            },
        ) => BackendError::typed(
            FailKind::SnapshotCorrupt(format!("{snapshot_id}: {detail}")),
            "source snapshot integrity failure",
        ),
        other => BackendError::typed(FailKind::Query(other.to_string()), other.to_string()),
    }
}

fn snapshot_backend_error(error: omo_engine::snapshot::SnapshotError) -> BackendError {
    match error {
        omo_engine::snapshot::SnapshotError::NotFound(id) => BackendError::typed(
            FailKind::SnapshotNotFound(id.clone()),
            format!("snapshot `{id}` was not found"),
        ),
        omo_engine::snapshot::SnapshotError::Corrupt {
            snapshot_id,
            detail,
        } => BackendError::typed(
            FailKind::SnapshotCorrupt(format!("{snapshot_id}: {detail}")),
            format!("snapshot `{snapshot_id}` is corrupt: {detail}"),
        ),
        other => BackendError::new(other.to_string()),
    }
}

fn snapshot_query_backend_error(
    error: omo_engine::snapshot::query::SnapshotQueryError,
) -> BackendError {
    match error {
        omo_engine::snapshot::query::SnapshotQueryError::Store(store_error) => {
            snapshot_backend_error(store_error)
        }
        other => BackendError::typed(FailKind::Query(other.to_string()), other.to_string()),
    }
}

fn tile_coords_for_bbox(
    bbox: &omo_protocol::map::MapBbox,
    zoom: u8,
) -> Result<Vec<omo_protocol::map::TileCoord>, BackendError> {
    use omo_protocol::{map::TileCoord, mercator};
    if zoom > 22
        || !bbox.lat_min.is_finite()
        || !bbox.lat_max.is_finite()
        || bbox.lat_min >= bbox.lat_max
        || bbox.lat_min < -90.0
        || bbox.lat_max > 90.0
        || bbox.lon_spans.is_empty()
        || bbox.lon_spans.iter().any(|span| {
            !span[0].is_finite()
                || !span[1].is_finite()
                || span[0] < -180.0
                || span[1] > 180.0
                || span[0] >= span[1]
        })
    {
        return Err(BackendError::typed(
            FailKind::InvalidArgument("invalid source export ROI or zoom".into()),
            "invalid source export ROI or zoom",
        ));
    }
    let n = 1u32 << zoom;
    let tile_size = f64::from(omo_protocol::map::MAP_TILE_SIZE);
    let (_, top_px) = mercator::lonlat_to_world_px(zoom, 0.0, bbox.lat_max);
    let (_, bottom_px) = mercator::lonlat_to_world_px(zoom, 0.0, bbox.lat_min);
    let y0 = ((top_px / tile_size).floor() as i64).clamp(0, i64::from(n - 1)) as u32;
    let y1 = (((bottom_px / tile_size).ceil() as i64) - 1).clamp(0, i64::from(n - 1)) as u32;
    let mut tiles = Vec::new();
    for span in &bbox.lon_spans {
        let (left_px, _) = mercator::lonlat_to_world_px(zoom, span[0], 0.0);
        let (right_px, _) = mercator::lonlat_to_world_px(zoom, span[1], 0.0);
        let x0 = ((left_px / tile_size).floor() as i64).clamp(0, i64::from(n - 1)) as u32;
        let x1 = (((right_px / tile_size).ceil() as i64) - 1).clamp(0, i64::from(n - 1)) as u32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                tiles.push(TileCoord { z: zoom, x, y });
                if tiles.len() > 8192 {
                    return Err(BackendError::typed(
                        FailKind::BudgetExceeded("source export ROI spans too many tiles".into()),
                        "source export ROI spans too many tiles",
                    ));
                }
            }
        }
    }
    Ok(tiles)
}

fn regular_grid_from_points(
    points: Vec<(f64, f64, f32)>,
) -> Result<omo_engine::map::raster::RegularGrid, BackendError> {
    if points.len() < 4 {
        return Err(BackendError::typed(
            FailKind::InvalidArgument("snapshot grid slice has too few coordinate points".into()),
            "snapshot grid slice has too few coordinate points",
        ));
    }
    let mut lats = points.iter().map(|(_, lat, _)| *lat).collect::<Vec<_>>();
    let mut lons = points.iter().map(|(lon, _, _)| *lon).collect::<Vec<_>>();
    lats.sort_by(f64::total_cmp);
    lons.sort_by(f64::total_cmp);
    lats.dedup_by(|left, right| left.to_bits() == right.to_bits());
    lons.dedup_by(|left, right| left.to_bits() == right.to_bits());
    if lats.len() < 2 || lons.len() < 2 {
        return Err(BackendError::typed(
            FailKind::InvalidArgument("snapshot grid slice is not a 2D grid".into()),
            "snapshot grid slice is not a 2D grid",
        ));
    }
    lats.reverse();
    let lat_top = lats[0];
    let lon_west = lons[0];
    let dlat = (lat_top - lats[1]).abs();
    let dlon = lons[1] - lon_west;
    if !dlat.is_finite() || !dlon.is_finite() || dlat <= 0.0 || dlon <= 0.0 {
        return Err(BackendError::typed(
            FailKind::InvalidArgument("snapshot grid coordinate spacing is invalid".into()),
            "snapshot grid coordinate spacing is invalid",
        ));
    }
    let mut values = vec![f32::NAN; lats.len() * lons.len()];
    for (lon, lat, value) in points {
        let x = ((lon - lon_west) / dlon).round();
        let y = ((lat_top - lat) / dlat).round();
        if x < 0.0 || y < 0.0 || x >= lons.len() as f64 || y >= lats.len() as f64 {
            continue;
        }
        let expected_lon = lon_west + x * dlon;
        let expected_lat = lat_top - y * dlat;
        if (expected_lon - lon).abs() > dlon * 1e-4 || (expected_lat - lat).abs() > dlat * 1e-4 {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("snapshot grid coordinates are not regular".into()),
                "snapshot grid coordinates are not regular",
            ));
        }
        values[y as usize * lons.len() + x as usize] = value;
    }
    Ok(omo_engine::map::raster::RegularGrid {
        lat_top,
        lon_west,
        dlat,
        dlon,
        nx: lons.len(),
        ny: lats.len(),
        values,
    })
}

fn bbox_contains(bbox: &omo_protocol::map::MapBbox, lon: f64, lat: f64) -> bool {
    lat >= bbox.lat_min
        && lat <= bbox.lat_max
        && bbox
            .lon_spans
            .iter()
            .any(|span| lon >= span[0] && lon <= span[1])
}

#[derive(Clone)]
struct QueryInfo {
    sql: String,
    rows: u64,
}

#[derive(Clone)]
struct BlockPayload {
    tile: omo_protocol::map::TileCoord,
    bytes: Vec<u8>,
    pixel_format: omo_protocol::data_source::BlockPixelFormat,
    decoder: omo_protocol::data_source::ValueDecoderSpec,
    provenance: omo_protocol::map::ValueProvenance,
    source_object: Option<String>,
    snapshot_id: Option<String>,
}

fn sample_regular_grid_tile_payloads(
    grid: &omo_engine::map::raster::RegularGrid,
    tiles: &[omo_protocol::map::TileCoord],
    provenance: omo_protocol::map::ValueProvenance,
    source_object: Option<String>,
    snapshot_id: Option<String>,
) -> Vec<BlockPayload> {
    use omo_engine::map::raster::{PixelSampler, RegularSampler};
    use omo_protocol::data_source::{BlockPixelFormat, ScalarDtype, ValueDecoderSpec};
    const TILE_SIZE: u32 = omo_protocol::map::MAP_TILE_SIZE;

    let sampler = RegularSampler::new(grid);
    let mut payloads = Vec::with_capacity(tiles.len());
    let mut row = vec![f32::NAN; TILE_SIZE as usize];
    for &tile in tiles {
        let mut bytes = Vec::with_capacity((TILE_SIZE * TILE_SIZE) as usize * 4);
        for py in 0..TILE_SIZE {
            sampler.sample_row(
                tile.z,
                u64::from(tile.y) * u64::from(TILE_SIZE) + u64::from(py),
                u64::from(tile.x) * u64::from(TILE_SIZE),
                &mut row,
            );
            for &value in &row {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        payloads.push(BlockPayload {
            tile,
            bytes,
            pixel_format: BlockPixelFormat::R32Float,
            decoder: ValueDecoderSpec::IdentityFloat {
                dtype: ScalarDtype::F32,
                scale: 1.0,
                offset: 0.0,
                no_data: None,
            },
            provenance,
            source_object: source_object.clone(),
            snapshot_id: snapshot_id.clone(),
        });
    }
    payloads
}

#[derive(Default)]
struct EngineBackend {
    bootstrap_config: Option<BootstrapConfig>,
    conn: Option<BootstrappedConn>,
    archive_catalog: Option<omo_engine::catalog::Catalog>,
    result_root: PathBuf,
    generation: u64,
    query_by_result: HashMap<String, QueryInfo>,
    series_cancel: std::sync::Arc<omo_engine::series::SeriesCancel>,
    stage_reporter: Option<StageReporter>,
    fields: omo_engine::map::FieldCache,
    sources: omo_engine::source::SourceRegistry,
    tile_proxy: Option<std::sync::Arc<omo_worker::proxy::TileProxy>>,
    local_http: Option<omo_worker::local_http::LocalHttpServer>,
    local_http_handle: Option<omo_worker::local_http::LocalHttpHandle>,
    block_arena: Option<omo_engine::block_arena::BlockArenaWriter>,
    block_sequence: u64,
    pmtiles: HashMap<String, CachedPmtiles>,
    icechunk_grids: Vec<CachedIcechunkGrid>,
}

/// Bounded worker cache of fetched Icechunk regional grids for `DataSourceSpec::ZarrChunk`.
struct CachedIcechunkGrid {
    key: String,
    grid: omo_engine::map::raster::RegularGrid,
    repo_uri: String,
    snapshot_id: String,
}

/// An open `.pmtiles` archive keyed by path; reopened when the file changes on disk.
struct CachedPmtiles {
    len: u64,
    modified: Option<std::time::SystemTime>,
    layer: std::sync::Arc<omo_engine::map::pmtiles_layer::PmtilesLayer>,
}

impl EngineBackend {
    fn fetch_zarr_chunk_grid(
        &mut self,
        source_hash: &str,
        slice: &omo_engine::icechunk::IcechunkZarrSlice,
        bbox: &omo_protocol::map::MapBbox,
    ) -> Result<(omo_engine::map::raster::RegularGrid, String, String), BackendError> {
        let spans_key = bbox
            .lon_spans
            .iter()
            .map(|[lo, hi]| format!("{lo:.4}..{hi:.4}"))
            .collect::<Vec<_>>()
            .join(",");
        let cache_key = format!(
            "{source_hash}|{:.4},{:.4}|{spans_key}",
            bbox.lat_min, bbox.lat_max
        );
        if let Some(pos) = self
            .icechunk_grids
            .iter()
            .position(|entry| entry.key == cache_key)
        {
            let entry = self.icechunk_grids.remove(pos);
            let out = (
                entry.grid.clone(),
                entry.repo_uri.clone(),
                entry.snapshot_id.clone(),
            );
            self.icechunk_grids.push(entry);
            return Ok(out);
        }
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        if !conn.capabilities().icechunk {
            return Err(BackendError::typed(
                FailKind::Capability("capability `icechunk` is unavailable".into()),
                "capability `icechunk` is unavailable",
            ));
        }
        let fetched = omo_engine::icechunk::fetch_bbox_slice(
            conn,
            &slice.layout,
            &slice.variable,
            &slice.init_time_utc,
            slice.lead_hours,
            bbox,
            None,
            None,
            Some(&self.series_cancel),
        )
        .map_err(map_fetch_error)?;
        let grid = omo_engine::icechunk::regular_grid_from_bbox_points(&fetched.points, bbox)
            .map_err(map_fetch_error)?;
        let repo_uri = fetched.resolved_repo_uri;
        let snapshot_id = fetched.resolved_snapshot_id;
        if self.icechunk_grids.len() >= 4 {
            self.icechunk_grids.remove(0);
        }
        self.icechunk_grids.push(CachedIcechunkGrid {
            key: cache_key,
            grid: grid.clone(),
            repo_uri: repo_uri.clone(),
            snapshot_id: snapshot_id.clone(),
        });
        Ok((grid, repo_uri, snapshot_id))
    }

    fn map_load_icechunk_field(
        &mut self,
        req: &omo_protocol::map::LoadFieldRequest,
    ) -> Result<Value, BackendError> {
        use omo_protocol::map::{LoadFieldResult, MapRunSelector};
        use omo_protocol::series::ForecastRun;

        let layout = omo_engine::icechunk::require_icechunk_layout(&req.catalog_entry)
            .map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid icechunk catalog entry",
                )
            })?
            .clone();
        let (mut run, valid_time_target, lead_h, pinned_repo, pinned_snap) = {
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            if !conn.capabilities().icechunk {
                return Err(BackendError::typed(
                    FailKind::Capability("capability `icechunk` is unavailable".into()),
                    "capability `icechunk` is unavailable",
                ));
            }
            match &req.run {
                MapRunSelector::LatestComplete => {
                    let run = omo_engine::icechunk::resolve_icechunk_run(
                        conn,
                        &req.catalog_entry,
                        RunRef::LatestComplete,
                    )
                    .map_err(map_run_error)?;
                    let ref_unix = omo_protocol::utc::parse_utc_rfc3339(&run.reference_time_utc)
                        .ok_or_else(|| {
                            BackendError::new("resolved icechunk reference_time_utc is invalid")
                        })?;
                    let (target_valid, lead_h) = match req.valid_time_utc.as_deref() {
                        None => {
                            let valid = run.valid_times.first().cloned().unwrap_or_else(|| {
                                omo_protocol::utc::format_utc_rfc3339(
                                    ref_unix + i64::from(layout.first_lead_h) * 3600,
                                )
                            });
                            let valid_unix =
                                omo_protocol::utc::parse_utc_rfc3339(&valid).unwrap_or(ref_unix);
                            let lead = ((valid_unix - ref_unix).max(0) / 3600) as u32;
                            (valid, lead)
                        }
                        Some(requested) => {
                            let canonical =
                                omo_engine::catalog::run::canonicalize_utc(requested).map_err(
                                    |error| {
                                        BackendError::typed(
                                            FailKind::ValidTimeUnavailable,
                                            format!("invalid valid_time_utc: {error}"),
                                        )
                                    },
                                )?;
                            let valid_unix =
                                omo_protocol::utc::parse_utc_rfc3339(&canonical).ok_or_else(
                                    || {
                                        BackendError::typed(
                                            FailKind::ValidTimeUnavailable,
                                            format!("invalid valid_time_utc `{canonical}`"),
                                        )
                                    },
                                )?;
                            let delta = valid_unix - ref_unix;
                            if delta < 0 || delta % 3600 != 0 {
                                return Err(BackendError::typed(
                                    FailKind::ValidTimeUnavailable,
                                    format!(
                                        "valid time {canonical} is not a whole-hour lead from {}",
                                        run.reference_time_utc
                                    ),
                                ));
                            }
                            (canonical, (delta / 3600) as u32)
                        }
                    };
                    let pinned_repo = (!run.object_url.is_empty()).then(|| run.object_url.clone());
                    let pinned_snap = run.meta_etag.clone();
                    (run, target_valid, lead_h, pinned_repo, pinned_snap)
                }
                MapRunSelector::Explicit(utc) => {
                    let (canonical, cycle, horizon_h) =
                        omo_engine::icechunk::parse_explicit_init_time(&req.catalog_entry, utc)
                            .map_err(|error| {
                                BackendError::typed(
                                    FailKind::InvalidArgument(error.to_string()),
                                    "invalid explicit init_time",
                                )
                            })?;
                    let ref_unix = omo_protocol::utc::parse_utc_rfc3339(&canonical)
                        .ok_or_else(|| BackendError::new("invalid explicit init_time"))?;
                    let (target_valid, lead_h) = match req.valid_time_utc.as_deref() {
                        None => (
                            omo_protocol::utc::format_utc_rfc3339(
                                ref_unix + i64::from(layout.first_lead_h) * 3600,
                            ),
                            layout.first_lead_h,
                        ),
                        Some(requested) => {
                            let canonical_valid =
                                omo_engine::catalog::run::canonicalize_utc(requested).map_err(
                                    |error| {
                                        BackendError::typed(
                                            FailKind::ValidTimeUnavailable,
                                            format!("invalid valid_time_utc: {error}"),
                                        )
                                    },
                                )?;
                            let valid_unix =
                                omo_protocol::utc::parse_utc_rfc3339(&canonical_valid)
                                    .ok_or_else(|| {
                                        BackendError::typed(
                                            FailKind::ValidTimeUnavailable,
                                            format!("invalid valid_time_utc `{canonical_valid}`"),
                                        )
                                    })?;
                            let delta = valid_unix - ref_unix;
                            if delta < 0 || delta % 3600 != 0 {
                                return Err(BackendError::typed(
                                    FailKind::ValidTimeUnavailable,
                                    format!(
                                        "valid time {canonical_valid} is not a whole-hour lead from {canonical}"
                                    ),
                                ));
                            }
                            (canonical_valid, (delta / 3600) as u32)
                        }
                    };
                    let valid_times = omo_engine::icechunk::synthetic_icechunk_valid_times(
                        &canonical,
                        layout.first_lead_h,
                        horizon_h,
                        &layout.lead_steps,
                        Some(&target_valid),
                    );
                    let run = ForecastRun {
                        reference_time_utc: canonical,
                        cycle,
                        horizon_h,
                        valid_times,
                        object_url: layout.repo_uri.clone().unwrap_or_default(),
                        meta_etag: layout.snapshot_id.clone(),
                    };
                    (
                        run,
                        target_valid,
                        lead_h,
                        layout.repo_uri.clone(),
                        layout.snapshot_id.clone(),
                    )
                }
            }
        };

        self.series_cancel.check().map_err(map_series_error)?;
        self.report_stage("reading");
        let loaded = {
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            omo_engine::icechunk::load_icechunk_field(
                conn,
                &req.catalog_entry,
                &req.field_id,
                &run.reference_time_utc,
                lead_h,
                &req.bbox,
                pinned_repo.as_deref(),
                pinned_snap.as_deref(),
                Some(&self.series_cancel),
            )
            .map_err(map_fetch_error)?
        };
        self.report_stage("writing");
        let field = loaded.field;
        if !field.source_object.is_empty() {
            run.object_url = field.source_object.clone();
        }
        if field.object_version.is_some() {
            run.meta_etag = field.object_version.clone();
        }
        let actual_valid = if field.valid_time_utc.is_empty() {
            valid_time_target
        } else {
            field.valid_time_utc.clone()
        };
        if !run.valid_times.contains(&actual_valid) {
            run.valid_times.push(actual_valid.clone());
            run.valid_times.sort();
            run.valid_times.dedup();
        }
        let result = LoadFieldResult {
            field_id: field.field_id.clone(),
            run,
            valid_time_utc: actual_valid,
            source_layout: field.source_layout,
            fallback_notice: loaded.fallback_notice,
            source_object: field.source_object.clone(),
            object_version: field.object_version.clone(),
            stats: field.stats.clone(),
            coverage_bbox: field.coverage.clone(),
            scan_metrics: loaded.metrics.to_json(),
            readout_path: None,
        };
        self.fields.insert(field);
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }
    /// Open (or reuse) the archive at `path`.
    fn open_pmtiles(
        &mut self,
        path: &str,
    ) -> Result<std::sync::Arc<omo_engine::map::pmtiles_layer::PmtilesLayer>, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("cannot read `{path}`: {e}"))?;
        let (len, modified) = (meta.len(), meta.modified().ok());
        if let Some(cached) = self.pmtiles.get(path)
            && cached.len == len
            && cached.modified == modified
        {
            return Ok(std::sync::Arc::clone(&cached.layer));
        }
        let layer = std::sync::Arc::new(
            omo_engine::map::pmtiles_layer::PmtilesLayer::open(std::path::Path::new(path))
                .map_err(|e| e.to_string())?,
        );
        if self.pmtiles.len() >= 8 {
            self.pmtiles.clear();
        }
        self.pmtiles.insert(
            path.to_owned(),
            CachedPmtiles {
                len,
                modified,
                layer: std::sync::Arc::clone(&layer),
            },
        );
        Ok(layer)
    }

    fn publish_block_payloads(
        &mut self,
        request_id: u64,
        source_id: &str,
        payloads: Vec<BlockPayload>,
        transport_kind: omo_protocol::data_source::BlockTransportKind,
    ) -> Result<Value, BackendError> {
        use omo_protocol::data_source::{
            BlockAcquireResult, BlockTransport, GridGeometry, NumericBlockRef,
        };
        const TILE_SIZE: u32 = omo_protocol::map::MAP_TILE_SIZE;
        let arena = self.block_arena.get_or_insert(
            omo_engine::block_arena::BlockArenaWriter::new(
                self.result_root.parent().unwrap_or(&self.result_root),
                self.generation,
            )
            .map_err(|error| BackendError::new(error.to_string()))?,
        );
        let mut blocks = Vec::with_capacity(payloads.len());
        for payload in payloads {
            self.block_sequence = self.block_sequence.saturating_add(1);
            let block_id = format!("{source_id}-{}", self.block_sequence);
            let (transport, content_sha256) = arena
                .append(&block_id, &payload.bytes)
                .map_err(|error| BackendError::new(error.to_string()))?;
            let arena_block = NumericBlockRef {
                block_id: block_id.clone(),
                source_id: source_id.to_owned(),
                generation: self.generation,
                provenance: payload.provenance,
                geometry: GridGeometry::WebMercatorTile {
                    coord: payload.tile,
                    width: TILE_SIZE,
                    height: TILE_SIZE,
                },
                pixel_format: payload.pixel_format,
                decoder: payload.decoder,
                transport,
                content_sha256,
                source_object: payload.source_object,
                snapshot_id: payload.snapshot_id,
            };
            if let Some(handle) = &self.local_http_handle {
                handle
                    .register_block(arena_block.clone())
                    .map_err(|error| BackendError::new(error.to_string()))?;
            }
            if self.sources.get(source_id).is_ok() {
                self.sources
                    .store_block(source_id, arena_block.clone())
                    .map_err(|error| BackendError::new(error.to_string()))?;
            }
            let mut returned_block = arena_block;
            if transport_kind == omo_protocol::data_source::BlockTransportKind::LocalHttp {
                let Some(handle) = &self.local_http_handle else {
                    return Err(BackendError::typed(
                        FailKind::Capability("LocalHttp block transport is not enabled".into()),
                        "LocalHttp block transport is not enabled",
                    ));
                };
                returned_block.transport = BlockTransport::LocalHttp {
                    path: handle.block_path(&block_id),
                    byte_len: match &returned_block.transport {
                        BlockTransport::ArenaSlice { byte_len, .. } => *byte_len,
                        BlockTransport::LocalHttp { byte_len, .. } => *byte_len,
                    },
                };
            }
            blocks.push(returned_block);
        }
        serde_json::to_value(BlockAcquireResult {
            request_id,
            blocks,
            cache_hits: 0,
            cache_misses: 0,
        })
        .map_err(|error| BackendError::new(error.to_string()))
    }

    fn publish_inference_frame(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::data_source::{
            BlockPixelFormat, BlockTransport, InferenceTensorPublishRequest,
            InferenceTensorPublishResult, NumericBlockRef, ValueDecoderSpec,
        };
        let request: InferenceTensorPublishRequest =
            serde_json::from_value(body.clone()).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid inference_tensor_publish request",
                )
            })?;
        if request.frame_revision == 0
            || request.width == 0
            || request.height == 0
            || request.width > 8192
            || request.height > 8192
            || !request.little_endian_f32
        {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "inference frame dimensions/revision/endianness are invalid".into(),
                ),
                "invalid inference frame",
            ));
        }
        let expected = u64::from(request.width)
            .checked_mul(u64::from(request.height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| BackendError::new("inference frame size overflow"))?;
        const MAX_FRAME_BYTES: u64 = 256 * 1024 * 1024;
        if expected > MAX_FRAME_BYTES {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("inference frame exceeds 256 MiB".into()),
                "inference frame exceeds 256 MiB",
            ));
        }
        let source = self.sources.get(&request.source_id).map_err(|error| {
            BackendError::typed(
                FailKind::InvalidArgument(error.to_string()),
                "inference source is not registered",
            )
        })?;
        if !matches!(
            source.spec(),
            omo_protocol::data_source::DataSourceSpec::InferenceTensor { .. }
        ) {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("frame source is not an InferenceTensor".into()),
                "frame source is not an InferenceTensor",
            ));
        }
        let path = std::path::Path::new(&request.payload_path);
        if !path.is_absolute() {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("inference payload path must be absolute".into()),
                "inference payload path must be absolute",
            ));
        }
        let metadata =
            std::fs::metadata(path).map_err(|error| BackendError::new(error.to_string()))?;
        if !metadata.is_file() || metadata.len() != expected {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "inference payload length does not match frame dimensions".into(),
                ),
                "inference payload length does not match frame dimensions",
            ));
        }
        let bytes = std::fs::read(path).map_err(|error| BackendError::new(error.to_string()))?;
        let arena = self.block_arena.get_or_insert(
            omo_engine::block_arena::BlockArenaWriter::new(
                self.result_root.parent().unwrap_or(&self.result_root),
                self.generation,
            )
            .map_err(|error| BackendError::new(error.to_string()))?,
        );
        self.block_sequence = self.block_sequence.saturating_add(1);
        let block_id = format!("{}-frame-{}", request.source_id, request.frame_revision);
        let (transport, content_sha256) = arena
            .append(&block_id, &bytes)
            .map_err(|error| BackendError::new(error.to_string()))?;
        let block = NumericBlockRef {
            block_id: block_id.clone(),
            source_id: request.source_id.clone(),
            generation: self.generation,
            provenance: omo_protocol::map::ValueProvenance::NativeNumeric,
            geometry: omo_protocol::data_source::GridGeometry::RegularLonLat {
                bbox: request.bbox,
                width: request.width,
                height: request.height,
                lat_ascending: true,
            },
            pixel_format: BlockPixelFormat::R32Float,
            decoder: ValueDecoderSpec::IdentityFloat {
                dtype: omo_protocol::data_source::ScalarDtype::F32,
                scale: 1.0,
                offset: 0.0,
                no_data: None,
            },
            transport,
            content_sha256,
            source_object: None,
            snapshot_id: None,
        };
        if let Some(handle) = &self.local_http_handle {
            handle
                .register_block(block.clone())
                .map_err(|error| BackendError::new(error.to_string()))?;
        }
        self.sources
            .replace_frame(&request.source_id, block.clone())
            .map_err(|error| BackendError::new(error.to_string()))?;
        let mut returned = block;
        if let Some(handle) = &self.local_http_handle {
            let byte_len = match returned.transport {
                BlockTransport::ArenaSlice { byte_len, .. } => byte_len,
                BlockTransport::LocalHttp { byte_len, .. } => byte_len,
            };
            returned.transport = BlockTransport::LocalHttp {
                path: handle.block_path(&returned.block_id),
                byte_len,
            };
        }
        serde_json::to_value(InferenceTensorPublishResult {
            request_id: body
                .get("request_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            source_id: request.source_id,
            frame_revision: request.frame_revision,
            block: returned,
        })
        .map_err(|error| BackendError::new(error.to_string()))
    }

    fn acquire_registered_source(
        &mut self,
        request: &omo_protocol::data_source::BlockAcquireRequest,
        request_id: u64,
        spec: &omo_protocol::data_source::DataSourceSpec,
        source_hash: &str,
        provenance: omo_protocol::map::ValueProvenance,
    ) -> Result<Value, BackendError> {
        use omo_protocol::data_source::{BlockPixelFormat, DataSourceSpec, ValueDecoderSpec};
        if request.transport == omo_protocol::data_source::BlockTransportKind::LocalHttp
            && self.local_http_handle.is_none()
        {
            return Err(BackendError::typed(
                FailKind::Capability("LocalHttp block transport is not enabled".into()),
                "LocalHttp block transport is not enabled",
            ));
        }
        let mut payloads = Vec::with_capacity(request.tiles.len());
        match spec {
            DataSourceSpec::WebTile { decoder, .. } => {
                let proxy = self
                    .tile_proxy
                    .as_ref()
                    .ok_or_else(|| BackendError::new("tile proxy is unavailable"))?;
                for tile in &request.tiles {
                    let cached = proxy
                        .fetch(spec, source_hash, tile.z, tile.x, tile.y)
                        .map_err(|error| {
                            BackendError::typed(error.kind.clone(), error.to_string())
                        })?;
                    self.sources
                        .store_tile_payload(&request.source_id, *tile, cached.bytes.clone())
                        .map_err(|error| BackendError::new(error.to_string()))?;
                    let decoded = image::load_from_memory(&cached.bytes)
                        .map_err(|_| {
                            BackendError::typed(
                                FailKind::InvalidArgument(
                                    "WebTile image could not be decoded".into(),
                                ),
                                "WebTile image could not be decoded",
                            )
                        })?
                        .to_rgba8();
                    let rgba = if decoded.width() == omo_protocol::map::MAP_TILE_SIZE
                        && decoded.height() == omo_protocol::map::MAP_TILE_SIZE
                    {
                        decoded
                    } else {
                        let filter = if matches!(decoder, ValueDecoderSpec::DisplayOnly) {
                            image::imageops::FilterType::Triangle
                        } else {
                            // Never linearly interpolate encoded/palette RGB before decoding.
                            image::imageops::FilterType::Nearest
                        };
                        image::imageops::resize(
                            &decoded,
                            omo_protocol::map::MAP_TILE_SIZE,
                            omo_protocol::map::MAP_TILE_SIZE,
                            filter,
                        )
                    };
                    payloads.push(BlockPayload {
                        tile: *tile,
                        bytes: rgba.into_raw(),
                        pixel_format: BlockPixelFormat::Rgba8Unorm,
                        decoder: decoder.clone(),
                        provenance,
                        source_object: None,
                        snapshot_id: None,
                    });
                }
            }
            DataSourceSpec::LocalPmtiles { path, decoder } => {
                let layer = self.open_pmtiles(path).map_err(|_| {
                    BackendError::typed(
                        FailKind::InvalidArgument("local PMTiles source is unavailable".into()),
                        "local PMTiles source is unavailable",
                    )
                })?;
                for tile in &request.tiles {
                    let bytes = layer
                        .tile_rgba(tile.z, tile.x, tile.y)
                        .map_err(|_| {
                            BackendError::typed(
                                FailKind::InvalidArgument(
                                    "local PMTiles tile could not be read".into(),
                                ),
                                "local PMTiles tile could not be read",
                            )
                        })?
                        .unwrap_or_else(|| {
                            vec![0; (omo_protocol::map::MAP_TILE_SIZE.pow(2) * 4) as usize]
                        });
                    payloads.push(BlockPayload {
                        tile: *tile,
                        bytes,
                        pixel_format: BlockPixelFormat::Rgba8Unorm,
                        decoder: decoder.clone(),
                        provenance,
                        source_object: None,
                        snapshot_id: None,
                    });
                }
            }
            DataSourceSpec::SnapshotGrid {
                snapshot_id,
                variable,
                slice_selector,
            } => {
                let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
                let data_dir = &self
                    .bootstrap_config
                    .as_ref()
                    .ok_or("bootstrap config is missing")?
                    .data_dir;
                let points = omo_engine::source::read_snapshot_grid(
                    conn,
                    data_dir,
                    snapshot_id,
                    variable,
                    slice_selector,
                    1_000_000,
                )
                .map_err(|_| {
                    BackendError::typed(
                        FailKind::InvalidArgument("snapshot grid could not be read".into()),
                        "snapshot grid could not be read",
                    )
                })?;
                let grid = regular_grid_from_points(points)?;
                payloads.extend(sample_regular_grid_tile_payloads(
                    &grid,
                    &request.tiles,
                    provenance,
                    None,
                    Some(snapshot_id.clone()),
                ));
            }
            DataSourceSpec::ZarrChunk {
                store_url,
                variable,
                selector,
            } => {
                let slice = omo_engine::icechunk::IcechunkZarrSlice::parse(
                    store_url, variable, selector,
                )
                .map_err(|error| {
                    BackendError::typed(
                        FailKind::InvalidArgument(error.to_string()),
                        "invalid ZarrChunk Icechunk selector",
                    )
                })?;
                let padded_bbox = omo_engine::icechunk::pad_bbox_deg(
                    &omo_engine::map::fetch::clip_bbox(&request.bbox, None, 0.0),
                    1.0,
                );
                let (grid, repo_uri, snapshot_id) =
                    self.fetch_zarr_chunk_grid(source_hash, &slice, &padded_bbox)?;
                payloads.extend(sample_regular_grid_tile_payloads(
                    &grid,
                    &request.tiles,
                    provenance,
                    (!repo_uri.is_empty()).then_some(repo_uri),
                    (!snapshot_id.is_empty()).then_some(snapshot_id),
                ));
            }
            DataSourceSpec::OmField { .. } => {
                return Err(BackendError::typed(
                    FailKind::InvalidArgument(
                        "OmField block source must be loaded by map_load_field".into(),
                    ),
                    "OmField block source must be loaded by map_load_field",
                ));
            }
            _ => {
                return Err(BackendError::typed(
                    FailKind::Capability(
                        "registered source type is not available for block acquisition".into(),
                    ),
                    "registered source type is not available for block acquisition",
                ));
            }
        }
        self.publish_block_payloads(request_id, &request.source_id, payloads, request.transport)
    }

    fn evaluate_export_graph(
        &mut self,
        graph: &omo_protocol::compute::ComputeGraph,
        base_field_id: &str,
    ) -> Result<(omo_engine::map::CachedField, Vec<Value>), BackendError> {
        use omo_protocol::compute::{BinaryOp, CompareOp, ComputeNode};
        use omo_protocol::data_source::DataSourceSpec;
        let mut base = self.fields.get(base_field_id).cloned().ok_or_else(|| {
            BackendError::typed(
                FailKind::InvalidArgument("compute graph base field is not loaded".into()),
                "compute graph base field is not loaded",
            )
        })?;
        let validation = graph
            .validate(&self.sources.provenance_map())
            .map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "export compute graph validation failed",
                )
            })?;
        let length = base.values.as_slice().len();
        let mut values = std::collections::HashMap::<String, Vec<f32>>::new();
        let mut source_metadata = Vec::<Value>::new();
        let mut seen_sources = std::collections::BTreeSet::<String>::new();
        for node_id in validation.topo_order {
            let node = graph
                .nodes
                .iter()
                .find(|node| match node {
                    ComputeNode::Sample { id, .. }
                    | ComputeNode::Binary { id, .. }
                    | ComputeNode::Mask { id, .. }
                    | ComputeNode::Colorize { id, .. } => id == &node_id,
                })
                .expect("validated graph node");
            let output = match node {
                ComputeNode::Sample {
                    source_id, interp, ..
                } => {
                    if let Some(field) = self.fields.get(source_id).cloned() {
                        let raw_slice = field.values.as_slice();
                        let resampled = if raw_slice.len() == length
                            && field.source_layout == base.source_layout
                            && field.coverage == base.coverage
                        {
                            raw_slice.to_vec()
                        } else {
                            resample_values_to_base(&base.values, &field.values, *interp)
                        };
                        if seen_sources.insert(source_id.clone()) {
                            let content_sha = sha256_f32_slice(raw_slice);
                            let (source_hash, kind, provenance, decoder) = self
                                .sources
                                .get(source_id)
                                .ok()
                                .map(|source| {
                                    let desc = source.descriptor();
                                    (
                                        desc.source_hash.clone(),
                                        data_source_kind_label(source.spec()).to_owned(),
                                        desc.provenance,
                                        serde_json::to_value(&desc.decoder)
                                            .unwrap_or_else(|_| serde_json::json!({})),
                                    )
                                })
                                .unwrap_or_else(|| {
                                    let kind_label = if field.source_layout
                                        == omo_protocol::map::SourceLayout::Icechunk
                                    {
                                        "zarr_chunk"
                                    } else {
                                        "om_field"
                                    };
                                    (
                                        content_sha.clone(),
                                        kind_label.to_owned(),
                                        omo_protocol::map::ValueProvenance::NativeNumeric,
                                        serde_json::json!({"kind":"identity_float","dtype":"f32","scale":1.0,"offset":0.0}),
                                    )
                                });
                            let mut meta = serde_json::json!({
                                "source_id": source_id,
                                "source_hash": source_hash,
                                "kind": kind,
                                "provenance": provenance,
                                "decoder": decoder,
                                "content_sha256s": [content_sha],
                                "decode_stats": {
                                    "total_px": raw_slice.len() as u64,
                                    "valid_px": field.stats.valid_count,
                                    "rejected_dist_px": 0u64,
                                    "rejected_isolated_px": 0u64,
                                    "alpha_zero_px": 0u64,
                                },
                            });
                            if field.source_layout == omo_protocol::map::SourceLayout::Icechunk
                                && let Some(obj) = meta.as_object_mut()
                            {
                                if !field.source_object.is_empty() {
                                    obj.insert(
                                        "source_object".into(),
                                        serde_json::json!(field.source_object),
                                    );
                                }
                                if let Some(version) = &field.object_version {
                                    obj.insert(
                                        "object_version".into(),
                                        serde_json::json!(version),
                                    );
                                    obj.insert("snapshot_id".into(), serde_json::json!(version));
                                }
                            }
                            source_metadata.push(meta);
                        }
                        resampled
                    } else if let Ok((spec, desc, last_block)) =
                        self.sources.get(source_id).map(|source| {
                            (
                                source.spec().clone(),
                                source.descriptor().clone(),
                                source.blocks().last().cloned(),
                            )
                        })
                    {
                        match spec {
                            DataSourceSpec::InferenceTensor { .. } => {
                                let block = last_block.ok_or_else(|| {
                                    BackendError::typed(
                                        FailKind::InvalidArgument(format!(
                                            "inference source `{source_id}` has no published frame"
                                        )),
                                        "inference source has no published frame",
                                    )
                                })?;
                                let grid = regular_grid_from_arena_block(&block)?;
                                let valid_px =
                                    grid.values.iter().filter(|v| v.is_finite()).count() as u64;
                                let total_px = grid.values.len() as u64;
                                let resampled = resample_values_to_base(
                                    &base.values,
                                    &omo_engine::map::GridValues::Regular(grid),
                                    *interp,
                                );
                                if seen_sources.insert(source_id.clone()) {
                                    source_metadata.push(serde_json::json!({
                                        "source_id": source_id,
                                        "source_hash": desc.source_hash,
                                        "kind": "inference_tensor",
                                        "provenance": desc.provenance,
                                        "decoder": serde_json::to_value(&desc.decoder)
                                            .unwrap_or_else(|_| serde_json::json!({})),
                                        "content_sha256s": [block.content_sha256],
                                        "decode_stats": {
                                            "total_px": total_px,
                                            "valid_px": valid_px,
                                            "rejected_dist_px": 0u64,
                                            "rejected_isolated_px": 0u64,
                                            "alpha_zero_px": 0u64,
                                        },
                                    }));
                                }
                                resampled
                            }
                            DataSourceSpec::ZarrChunk {
                                store_url,
                                variable,
                                selector,
                            } => {
                                let slice = omo_engine::icechunk::IcechunkZarrSlice::parse(
                                    &store_url, &variable, &selector,
                                )
                                .map_err(|error| {
                                    BackendError::typed(
                                        FailKind::InvalidArgument(error.to_string()),
                                        "invalid ZarrChunk Icechunk selector",
                                    )
                                })?;
                                let padded =
                                    omo_engine::icechunk::pad_bbox_deg(&base.coverage, 1.0);
                                let (grid, repo_uri, snapshot_id) =
                                    self.fetch_zarr_chunk_grid(&desc.source_hash, &slice, &padded)?;
                                let valid_px =
                                    grid.values.iter().filter(|v| v.is_finite()).count() as u64;
                                let total_px = grid.values.len() as u64;
                                let content_sha = sha256_f32_slice(&grid.values);
                                let resampled = resample_values_to_base(
                                    &base.values,
                                    &omo_engine::map::GridValues::Regular(grid),
                                    *interp,
                                );
                                if seen_sources.insert(source_id.clone()) {
                                    source_metadata.push(serde_json::json!({
                                        "source_id": source_id,
                                        "source_hash": desc.source_hash,
                                        "kind": "zarr_chunk",
                                        "provenance": desc.provenance,
                                        "decoder": serde_json::to_value(&desc.decoder)
                                            .unwrap_or_else(|_| serde_json::json!({})),
                                        "source_object": repo_uri,
                                        "object_version": snapshot_id,
                                        "snapshot_id": snapshot_id,
                                        "content_sha256s": [content_sha],
                                        "decode_stats": {
                                            "total_px": total_px,
                                            "valid_px": valid_px,
                                            "rejected_dist_px": 0u64,
                                            "rejected_isolated_px": 0u64,
                                            "alpha_zero_px": 0u64,
                                        },
                                    }));
                                }
                                resampled
                            }
                            _ => {
                                return Err(BackendError::typed(
                                    FailKind::InvalidArgument(format!(
                                        "compute source `{source_id}` is not a loaded numeric field, ZarrChunk Icechunk source, or published inference tensor"
                                    )),
                                    "compute source is not loaded",
                                ));
                            }
                        }
                    } else {
                        return Err(BackendError::typed(
                            FailKind::InvalidArgument(format!(
                                "compute source `{source_id}` is not a loaded numeric field"
                            )),
                            "compute source is not loaded",
                        ));
                    }
                }
                ComputeNode::Binary { func, lhs, rhs, .. } => {
                    let left = values.get(lhs).expect("validated graph input");
                    let right = values.get(rhs).expect("validated graph input");
                    left.iter()
                        .zip(right)
                        .map(|(a, b)| {
                            if !a.is_finite() || !b.is_finite() {
                                return f32::NAN;
                            }
                            match func {
                                BinaryOp::Add => *a + *b,
                                BinaryOp::Sub => *a - *b,
                                BinaryOp::Mul => *a * *b,
                                BinaryOp::Div => {
                                    if *b == 0.0 {
                                        f32::NAN
                                    } else {
                                        *a / *b
                                    }
                                }
                                BinaryOp::Hypot => a.hypot(*b),
                                BinaryOp::Min => a.min(*b),
                                BinaryOp::Max => a.max(*b),
                            }
                        })
                        .collect()
                }
                ComputeNode::Mask {
                    input,
                    condition,
                    threshold,
                    ..
                } => values
                    .get(input)
                    .expect("validated graph input")
                    .iter()
                    .map(|value| {
                        let keep = value.is_finite()
                            && match condition {
                                CompareOp::Gt => *value > *threshold,
                                CompareOp::Ge => *value >= *threshold,
                                CompareOp::Lt => *value < *threshold,
                                CompareOp::Le => *value <= *threshold,
                                CompareOp::Eq => *value == *threshold,
                                CompareOp::Ne => *value != *threshold,
                            };
                        if keep { *value } else { f32::NAN }
                    })
                    .collect(),
                ComputeNode::Colorize { input, .. } => {
                    values.get(input).expect("validated graph input").clone()
                }
            };
            values.insert(node_id, output);
        }
        let output = values
            .remove(&graph.output_node)
            .expect("validated graph output");
        base.values.as_mut_slice().copy_from_slice(&output);
        base.stats = omo_engine::map::field::compute_stats(&output, &base.unit);
        Ok((base, source_metadata))
    }

    /// `export` with a `map_export` snapshot: render the composite PNG synchronously from the
    /// worker-resident field and mounted archives, then publish it with its `/4` sidecar.
    fn export_map_png(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_engine::map::compose_export::{self, ComposeError};
        use omo_protocol::map::{ExportLayerKind, MapExportRequest};
        let report = self
            .conn
            .as_ref()
            .ok_or("engine is not bootstrapped")?
            .report()
            .clone();
        let target = PathBuf::from(
            body.get("target")
                .and_then(Value::as_str)
                .ok_or("export target is required")?,
        );
        if !target.is_absolute() {
            return Err("export target must be absolute".into());
        }
        if body.get("format").and_then(Value::as_str) != Some("png") {
            return Err("map export format must be png".into());
        }
        let confirmed = body
            .get("overwrite_confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let req: MapExportRequest = serde_json::from_value(
            body.get("map_export")
                .cloned()
                .ok_or("map_export snapshot is required")?,
        )
        .map_err(|e| e.to_string())?;
        let (compute_graph_value, graph_provenance) = if let Some(graph_value) =
            body.get("compute_graph")
        {
            let graph: omo_protocol::compute::ComputeGraph =
                serde_json::from_value(graph_value.clone()).map_err(|error| {
                    BackendError::typed(
                        FailKind::InvalidArgument(error.to_string()),
                        "invalid export compute graph",
                    )
                })?;
            let validation = graph
                .validate(&self.sources.provenance_map())
                .map_err(|error| {
                    BackendError::typed(
                        FailKind::InvalidArgument(error.to_string()),
                        "export compute graph validation failed",
                    )
                })?;
            (
                Some(graph_value.clone()),
                Some(validation.output_provenance),
            )
        } else {
            (None, None)
        };
        // Fail before any file is staged when the target would need confirmation.
        if (target.exists() || omo_engine::export::sidecar_path(&target).exists()) && !confirmed {
            return Err(BackendError::new(
                omo_engine::export::ExportError::OverwriteConfirmationRequired.to_string(),
            ));
        }
        self.report_stage("reading");
        let mut archives = HashMap::new();
        for layer in &req.layers {
            if layer.kind != ExportLayerKind::LocalPmtiles {
                continue;
            }
            let path = layer.path.as_deref().unwrap_or_default();
            match self.open_pmtiles(path) {
                Ok(archive) => {
                    archives.insert(layer.id.clone(), archive);
                }
                Err(message) => {
                    return Err(BackendError::typed(
                        FailKind::InvalidLayer,
                        format!("layer `{}`: {message}", layer.id),
                    ));
                }
            }
        }
        self.report_stage("rendering");
        let cancel = std::sync::Arc::clone(&self.series_cancel);
        let field_id = req.field_id.clone();
        let (evaluated_field, source_overrides) =
            match (compute_graph_value.as_ref(), field_id.as_deref()) {
                (Some(graph_value), Some(base_field_id)) => {
                    let graph: omo_protocol::compute::ComputeGraph =
                        serde_json::from_value(graph_value.clone()).map_err(|error| {
                            BackendError::typed(
                                FailKind::InvalidArgument(error.to_string()),
                                "invalid export compute graph",
                            )
                        })?;
                    let (field, sources) = self.evaluate_export_graph(&graph, base_field_id)?;
                    (Some(field), Some(sources))
                }
                (Some(_), None) => {
                    return Err(BackendError::typed(
                        FailKind::InvalidArgument("compute graph export requires field_id".into()),
                        "compute graph export requires field_id",
                    ));
                }
                _ => (None, None),
            };
        let field = evaluated_field
            .as_ref()
            .or_else(|| field_id.as_deref().and_then(|id| self.fields.get(id)));
        let composed = compose_export::compose(&req, field, &archives, &mut || {
            cancel.check().map_err(|_| ComposeError::Cancelled)
        })
        .map_err(|e| match e {
            ComposeError::Cancelled => BackendError::new("export cancelled"),
            ComposeError::Layer { .. } => {
                BackendError::typed(FailKind::InvalidLayer, e.to_string())
            }
            other => BackendError::new(other.to_string()),
        })?;
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("export target has no file name")?
            .to_owned();
        let mut engine = serde_json::json!({
            "duckdb_version": report.duckdb_version,
            "duckomo_version": report.duckomo_version,
            "channel": report.channel.as_str(),
        });
        if let (Some(version), Some(map)) = (&report.duckice_version, engine.as_object_mut()) {
            map.insert("duckice_version".into(), serde_json::json!(version));
        }
        let exported_at = omo_protocol::utc::now_utc_rfc3339();
        let stage_reporter = self.stage_reporter.clone();
        let sha256 = omo_engine::export::export_map_png(
            &target,
            &composed.png,
            |sha| {
                compose_export::build_sidecar_with_sources(
                    &req,
                    &composed,
                    sha,
                    &file_name,
                    engine,
                    &exported_at,
                    compute_graph_value.clone(),
                    graph_provenance,
                    source_overrides.as_deref(),
                )
            },
            confirmed,
            |stage| {
                if let Some(reporter) = &stage_reporter {
                    reporter.set_stage(stage);
                }
            },
            |_| Ok(()),
        )
        .map_err(|e| BackendError::new(e.to_string()))?;
        Ok(serde_json::json!({
            "request_id": body.get("request_id"),
            "target": target,
            "sidecar": omo_engine::export::sidecar_path(&target),
            "sidecar_path": omo_engine::export::sidecar_path(&target),
            "data_sha256": sha256,
            "sha256": sha256,
            "bytes": composed.png.len(),
        }))
    }

    fn report_stage(&self, stage: &'static str) {
        if let Some(reporter) = &self.stage_reporter {
            reporter.set_stage(stage);
        }
    }

    fn series_icechunk(
        &mut self,
        req: SeriesRequest,
        stations: &[omo_engine::series::Station],
        started: Instant,
    ) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        if !conn.capabilities().icechunk {
            return Err(BackendError::typed(
                FailKind::Capability("capability `icechunk` is unavailable".into()),
                "capability `icechunk` is unavailable",
            ));
        }
        let layout = omo_engine::icechunk::require_icechunk_layout(&req.catalog_entry)
            .map_err(map_icechunk_error)?;
        let (mut forecast_run, pinned_repo_uri, pinned_snapshot_id) = match &req.run {
            RunSelector::Explicit { reference_time_utc } => {
                let (canonical, cycle, horizon_h) = omo_engine::icechunk::parse_explicit_init_time(
                    &req.catalog_entry,
                    reference_time_utc,
                )
                .map_err(map_run_error)?;
                let run = omo_protocol::series::ForecastRun {
                    reference_time_utc: canonical,
                    cycle,
                    horizon_h,
                    valid_times: Vec::new(),
                    object_url: layout.repo_uri.clone().unwrap_or_default(),
                    meta_etag: layout.snapshot_id.clone(),
                };
                (run, layout.repo_uri.clone(), layout.snapshot_id.clone())
            }
            RunSelector::LatestComplete(_) => {
                let run = omo_engine::icechunk::resolve_icechunk_run(
                    conn,
                    &req.catalog_entry,
                    RunRef::LatestComplete,
                )
                .map_err(map_run_error)?;
                let repo = (!run.object_url.is_empty()).then(|| run.object_url.clone());
                let snap = run.meta_etag.clone();
                (run, repo, snap)
            }
        };

        let eff_window = effective_window(req.window, &forecast_run);
        let series_stations = stations
            .iter()
            .map(|s| plan_g::SeriesStation {
                station_id: s.station_id.clone(),
                latitude: s.latitude,
                longitude: s.longitude,
            })
            .collect::<Vec<_>>();

        self.report_stage("reading");
        let output = omo_engine::icechunk::run_station_series(
            conn,
            &req.catalog_entry,
            &series_stations,
            &forecast_run.reference_time_utc,
            pinned_repo_uri.as_deref(),
            pinned_snapshot_id.as_deref(),
            &eff_window,
            f64::from(req.max_distance_m),
            Some(&self.series_cancel),
        )
        .map_err(map_series_error)?;
        self.series_cancel.check().map_err(map_series_error)?;

        forecast_run.object_url = output.resolved_repo_uri.clone();
        forecast_run.meta_etag = (!output.resolved_snapshot_id.is_empty())
            .then(|| output.resolved_snapshot_id.clone());
        if !output.observed_valid_times.is_empty() {
            forecast_run.valid_times = output.observed_valid_times.clone();
        }

        self.report_stage("writing");
        let assembled = output.plan_output;
        let result_ref = write_series_arrow(
            &assembled.rows,
            self.generation,
            req.limits,
            &self.result_root,
            &req.result_id,
        )
        .map_err(map_series_error)?;
        let matches_ref = write_matches_arrow(
            &assembled.matches,
            self.generation,
            req.limits,
            &self.result_root,
            &req.result_id,
        )
        .map_err(map_series_error)?;
        let parquet_path = write_series_parquet(
            conn,
            &assembled.rows,
            self.generation,
            &self.result_root,
            &req.result_id,
        )
        .map_err(map_series_error)?;
        let parquet_lit = quote_sql_literal(&parquet_path.to_string_lossy());
        self.query_by_result.insert(
            req.result_id.clone(),
            QueryInfo {
                sql: format!("SELECT * FROM read_parquet({parquet_lit})"),
                rows: assembled.rows.len() as u64,
            },
        );
        let plot_artifact =
            create_plot_artifact(&result_ref, &self.result_root).map_err(|e| e.to_string())?;
        let duration_ms = started.elapsed().as_millis() as u64;
        let parquet_bytes = std::fs::metadata(&parquet_path)
            .map(|meta| meta.len())
            .unwrap_or(0);

        let result_body = SeriesResultBody {
            result_ref: serde_json::to_value(&result_ref).map_err(|e| e.to_string())?,
            parquet_path: parquet_path.to_string_lossy().into_owned(),
            matches_ref: serde_json::to_value(&matches_ref).map_err(|e| e.to_string())?,
            plot_ref: plot_artifact
                .reference
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| e.to_string())?,
            run: forecast_run,
            effective_window: eff_window,
            plan: "Icechunk".to_owned(),
            scan_metrics: serde_json::json!({
                "snapshot_id": output.resolved_snapshot_id,
                "repo_uri": output.resolved_repo_uri,
                "statistic": output.statistic,
                "units": output.observed_units,
                "batches": output.batches_executed,
                "output_parquet_bytes": parquet_bytes,
                "duration_ms": duration_ms,
                "matched_stations": assembled.matches.iter().filter(|m| matches!(m.status, plan_g::MatchStatus::Matched)).count(),
                "total_stations": assembled.matches.len(),
                "rows": assembled.rows.len(),
            }),
        };
        serde_json::to_value(result_body).map_err(|e| e.to_string().into())
    }
}

impl WorkerBackend for EngineBackend {
    fn set_generation(&mut self, generation: u64) {
        self.local_http = None;
        self.local_http_handle = None;
        self.generation = generation;
        self.block_arena = None;
        self.block_sequence = 0;
    }

    fn ready_metadata(&self) -> Value {
        self.local_http.as_ref().map_or(Value::Null, |server| {
            serde_json::json!({
                "base_url": server.metadata().base_url.clone(),
                "token": server.metadata().token.clone(),
            })
        })
    }

    fn set_stage_reporter(&mut self, reporter: Option<StageReporter>) {
        self.stage_reporter = reporter;
    }

    fn bootstrap(&mut self, config: &Value, diagnostics: &mut dyn Write) -> Result<Value, String> {
        let config: BootstrapConfig =
            serde_json::from_value(config.clone()).map_err(|e| e.to_string())?;
        self.archive_catalog = Some(load_archive_catalog()?);
        self.result_root = config.data_dir.join("results");
        let offline = config.no_network
            || std::env::var("OMO_OFFLINE")
                .ok()
                .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        let tile_proxy = std::sync::Arc::new(
            omo_worker::proxy::TileProxy::open(
                &config.data_dir,
                offline,
                omo_worker::proxy::cache::DEFAULT_MAX_CACHE_BYTES,
            )
            .map_err(|error| error.to_string())?,
        );
        self.tile_proxy = Some(std::sync::Arc::clone(&tile_proxy));
        if config.local_http_enabled {
            let (server, handle) = omo_worker::local_http::LocalHttpServer::bind(tile_proxy)
                .map_err(|error| error.to_string())?;
            self.local_http = Some(server);
            self.local_http_handle = Some(handle);
        }
        self.bootstrap_config = Some(config.clone());
        let mut conn = open_bootstrapped(config.clone()).map_err(|e| e.to_string())?;
        let recovered = omo_engine::snapshot::recover_snapshot_staging(&config.data_dir)
            .map_err(|e| e.to_string())?;
        writeln!(
            diagnostics,
            "snapshot startup recovery classified {} owned staging targets",
            recovered.len()
        )
        .map_err(|e| e.to_string())?;
        conn.set_generation(self.generation);
        let report = serde_json::to_value(conn.report()).map_err(|e| e.to_string())?;
        writeln!(
            diagnostics,
            "engine bootstrap completed for generation {}",
            self.generation
        )
        .map_err(|e| e.to_string())?;
        self.conn = Some(conn);
        Ok(report)
    }

    fn probe_task(&mut self) -> Result<(), String> {
        self.conn
            .as_mut()
            .ok_or("engine is not bootstrapped")?
            .probe_before_task()
            .map_err(|e| e.to_string())
    }

    fn cancellation(&self) -> Option<Box<dyn Fn() + Send + Sync>> {
        let handle = self.conn.as_ref()?.interrupt_handle().ok()?;
        // Called once per accepted request, before its task starts: forget the last request.
        self.series_cancel.reset();
        let series_cancel = std::sync::Arc::clone(&self.series_cancel);
        Some(Box::new(move || {
            series_cancel.cancel();
            handle.interrupt();
        }))
    }

    fn query(&mut self, body: &Value) -> Result<Value, BackendError> {
        let started = Instant::now();
        self.report_stage("reading");
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let sql = body
            .get("sql")
            .and_then(Value::as_str)
            .ok_or("query sql is required")?;
        let id = body
            .get("result_id")
            .and_then(Value::as_str)
            .ok_or("result id is required")?;
        let limits: ResultLimits = serde_json::from_value(
            body.get("limits")
                .cloned()
                .ok_or("query limits are required")?,
        )
        .map_err(|e| e.to_string())?;
        let purpose = match body.get("purpose").and_then(Value::as_str) {
            Some("preview") => QueryPurpose::Preview,
            Some("job") => QueryPurpose::Job,
            _ => return Err("query purpose must be preview or job".into()),
        };
        let result = execute_query(conn, sql, purpose, limits, &self.result_root, id)
            .map_err(|e| e.to_string())?;
        let rows = result.rows;
        self.report_stage("writing");
        let plot = if purpose == QueryPurpose::Preview {
            Some(create_plot_artifact(&result, &self.result_root).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let scan_bytes = omo_engine::series::latest_scan_measurement(conn)
            .ok()
            .and_then(|m| {
                m.raw_metrics
                    .pointer("/legacy_v2/bytes_fetched")
                    .and_then(Value::as_u64)
                    .or(m.physical_read_bytes)
                    .or(m.data_bytes)
            })
            .unwrap_or_else(|| {
                std::fs::metadata(&result.path)
                    .map(|meta| meta.len())
                    .unwrap_or(0)
            });
        let result_ref = serde_json::to_value(result).map_err(|e| e.to_string())?;
        let plot_ref = plot
            .as_ref()
            .and_then(|artifact| artifact.reference.as_ref())
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| e.to_string())?;
        self.query_by_result.insert(
            id.to_owned(),
            QueryInfo {
                sql: sql.to_owned(),
                rows,
            },
        );
        Ok(serde_json::json!({
            "result_ref": result_ref,
            "plot_ref": plot_ref,
            "plot_source_rows": plot.map(|artifact| artifact.source_rows),
            "scan_metrics": {
                "bytes_read": scan_bytes,
                "duration_ms": duration_ms,
                "rows": rows,
            },
        }))
    }

    fn archive_plan(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::archive::ArchivePlanRequest;
        let mut request_body = body.clone();
        if let Some(object) = request_body.as_object_mut() {
            object.remove("request_id");
        }
        let request: ArchivePlanRequest =
            serde_json::from_value(request_body).map_err(|e| e.to_string())?;
        let catalog = match &self.archive_catalog {
            Some(catalog) => catalog.clone(),
            None => load_archive_catalog().map_err(BackendError::new)?,
        };
        if request.catalog_version != catalog.version {
            return Err(BackendError::typed(
                FailKind::Query("catalog version mismatch".into()),
                "requested catalog version does not match worker catalog",
            ));
        }
        if request.probe_remote_meta
            && !self
                .conn
                .as_ref()
                .is_some_and(|conn| conn.capabilities().remote)
        {
            return Err(BackendError::typed(
                FailKind::Capability(
                    "remote data unavailable: metadata probe requires httpfs".into(),
                ),
                "remote data unavailable: metadata probe requires httpfs",
            ));
        }
        let query_spec = omo_engine::archive::ArchiveQuerySpec {
            catalog_entry_id: &request.catalog_entry_id,
            catalog_version: &request.catalog_version,
            variable: &request.variable,
            scope: &request.spatial_scope,
            start_utc: &request.start_utc,
            end_utc: &request.end_utc,
            rollup: &request.rollup,
        };
        let mut plan = omo_engine::archive::planner::plan_archive_query(
            &catalog,
            &query_spec,
            request.budget.as_ref(),
        )
        .map_err(|error| match error {
            omo_engine::archive::planner::ArchivePlanError::CoverageUnavailable(detail) => {
                BackendError::typed(FailKind::CoverageUnavailable(detail.clone()), detail)
            }
            error => BackendError::new(error.to_string()),
        })?;
        if let Some(config) = &self.bootstrap_config {
            plan.cache_candidate = omo_engine::snapshot::find_cache_candidate(
                &config.data_dir,
                &plan.canonical_request_hash,
            )
            .ok()
            .flatten();
        }
        if request.probe_remote_meta {
            let entry = catalog
                .entries
                .iter()
                .find(|entry| entry.id == request.catalog_entry_id)
                .ok_or_else(|| {
                    BackendError::typed(
                        FailKind::CoverageUnavailable(format!(
                            "unknown archive entry {}",
                            request.catalog_entry_id
                        )),
                        "unknown archive catalog entry",
                    )
                })?;
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            let meta =
                omo_engine::archive::adapter::probe_static_meta(conn, entry).map_err(|e| {
                    BackendError::typed(
                        FailKind::CoverageUnavailable(format!(
                            "static/meta.json probe failed: {e}"
                        )),
                        e.to_string(),
                    )
                })?;
            if request.end_utc > meta.data_end_time {
                return Err(BackendError::typed(
                    FailKind::CoverageUnavailable(format!(
                        "requested end {} exceeds metadata data_end_time {}",
                        request.end_utc, meta.data_end_time
                    )),
                    "requested archive interval exceeds published coverage",
                ));
            }
            plan.available_end_utc = Some(meta.data_end_time.clone());
            plan.diagnostics
                .retain(|d| !d.starts_with("coverage_end=provisional"));
            plan.diagnostics
                .push("coverage_end=metadata_confirmed".into());
            plan.diagnostics.push(format!(
                "remote static/meta.json probe observed data_end_time={} content_bytes={}",
                meta.data_end_time, meta.content_bytes
            ));
        }
        serde_json::to_value(omo_protocol::archive::ArchivePlanResult {
            request_id: body
                .get("request_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            plan,
        })
        .map_err(|e| BackendError::new(e.to_string()))
    }

    fn archive_materialize(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::archive::ArchiveMaterializeRequest;
        let mut request_body = body.clone();
        if let Some(object) = request_body.as_object_mut() {
            object.remove("request_id");
        }
        let request: ArchiveMaterializeRequest =
            serde_json::from_value(request_body).map_err(|e| e.to_string())?;
        let fault_step = parse_fault_commit_step(request.fault_inject_commit_step.as_deref())?;
        let config = self
            .bootstrap_config
            .as_ref()
            .ok_or("engine is not bootstrapped")?;
        let progress_reporter = self.stage_reporter.clone();
        let catalog = match &self.archive_catalog {
            Some(catalog) => catalog.clone(),
            None => load_archive_catalog().map_err(BackendError::new)?,
        };
        let conn = self.conn.as_mut().ok_or("engine is not bootstrapped")?;
        if request.catalog_version != catalog.version {
            return Err(BackendError::typed(
                FailKind::Query("catalog version mismatch".into()),
                "requested catalog version does not match worker catalog",
            ));
        }
        let catalog_entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == request.catalog_entry_id)
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::CoverageUnavailable(format!(
                        "unknown catalog entry {}",
                        request.catalog_entry_id
                    )),
                    "unknown archive catalog entry",
                )
            })?;
        let query_spec = omo_engine::archive::ArchiveQuerySpec {
            catalog_entry_id: &catalog_entry.id,
            catalog_version: &request.catalog_version,
            variable: &request.variable,
            scope: &request.spatial_scope,
            start_utc: &request.start_utc,
            end_utc: &request.end_utc,
            rollup: &request.rollup,
        };
        let run = omo_engine::archive::materialize_archive(
            conn,
            &config.data_dir,
            &catalog,
            &query_spec,
            request.budget.as_ref(),
            request.force_refresh,
            fault_step,
            &self.series_cancel,
            |stage, details| {
                if let Some(reporter) = &progress_reporter {
                    reporter.set_details(stage, details);
                }
            },
        )
        .map_err(|error| match error {
            omo_engine::archive::ArchiveError::Plan(
                omo_engine::archive::planner::ArchivePlanError::CoverageUnavailable(detail),
            ) => BackendError::typed(FailKind::CoverageUnavailable(detail.clone()), detail),
            omo_engine::archive::ArchiveError::Coverage(detail) => {
                BackendError::typed(FailKind::CoverageUnavailable(detail.clone()), detail)
            }
            omo_engine::archive::ArchiveError::Budget(detail) => {
                BackendError::typed(FailKind::BudgetExceeded(detail.clone()), detail)
            }
            omo_engine::archive::ArchiveError::Capability(detail) => {
                BackendError::typed(FailKind::Capability(detail.clone()), detail)
            }
            omo_engine::archive::ArchiveError::Cancelled => BackendError::typed(
                FailKind::Cancelled(omo_protocol::state::CancelLevel::Interrupt),
                "archive operation cancelled",
            ),
            omo_engine::archive::ArchiveError::Snapshot(
                omo_engine::snapshot::SnapshotError::NotFound(id),
            ) => BackendError::typed(FailKind::SnapshotNotFound(id.clone()), id),
            omo_engine::archive::ArchiveError::Snapshot(
                omo_engine::snapshot::SnapshotError::Corrupt {
                    snapshot_id,
                    detail,
                },
            ) => BackendError::typed(
                FailKind::SnapshotCorrupt(format!("{snapshot_id}: {detail}")),
                "archive snapshot integrity failure",
            ),
            other => BackendError::typed(FailKind::Query(other.to_string()), other.to_string()),
        })?;
        serde_json::to_value(omo_protocol::archive::ArchiveMaterializeResult {
            request_id: body
                .get("request_id")
                .and_then(Value::as_u64)
                .unwrap_or_default()
                .to_string(),
            snapshot: run.snapshot,
            cache_hit: run.cache_hit,
            scan_metrics: run.scan_metrics,
        })
        .map_err(|e| BackendError::new(e.to_string()))
    }

    fn snapshot_operation(&mut self, kind: &str, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::snapshot::*;
        let data_dir = self
            .bootstrap_config
            .as_ref()
            .ok_or("engine is not bootstrapped")?
            .data_dir
            .clone();
        let request_id = body
            .get("request_id")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        match kind {
            "snapshot_list" => {
                let request: SnapshotListRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let mut snapshots = omo_engine::snapshot::list_snapshots(&data_dir)
                    .map_err(snapshot_backend_error)?;
                let total = snapshots.len();
                let start = request
                    .cursor
                    .as_deref()
                    .unwrap_or("0")
                    .parse::<usize>()
                    .map_err(|_| "invalid snapshot cursor")?;
                let limit = request.limit.unwrap_or(100).clamp(1, 500) as usize;
                let page: Vec<_> = snapshots
                    .drain(start.min(snapshots.len())..)
                    .take(limit)
                    .collect();
                let next_cursor =
                    (start + page.len() < total).then(|| (start + page.len()).to_string());
                let recovery = if request.include_recovery {
                    omo_engine::snapshot::recover_snapshot_staging(&data_dir).map_err(snapshot_backend_error)?.into_iter().map(|entry| serde_json::json!({"target":entry.target,"verdict":format!("{:?}",entry.verdict)})).collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                Ok(serde_json::to_value(SnapshotListResult {
                    request_id: request_id.to_string(),
                    snapshots: page,
                    recovery,
                    next_cursor,
                })
                .map_err(|e| e.to_string())?)
            }
            "snapshot_inspect" => {
                let request: SnapshotInspectRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let sidecar =
                    omo_engine::snapshot::inspect_snapshot(&data_dir, &request.snapshot_id)
                        .map_err(snapshot_backend_error)?;
                Ok(serde_json::to_value(SnapshotInspectResult {
                    request_id: request_id.to_string(),
                    sidecar: serde_json::to_value(sidecar).map_err(|e| e.to_string())?,
                    parquet_path: omo_engine::snapshot::parquet_path(
                        &data_dir,
                        &request.snapshot_id,
                    )
                    .to_string_lossy()
                    .into_owned(),
                })
                .map_err(|e| e.to_string())?)
            }
            "snapshot_verify" => {
                let request: SnapshotVerifyRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let results = omo_engine::snapshot::verify_snapshots(
                    &data_dir,
                    request.snapshot_id.as_deref(),
                )
                .map_err(snapshot_backend_error)?;
                let all_ok = results.iter().all(|r| r.status == "ok");
                Ok(serde_json::to_value(SnapshotVerifyResult {
                    request_id: request_id.to_string(),
                    results,
                    all_ok,
                })
                .map_err(|e| e.to_string())?)
            }
            "snapshot_export" => {
                let request: SnapshotExportRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let target = PathBuf::from(&request.target);
                omo_engine::snapshot::export_snapshot(
                    &data_dir,
                    &request.snapshot_id,
                    &target,
                    request.overwrite_confirmed,
                )
                .map_err(snapshot_backend_error)?;
                let sidecar =
                    omo_engine::snapshot::inspect_snapshot(&data_dir, &request.snapshot_id)
                        .map_err(snapshot_backend_error)?;
                Ok(
                    serde_json::json!({"request_id":request_id,"target":target,"sidecar_path":omo_engine::export::sidecar_path(&target),"data_sha256":sidecar.data.sha256,"bytes":sidecar.data.bytes}),
                )
            }
            "snapshot_gc" => {
                let request: SnapshotGcRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let report = omo_engine::snapshot::gc_snapshots(&data_dir, &request)
                    .map_err(snapshot_backend_error)?;
                Ok(
                    serde_json::json!({"request_id":request_id,"removed_snapshots":report.removed_snapshots,"removed_incomplete":report.removed_incomplete,"reclaimed_bytes":report.reclaimed_bytes}),
                )
            }
            "snapshot_query" => {
                let request: SnapshotQueryRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
                let result = omo_engine::snapshot::query::query_snapshot(
                    conn,
                    &data_dir,
                    &self.result_root,
                    &request.snapshot_id,
                    request.columns.as_deref(),
                    request.offset,
                    request.limits,
                    &format!("snapshot-{request_id}"),
                )
                .map_err(snapshot_query_backend_error)?;
                Ok(
                    serde_json::json!({"request_id":request_id,"result_ref":result,"scan_metrics":{"remote_requests":0,"remote_bytes":0}}),
                )
            }
            _ => Err(BackendError::new(format!(
                "unknown snapshot operation `{kind}`"
            ))),
        }
    }

    fn spatial_operation(&mut self, kind: &str, body: &Value) -> Result<Value, BackendError> {
        let config = self
            .bootstrap_config
            .as_ref()
            .ok_or("engine is not bootstrapped")?;
        let request_id = body
            .get("request_id")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        match kind {
            "aux_register" => {
                let request: omo_protocol::spatial::AuxRegisterRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
                let table = omo_engine::snapshot::inputs::stage_auxiliary(
                    conn,
                    &config.data_dir,
                    Path::new(&request.path),
                )
                .map_err(|e| BackendError::typed(FailKind::Query(e.to_string()), e.to_string()))?;
                Ok(serde_json::json!({"request_id":request_id,"table":table}))
            }
            "spatial_aggregate" => {
                let request: omo_protocol::spatial::SpatialAggregateRequest =
                    serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
                let conn = self.conn.as_mut().ok_or("engine is not bootstrapped")?;
                let result = omo_engine::spatial::aggregate::aggregate_polygons(
                    conn,
                    &config.data_dir,
                    &request.source_snapshot_id,
                    &request.boundary,
                    request.small_polygon_policy,
                    request.force_refresh,
                )
                .map_err(spatial_backend_error)?;
                Ok(serde_json::json!({
                    "request_id": request_id,
                    "snapshot": result.snapshot,
                    "cache_hit": result.cache_hit,
                    "diagnostics": result.diagnostics,
                    "scan_metrics": {"remote_requests": 0, "remote_bytes": 0}
                }))
            }
            "event_composite" => {
                let spec_value = body.get("spec").cloned().unwrap_or_else(|| body.clone());
                let request: omo_protocol::spatial::EventCompositeSpec =
                    serde_json::from_value(spec_value).map_err(|e| e.to_string())?;
                let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
                let result = omo_engine::spatial::composite::event_composite(
                    conn,
                    &config.data_dir,
                    &request,
                    request.force_refresh,
                )
                .map_err(spatial_backend_error)?;
                Ok(serde_json::json!({
                    "request_id": request_id,
                    "snapshot": result.snapshot,
                    "cache_hit": result.cache_hit,
                    "diagnostics": result.diagnostics,
                    "scan_metrics": {"remote_requests": 0, "remote_bytes": 0}
                }))
            }
            _ => Err(BackendError::new(format!(
                "unknown spatial operation `{kind}`"
            ))),
        }
    }

    fn catalog_check(&mut self, body: &Value) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let req: CatalogCheckRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let readiness = if req.entry.layout.kind == ICECHUNK_LAYOUT_KIND {
            omo_engine::icechunk::check_icechunk_readiness(conn, &req.entry)
        } else {
            check_readiness(conn, &req.entry)
        };
        let result = CatalogCheckResult {
            entry_id: req.entry.id,
            readiness,
        };
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    fn resolve_run(&mut self, body: &Value) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let req: ResolveRunRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let selector = match &req.run {
            RunSelector::LatestComplete(_) => RunRef::LatestComplete,
            RunSelector::Explicit { reference_time_utc } => {
                RunRef::Explicit(reference_time_utc.clone())
            }
        };
        let run = if req.entry.layout.kind == ICECHUNK_LAYOUT_KIND {
            omo_engine::icechunk::resolve_icechunk_run(conn, &req.entry, selector)
                .map_err(map_run_error)?
        } else {
            if !conn.capabilities().remote {
                return Err(BackendError::typed(
                    FailKind::Capability("capability `remote` is unavailable".into()),
                    "capability `remote` is unavailable",
                ));
            }
            let source = ConnMetaSource {
                conn,
                entry: &req.entry,
            };
            resolve(&req.entry, &source, selector).map_err(map_run_error)?
        };
        serde_json::to_value(ResolveRunResult { run }).map_err(|e| e.to_string().into())
    }

    fn icechunk_catalog_list(&mut self, body: &Value) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let req: IcechunkCatalogListRequest =
            serde_json::from_value(body.clone()).map_err(|e| {
                BackendError::typed(
                    FailKind::InvalidArgument(e.to_string()),
                    "invalid icechunk_catalog_list request",
                )
            })?;
        let result = omo_engine::icechunk::list_stac_catalog(conn, &req.catalog_url)
            .map_err(map_icechunk_error)?;
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    fn icechunk_variables_list(&mut self, body: &Value) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let req: IcechunkVariablesListRequest =
            serde_json::from_value(body.clone()).map_err(|e| {
                BackendError::typed(
                    FailKind::InvalidArgument(e.to_string()),
                    "invalid icechunk_variables_list request",
                )
            })?;
        let result = omo_engine::icechunk::list_stac_variables(
            conn,
            &req.catalog_url,
            &req.collection_id,
        )
        .map_err(map_icechunk_error)?;
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    /// `source_register` validates a source specification before storing its worker-local
    /// descriptor. Credentials are only resolved by the proxy and never echoed in responses.
    fn publish_inference_frame(&mut self, body: &Value) -> Result<Value, BackendError> {
        EngineBackend::publish_inference_frame(self, body)
    }

    fn source_register(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::data_source::{
            DataSourceSpec, SourceRegisterRequest, SourceRegisterResult,
        };
        let request: SourceRegisterRequest =
            serde_json::from_value(body.clone()).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid source_register request",
                )
            })?;
        request.validate().map_err(|error| {
            BackendError::typed(
                FailKind::InvalidArgument(error),
                "invalid source specification",
            )
        })?;
        match &request.spec {
            DataSourceSpec::WebTile {
                auth_profile: Some(profile),
                ..
            } => {
                self.tile_proxy
                    .as_ref()
                    .ok_or_else(|| BackendError::new("tile proxy is unavailable"))?
                    .validate_auth_profile(profile)
                    .map_err(|error| BackendError::typed(error.kind.clone(), error.to_string()))?;
            }
            DataSourceSpec::SnapshotGrid { snapshot_id, .. } => {
                let data_dir = &self
                    .bootstrap_config
                    .as_ref()
                    .ok_or("bootstrap config is missing")?
                    .data_dir;
                let snapshot = omo_engine::snapshot::inspect_snapshot(data_dir, snapshot_id)
                    .map_err(|_| {
                        BackendError::typed(
                            FailKind::SnapshotNotFound(snapshot_id.clone()),
                            "snapshot source is unavailable",
                        )
                    })?;
                if !matches!(
                    snapshot.snapshot_kind,
                    omo_protocol::snapshot::SnapshotKind::ArchiveGridHourly
                        | omo_protocol::snapshot::SnapshotKind::ArchiveGridRollup
                ) {
                    return Err(BackendError::typed(
                        FailKind::InvalidArgument(
                            "SnapshotGrid requires a gridded archive snapshot".into(),
                        ),
                        "SnapshotGrid requires a gridded archive snapshot",
                    ));
                }
            }
            DataSourceSpec::ZarrChunk {
                store_url,
                variable,
                selector,
            } => {
                omo_engine::icechunk::IcechunkZarrSlice::parse(store_url, variable, selector)
                    .map_err(|error| {
                        BackendError::typed(
                            FailKind::InvalidArgument(error.to_string()),
                            "invalid ZarrChunk Icechunk selector",
                        )
                    })?;
            }
            DataSourceSpec::LocalPmtiles { path, .. } => {
                let archive = self.open_pmtiles(path).map_err(|_| {
                    BackendError::typed(
                        FailKind::InvalidArgument("local PMTiles source is unavailable".into()),
                        "local PMTiles source is unavailable",
                    )
                })?;
                if archive.tile_kind() == omo_protocol::map::PmtilesTileKind::VectorMvt {
                    return Err(BackendError::typed(
                        FailKind::InvalidArgument(
                            "vector PMTiles cannot be registered as a numeric source".into(),
                        ),
                        "vector PMTiles cannot be registered as a numeric source",
                    ));
                }
            }
            _ => {}
        }
        let source_spec = request.spec.clone();
        let descriptor = self
            .sources
            .register(request.source_id, request.spec)
            .map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "source registration failed",
                )
            })?;
        if let Some(handle) = &self.local_http_handle {
            handle.register_source(descriptor.clone(), source_spec);
        }
        serde_json::to_value(SourceRegisterResult {
            request_id: body
                .get("request_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            descriptor,
        })
        .map_err(|error| BackendError::new(error.to_string()))
    }

    fn compute_validate(&mut self, body: &Value) -> Result<Value, BackendError> {
        let graph_value = body.get("graph").cloned().unwrap_or_else(|| body.clone());
        let graph: omo_protocol::compute::ComputeGraph = serde_json::from_value(graph_value)
            .map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid compute graph",
                )
            })?;
        let validation = graph
            .validate(&self.sources.provenance_map())
            .map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "compute graph validation failed",
                )
            })?;
        let request_id = body
            .get("request_id")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        Ok(serde_json::json!({
            "request_id": request_id,
            "valid": validation.valid,
            "output_provenance": validation.output_provenance,
            "topo_order": validation.topo_order,
        }))
    }

    fn source_export_arrow(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_engine::map::raster::PixelSampler;
        use omo_engine::source::{
            arrow_export::write_source_export_arrow,
            decoder::{self, DecoderInput, PixelDecodeStatus},
        };
        use omo_protocol::{
            data_source::{
                DataSourceSpec, DecodeStats, SourceExportArrowRequest, SourceExportArrowResult,
            },
            map::ValueProvenance,
        };
        let request: SourceExportArrowRequest =
            serde_json::from_value(body.clone()).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid source_export_arrow request",
                )
            })?;
        if request.max_rows == 0 {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("max_rows must be greater than zero".into()),
                "max_rows must be greater than zero",
            ));
        }
        let (spec, descriptor) = {
            let source = self.sources.get(&request.source_id).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "source is not registered",
                )
            })?;
            (source.spec().clone(), source.descriptor().clone())
        };
        if descriptor.provenance == ValueProvenance::DisplayOnly {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "DisplayOnly source cannot be exported as numeric Arrow data".into(),
                ),
                "DisplayOnly source cannot be exported as numeric Arrow data",
            ));
        }
        if request.zoom < descriptor.min_zoom || request.zoom > descriptor.max_zoom {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "source export zoom is outside registered source limits".into(),
                ),
                "source export zoom is outside registered source limits",
            ));
        }
        let mut tiles = tile_coords_for_bbox(&request.roi_bbox, request.zoom)?;
        let max_rows = usize::try_from(request.max_rows.min(500_000)).unwrap_or(500_000);
        let mut rows = Vec::with_capacity(max_rows.min(65_536));
        let mut stats = DecodeStats::default();
        let source_values = if matches!(spec, DataSourceSpec::OmField { .. }) {
            Some(
                self.fields
                    .get(&request.source_id)
                    .ok_or_else(|| {
                        BackendError::typed(
                            FailKind::InvalidArgument(
                                "OmField must be loaded before export".into(),
                            ),
                            "OmField must be loaded before export",
                        )
                    })?
                    .values
                    .clone(),
            )
        } else {
            None
        };
        let sampler = source_values.as_ref().map(|values| values.sampler());
        if let DataSourceSpec::SnapshotGrid {
            snapshot_id,
            variable,
            slice_selector,
        } = &spec
        {
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            let data_dir = &self
                .bootstrap_config
                .as_ref()
                .ok_or("bootstrap config is missing")?
                .data_dir;
            let points = omo_engine::source::read_snapshot_grid(
                conn,
                data_dir,
                snapshot_id,
                variable,
                slice_selector,
                max_rows as u64 + 1,
            )
            .map_err(|_| {
                BackendError::typed(
                    FailKind::InvalidArgument("snapshot grid could not be read".into()),
                    "snapshot grid could not be read",
                )
            })?;
            for (lon, lat, value) in points {
                if !bbox_contains(&request.roi_bbox, lon, lat) {
                    continue;
                }
                stats.total_px = stats.total_px.saturating_add(1);
                stats.valid_px = stats.valid_px.saturating_add(u64::from(value.is_finite()));
                rows.push((lon, lat, value));
                if rows.len() > max_rows {
                    break;
                }
            }
            tiles.clear();
        } else if let DataSourceSpec::ZarrChunk {
            store_url,
            variable,
            selector,
        } = &spec
        {
            let slice =
                omo_engine::icechunk::IcechunkZarrSlice::parse(store_url, variable, selector)
                    .map_err(|error| {
                        BackendError::typed(
                            FailKind::InvalidArgument(error.to_string()),
                            "invalid ZarrChunk Icechunk selector",
                        )
                    })?;
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            if !conn.capabilities().icechunk {
                return Err(BackendError::typed(
                    FailKind::Capability("capability `icechunk` is unavailable".into()),
                    "capability `icechunk` is unavailable",
                ));
            }
            let fetched = omo_engine::icechunk::fetch_bbox_slice(
                conn,
                &slice.layout,
                &slice.variable,
                &slice.init_time_utc,
                slice.lead_hours,
                &request.roi_bbox,
                None,
                None,
                Some(&self.series_cancel),
            )
            .map_err(map_fetch_error)?;
            for (lon, lat, value) in fetched.points {
                if !bbox_contains(&request.roi_bbox, lon, lat) {
                    continue;
                }
                stats.total_px = stats.total_px.saturating_add(1);
                stats.valid_px = stats.valid_px.saturating_add(u64::from(value.is_finite()));
                rows.push((lon, lat, value));
                if rows.len() > max_rows {
                    break;
                }
            }
            tiles.clear();
        }
        for tile in tiles {
            let rgba = match &spec {
                DataSourceSpec::WebTile { .. } => {
                    let cached = self
                        .tile_proxy
                        .as_ref()
                        .ok_or_else(|| BackendError::new("tile proxy is unavailable"))?
                        .fetch(&spec, &descriptor.source_hash, tile.z, tile.x, tile.y)
                        .map_err(|error| {
                            BackendError::typed(error.kind.clone(), error.to_string())
                        })?;
                    image::load_from_memory(&cached.bytes)
                        .map_err(|_| {
                            BackendError::typed(
                                FailKind::InvalidArgument(
                                    "WebTile image could not be decoded".into(),
                                ),
                                "WebTile image could not be decoded",
                            )
                        })?
                        .to_rgba8()
                }
                DataSourceSpec::LocalPmtiles { path, .. } => {
                    let layer = self.open_pmtiles(path).map_err(|_| {
                        BackendError::typed(
                            FailKind::InvalidArgument("local PMTiles source is unavailable".into()),
                            "local PMTiles source is unavailable",
                        )
                    })?;
                    let bytes = layer
                        .tile_rgba(tile.z, tile.x, tile.y)
                        .map_err(|_| {
                            BackendError::typed(
                                FailKind::InvalidArgument(
                                    "local PMTiles tile could not be read".into(),
                                ),
                                "local PMTiles tile could not be read",
                            )
                        })?
                        .unwrap_or_else(|| {
                            vec![0; (omo_protocol::map::MAP_TILE_SIZE.pow(2) * 4) as usize]
                        });
                    image::RgbaImage::from_raw(
                        omo_protocol::map::MAP_TILE_SIZE,
                        omo_protocol::map::MAP_TILE_SIZE,
                        bytes,
                    )
                    .ok_or_else(|| BackendError::new("invalid local PMTiles raster dimensions"))?
                }
                DataSourceSpec::OmField { .. } => image::RgbaImage::new(0, 0),
                _ => {
                    return Err(BackendError::typed(
                        FailKind::Capability(
                            "registered source type does not support Arrow export yet".into(),
                        ),
                        "registered source type does not support Arrow export yet",
                    ));
                }
            };
            let rgba = if sampler.is_some()
                || (rgba.width() == omo_protocol::map::MAP_TILE_SIZE
                    && rgba.height() == omo_protocol::map::MAP_TILE_SIZE)
            {
                rgba
            } else {
                // Never linearly interpolate encoded/palette RGB prior to value decoding.
                image::imageops::resize(
                    &rgba,
                    omo_protocol::map::MAP_TILE_SIZE,
                    omo_protocol::map::MAP_TILE_SIZE,
                    image::imageops::FilterType::Nearest,
                )
            };
            let decoded_values = if sampler.is_none() {
                let decoder = match &spec {
                    DataSourceSpec::WebTile { decoder, .. }
                    | DataSourceSpec::LocalPmtiles { decoder, .. } => decoder,
                    _ => unreachable!(),
                };
                let pixels = rgba.pixels().map(|p| p.0).collect::<Vec<_>>();
                let (decoded, statuses) = decoder::decode_classified(
                    decoder,
                    DecoderInput::Rgba8(pixels),
                    omo_protocol::map::MAP_TILE_SIZE as usize,
                    omo_protocol::map::MAP_TILE_SIZE as usize,
                )
                .map_err(|error| {
                    BackendError::typed(
                        FailKind::InvalidArgument(error.to_string()),
                        "source tile decoder rejected the input",
                    )
                })?;
                Some((decoded.values, statuses))
            } else {
                None
            };
            for py in 0..omo_protocol::map::MAP_TILE_SIZE {
                for px in 0..omo_protocol::map::MAP_TILE_SIZE {
                    let (gx, gy) =
                        omo_protocol::mercator::tile_pixel_global(tile.z, tile.x, tile.y, px, py);
                    let (lon, lat) = omo_protocol::mercator::world_px_to_lonlat(
                        tile.z,
                        gx as f64 + 0.5,
                        gy as f64 + 0.5,
                    );
                    if !bbox_contains(&request.roi_bbox, lon, lat) {
                        continue;
                    }
                    let index = (py * omo_protocol::map::MAP_TILE_SIZE + px) as usize;
                    let value = if let Some(sampler) = sampler.as_ref() {
                        sampler.sample(tile.z, gx, gy)
                    } else {
                        decoded_values
                            .as_ref()
                            .expect("raster values were decoded")
                            .0[index]
                    };
                    if let Some((_, statuses)) = decoded_values.as_ref() {
                        match statuses[index] {
                            PixelDecodeStatus::Valid => {
                                stats.valid_px = stats.valid_px.saturating_add(1);
                            }
                            PixelDecodeStatus::AlphaZero => {
                                stats.alpha_zero_px = stats.alpha_zero_px.saturating_add(1);
                            }
                            PixelDecodeStatus::RejectedDist => {
                                stats.rejected_dist_px = stats.rejected_dist_px.saturating_add(1);
                            }
                            PixelDecodeStatus::RejectedIsolated => {
                                stats.rejected_isolated_px =
                                    stats.rejected_isolated_px.saturating_add(1);
                            }
                            PixelDecodeStatus::NoData => {}
                        }
                    } else if value.is_finite() {
                        stats.valid_px = stats.valid_px.saturating_add(1);
                    }
                    stats.total_px = stats.total_px.saturating_add(1);
                    if rows.len() <= max_rows {
                        rows.push((lon, lat, value));
                    }
                    if rows.len() > max_rows {
                        break;
                    }
                }
                if rows.len() > max_rows {
                    break;
                }
            }
            if rows.len() > max_rows {
                break;
            }
        }
        if matches!(spec, DataSourceSpec::OmField { .. }) {
            stats.valid_px = rows.iter().filter(|row| row.2.is_finite()).count() as u64;
            stats.total_px = rows.len() as u64;
        }
        let data_dir = &self
            .bootstrap_config
            .as_ref()
            .ok_or("bootstrap config is missing")?
            .data_dir;
        let request_id = body
            .get("request_id")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let result_ref = write_source_export_arrow(
            &spec,
            data_dir,
            &format!("source-{}-{}", request.source_id, request_id),
            self.generation,
            rows,
            ResultLimits {
                rows: max_rows as u64,
                bytes: 512 * 1024 * 1024,
            },
        )
        .map_err(|error| match error {
            omo_engine::source::arrow_export::SourceArrowExportError::Rejected(kind) => {
                BackendError::typed(kind, "source export rejected")
            }
            other => BackendError::new(other.to_string()),
        })?;
        serde_json::to_value(SourceExportArrowResult {
            request_id,
            result_ref,
            provenance: descriptor.provenance,
            decode_stats: stats,
        })
        .map_err(|error| BackendError::new(error.to_string()))
    }

    /// `block_acquire` publishes source tiles into the generation-scoped OMBA arena.
    fn block_acquire(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_engine::map::raster::PixelSampler;
        use omo_protocol::data_source::{
            BlockAcquireRequest, BlockPixelFormat, BlockTransportKind, ScalarDtype,
            ValueDecoderSpec,
        };
        use omo_protocol::map::TileCoord;
        const TILE_SIZE: u32 = omo_protocol::map::MAP_TILE_SIZE;

        let request_id = body
            .get("request_id")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let request: BlockAcquireRequest =
            serde_json::from_value(body.clone()).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid block_acquire request",
                )
            })?;
        if request.transport == BlockTransportKind::LocalHttp && self.local_http_handle.is_none() {
            return Err(BackendError::typed(
                FailKind::Capability("LocalHttp block transport is not enabled".into()),
                "LocalHttp block transport is not enabled",
            ));
        }
        if request.tiles.iter().any(|tile| {
            tile.z != request.zoom
                || tile.z > 22
                || tile.x >= (1u32 << tile.z)
                || tile.y >= (1u32 << tile.z)
        }) {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("block_acquire has an invalid tile coordinate".into()),
                "block_acquire has an invalid tile coordinate",
            ));
        }
        if let Ok(source) = self.sources.get(&request.source_id) {
            let spec = source.spec().clone();
            let descriptor = source.descriptor().clone();
            if !matches!(
                spec,
                omo_protocol::data_source::DataSourceSpec::OmField { .. }
            ) {
                return self.acquire_registered_source(
                    &request,
                    request_id,
                    &spec,
                    &descriptor.source_hash,
                    descriptor.provenance,
                );
            }
        }
        let Some(field) = self.fields.get(&request.source_id) else {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(format!(
                    "numeric field `{}` is not loaded",
                    request.source_id
                )),
                "numeric field is not loaded",
            ));
        };
        let field_source_object = (field.source_layout
            == omo_protocol::map::SourceLayout::Icechunk
            && !field.source_object.is_empty())
        .then(|| field.source_object.clone());
        let field_snapshot_id = (field.source_layout == omo_protocol::map::SourceLayout::Icechunk)
            .then(|| field.object_version.clone())
            .flatten();
        let sampler = field.values.sampler();
        let mut payloads = Vec::with_capacity(request.tiles.len());
        for tile in &request.tiles {
            let mut values = Vec::with_capacity((TILE_SIZE * TILE_SIZE) as usize);
            for py in 0..TILE_SIZE {
                for px in 0..TILE_SIZE {
                    let gx = u64::from(tile.x) * u64::from(TILE_SIZE) + u64::from(px);
                    let gy = u64::from(tile.y) * u64::from(TILE_SIZE) + u64::from(py);
                    values.push(sampler.sample(tile.z, gx, gy));
                }
            }
            let mut bytes = Vec::with_capacity(values.len() * std::mem::size_of::<f32>());
            for value in values {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            payloads.push(BlockPayload {
                tile: TileCoord {
                    z: tile.z,
                    x: tile.x,
                    y: tile.y,
                },
                bytes,
                pixel_format: BlockPixelFormat::R32Float,
                decoder: ValueDecoderSpec::IdentityFloat {
                    dtype: ScalarDtype::F32,
                    scale: 1.0,
                    offset: 0.0,
                    no_data: None,
                },
                provenance: omo_protocol::map::ValueProvenance::NativeNumeric,
                source_object: field_source_object.clone(),
                snapshot_id: field_snapshot_id.clone(),
            });
        }
        self.publish_block_payloads(request_id, &request.source_id, payloads, request.transport)
    }

    /// `map_load_field`: resolve the run and valid time, read the regional field, and keep it in
    /// the bounded per-generation cache for tile rendering and inspection.
    fn map_load_field(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_engine::map::fetch::{self, LoadFieldParams};
        use omo_protocol::map::{LoadFieldRequest, LoadFieldResult, MapRunSelector};
        self.report_stage("planning");
        let config = self
            .bootstrap_config
            .clone()
            .ok_or("bootstrap config is missing")?;
        let req: LoadFieldRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        if req.catalog_entry.layout.kind == ICECHUNK_LAYOUT_KIND {
            return self.map_load_icechunk_field(&req);
        }
        let run = {
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            if !conn.capabilities().remote {
                return Err(BackendError::typed(
                    FailKind::Capability("capability `remote` is unavailable".into()),
                    "capability `remote` is unavailable",
                ));
            }
            let source = ConnMetaSource {
                conn,
                entry: &req.catalog_entry,
            };
            let selector = match &req.run {
                MapRunSelector::LatestComplete => RunRef::LatestComplete,
                MapRunSelector::Explicit(utc) => RunRef::Explicit(utc.clone()),
            };
            resolve(&req.catalog_entry, &source, selector).map_err(map_run_error)?
        };
        let valid_time = match &req.valid_time_utc {
            None => run.valid_times.first().cloned(),
            Some(requested) => run
                .valid_times
                .iter()
                .find(|published| published.as_str() == requested.as_str())
                .cloned(),
        }
        .ok_or_else(|| {
            BackendError::typed(
                FailKind::ValidTimeUnavailable,
                format!(
                    "valid time {} is not published by run {}",
                    req.valid_time_utc.as_deref().unwrap_or("<first>"),
                    run.reference_time_utc
                ),
            )
        })?;
        self.series_cancel.check().map_err(map_series_error)?;
        let stage = self.stage_reporter.clone();
        let mut progress = |name: &'static str, _detail: Option<&str>| {
            if let Some(reporter) = &stage {
                reporter.set_stage(name);
            }
        };
        let loaded = fetch::load_field(
            &LoadFieldParams {
                config: &config,
                entry: &req.catalog_entry,
                field_id: &req.field_id,
                reference_time_utc: &run.reference_time_utc,
                valid_time_utc: &valid_time,
                bbox: &req.bbox,
                force_data_run: req.force_data_run,
                readers: std::env::var("OMO_MAP_READERS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(fetch::MAX_READERS),
                cancel: Some(std::sync::Arc::clone(&self.series_cancel)),
            },
            &mut progress,
        )
        .map_err(map_fetch_error)?;
        let field = loaded.field;
        let result = LoadFieldResult {
            field_id: field.field_id.clone(),
            run,
            valid_time_utc: field.valid_time_utc.clone(),
            source_layout: field.source_layout,
            fallback_notice: loaded.fallback_notice,
            source_object: field.source_object.clone(),
            object_version: field.object_version.clone(),
            stats: field.stats.clone(),
            coverage_bbox: field.coverage.clone(),
            scan_metrics: loaded.metrics.to_json(),
            readout_path: None,
        };
        self.fields.insert(field);
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    /// `map_render_tiles`: rasterize the visible tile batch from the cached numeric field and
    /// write each non-empty tile as generation-scoped straight RGBA8 (`256 x 256`).
    fn map_render_tiles(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_engine::map::raster::PixelSampler;
        use omo_protocol::map::{
            LayerError, RenderLayerKind, RenderTilesRequest, RenderTilesResult, RenderedTile,
        };
        const MAX_TILES_PER_BATCH: usize = 128;
        self.report_stage("reading");
        let req: RenderTilesRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        if req.tiles.len() > MAX_TILES_PER_BATCH {
            return Err(format!(
                "tile batch of {} exceeds {MAX_TILES_PER_BATCH}",
                req.tiles.len()
            )
            .into());
        }
        if let Some(bad) = req.tiles.iter().find(|tile| !tile.is_valid()) {
            return Err(format!("invalid tile coordinate z{}/{}/{}", bad.z, bad.x, bad.y).into());
        }
        let dir = self.result_root.join(format!("g{}", self.generation));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut tiles = Vec::new();
        let mut layer_errors = Vec::new();
        for layer in &req.layers {
            match layer.kind {
                RenderLayerKind::ForecastField => {
                    let Some(field_id) = req.field_id.as_deref() else {
                        layer_errors.push(LayerError {
                            layer_id: layer.layer_id.clone(),
                            message: "no field is loaded".into(),
                        });
                        continue;
                    };
                    let Some(field) = self.fields.get(field_id) else {
                        layer_errors.push(LayerError {
                            layer_id: layer.layer_id.clone(),
                            message: format!("field `{field_id}` is not loaded"),
                        });
                        continue;
                    };
                    let field_source_object = (field.source_layout
                        == omo_protocol::map::SourceLayout::Icechunk
                        && !field.source_object.is_empty())
                    .then(|| field.source_object.clone());
                    let field_snapshot_id =
                        (field.source_layout == omo_protocol::map::SourceLayout::Icechunk)
                            .then(|| field.object_version.clone())
                            .flatten();
                    let mut raw_tiles = Vec::with_capacity(req.tiles.len());
                    {
                        let sampler = field.values.sampler();
                        for tile in &req.tiles {
                            self.series_cancel.check().map_err(map_series_error)?;
                            let mut values = Vec::with_capacity(
                                (omo_protocol::map::MAP_TILE_SIZE.pow(2)) as usize,
                            );
                            let mut row = vec![f32::NAN; omo_protocol::map::MAP_TILE_SIZE as usize];
                            for py in 0..omo_protocol::map::MAP_TILE_SIZE {
                                sampler.sample_row(
                                    tile.z,
                                    u64::from(tile.y) * u64::from(omo_protocol::map::MAP_TILE_SIZE)
                                        + u64::from(py),
                                    u64::from(tile.x) * u64::from(omo_protocol::map::MAP_TILE_SIZE),
                                    &mut row,
                                );
                                values.extend_from_slice(&row);
                            }
                            let empty = !values.iter().any(|value| value.is_finite());
                            let mut bytes = Vec::with_capacity(values.len() * 4);
                            for value in values {
                                bytes.extend_from_slice(&value.to_le_bytes());
                            }
                            raw_tiles.push((*tile, bytes, empty));
                        }
                    }
                    for (tile, bytes, empty) in raw_tiles {
                        let block_ref = if empty {
                            None
                        } else {
                            let result = self.publish_block_payloads(
                                req.revision,
                                field_id,
                                vec![BlockPayload {
                                    tile,
                                    bytes,
                                    pixel_format:
                                        omo_protocol::data_source::BlockPixelFormat::R32Float,
                                    decoder:
                                        omo_protocol::data_source::ValueDecoderSpec::IdentityFloat {
                                            dtype: omo_protocol::data_source::ScalarDtype::F32,
                                            scale: 1.0,
                                            offset: 0.0,
                                            no_data: None,
                                        },
                                    provenance: omo_protocol::map::ValueProvenance::NativeNumeric,
                                    source_object: field_source_object.clone(),
                                    snapshot_id: field_snapshot_id.clone(),
                                }],
                                omo_protocol::data_source::BlockTransportKind::ArenaSlice,
                            )?;
                            serde_json::from_value::<omo_protocol::data_source::BlockAcquireResult>(
                                result,
                            )
                            .map_err(|error| BackendError::new(error.to_string()))?
                            .blocks
                            .into_iter()
                            .next()
                        };
                        tiles.push(RenderedTile {
                            layer_id: layer.layer_id.clone(),
                            z: tile.z,
                            x: tile.x,
                            y: tile.y,
                            width: omo_protocol::map::MAP_TILE_SIZE,
                            height: omo_protocol::map::MAP_TILE_SIZE,
                            rgba_path: String::new(),
                            block_ref,
                            empty,
                        });
                    }
                }
                RenderLayerKind::LocalPmtiles => {
                    let archive = layer
                        .path
                        .as_deref()
                        .ok_or_else(|| "local PMTiles layer has no path".to_owned())
                        .and_then(|path| self.open_pmtiles(path));
                    let archive = match archive {
                        Ok(archive) => archive,
                        Err(message) => {
                            layer_errors.push(LayerError {
                                layer_id: layer.layer_id.clone(),
                                message,
                            });
                            continue;
                        }
                    };
                    let mut failed = false;
                    for tile in &req.tiles {
                        self.series_cancel.check().map_err(map_series_error)?;
                        let rendered = if failed {
                            Ok(None)
                        } else {
                            archive.tile_rgba(tile.z, tile.x, tile.y)
                        };
                        let pixels = match rendered {
                            Ok(pixels) => pixels,
                            Err(error) => {
                                // One broken tile marks the layer; healthy layers still render.
                                failed = true;
                                layer_errors.push(LayerError {
                                    layer_id: layer.layer_id.clone(),
                                    message: error.to_string(),
                                });
                                None
                            }
                        };
                        let pixels =
                            pixels.filter(|px| px.as_chunks::<4>().0.iter().any(|p| p[3] != 0));
                        let empty = pixels.is_none();
                        let block_ref = if let Some(bytes) = pixels {
                            let result = self.publish_block_payloads(
                                req.revision,
                                &layer.layer_id,
                                vec![BlockPayload {
                                    tile: *tile,
                                    bytes,
                                    pixel_format:
                                        omo_protocol::data_source::BlockPixelFormat::Rgba8Unorm,
                                    decoder:
                                        omo_protocol::data_source::ValueDecoderSpec::DisplayOnly,
                                    provenance: omo_protocol::map::ValueProvenance::DisplayOnly,
                                    source_object: None,
                                    snapshot_id: None,
                                }],
                                omo_protocol::data_source::BlockTransportKind::ArenaSlice,
                            )?;
                            serde_json::from_value::<omo_protocol::data_source::BlockAcquireResult>(
                                result,
                            )
                            .map_err(|error| BackendError::new(error.to_string()))?
                            .blocks
                            .into_iter()
                            .next()
                        } else {
                            None
                        };
                        tiles.push(RenderedTile {
                            layer_id: layer.layer_id.clone(),
                            z: tile.z,
                            x: tile.x,
                            y: tile.y,
                            width: omo_protocol::map::MAP_TILE_SIZE,
                            height: omo_protocol::map::MAP_TILE_SIZE,
                            rgba_path: String::new(),
                            block_ref,
                            empty,
                        });
                    }
                }
            }
        }
        serde_json::to_value(RenderTilesResult {
            result_id: req.result_id,
            revision: req.revision,
            tiles,
            layer_errors,
        })
        .map_err(|e| e.to_string().into())
    }

    /// `map_layer_probe`: validate a local `.pmtiles` archive and describe it.
    fn map_layer_probe(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::map::{LayerProbeRequest, LayerProbeResult, RenderLayerKind};
        self.report_stage("reading");
        let req: LayerProbeRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let invalid = |message: String| BackendError::typed(FailKind::InvalidLayer, message);
        if req.kind != RenderLayerKind::LocalPmtiles {
            return Err(invalid(format!(
                "layer `{}` is not a local PMTiles layer",
                req.layer_id
            )));
        }
        let archive =
            omo_engine::map::pmtiles_layer::PmtilesLayer::open(std::path::Path::new(&req.path))
                .map_err(|e| invalid(format!("{}: {e}", req.path)))?;
        archive
            .smoke_check()
            .map_err(|e| invalid(format!("{}: {e}", req.path)))?;
        let info = archive.info(true);
        serde_json::to_value(LayerProbeResult {
            layer_id: req.layer_id,
            info,
        })
        .map_err(|e| e.to_string().into())
    }

    /// `map_inspect`: exact nearest-cell numeric readout from the cached field.
    fn map_inspect(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::map::{ForecastSampleState, InspectRequest, InspectResult};
        self.report_stage("reading");
        let req: InspectRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let sample = match self.fields.peek(&req.field_id) {
            Some(field) => omo_engine::map::inspect_field(
                field,
                req.latitude,
                req.longitude,
                req.max_distance_m,
            ),
            None => ForecastSampleState::NotLoaded,
        };
        serde_json::to_value(InspectResult {
            latitude: req.latitude,
            longitude: req.longitude,
            sample,
        })
        .map_err(|e| e.to_string().into())
    }

    fn series(&mut self, body: &Value) -> Result<Value, BackendError> {
        let started = Instant::now();
        self.report_stage("planning");
        let config = self
            .bootstrap_config
            .clone()
            .ok_or("bootstrap config is missing")?;
        let req: SeriesRequest = serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let stations = read_canonical_stations(std::path::Path::new(&req.stations_ref))
            .map_err(|e| e.to_string())?;
        if req.catalog_entry.layout.kind == ICECHUNK_LAYOUT_KIND {
            return self.series_icechunk(req, &stations, started);
        }

        let (forecast_run, eff_window, time_index, version_before) = {
            let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
            if !conn.capabilities().remote {
                return Err(BackendError::typed(
                    FailKind::Capability("capability `remote` is unavailable".into()),
                    "capability `remote` is unavailable",
                ));
            }
            let source = ConnMetaSource {
                conn,
                entry: &req.catalog_entry,
            };
            let selector = match &req.run {
                RunSelector::LatestComplete(_) => RunRef::LatestComplete,
                RunSelector::Explicit { reference_time_utc } => {
                    RunRef::Explicit(reference_time_utc.clone())
                }
            };
            let forecast_run =
                resolve(&req.catalog_entry, &source, selector).map_err(map_run_error)?;
            let eff_window = effective_window(req.window, &forecast_run);
            let time_index = time_index_table(&forecast_run, &eff_window).map_err(map_run_error)?;
            let version_before =
                object_version_token(conn, &forecast_run.object_url).map_err(map_series_error)?;
            (forecast_run, eff_window, time_index, version_before)
        };

        let series_stations = stations
            .iter()
            .map(|s| plan_g::SeriesStation {
                station_id: s.station_id.clone(),
                latitude: s.latitude,
                longitude: s.longitude,
            })
            .collect::<Vec<_>>();

        self.report_stage("reading");
        let (plan_name, assembled, scan_stats) = match req.catalog_entry.grid.kind.as_str() {
            "reduced_gaussian_o1280" => {
                let mut reader = ParallelDuckDbPointReader {
                    config: &config,
                    domain: &req.catalog_entry.grid.duckomo_domain,
                    max_workers: 20,
                    cancel: Some(std::sync::Arc::clone(&self.series_cancel)),
                    scan_stats: plan_g::PlanGScanStats::default(),
                };
                let assembled = plan_g::assemble(
                    &series_stations,
                    &req.catalog_entry.variable.name,
                    &forecast_run.object_url,
                    &version_before,
                    f64::from(req.max_distance_m),
                    &time_index,
                    &forecast_run.object_url,
                    &mut reader,
                )
                .map_err(map_series_error)?;
                ("G", assembled, reader.scan_stats)
            }
            "regular_latlon" => {
                let conn = self.conn.as_mut().ok_or("engine is not bootstrapped")?;
                let (assembled, stats) = plan_b::run_remote_domain(
                    conn,
                    &series_stations,
                    &req.catalog_entry.variable.name,
                    &req.catalog_entry.grid.duckomo_domain,
                    &forecast_run.object_url,
                    &version_before,
                    f64::from(req.max_distance_m),
                    &time_index,
                )
                .map_err(map_series_error)?;
                ("B", assembled, stats)
            }
            other => {
                return Err(BackendError::typed(
                    FailKind::GridMismatch,
                    format!("unsupported catalog grid kind `{other}`"),
                ));
            }
        };

        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let version_after =
            object_version_token(conn, &forecast_run.object_url).map_err(map_series_error)?;
        ensure_stable_version(&version_before, &version_after).map_err(map_series_error)?;
        self.series_cancel.check().map_err(map_series_error)?;

        self.report_stage("writing");
        let result_ref = write_series_arrow(
            &assembled.rows,
            self.generation,
            req.limits,
            &self.result_root,
            &req.result_id,
        )
        .map_err(map_series_error)?;
        let matches_ref = write_matches_arrow(
            &assembled.matches,
            self.generation,
            req.limits,
            &self.result_root,
            &req.result_id,
        )
        .map_err(map_series_error)?;
        let parquet_path = write_series_parquet(
            conn,
            &assembled.rows,
            self.generation,
            &self.result_root,
            &req.result_id,
        )
        .map_err(map_series_error)?;
        let parquet_lit = quote_sql_literal(&parquet_path.to_string_lossy());
        self.query_by_result.insert(
            req.result_id.clone(),
            QueryInfo {
                sql: format!("SELECT * FROM read_parquet({parquet_lit})"),
                rows: assembled.rows.len() as u64,
            },
        );
        let plot_artifact =
            create_plot_artifact(&result_ref, &self.result_root).map_err(|e| e.to_string())?;
        let mut forecast_run = forecast_run;
        if forecast_run.meta_etag.is_none() {
            forecast_run.meta_etag = Some(version_after.clone());
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        let bytes_read = if scan_stats.bytes_fetched > 0 {
            scan_stats.bytes_fetched
        } else {
            scan_stats.data_bytes
        };

        let result_body = SeriesResultBody {
            result_ref: serde_json::to_value(&result_ref).map_err(|e| e.to_string())?,
            parquet_path: parquet_path.to_string_lossy().into_owned(),
            matches_ref: serde_json::to_value(&matches_ref).map_err(|e| e.to_string())?,
            plot_ref: plot_artifact
                .reference
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| e.to_string())?,
            run: forecast_run,
            effective_window: eff_window,
            plan: plan_name.to_owned(),
            scan_metrics: serde_json::json!({
                "version_token": version_after,
                "bytes_read": bytes_read,
                "bytes_fetched": scan_stats.bytes_fetched,
                "data_bytes": scan_stats.data_bytes,
                "read_requests": scan_stats.read_requests,
                "duration_ms": duration_ms,
                "matched_stations": assembled.matches.iter().filter(|m| matches!(m.status, plan_g::MatchStatus::Matched)).count(),
                "total_stations": assembled.matches.len(),
                "rows": assembled.rows.len(),
            }),
        };
        serde_json::to_value(result_body).map_err(|e| e.to_string().into())
    }

    fn sql_session(&mut self, body: &Value) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let req: SqlSessionRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let views = omo_engine::query::setup_sql_session(
            conn,
            &req.stations_ref,
            req.series_parquet.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        serde_json::to_value(SqlSessionResult { views }).map_err(|e| e.to_string().into())
    }

    fn series_plan(&mut self, body: &Value) -> Result<Value, BackendError> {
        let plan = body
            .get("plan")
            .and_then(Value::as_str)
            .ok_or("series_plan plan is required")?;
        if plan != "A" && plan != "B" {
            return Err(format!("series_plan plan must be \"A\" or \"B\", got `{plan}`").into());
        }
        let stations_path = body
            .get("stations_ref")
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("path").and_then(Value::as_str))
            })
            .map(PathBuf::from)
            .ok_or("series_plan stations_ref path is required")?;
        let variable = body
            .get("variable")
            .and_then(Value::as_str)
            .ok_or("series_plan variable is required")?;
        if variable != SERIES_VARIABLE {
            return Err(format!(
                "unsupported series_plan variable `{variable}`; expected `{SERIES_VARIABLE}`"
            )
            .into());
        }
        let (window_start_seconds, window_end_seconds) = parse_window_utc(
            body.get("window_utc")
                .ok_or("series_plan window_utc is required")?,
        )?;
        let catalog_entry = body
            .get("catalog_entry")
            .ok_or("series_plan catalog_entry is required")?;
        let series_prefix = catalog_entry
            .as_str()
            .or_else(|| {
                catalog_entry
                    .get("series_prefix")
                    .or_else(|| catalog_entry.get("prefix"))
                    .or_else(|| catalog_entry.get("path"))
                    .and_then(Value::as_str)
            })
            .map(PathBuf::from)
            .ok_or("series_plan catalog_entry must provide series_prefix/path")?;
        let object_path = catalog_entry
            .get("object_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| series_prefix.join("chunk_0000.om"));
        let id = body
            .get("result_id")
            .and_then(Value::as_str)
            .ok_or("result id is required")?;
        let limits: ResultLimits = match body.get("limits") {
            Some(value) => serde_json::from_value(value.clone()).map_err(|e| e.to_string())?,
            None => job_limits(),
        };

        let stations = read_stations(&stations_path).map_err(|e| e.to_string())?;
        let conn = self.conn.as_mut().ok_or("engine is not bootstrapped")?;
        let run = match plan {
            "A" => plan_a::run(conn, &stations, &series_prefix, &object_path),
            "B" => plan_b::run(
                conn,
                &stations,
                &series_prefix,
                window_start_seconds,
                window_end_seconds,
            ),
            _ => unreachable!(),
        }
        .map_err(|e| e.to_string())?;
        let result = write_series_arrow(&run.rows, self.generation, limits, &self.result_root, id)
            .map_err(|e| e.to_string())?;
        let result_ref = serde_json::to_value(result).map_err(|e| e.to_string())?;
        let scan_metrics = serde_json::to_value(run.scan).map_err(|e| e.to_string())?;
        Ok(serde_json::json!({
            "result_ref": result_ref,
            "scan_metrics": scan_metrics,
            "plan_details": run.plan_details,
        }))
    }

    fn export(&mut self, body: &Value) -> Result<Value, BackendError> {
        if body.get("map_export").is_some() {
            return self.export_map_png(body);
        }
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let (sql, known_rows) = if let Some(sql) = body.get("sql").and_then(Value::as_str) {
            (
                sql.to_owned(),
                body.get("row_count").and_then(Value::as_u64),
            )
        } else {
            let id = body
                .get("result_id")
                .and_then(Value::as_str)
                .ok_or("export sql or result_id is required")?;
            let query = self.query_by_result.get(id).ok_or("unknown result_id")?;
            (query.sql.clone(), Some(query.rows))
        };
        let target = PathBuf::from(
            body.get("target")
                .and_then(Value::as_str)
                .ok_or("export target is required")?,
        );
        if !target.is_absolute() {
            return Err("export target must be absolute".into());
        }
        let format = body
            .get("format")
            .and_then(Value::as_str)
            .ok_or("export format is required")?;
        let snapshot = body
            .get("job_snapshot")
            .cloned()
            .ok_or("export job snapshot is required")?;
        let confirmed = body
            .get("overwrite_confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let stage_reporter = self.stage_reporter.clone();
        let hash = omo_engine::export::export_sql_with_progress(
            conn,
            &sql,
            &target,
            format,
            snapshot,
            confirmed,
            known_rows,
            |stage| {
                if let Some(reporter) = &stage_reporter {
                    reporter.set_stage(stage);
                }
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(
            serde_json::json!({"request_id":body.get("request_id"),"target":target,"sidecar":omo_engine::export::sidecar_path(&target),"data_sha256":hash}),
        )
    }

    fn interrupt(&mut self, _request_id: u64) -> Result<(), String> {
        Err("no active query".into())
    }
    fn ensure_spatial(&mut self) -> Result<Value, String> {
        let conn = self.conn.as_mut().ok_or("engine is not bootstrapped")?;
        conn.ensure_spatial().map_err(|e| e.to_string())?;
        serde_json::to_value(conn.report()).map_err(|e| e.to_string())
    }
}

fn parse_window_utc(value: &Value) -> Result<(i64, i64), String> {
    let pair = value
        .as_array()
        .filter(|items| items.len() == 2)
        .ok_or("series_plan window_utc must be a 2-element [start, end] array")?;
    let start = parse_utc_instant(&pair[0])?;
    let end = parse_utc_instant(&pair[1])?;
    if end < start {
        return Err("series_plan window_utc end must be >= start".into());
    }
    Ok((start, end))
}

fn parse_utc_instant(value: &Value) -> Result<i64, String> {
    if let Some(secs) = value.as_i64() {
        return Ok(secs);
    }
    let text = value
        .as_str()
        .ok_or("window_utc entries must be Unix seconds or RFC 3339 UTC strings")?;
    parse_rfc3339_utc_seconds(text)
}

fn parse_rfc3339_utc_seconds(text: &str) -> Result<i64, String> {
    if !text.ends_with('Z') {
        return Err(format!("window_utc timestamp must end with Z: {text}"));
    }
    omo_protocol::utc::parse_utc_rfc3339(text)
        .ok_or_else(|| format!("invalid RFC 3339 UTC timestamp: {text}"))
}

fn map_icechunk_error(error: omo_engine::icechunk::IcechunkError) -> BackendError {
    match error {
        omo_engine::icechunk::IcechunkError::CapabilityUnavailable(ref msg) => {
            BackendError::typed(FailKind::Capability(msg.clone()), msg.clone())
        }
        omo_engine::icechunk::IcechunkError::Invalid(ref msg) => {
            BackendError::typed(FailKind::InvalidArgument(msg.clone()), msg.clone())
        }
        other => BackendError::new(other.to_string()),
    }
}

fn map_run_error(error: RunError) -> BackendError {
    match error {
        RunError::NoCompleteRun => BackendError::typed(FailKind::NoCompleteRun, error.to_string()),
        RunError::RunIncomplete { .. } => {
            BackendError::typed(FailKind::RunIncomplete, error.to_string())
        }
        RunError::VariableMissing { .. } => {
            BackendError::typed(FailKind::VariableMissing, error.to_string())
        }
        RunError::CapabilityUnavailable(ref msg) => {
            BackendError::typed(FailKind::Capability(msg.clone()), error.to_string())
        }
        other => BackendError::new(other.to_string()),
    }
}

fn map_series_error(error: SeriesError) -> BackendError {
    match error {
        SeriesError::GridMismatch(ref msg) => {
            BackendError::typed(FailKind::GridMismatch, msg.clone())
        }
        SeriesError::SourceChanged(ref msg) => {
            BackendError::typed(FailKind::SourceChanged, msg.clone())
        }
        other => BackendError::new(other.to_string()),
    }
}

fn map_fetch_error(error: omo_engine::map::fetch::FetchError) -> BackendError {
    use omo_engine::map::fetch::FetchError;
    match error {
        FetchError::Cancelled => BackendError::typed(
            FailKind::Cancelled(omo_protocol::state::CancelLevel::Interrupt),
            "map field load interrupted",
        ),
        FetchError::ValidTimeUnavailable(ref msg) => {
            BackendError::typed(FailKind::ValidTimeUnavailable, msg.clone())
        }
        FetchError::SourceChanged(ref msg) => {
            BackendError::typed(FailKind::SourceChanged, msg.clone())
        }
        FetchError::GridMismatch(ref msg) => {
            BackendError::typed(FailKind::GridMismatch, msg.clone())
        }
        FetchError::InvalidInput(ref msg) => {
            BackendError::typed(FailKind::InvalidArgument(msg.clone()), msg.clone())
        }
        other => BackendError::new(other.to_string()),
    }
}

fn sha256_f32_slice(values: &[f32]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for value in values {
        hasher.update(value.to_le_bytes());
    }
    format!("{:x}", hasher.finalize())
}

fn data_source_kind_label(spec: &omo_protocol::data_source::DataSourceSpec) -> &'static str {
    use omo_protocol::data_source::DataSourceSpec;
    match spec {
        DataSourceSpec::OmField { .. } => "om_field",
        DataSourceSpec::SnapshotGrid { .. } => "snapshot_grid",
        DataSourceSpec::ZarrChunk { .. } => "zarr_chunk",
        DataSourceSpec::InferenceTensor { .. } => "inference_tensor",
        DataSourceSpec::WebTile { .. } => "web_tile",
        DataSourceSpec::LocalPmtiles { .. } => "local_pmtiles",
    }
}

fn regular_grid_from_arena_block(
    block: &omo_protocol::data_source::NumericBlockRef,
) -> Result<omo_engine::map::raster::RegularGrid, BackendError> {
    use omo_protocol::data_source::{BlockPixelFormat, GridGeometry};
    if block.pixel_format != BlockPixelFormat::R32Float {
        return Err(BackendError::typed(
            FailKind::InvalidArgument("inference block pixel format must be r32_float".into()),
            "unsupported inference block format",
        ));
    }
    let GridGeometry::RegularLonLat {
        bbox,
        width,
        height,
        lat_ascending,
    } = &block.geometry
    else {
        return Err(BackendError::typed(
            FailKind::InvalidArgument("inference block geometry must be regular_lon_lat".into()),
            "unsupported inference block geometry",
        ));
    };
    let [west, east] = bbox.lon_spans.first().copied().ok_or_else(|| {
        BackendError::typed(
            FailKind::InvalidArgument("missing lon span".into()),
            "missing lon span",
        )
    })?;
    let nx = *width as usize;
    let ny = *height as usize;
    let reader = omo_engine::block_arena::BlockArenaReader::open(block)
        .map_err(|error| BackendError::new(error.to_string()))?;
    let bytes = reader.bytes();
    let expected = nx
        .checked_mul(ny)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| BackendError::new("inference block dimensions overflow"))?;
    if bytes.len() != expected {
        return Err(BackendError::new("inference block payload length mismatch"));
    }
    let mut values = Vec::with_capacity(nx * ny);
    for chunk in bytes.chunks_exact(4) {
        values.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    // `RegularGrid` stores row 0 at the northern edge.
    if *lat_ascending && ny > 1 {
        let mut flipped = Vec::with_capacity(values.len());
        for row in (0..ny).rev() {
            flipped.extend_from_slice(&values[row * nx..(row + 1) * nx]);
        }
        values = flipped;
    }
    let dlat = if ny > 1 {
        (bbox.lat_max - bbox.lat_min) / (ny - 1) as f64
    } else {
        1.0
    };
    let lon_span = if east >= west {
        east - west
    } else {
        east + 360.0 - west
    };
    let dlon = if nx > 1 {
        lon_span / (nx - 1) as f64
    } else {
        1.0
    };
    Ok(omo_engine::map::raster::RegularGrid {
        lat_top: bbox.lat_max,
        lon_west: west,
        dlat,
        dlon,
        nx,
        ny,
        values,
    })
}

fn resample_values_to_base(
    target: &omo_engine::map::GridValues,
    source: &omo_engine::map::GridValues,
    interp: omo_protocol::compute::InterpMode,
) -> Vec<f32> {
    use omo_engine::map::GridValues;
    use omo_protocol::grid_math::O1280;
    let mut out = Vec::with_capacity(target.as_slice().len());
    match target {
        GridValues::Regular(grid) => {
            for row in 0..grid.ny {
                let lat = grid.lat_top - row as f64 * grid.dlat;
                for col in 0..grid.nx {
                    let lon = omo_protocol::mercator::normalize_lon(
                        grid.lon_west + col as f64 * grid.dlon,
                    );
                    out.push(sample_grid_values_at(source, lat, lon, interp));
                }
            }
        }
        GridValues::O1280Dense(_) => {
            for row in 0..O1280::rows() {
                let lat = f64::from(O1280::lat_of_row(row));
                let nx = O1280::nx(row) as usize;
                for col in 0..nx {
                    let lon =
                        omo_protocol::mercator::normalize_lon((col as f64 / nx as f64) * 360.0);
                    out.push(sample_grid_values_at(source, lat, lon, interp));
                }
            }
        }
    }
    out
}

fn sample_grid_values_at(
    source: &omo_engine::map::GridValues,
    lat: f64,
    lon: f64,
    interp: omo_protocol::compute::InterpMode,
) -> f32 {
    use omo_engine::map::GridValues;
    use omo_protocol::compute::InterpMode;
    use omo_protocol::grid_math::{O1280, RegularGridGeometry};
    match source {
        GridValues::Regular(grid) => {
            let geom = RegularGridGeometry {
                lat_top: grid.lat_top,
                lon_west: grid.lon_west,
                dlat: grid.dlat,
                dlon: grid.dlon,
                nx: grid.nx,
                ny: grid.ny,
            };
            if interp == InterpMode::Bilinear {
                return geom.sample(&grid.values, lat, lon);
            }
            if grid.nx == 0 || grid.ny == 0 || grid.dlat <= 0.0 || grid.dlon <= 0.0 {
                return f32::NAN;
            }
            let fy = (grid.lat_top - lat) / grid.dlat;
            if fy < -0.5 || fy > (grid.ny - 1) as f64 + 0.5 {
                return f32::NAN;
            }
            let y = fy.round().clamp(0.0, (grid.ny - 1) as f64) as usize;
            let delta_lon = (lon - grid.lon_west).rem_euclid(360.0);
            let fx = delta_lon / grid.dlon;
            let x = if geom.is_global_lon() {
                (fx.round() as usize) % grid.nx
            } else if fx < -0.5 || fx > (grid.nx - 1) as f64 + 0.5 {
                return f32::NAN;
            } else {
                fx.round().clamp(0.0, (grid.nx - 1) as f64) as usize
            };
            grid.values[y * grid.nx + x]
        }
        GridValues::O1280Dense(values) => {
            let last = O1280::rows() - 1;
            let east_lon = lon.rem_euclid(360.0);
            let row_sample = |row: usize| {
                let nx = O1280::nx(row) as usize;
                let offset = O1280::row_offset(row) as usize;
                let pos = east_lon * nx as f64 / 360.0;
                if interp == InterpMode::Nearest {
                    let c = (pos.round() as usize) % nx;
                    return values[offset + c];
                }
                let c0 = (pos.floor() as usize) % nx;
                let c1 = (c0 + 1) % nx;
                let frac = pos - pos.floor();
                let a = values[offset + c0];
                let b = values[offset + c1];
                if !a.is_finite() || !b.is_finite() {
                    f32::NAN
                } else {
                    (f64::from(a) + (f64::from(b) - f64::from(a)) * frac) as f32
                }
            };
            let near = O1280::row_near_lat(lat);
            if interp == InterpMode::Nearest
                || lat >= f64::from(O1280::lat_of_row(0))
                || lat <= f64::from(O1280::lat_of_row(last))
            {
                return row_sample(near);
            }
            let y0 = if f64::from(O1280::lat_of_row(near)) >= lat {
                near
            } else {
                near - 1
            };
            let y1 = y0 + 1;
            let lat0 = f64::from(O1280::lat_of_row(y0));
            let lat1 = f64::from(O1280::lat_of_row(y1));
            let ty = (lat0 - lat) / (lat0 - lat1);
            let north = row_sample(y0);
            let south = row_sample(y1);
            if !north.is_finite() || !south.is_finite() {
                f32::NAN
            } else {
                (f64::from(north) + (f64::from(south) - f64::from(north)) * ty) as f32
            }
        }
    }
}

fn main() {
    match run_stdio(EngineBackend::default()) {
        Ok(
            omo_worker::server::WorkerExit::InputClosed | omo_worker::server::WorkerExit::Shutdown,
        ) => {}
        Ok(omo_worker::server::WorkerExit::BootstrapFailed) => std::process::exit(78),
        Err(error) => {
            eprintln!("worker protocol error: {error}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use omo_protocol::state::FailKind;
    use omo_worker::server::WorkerBackend;

    use super::{
        EngineBackend, parse_fault_commit_step, parse_window_utc, regular_grid_from_points,
        snapshot_query_backend_error,
    };

    use omo_engine::snapshot::{SnapshotError, query::SnapshotQueryError};

    fn test_field() -> omo_engine::map::CachedField {
        use omo_engine::map::{CachedField, GridValues, raster::RegularGrid};
        use omo_protocol::map::{FieldStats, MapBbox, SourceLayout};
        CachedField {
            field_id: "field-1".into(),
            entry_id: "fixture".into(),
            reference_time_utc: "2026-01-01T00:00:00Z".into(),
            valid_time_utc: "2026-01-01T00:00:00Z".into(),
            variable: "t2m".into(),
            unit: "K".into(),
            source_layout: SourceLayout::DataSpatial,
            source_object: "fixture-object".into(),
            object_version: None,
            coverage: MapBbox {
                lat_min: -85.0,
                lat_max: 85.0,
                lon_spans: vec![[-180.0, 180.0]],
            },
            values: GridValues::Regular(RegularGrid {
                lat_top: 85.0,
                lon_west: -180.0,
                dlat: 170.0,
                dlon: 360.0,
                nx: 2,
                ny: 2,
                values: vec![1.0, 2.0, 3.0, 4.0],
            }),
            stats: FieldStats {
                valid_count: 4,
                min: 1.0,
                max: 4.0,
                unit: "K".into(),
            },
        }
    }

    #[test]
    fn registered_web_tile_acquire_uses_cached_payload_and_publishes_rgba_block() {
        use omo_protocol::data_source::{
            BlockAcquireResult, DataSourceSpec, TileScheme, ValueDecoderSpec,
        };
        use omo_worker::proxy::{TileCache, TileKey, TileProxy};
        let dir = tempfile::tempdir().unwrap();
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 256, 256);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let pixels = [9u8, 20, 30, 255].repeat(256 * 256);
            writer.write_image_data(&pixels).unwrap();
        }
        let spec = DataSourceSpec::WebTile {
            url_template: "http://127.0.0.1:1/{z}/{x}/{y}.png".into(),
            scheme: TileScheme::Xyz,
            auth_profile: None,
            min_zoom: 0,
            max_zoom: 12,
            decoder: ValueDecoderSpec::LinearRgb {
                weights: [1.0, 0.0, 0.0],
                offset: 0.0,
                no_data_rgb: None,
            },
        };
        let mut backend = EngineBackend::default();
        backend.result_root = dir.path().join("results");
        backend.generation = 4;
        let descriptor = backend.sources.register("web", spec.clone()).unwrap();
        backend.tile_proxy = Some(std::sync::Arc::new(
            TileProxy::open(dir.path(), true, 4096).unwrap(),
        ));
        let mut cache = TileCache::open_with_max_bytes(dir.path(), 4096).unwrap();
        cache
            .put(
                &TileKey {
                    source_hash: descriptor.source_hash,
                    z: 1,
                    x: 0,
                    y: 0,
                },
                "image/png",
                &png_bytes,
                None,
                None,
            )
            .unwrap();
        let request = json!({
            "request_id": 28,
            "source_id": "web",
            "transport": "arena_slice",
            "bbox": {"lat_min": 0.0, "lat_max": 85.0, "lon_spans": [[-180.0, 0.0]]},
            "zoom": 1,
            "tiles": [{"z": 1, "x": 0, "y": 0}]
        });
        let result: BlockAcquireResult =
            serde_json::from_value(backend.block_acquire(&request).unwrap()).unwrap();
        assert_eq!(result.blocks.len(), 1);
        let block = &result.blocks[0];
        assert_eq!(
            block.pixel_format,
            omo_protocol::data_source::BlockPixelFormat::Rgba8Unorm
        );
        assert_eq!(
            block.provenance,
            omo_protocol::map::ValueProvenance::EncodedNumeric
        );
        let reader = omo_engine::block_arena::BlockArenaReader::open(block).unwrap();
        assert_eq!(&reader.bytes()[..4], &[9, 20, 30, 255]);
        assert_eq!(
            backend
                .sources
                .get("web")
                .unwrap()
                .tile_payload(omo_protocol::map::TileCoord { z: 1, x: 0, y: 0 }),
            Some(png_bytes.as_slice())
        );
    }

    #[test]
    fn feature_009_register_compute_validation_and_display_only_export_guard() {
        use omo_protocol::data_source::SourceRegisterResult;
        let mut backend = EngineBackend::default();
        let registration = json!({
            "request_id": 23,
            "source_id": "fixture",
            "spec": {
                "kind": "om_field",
                "entry_id": "fixture-entry",
                "variable": "t2m",
                "run": "latest_complete",
                "valid_time_utc": "2026-01-01T00:00:00Z"
            }
        });
        let registered = backend.source_register(&registration).unwrap();
        let registered: SourceRegisterResult = serde_json::from_value(registered).unwrap();
        assert_eq!(registered.request_id, 23);
        assert_eq!(registered.descriptor.source_id, "fixture");

        let graph = json!({
            "request_id": 230,
            "graph": {
                "output_node": "sample",
                "nodes": [{"kind": "sample", "id": "sample", "source_id": "fixture", "interp": "bilinear"}]
            }
        });
        let validation = backend.compute_validate(&graph).unwrap();
        assert_eq!(validation["request_id"], 230);
        assert_eq!(validation["valid"], true);

        let display = json!({
            "request_id": 24,
            "source_id": "basemap",
            "spec": {
                "kind": "web_tile",
                "url_template": "https://tiles.example/{z}/{x}/{y}.png",
                "scheme": "xyz",
                "auth_profile": null,
                "min_zoom": 0,
                "max_zoom": 12,
                "decoder": {"kind": "display_only"}
            }
        });
        backend.source_register(&display).unwrap();
        let export = json!({
            "request_id": 25,
            "source_id": "basemap",
            "roi_bbox": {"lat_min": 0.0, "lat_max": 1.0, "lon_spans": [[0.0, 1.0]]},
            "zoom": 1,
            "max_rows": 100
        });
        let error = backend.source_export_arrow(&export).unwrap_err();
        assert!(matches!(error.kind, Some(FailKind::InvalidArgument(_))));
    }

    fn test_bootstrap_config(
        data_dir: std::path::PathBuf,
        no_network: bool,
    ) -> super::BootstrapConfig {
        let lock = omo_engine::lock::ArtifactLock::from_json(include_bytes!(
            "../../../artifacts/duckomo.lock.json"
        ))
        .unwrap();
        let entry = lock.entries[0].clone();
        super::BootstrapConfig {
            data_dir: data_dir.clone(),
            ext_cache_dir: data_dir.join("ext"),
            artifact_path: data_dir.join("missing.duckdb_extension"),
            fixture_path: data_dir.join("missing.om"),
            artifact: entry,
            duckice: None,
            platform: omo_engine::config::Platform::LinuxArm64,
            threads: Some(1),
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
    fn bootstrap_no_network_enforces_offline_tile_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let mut backend = EngineBackend::default();
        let config = test_bootstrap_config(dir.path().to_path_buf(), true);
        let mut diagnostics = Vec::new();
        // `open_bootstrapped` fails on the synthetic missing extension path after `tile_proxy` is
        // initialized; verify the configured proxy rejects uncached remote fetches offline.
        let _ = backend.bootstrap(&serde_json::to_value(&config).unwrap(), &mut diagnostics);
        assert!(backend.tile_proxy.is_some());
        let registration = json!({
            "request_id": 51,
            "source_id": "remote-tile",
            "spec": {
                "kind": "web_tile",
                "url_template": "http://127.0.0.1:1/{z}/{x}/{y}.png",
                "scheme": "xyz",
                "auth_profile": null,
                "min_zoom": 0,
                "max_zoom": 2,
                "decoder": {"kind": "display_only"}
            }
        });
        backend.source_register(&registration).unwrap();
        let acquire = json!({
            "request_id": 52,
            "source_id": "remote-tile",
            "transport": "arena_slice",
            "bbox": {"lat_min": 0.0, "lat_max": 10.0, "lon_spans": [[0.0, 10.0]]},
            "zoom": 1,
            "tiles": [{"z": 1, "x": 0, "y": 0}]
        });
        let error = backend.block_acquire(&acquire).unwrap_err();
        assert_eq!(
            error.kind,
            Some(FailKind::Capability("remote data unavailable".into()))
        );
    }

    #[test]
    fn om_field_block_acquire_supports_local_http_transport() {
        use omo_protocol::data_source::{BlockAcquireResult, BlockTransport};
        let dir = tempfile::tempdir().unwrap();
        let mut backend = EngineBackend::default();
        backend.result_root = dir.path().join("results");
        backend.generation = 4;
        let proxy = std::sync::Arc::new(
            omo_worker::proxy::TileProxy::open(dir.path(), true, 1024 * 1024).unwrap(),
        );
        let (server, handle) = omo_worker::local_http::LocalHttpServer::bind(proxy).unwrap();
        backend.local_http = Some(server);
        backend.local_http_handle = Some(handle);
        backend.fields.insert(test_field());
        let acquire = json!({
            "request_id": 61,
            "source_id": "field-1",
            "transport": "local_http",
            "bbox": {"lat_min": 0.0, "lat_max": 10.0, "lon_spans": [[0.0, 10.0]]},
            "zoom": 1,
            "tiles": [{"z": 1, "x": 0, "y": 0}]
        });
        let result: BlockAcquireResult =
            serde_json::from_value(backend.block_acquire(&acquire).unwrap()).unwrap();
        assert_eq!(result.request_id, 61);
        assert_eq!(result.blocks.len(), 1);
        assert!(matches!(
            result.blocks[0].transport,
            BlockTransport::LocalHttp { .. }
        ));
    }

    #[test]
    fn source_export_arrow_counts_rejected_isolated_px_and_writes_arrow_file() {
        use omo_protocol::data_source::{
            ColorMetric, DataSourceSpec, PaletteStop, SourceExportArrowResult, TileScheme,
            ValueDecoderSpec,
        };
        let dir = tempfile::tempdir().unwrap();
        let proxy = std::sync::Arc::new(
            omo_worker::proxy::TileProxy::open(dir.path(), true, 4 * 1024 * 1024).unwrap(),
        );
        let spec = DataSourceSpec::WebTile {
            url_template: "https://tiles.example/{z}/{x}/{y}.png".into(),
            scheme: TileScheme::Xyz,
            auth_profile: None,
            min_zoom: 0,
            max_zoom: 2,
            decoder: ValueDecoderSpec::PaletteLut {
                stops: vec![
                    PaletteStop {
                        rgb: [0, 0, 0],
                        value: 0.0,
                    },
                    PaletteStop {
                        rgb: [255, 0, 0],
                        value: 10.0,
                    },
                ],
                metric: ColorMetric::RgbEuclidean,
                max_dist: 1.0,
                reject_isolated_px: true,
            },
        };
        let source_hash = spec.source_hash().unwrap();
        // Build a 256x256 tile: all off-palette green except one isolated red pixel at (128, 128).
        let mut img = image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 255, 0, 255]));
        img.put_pixel(128, 128, image::Rgba([255, 0, 0, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut cache =
            omo_worker::proxy::TileCache::open_with_max_bytes(dir.path(), 4 * 1024 * 1024).unwrap();
        cache
            .put(
                &omo_worker::proxy::TileKey {
                    source_hash,
                    z: 0,
                    x: 0,
                    y: 0,
                },
                "image/png",
                &png,
                None,
                None,
            )
            .unwrap();
        drop(cache);

        let mut backend = EngineBackend::default();
        backend.bootstrap_config = Some(test_bootstrap_config(dir.path().to_path_buf(), true));
        backend.result_root = dir.path().join("results");
        backend.generation = 2;
        backend.tile_proxy = Some(proxy);
        backend.sources.register("palette-src", spec).unwrap();

        let export = json!({
            "request_id": 77,
            "source_id": "palette-src",
            "roi_bbox": {"lat_min": -85.0, "lat_max": 85.0, "lon_spans": [[-180.0, 180.0]]},
            "zoom": 0,
            "max_rows": 70000
        });
        let result: SourceExportArrowResult =
            serde_json::from_value(backend.source_export_arrow(&export).unwrap()).unwrap();
        assert_eq!(result.request_id, 77);
        assert_eq!(result.decode_stats.rejected_isolated_px, 1);
        assert!(result.decode_stats.rejected_dist_px > 0);
        assert_eq!(result.decode_stats.valid_px, 0);
        assert!(result.result_ref.path.exists());
    }

    #[test]
    fn inference_tensor_frames_replace_the_visible_block_without_rgba_files() {
        use omo_protocol::data_source::{DataSourceSpec, InferenceTensorPublishResult};
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("frame.f32");
        std::fs::write(
            &payload,
            [1.0f32, 2.0, f32::NAN, 4.0]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let mut backend = EngineBackend::default();
        backend.result_root = dir.path().join("results");
        backend.generation = 3;
        backend
            .sources
            .register(
                "model",
                DataSourceSpec::InferenceTensor {
                    model_id: "m".into(),
                    run_id: "r".into(),
                    output_name: "o".into(),
                },
            )
            .unwrap();
        let request = json!({
            "request_id": 41,
            "source_id": "model",
            "frame_revision": 7,
            "payload_path": payload,
            "width": 2,
            "height": 2,
            "bbox": {"lat_min": 0.0, "lat_max": 1.0, "lon_spans": [[0.0, 1.0]]},
            "little_endian_f32": true
        });
        let result: InferenceTensorPublishResult = serde_json::from_value(
            EngineBackend::publish_inference_frame(&mut backend, &request).unwrap(),
        )
        .unwrap();
        assert_eq!(result.frame_revision, 7);
        assert_eq!(backend.sources.get("model").unwrap().blocks().len(), 1);
        assert!(dir.path().join("results/g3/blocks.arena").exists());
        assert!(!dir.path().join("results/g3/model-frame-7.rgba").exists());
    }

    #[test]
    fn export_compute_graph_evaluates_numeric_sources_before_composition() {
        use omo_protocol::compute::{BinaryOp, ComputeGraph, ComputeNode, InterpMode};
        use omo_protocol::data_source::DataSourceSpec;
        let mut backend = EngineBackend::default();
        let mut first = test_field();
        first.field_id = "field-1".into();
        let mut second = test_field();
        second.field_id = "field-2".into();
        second.values.as_mut_slice().fill(10.0);
        backend.fields.insert(first);
        backend.fields.insert(second);
        for id in ["field-1", "field-2"] {
            backend
                .sources
                .register(
                    id,
                    DataSourceSpec::OmField {
                        entry_id: id.into(),
                        variable: "t2m".into(),
                        run: omo_protocol::map::MapRunSelector::LatestComplete,
                        valid_time_utc: "2026-01-01T00:00:00Z".into(),
                    },
                )
                .unwrap();
        }
        let graph = ComputeGraph {
            output_node: "sum".into(),
            nodes: vec![
                ComputeNode::Sample {
                    id: "left".into(),
                    source_id: "field-1".into(),
                    interp: InterpMode::Nearest,
                },
                ComputeNode::Sample {
                    id: "right".into(),
                    source_id: "field-2".into(),
                    interp: InterpMode::Nearest,
                },
                ComputeNode::Binary {
                    id: "sum".into(),
                    func: BinaryOp::Add,
                    lhs: "left".into(),
                    rhs: "right".into(),
                },
            ],
        };
        let (output, sources) = backend.evaluate_export_graph(&graph, "field-1").unwrap();
        assert_eq!(output.values.as_slice(), &[11.0, 12.0, 13.0, 14.0]);
        assert_eq!(output.stats.valid_count, 4);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0]["content_sha256s"].as_array().unwrap().len(), 1);
        assert_eq!(sources[0]["decode_stats"]["total_px"], 4);
    }

    #[test]
    fn export_compute_graph_resamples_cross_grid_and_inference_tensor_sources() {
        use omo_engine::map::{GridValues, raster::RegularGrid};
        use omo_protocol::compute::{BinaryOp, ComputeGraph, ComputeNode, InterpMode};
        use omo_protocol::data_source::DataSourceSpec;
        let dir = tempfile::tempdir().unwrap();
        let mut backend = EngineBackend::default();
        backend.result_root = dir.path().join("results");
        backend.generation = 5;

        let mut base = test_field();
        base.field_id = "base".into();
        base.values = GridValues::Regular(RegularGrid {
            lat_top: 10.0,
            lon_west: 100.0,
            dlat: 10.0,
            dlon: 10.0,
            nx: 2,
            ny: 2,
            values: vec![1.0, 2.0, 3.0, 4.0],
        });
        base.coverage = omo_protocol::map::MapBbox {
            lat_min: 0.0,
            lat_max: 10.0,
            lon_spans: vec![[100.0, 110.0]],
        };
        backend.fields.insert(base);

        let mut other = test_field();
        other.field_id = "coarse".into();
        other.values = GridValues::Regular(RegularGrid {
            lat_top: 10.0,
            lon_west: 100.0,
            dlat: 10.0,
            dlon: 10.0,
            nx: 3,
            ny: 3,
            values: vec![10.0; 9],
        });
        other.coverage = omo_protocol::map::MapBbox {
            lat_min: -10.0,
            lat_max: 10.0,
            lon_spans: vec![[100.0, 120.0]],
        };
        backend.fields.insert(other);
        backend
            .sources
            .register(
                "base",
                DataSourceSpec::OmField {
                    entry_id: "base".into(),
                    variable: "t2m".into(),
                    run: omo_protocol::map::MapRunSelector::LatestComplete,
                    valid_time_utc: "2026-01-01T00:00:00Z".into(),
                },
            )
            .unwrap();
        backend
            .sources
            .register(
                "coarse",
                DataSourceSpec::OmField {
                    entry_id: "coarse".into(),
                    variable: "t2m".into(),
                    run: omo_protocol::map::MapRunSelector::LatestComplete,
                    valid_time_utc: "2026-01-01T00:00:00Z".into(),
                },
            )
            .unwrap();
        backend
            .sources
            .register(
                "model",
                DataSourceSpec::InferenceTensor {
                    model_id: "m".into(),
                    run_id: "r".into(),
                    output_name: "delta".into(),
                },
            )
            .unwrap();
        let payload = dir.path().join("delta.f32");
        std::fs::write(
            &payload,
            [2.0f32; 4]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        EngineBackend::publish_inference_frame(
            &mut backend,
            &json!({
                "request_id": 9,
                "source_id": "model",
                "frame_revision": 1,
                "payload_path": payload,
                "width": 2,
                "height": 2,
                "bbox": {"lat_min": 0.0, "lat_max": 10.0, "lon_spans": [[100.0, 110.0]]},
                "little_endian_f32": true
            }),
        )
        .unwrap();

        let graph = ComputeGraph {
            output_node: "total".into(),
            nodes: vec![
                ComputeNode::Sample {
                    id: "b".into(),
                    source_id: "base".into(),
                    interp: InterpMode::Nearest,
                },
                ComputeNode::Sample {
                    id: "c".into(),
                    source_id: "coarse".into(),
                    interp: InterpMode::Bilinear,
                },
                ComputeNode::Sample {
                    id: "m".into(),
                    source_id: "model".into(),
                    interp: InterpMode::Bilinear,
                },
                ComputeNode::Binary {
                    id: "bc".into(),
                    func: BinaryOp::Add,
                    lhs: "b".into(),
                    rhs: "c".into(),
                },
                ComputeNode::Binary {
                    id: "total".into(),
                    func: BinaryOp::Add,
                    lhs: "bc".into(),
                    rhs: "m".into(),
                },
            ],
        };
        let (output, sources) = backend.evaluate_export_graph(&graph, "base").unwrap();
        assert_eq!(output.values.as_slice(), &[13.0, 14.0, 15.0, 16.0]);
        assert_eq!(sources.len(), 3);
        assert!(sources.iter().any(|s| s["kind"] == "inference_tensor"
            && s["content_sha256s"].as_array().unwrap().len() == 1
            && s["decode_stats"]["valid_px"] == 4));
    }

    #[test]
    fn snapshot_grid_points_build_a_regular_sampling_grid() {
        let grid = regular_grid_from_points(vec![
            (100.0, 40.0, 1.0),
            (101.0, 40.0, 2.0),
            (100.0, 39.0, 3.0),
            (101.0, 39.0, 4.0),
        ])
        .unwrap();
        assert_eq!(grid.lat_top, 40.0);
        assert_eq!(grid.lon_west, 100.0);
        assert_eq!(grid.dlat, 1.0);
        assert_eq!(grid.dlon, 1.0);
        assert_eq!(grid.nx, 2);
        assert_eq!(grid.ny, 2);
        assert_eq!(grid.values, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn map_render_tiles_returns_arena_blocks_and_writes_no_rgba_tiles() {
        use omo_protocol::map::RenderTilesResult;
        let dir = tempfile::tempdir().unwrap();
        let mut backend = EngineBackend::default();
        backend.result_root = dir.path().join("results");
        backend.generation = 9;
        backend.fields.insert(test_field());
        let body = json!({
            "request_id": 17,
            "result_id": "tiles-1",
            "field_id": "field-1",
            "revision": 1,
            "color_scale": {"palette": "viridis", "min": 1.0, "max": 4.0},
            "layers": [{"layer_id": "forecast", "kind": "forecast_field", "path": null}],
            "tiles": [{"z": 1, "x": 0, "y": 0}]
        });
        let value = backend.map_render_tiles(&body).unwrap();
        let result: RenderTilesResult = serde_json::from_value(value).unwrap();
        let tile = &result.tiles[0];
        assert!(tile.rgba_path.is_empty());
        let block = tile.block_ref.as_ref().unwrap();
        assert!(matches!(
            block.transport,
            omo_protocol::data_source::BlockTransport::ArenaSlice { .. }
        ));
        let reader = omo_engine::block_arena::BlockArenaReader::open(block).unwrap();
        assert_eq!(reader.bytes().len(), 256 * 256 * 4);
        let generation = dir.path().join("results/g9");
        let files = std::fs::read_dir(generation)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(files, ["blocks.arena"]);
    }

    #[test]
    fn commit_fault_injection_is_only_accepted_by_gated_worker_builds() {
        for (input, _expected) in [
            ("step1", omo_engine::export::ExportStep::OldSidecarMoved),
            ("step2", omo_engine::export::ExportStep::DataMoved),
            ("step3", omo_engine::export::ExportStep::SidecarMoved),
            ("data_moved", omo_engine::export::ExportStep::DataMoved),
        ] {
            let result = parse_fault_commit_step(Some(input));
            #[cfg(feature = "test-fault-injection")]
            assert_eq!(result.unwrap(), Some(_expected));
            #[cfg(not(feature = "test-fault-injection"))]
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("disabled outside the gated test harness")
            );
        }
    }

    #[test]
    fn snapshot_query_error_mapping_preserves_not_found_corrupt_and_query_kinds() {
        let not_found = snapshot_query_backend_error(SnapshotQueryError::Store(
            SnapshotError::NotFound("snap-missing".into()),
        ));
        assert!(matches!(
            not_found.kind,
            Some(FailKind::SnapshotNotFound(_))
        ));

        let corrupt =
            snapshot_query_backend_error(SnapshotQueryError::Store(SnapshotError::Corrupt {
                snapshot_id: "snap-bad".into(),
                detail: "digest mismatch".into(),
            }));
        assert!(matches!(corrupt.kind, Some(FailKind::SnapshotCorrupt(_))));

        let unknown_col =
            snapshot_query_backend_error(SnapshotQueryError::UnknownColumn("nonexistent".into()));
        assert!(matches!(unknown_col.kind, Some(FailKind::Query(_))));
    }

    #[test]
    fn parse_window_utc_accepts_unix_seconds_and_rfc3339() {
        assert_eq!(parse_window_utc(&json!([0, 7_200])).unwrap(), (0, 7_200));
        assert_eq!(
            parse_window_utc(&json!(["1970-01-01T00:00:00Z", "1970-01-01T02:00:00Z"])).unwrap(),
            (0, 7_200)
        );
        assert_eq!(
            parse_window_utc(&json!(["2024-02-29T23:59:59Z", "2024-03-01T00:00:00Z"])).unwrap(),
            (1_709_251_199, 1_709_251_200)
        );
        assert!(parse_window_utc(&json!([7_200, 0])).is_err());
        assert!(
            parse_window_utc(&json!([
                "2024-02-29T00:00:00+08:00",
                "2024-03-01T00:00:00Z"
            ]))
            .is_err()
        );
    }

    #[test]
    fn zarr_chunk_source_register_validates_icechunk_selector_and_compute_graph() {
        let mut backend = EngineBackend::default();
        let valid_resp = backend
            .source_register(&json!({
                "request_id": 41,
                "source_id": "gfs_t2m",
                "spec": {
                    "kind": "zarr_chunk",
                    "store_url": "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk",
                    "variable": "temperature_2m",
                    "selector": {
                        "init_time_utc": "2025-01-01T00:00:00Z",
                        "lead_hours": 0,
                        "snapshot_id": "74SR2FAATS3DC9PB21Q0"
                    }
                }
            }))
            .unwrap();
        assert_eq!(valid_resp["descriptor"]["provenance"], "native_numeric");
        assert_eq!(valid_resp["descriptor"]["supports_numeric_compute"], true);

        // Reject missing init_time_utc.
        let bad_selector = backend
            .source_register(&json!({
                "request_id": 42,
                "source_id": "gfs_bad",
                "spec": {
                    "kind": "zarr_chunk",
                    "store_url": "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk",
                    "variable": "temperature_2m",
                    "selector": {"lead_hours": 0}
                }
            }))
            .unwrap_err();
        assert!(matches!(bad_selector.kind, Some(FailKind::InvalidArgument(_))));

        // Reject embedded credentials in store_url.
        let bad_url = backend
            .source_register(&json!({
                "request_id": 43,
                "source_id": "gfs_creds",
                "spec": {
                    "kind": "zarr_chunk",
                    "store_url": "https://user:secret@example.test/repo.icechunk",
                    "variable": "temperature_2m",
                    "selector": {"init_time_utc": "2025-01-01T00:00:00Z", "lead_hours": 0}
                }
            }))
            .unwrap_err();
        assert!(matches!(bad_url.kind, Some(FailKind::InvalidArgument(_))));

        // Compute graph validation accepts registered ZarrChunk as NativeNumeric.
        let validated = backend
            .compute_validate(&json!({
                "request_id": 44,
                "graph": {
                    "output_node": "s",
                    "nodes": [
                        {"kind": "sample", "id": "s", "source_id": "gfs_t2m", "interp": "bilinear"}
                    ]
                }
            }))
            .unwrap();
        assert_eq!(validated["valid"], true);
        assert_eq!(validated["output_provenance"], "native_numeric");

        // Icechunk cached fields in evaluate_export_graph report kind "zarr_chunk" and snapshot_id.
        let mut ice_field = test_field();
        ice_field.field_id = "ice-base".into();
        ice_field.source_layout = omo_protocol::map::SourceLayout::Icechunk;
        ice_field.source_object =
            "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk".into();
        ice_field.object_version = Some("74SR2FAATS3DC9PB21Q0".into());
        backend.fields.insert(ice_field);
        backend
            .source_register(&json!({
                "request_id": 45,
                "source_id": "ice-base",
                "spec": {
                    "kind": "zarr_chunk",
                    "store_url": "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk",
                    "variable": "temperature_2m",
                    "selector": {"init_time_utc": "2025-01-01T00:00:00Z", "lead_hours": 0}
                }
            }))
            .unwrap();
        let graph: omo_protocol::compute::ComputeGraph = serde_json::from_value(json!({
            "output_node": "s",
            "nodes": [
                {"kind": "sample", "id": "s", "source_id": "ice-base", "interp": "nearest"}
            ]
        }))
        .unwrap();
        let (out, meta) = backend.evaluate_export_graph(&graph, "ice-base").unwrap();
        assert_eq!(out.values.as_slice(), &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(meta[0]["kind"], "zarr_chunk");
        assert_eq!(
            meta[0]["source_object"],
            "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk"
        );
        assert_eq!(meta[0]["object_version"], "74SR2FAATS3DC9PB21Q0");
        assert_eq!(meta[0]["snapshot_id"], "74SR2FAATS3DC9PB21Q0");
    }
}
