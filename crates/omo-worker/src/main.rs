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
        CatalogCheckRequest, CatalogCheckResult, ResolveRunRequest, ResolveRunResult, RunSelector,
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

#[derive(Clone)]
struct QueryInfo {
    sql: String,
    rows: u64,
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
    pmtiles: HashMap<String, CachedPmtiles>,
}

/// An open `.pmtiles` archive keyed by path; reopened when the file changes on disk.
struct CachedPmtiles {
    len: u64,
    modified: Option<std::time::SystemTime>,
    layer: std::sync::Arc<omo_engine::map::pmtiles_layer::PmtilesLayer>,
}

impl EngineBackend {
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

    /// `export` with a `map_export` snapshot: render the composite PNG synchronously from the
    /// worker-resident field and mounted archives, then publish it with its `/3` sidecar.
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
        let field = match field_id.as_deref() {
            Some(id) => self.fields.get(id),
            None => None,
        };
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
        let engine = serde_json::json!({
            "duckdb_version": report.duckdb_version,
            "duckomo_version": report.duckomo_version,
            "channel": report.channel.as_str(),
        });
        let exported_at = omo_protocol::utc::now_utc_rfc3339();
        let stage_reporter = self.stage_reporter.clone();
        let sha256 = omo_engine::export::export_map_png(
            &target,
            &composed.png,
            |sha| {
                compose_export::build_sidecar(
                    &req,
                    &composed,
                    sha,
                    &file_name,
                    engine,
                    &exported_at,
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
}

impl WorkerBackend for EngineBackend {
    fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    fn set_stage_reporter(&mut self, reporter: Option<StageReporter>) {
        self.stage_reporter = reporter;
    }

    fn bootstrap(&mut self, config: &Value, diagnostics: &mut dyn Write) -> Result<Value, String> {
        let config: BootstrapConfig =
            serde_json::from_value(config.clone()).map_err(|e| e.to_string())?;
        self.archive_catalog = Some(load_archive_catalog()?);
        self.result_root = config.data_dir.join("results");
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
        let readiness = check_readiness(conn, &req.entry);
        let result = CatalogCheckResult {
            entry_id: req.entry.id,
            readiness,
        };
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    fn resolve_run(&mut self, body: &Value) -> Result<Value, BackendError> {
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        if !conn.capabilities().remote {
            return Err(BackendError::typed(
                FailKind::Capability("capability `remote` is unavailable".into()),
                "capability `remote` is unavailable",
            ));
        }
        let req: ResolveRunRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        let source = ConnMetaSource {
            conn,
            entry: &req.entry,
        };
        let selector = match &req.run {
            RunSelector::LatestComplete(_) => RunRef::LatestComplete,
            RunSelector::Explicit { reference_time_utc } => {
                RunRef::Explicit(reference_time_utc.clone())
            }
        };
        let run = resolve(&req.entry, &source, selector).map_err(map_run_error)?;
        serde_json::to_value(ResolveRunResult { run }).map_err(|e| e.to_string().into())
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
        use omo_engine::map::raster::{ColorLut, render_tile};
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
        let lut = ColorLut::new(&req.color_scale.palette).map_err(|e| e.to_string())?;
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
                    let sampler = field.values.sampler();
                    for tile in &req.tiles {
                        self.series_cancel.check().map_err(map_series_error)?;
                        let (pixels, empty) = render_tile(
                            &sampler,
                            &lut,
                            req.color_scale.min,
                            req.color_scale.max,
                            tile.z,
                            tile.x,
                            tile.y,
                        );
                        let rgba_path = if empty {
                            String::new()
                        } else {
                            let path = dir.join(format!(
                                "tile_{}_{}_{}_{}_{}.rgba",
                                req.revision,
                                sanitize_layer_id(&layer.layer_id),
                                tile.z,
                                tile.x,
                                tile.y
                            ));
                            write_atomic(&path, &pixels).map_err(|e| e.to_string())?;
                            path.to_string_lossy().into_owned()
                        };
                        tiles.push(RenderedTile {
                            layer_id: layer.layer_id.clone(),
                            z: tile.z,
                            x: tile.x,
                            y: tile.y,
                            width: omo_protocol::map::MAP_TILE_SIZE,
                            height: omo_protocol::map::MAP_TILE_SIZE,
                            rgba_path,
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
                        let rgba_path = match &pixels {
                            Some(pixels) => {
                                let path = dir.join(format!(
                                    "tile_{}_{}_{}_{}_{}.rgba",
                                    req.revision,
                                    sanitize_layer_id(&layer.layer_id),
                                    tile.z,
                                    tile.x,
                                    tile.y
                                ));
                                write_atomic(&path, pixels).map_err(|e| e.to_string())?;
                                path.to_string_lossy().into_owned()
                            }
                            None => String::new(),
                        };
                        tiles.push(RenderedTile {
                            layer_id: layer.layer_id.clone(),
                            z: tile.z,
                            x: tile.x,
                            y: tile.y,
                            width: omo_protocol::map::MAP_TILE_SIZE,
                            height: omo_protocol::map::MAP_TILE_SIZE,
                            rgba_path,
                            empty: pixels.is_none(),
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

/// Layer ids become part of a file name: keep `[A-Za-z0-9_-]`, replace everything else.
fn sanitize_layer_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Write `bytes` to `path` via a sibling temp file and rename so readers never see a partial tile.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("rgba.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn map_fetch_error(error: omo_engine::map::fetch::FetchError) -> BackendError {
    use omo_engine::map::fetch::FetchError;
    match error {
        FetchError::ValidTimeUnavailable(ref msg) => {
            BackendError::typed(FailKind::ValidTimeUnavailable, msg.clone())
        }
        FetchError::SourceChanged(ref msg) => {
            BackendError::typed(FailKind::SourceChanged, msg.clone())
        }
        FetchError::GridMismatch(ref msg) => {
            BackendError::typed(FailKind::GridMismatch, msg.clone())
        }
        other => BackendError::new(other.to_string()),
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

    use super::{parse_fault_commit_step, parse_window_utc, snapshot_query_backend_error};
    use omo_engine::snapshot::{SnapshotError, query::SnapshotQueryError};
    use omo_protocol::state::FailKind;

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
}
