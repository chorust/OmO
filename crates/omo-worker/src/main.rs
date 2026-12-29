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

fn test_export_fault_step() -> Result<Option<omo_engine::export::ExportStep>, BackendError> {
    #[cfg(feature = "test-fault-injection")]
    {
        return parse_fault_commit_step(
            std::env::var("OMO_TEST_EXPORT_FAULT_STEP").ok().as_deref(),
        );
    }
    #[cfg(not(feature = "test-fault-injection"))]
    {
        Ok(None)
    }
}

fn terminate_after_export_step(
    selected: Option<omo_engine::export::ExportStep>,
    completed: omo_engine::export::ExportStep,
) {
    #[cfg(feature = "test-fault-injection")]
    if selected == Some(completed) {
        std::process::abort();
    }
    #[cfg(not(feature = "test-fault-injection"))]
    let _ = (selected, completed);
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

fn zarr_backend_error(error: omo_worker::zarr::service::ZarrServiceError) -> BackendError {
    use omo_worker::zarr::{auth::AuthError, service::ZarrServiceError, store::StoreError};

    let code = error.code();
    let kind = match error {
        ZarrServiceError::RemoteUnavailable
        | ZarrServiceError::Store(
            StoreError::OfflineUnavailable | StoreError::NetworkUnreachable,
        ) => FailKind::Capability("remote_unavailable".into()),
        ZarrServiceError::Authentication(AuthError::CredentialsUnavailable) => {
            FailKind::Capability("login_required".into())
        }
        ZarrServiceError::Authentication(AuthError::IdentityUnverified)
        | ZarrServiceError::Store(StoreError::UnverifiedIdentity) => {
            FailKind::Capability("identity_unverified".into())
        }
        ZarrServiceError::Authentication(AuthError::AccessDenied)
        | ZarrServiceError::Store(StoreError::AccessDenied) => {
            FailKind::Capability("access_denied".into())
        }
        ZarrServiceError::Authentication(AuthError::RequestFailed)
        | ZarrServiceError::Store(StoreError::Unauthorized) => {
            FailKind::Capability("reauth_required".into())
        }
        ZarrServiceError::Store(StoreError::Timeout) => FailKind::Timeout,
        ZarrServiceError::Store(StoreError::Cancelled) => {
            FailKind::Cancelled(omo_protocol::state::CancelLevel::Interrupt)
        }
        ZarrServiceError::Store(StoreError::RetryExhausted) => {
            FailKind::Query("retry_exhausted".into())
        }
        ZarrServiceError::Store(StoreError::ChecksumMismatch | StoreError::InvalidResponse) => {
            FailKind::Query("corrupt_range".into())
        }
        ZarrServiceError::Store(
            StoreError::NotFound | StoreError::PreconditionFailed | StoreError::InvalidVersion,
        )
        | ZarrServiceError::StaleReference
        | ZarrServiceError::InvalidManifest => FailKind::SourceChanged,
        ZarrServiceError::InvalidSelection
        | ZarrServiceError::Store(StoreError::UnsafeKey | StoreError::InvalidRange) => {
            FailKind::InvalidArgument(format!("Zarr request: {code}"))
        }
        ZarrServiceError::RegistryFull => {
            FailKind::BudgetExceeded("Zarr run reference registry is full".into())
        }
        ZarrServiceError::Store(_) => {
            FailKind::Query("Zarr source integrity or storage request failed".into())
        }
    };
    BackendError::typed(kind, code)
}

enum ZarrOperationError {
    Store(omo_worker::zarr::store::StoreError),
    Backend(BackendError),
}
impl ZarrOperationError {
    fn into_backend(self) -> BackendError {
        match self {
            Self::Store(error) => {
                zarr_backend_error(omo_worker::zarr::service::ZarrServiceError::Store(error))
            }
            Self::Backend(error) => error,
        }
    }
}

fn zarr_catalog_operation_error(
    error: omo_worker::zarr::remote_catalog::RemoteCatalogError,
) -> ZarrOperationError {
    use omo_worker::zarr::remote_catalog::RemoteCatalogError;

    match error {
        RemoteCatalogError::Store(error) => ZarrOperationError::Store(error),
        RemoteCatalogError::Limit => ZarrOperationError::Backend(BackendError::typed(
            FailKind::BudgetExceeded("Zarr metadata or coordinate limit exceeded".into()),
            "Zarr metadata or coordinate limit exceeded",
        )),
        RemoteCatalogError::Corrupt
        | RemoteCatalogError::Decode
        | RemoteCatalogError::Invalid(_) => ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("Zarr catalog metadata is corrupt or unsupported".into()),
            "Zarr catalog metadata is corrupt or unsupported",
        )),
    }
}

fn zarr_reader_operation_error(error: omo_worker::zarr::reader::ReaderError) -> ZarrOperationError {
    use omo_worker::zarr::reader::ReaderError;

    match error {
        ReaderError::Store(error) => ZarrOperationError::Store(error),
        ReaderError::BudgetExceeded => ZarrOperationError::Backend(BackendError::typed(
            FailKind::BudgetExceeded("Zarr decode working set exceeded".into()),
            "Zarr decode working set exceeded",
        )),
        ReaderError::SourceChanged => ZarrOperationError::Backend(BackendError::typed(
            FailKind::SourceChanged,
            "Zarr source object changed during the request",
        )),
        ReaderError::CorruptRange => ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("corrupt_range".into()),
            "corrupt_range",
        )),
        ReaderError::Decode => ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("decode_error".into()),
            "decode_error",
        )),
        ReaderError::InvalidMetadata => ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("Zarr array metadata is invalid".into()),
            "Zarr array metadata is invalid",
        )),
    }
}

fn zarr_plan_operation_error(error: omo_worker::zarr::planner::PlanError) -> BackendError {
    use omo_worker::zarr::planner::PlanError;

    match error {
        PlanError::BudgetExceeded | PlanError::Overflow => BackendError::typed(
            FailKind::BudgetExceeded(
                "Zarr station selection exceeds the working-set budget".into(),
            ),
            "Zarr station selection exceeds the working-set budget",
        ),
        PlanError::InvalidMetadata => BackendError::typed(
            FailKind::Query("Zarr array layout is invalid".into()),
            "Zarr array layout is invalid",
        ),
    }
}

fn zarr_resolve_backend_error(error: omo_worker::zarr::run::ResolveError) -> BackendError {
    use omo_worker::zarr::run::{EvidenceFailure, ResolveError};

    match error {
        ResolveError::InvalidSelection | ResolveError::MetricUnavailable => BackendError::typed(
            FailKind::InvalidArgument("Zarr run selection is invalid".into()),
            "Zarr run selection is invalid",
        ),
        ResolveError::ExplicitRunNotFound => {
            BackendError::typed(FailKind::NoCompleteRun, "requested Zarr run was not found")
        }
        ResolveError::RunIncomplete => {
            BackendError::typed(FailKind::RunIncomplete, "requested Zarr run is incomplete")
        }
        ResolveError::NoCompleteRun => BackendError::typed(
            FailKind::NoCompleteRun,
            "no complete Zarr run covers the request",
        ),
        ResolveError::Evidence(EvidenceFailure::VersionChanged) => BackendError::typed(
            FailKind::SourceChanged,
            "Zarr source object changed during run resolution",
        ),
        ResolveError::Evidence(EvidenceFailure::Transport | EvidenceFailure::Corrupt) => {
            BackendError::typed(
                FailKind::Query("Zarr target coverage could not be verified".into()),
                "Zarr target coverage could not be verified",
            )
        }
    }
}

fn zarr_valid_time(reference_time_utc: &str, lead_h: u32) -> Result<String, BackendError> {
    let reference = omo_protocol::utc::parse_utc_rfc3339(reference_time_utc).ok_or_else(|| {
        BackendError::typed(
            FailKind::Query("invalid Zarr run time".into()),
            "invalid Zarr run time",
        )
    })?;
    let seconds = i64::from(lead_h)
        .checked_mul(3600)
        .and_then(|delta| reference.checked_add(delta))
        .ok_or_else(|| {
            BackendError::typed(
                FailKind::BudgetExceeded("Zarr valid-time overflow".into()),
                "Zarr valid-time overflow",
            )
        })?;
    Ok(omo_protocol::utc::format_utc_rfc3339(seconds))
}

fn zarr_forecast_run(
    candidate: &omo_worker::zarr::catalog::CandidateRun,
    root_generation: Option<String>,
) -> Result<omo_protocol::series::ForecastRun, BackendError> {
    let cycle = candidate
        .reference_time_utc
        .get(11..13)
        .filter(|hour| hour.parse::<u8>().is_ok_and(|hour| hour < 24))
        .ok_or_else(|| {
            BackendError::typed(
                FailKind::Query("invalid Zarr cycle time".into()),
                "invalid Zarr cycle time",
            )
        })?
        .to_owned();
    let valid_times = candidate
        .lead_hours
        .iter()
        .map(|lead| zarr_valid_time(&candidate.reference_time_utc, *lead))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(omo_protocol::series::ForecastRun {
        reference_time_utc: candidate.reference_time_utc.clone(),
        cycle,
        horizon_h: candidate.max_lead_hours,
        valid_times,
        object_url: omo_protocol::zarr::ZARR_STATISTICS_ROOT.to_owned(),
        meta_etag: root_generation,
    })
}

fn zarr_metric_units(
    group: &omo_worker::zarr::catalog::GroupMetadata,
    metrics: &[omo_protocol::zarr::ZarrMetric],
) -> Result<Vec<omo_protocol::series::ZarrMetricUnit>, BackendError> {
    metrics
        .iter()
        .map(|metric| {
            let unit = group
                .arrays
                .iter()
                .find(|array| array.name == metric.array_name)
                .and_then(|array| array.units.as_deref())
                .filter(|unit| !unit.trim().is_empty())
                .ok_or_else(|| {
                    BackendError::typed(
                        FailKind::Query("selected Zarr metric has no source unit".into()),
                        "selected Zarr metric has no source unit",
                    )
                })?
                .to_owned();
            Ok(omo_protocol::series::ZarrMetricUnit {
                array_name: metric.array_name.clone(),
                source_unit: unit.clone(),
                display_unit: unit,
                conversion: None,
            })
        })
        .collect()
}

fn zarr_metric_layouts(
    loaded: &omo_worker::zarr::remote_catalog::LoadedGroup<omo_worker::zarr::store::GcsStore>,
    metrics: &[omo_protocol::zarr::ZarrMetric],
    init_index: u64,
) -> Result<Vec<omo_worker::zarr::planner::MetricArray>, BackendError> {
    metrics
        .iter()
        .map(|metric| {
            let array = loaded.arrays.get(&metric.array_name).ok_or_else(|| {
                BackendError::typed(
                    FailKind::Query("selected Zarr array is not decodable".into()),
                    "selected Zarr array is not decodable",
                )
            })?;
            let axis = |name: &str| {
                array
                    .dimensions
                    .iter()
                    .position(|dimension| dimension == name)
                    .ok_or_else(|| {
                        BackendError::typed(
                            FailKind::Query("selected Zarr array dimensions are invalid".into()),
                            "selected Zarr array dimensions are invalid",
                        )
                    })
            };
            if init_index >= array.shape[axis("init_time")?] {
                return Err(BackendError::typed(
                    FailKind::Query("Zarr run index is outside the array".into()),
                    "Zarr run index is outside the array",
                ));
            }
            Ok(omo_worker::zarr::planner::MetricArray(
                omo_worker::zarr::planner::ArrayLayout {
                    array_name: metric.array_name.clone(),
                    shape: array.shape.clone(),
                    shard_shape: array.shard_shape.clone(),
                    inner_shape: array.inner_shape.clone(),
                    init_axis: axis("init_time")?,
                    lead_axis: axis("lead_time")?,
                    latitude_axis: axis("lat")?,
                    longitude_axis: axis("lon")?,
                    init_index,
                    element_bytes: array.element_bytes,
                },
            ))
        })
        .collect()
}

fn zarr_match_report(
    matches: &[omo_worker::zarr::stations::StationMatch],
    longitude_count: usize,
) -> Result<Vec<plan_g::StationMatch>, BackendError> {
    use omo_worker::zarr::stations::{StationMatchResult, UnmatchedReason};

    matches
        .iter()
        .map(|station| match &station.result {
            StationMatchResult::Matched {
                latitude_index,
                longitude_index,
                grid_latitude,
                grid_longitude,
                distance_m,
            } => {
                let flat_index = latitude_index
                    .checked_mul(longitude_count)
                    .and_then(|index| index.checked_add(*longitude_index))
                    .and_then(|index| u32::try_from(index).ok())
                    .ok_or_else(|| {
                        BackendError::typed(
                            FailKind::BudgetExceeded("Zarr grid index overflow".into()),
                            "Zarr grid index overflow",
                        )
                    })?;
                Ok(plan_g::StationMatch {
                    station_id: station.station_id.clone(),
                    status: plan_g::MatchStatus::Matched,
                    flat_index: Some(flat_index),
                    grid_lat: Some(*grid_latitude),
                    grid_lon: Some(*grid_longitude),
                    distance_m: Some(*distance_m),
                    reason: None,
                })
            }
            StationMatchResult::Unmatched { reason } => Ok(plan_g::StationMatch {
                station_id: station.station_id.clone(),
                status: plan_g::MatchStatus::NoMatch,
                flat_index: None,
                grid_lat: None,
                grid_lon: None,
                distance_m: None,
                reason: Some(match reason {
                    UnmatchedReason::InvalidLatitude | UnmatchedReason::InvalidLongitude => {
                        plan_g::NoMatchReason::InvalidCoordinate
                    }
                    UnmatchedReason::BeyondMaximumDistance => {
                        plan_g::NoMatchReason::BeyondMaxDistance
                    }
                }),
            }),
        })
        .collect()
}

fn zarr_candidate_index(
    group: &omo_worker::zarr::catalog::GroupMetadata,
    candidate: &omo_worker::zarr::catalog::CandidateRun,
) -> Option<usize> {
    group
        .init_time
        .values
        .iter()
        .position(|time| time == &candidate.reference_time_utc)
}

fn zarr_lead_indices(
    group: &omo_worker::zarr::catalog::GroupMetadata,
    window: omo_protocol::zarr::ZarrLeadWindow,
) -> Vec<(u64, u32)> {
    group
        .lead_hours
        .values
        .iter()
        .enumerate()
        .filter_map(|(index, lead)| {
            if *lead < f64::from(window.start_h) || *lead > f64::from(window.end_h) {
                return None;
            }
            Some((index as u64, *lead as u32))
        })
        .collect()
}

fn select_zarr_map_lead(
    lead_values: &[f64],
    candidate_leads: &[u32],
    window: omo_protocol::zarr::ZarrLeadWindow,
    reference_time_utc: &str,
    requested_valid_time_utc: Option<&str>,
) -> Result<(u64, u32, String), BackendError> {
    lead_values
        .iter()
        .enumerate()
        .find_map(|(index, lead)| {
            if !lead.is_finite()
                || lead.fract() != 0.0
                || *lead < f64::from(window.start_h)
                || *lead > f64::from(window.end_h)
                || *lead < 0.0
                || *lead > f64::from(u32::MAX)
            {
                return None;
            }
            let lead_h = *lead as u32;
            if !candidate_leads.contains(&lead_h) {
                return None;
            }
            let valid_time = zarr_valid_time(reference_time_utc, lead_h).ok()?;
            requested_valid_time_utc
                .is_none_or(|requested| requested == valid_time)
                .then_some((index as u64, lead_h, valid_time))
        })
        .ok_or_else(|| {
            BackendError::typed(
                FailKind::ValidTimeUnavailable,
                "requested Zarr map frame is not published by the selected run",
            )
        })
}
fn zarr_skipped_candidates(skipped: &[omo_worker::zarr::run::SkippedCandidate]) -> Vec<String> {
    use omo_worker::zarr::run::SkippedReason;

    skipped
        .iter()
        .map(|candidate| {
            let detail = match candidate.reason {
                SkippedReason::NotProcessed => "not processed".to_owned(),
                SkippedReason::LeadLimitTooShort {
                    requested_end_h,
                    max_lead_hours,
                } => format!("max lead {max_lead_hours} h is below requested {requested_end_h} h"),
                SkippedReason::LeadCoordinateMissing { lead_h } => {
                    format!("lead coordinate {lead_h} h is missing")
                }
                SkippedReason::TargetCoverageMissing => {
                    "selected target shard is missing".to_owned()
                }
            };
            format!("{}: {detail}", candidate.reference_time_utc)
        })
        .collect()
}

struct ZarrReadOutput {
    run: omo_protocol::series::ForecastRun,
    selection: omo_protocol::zarr::ZarrSelection,
    metrics: Vec<omo_protocol::zarr::ZarrMetric>,
    metric_units: Vec<omo_protocol::series::ZarrMetricUnit>,
    rows: Vec<omo_engine::series::schema::StationSeriesRow>,
    matches: Vec<plan_g::StationMatch>,
    metadata_objects: Vec<omo_protocol::zarr::ObjectVersion>,
    target_objects: Vec<omo_worker::zarr::store::ObjectMetadata>,
    skipped: Vec<String>,
    index_bytes: u64,
    payload_bytes: u64,
    extra_bytes: u64,
    failed_bytes: u64,
    range_requests: u64,
    metadata_bytes: u64,
    validation_bytes: u64,
    unique_blocks: u64,
    reused_blocks: u64,
    scheduler_attempts: u64,
    scheduler_retries: u64,
    max_working_set_bytes: usize,
    catalog_ms: u64,
    group_cache_hit: bool,
    resolve_ms: u64,
    chunk_read_ms: u64,
}

type LoadedGroupHandle = std::sync::Arc<
    omo_worker::zarr::remote_catalog::LoadedGroup<omo_worker::zarr::store::GcsStore>,
>;
type ZarrCatalogParts = (
    Vec<omo_protocol::zarr::ZarrMetric>,
    Vec<omo_worker::zarr::catalog::CandidateRun>,
    Vec<omo_worker::zarr::catalog::SkippedArray>,
);
struct SessionGroupCacheEntry {
    loaded: LoadedGroupHandle,
    catalog: std::sync::Arc<ZarrCatalogParts>,
}
type ZarrGroupCache = HashMap<(String, String), SessionGroupCacheEntry>;

fn zarr_session_group(
    cache: &mut ZarrGroupCache,
    store: &std::sync::Arc<omo_worker::zarr::store::GcsStore>,
    group: omo_protocol::zarr::ZarrGroup,
    principal: &str,
) -> Result<(LoadedGroupHandle, std::sync::Arc<ZarrCatalogParts>, bool), ZarrOperationError> {
    let key = (principal.to_owned(), group.as_str().to_owned());
    if let Some(hit) = cache.get(&key) {
        return Ok((
            std::sync::Arc::clone(&hit.loaded),
            std::sync::Arc::clone(&hit.catalog),
            true,
        ));
    }
    let loaded = std::sync::Arc::new(
        omo_worker::zarr::remote_catalog::load_group(
            std::sync::Arc::clone(store),
            group,
        )
        .map_err(zarr_catalog_operation_error)?,
    );
    let catalog_parts = std::sync::Arc::new(
        omo_worker::zarr::catalog::parse_group(&loaded.metadata).map_err(|error| {
            ZarrOperationError::Backend(BackendError::typed(
                FailKind::Query("Zarr catalog metadata is invalid".into()),
                format!("Zarr catalog metadata is invalid: {error}"),
            ))
        })?,
    );
    cache.insert(
        key,
        SessionGroupCacheEntry {
            loaded: std::sync::Arc::clone(&loaded),
            catalog: std::sync::Arc::clone(&catalog_parts),
        },
    );
    Ok((loaded, catalog_parts, false))
}

struct ZarrSeriesReadContext<'a> {
    store: std::sync::Arc<omo_worker::zarr::store::GcsStore>,
    request: &'a SeriesRequest,
    entry: &'a omo_protocol::series::CatalogEntry,
    stations: &'a [omo_engine::series::Station],
    registered: Option<&'a omo_worker::zarr::service::RegisteredRun>,
    cancellation: &'a omo_engine::series::SeriesCancel,
    cache: Option<std::sync::Arc<omo_worker::zarr::cache::BlockCache>>,
    access: &'a omo_worker::zarr::auth::AccessContext,
    loaded_group: LoadedGroupHandle,
    catalog_parts: std::sync::Arc<ZarrCatalogParts>,
    shard_index_cache: std::sync::Arc<omo_worker::zarr::reader::ShardIndexCache>,
    group_cache_hit: bool,
    catalog_ms: u64,
    catalog_metadata_bytes: u64,
}

fn read_zarr_series(ctx: ZarrSeriesReadContext<'_>) -> Result<ZarrReadOutput, ZarrOperationError> {
    let ZarrSeriesReadContext {
        store,
        request,
        entry,
        stations,
        registered,
        cancellation,
        cache,
        access,
        loaded_group,
        catalog_parts,
        shard_index_cache,
        group_cache_hit,
        catalog_ms,
        catalog_metadata_bytes,
    } = ctx;
    use omo_protocol::{
        series::{RunSelector, ZarrDiscoverRequest, ZarrMetricRequest},
        zarr::ZarrLeadWindow,
    };
    use omo_worker::zarr::{
        catalog,
        planner::plan_station_read_batches,
        reader::{
            MAX_WORKING_SET_BYTES, Reader, Sample, Selection, run_parallel_bounded,
        },
        run::{self, EvidenceError, EvidenceFailure},
        stations::{self, Station as ZarrStation},
        store::{ObjectMetadata, RangeStore, StoreError},
    };

    let scheduled_before = store.schedule_stats();
    let discarded_before = store.discarded_retry_bytes();

    cancellation
        .check()
        .map_err(|error| ZarrOperationError::Backend(map_series_error(error)))?;
    let zarr_request = request.zarr.as_ref().ok_or_else(|| {
        ZarrOperationError::Backend(BackendError::typed(
            FailKind::InvalidArgument("Zarr series request is missing its selection".into()),
            "Zarr series request is missing its selection",
        ))
    })?;
    let group = entry
        .zarr_layout
        .as_ref()
        .map(|layout| layout.group)
        .ok_or_else(|| {
            ZarrOperationError::Backend(BackendError::typed(
                FailKind::InvalidArgument("catalog entry is not a Zarr statistics source".into()),
                "catalog entry is not a Zarr statistics source",
            ))
        })?;
    let window = ZarrLeadWindow {
        start_h: request.window.start_h,
        end_h: request.window.end_h,
    };
    let discovery_request = ZarrDiscoverRequest {
        entry_id: entry.id.clone(),
        run: Some(request.run.clone()),
        window: Some(window),
        metrics: Some(
            zarr_request
                .metrics
                .iter()
                .map(|metric| ZarrMetricRequest {
                    variable: metric.variable.clone(),
                    statistic: metric.statistic,
                })
                .collect(),
        ),
        cursor: None,
    };

    let loaded = loaded_group.as_ref();
    let resolve_started = Instant::now();
    let metadata_after_load = store.metadata_traffic_bytes();
    let (available_metrics, candidates, skipped_arrays) = catalog_parts.as_ref();
    let selected = discovery_request
        .validate_for_entry(entry, available_metrics)
        .map_err(|error| {
            ZarrOperationError::Backend(BackendError::typed(
                FailKind::InvalidArgument("invalid Zarr series selection".into()),
                format!("invalid Zarr series selection: {error}"),
            ))
        })?
        .ok_or_else(|| {
            ZarrOperationError::Backend(BackendError::typed(
                FailKind::InvalidArgument("Zarr series selection is incomplete".into()),
                "Zarr series selection is incomplete",
            ))
        })?;
    let selection = selected.selection;
    if let Some(registered) = registered {
        let explicit_ref = match &request.run {
            RunSelector::Explicit { reference_time_utc } => Some(reference_time_utc.as_str()),
            RunSelector::LatestComplete(_) => None,
        };
        registered
            .validate_derived_selection(&selection, explicit_ref)
            .map_err(|error| ZarrOperationError::Backend(zarr_backend_error(error)))?;
    }

    let zarr_stations = stations
        .iter()
        .map(|station| ZarrStation {
            id: station.station_id.clone(),
            latitude: station.latitude,
            longitude: station.longitude,
        })
        .collect::<Vec<_>>();
    let station_matches = stations::match_stations(
        &zarr_stations,
        &loaded.metadata.latitude.values,
        &loaded.metadata.longitude.values,
        f64::from(request.max_distance_m),
    )
    .map_err(|error| {
        ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("Zarr station grid is invalid".into()),
            format!("Zarr station grid is invalid: {error:?}"),
        ))
    })?;

    let selected_objects =
        std::cell::RefCell::new(std::collections::BTreeMap::<String, ObjectMetadata>::new());
    let selected_plans = std::cell::RefCell::new(None::<omo_worker::zarr::planner::PlanBatches>);
    let store_failure = std::cell::RefCell::new(None::<StoreError>);
    let plan_failure = std::cell::RefCell::new(None::<omo_worker::zarr::planner::PlanError>);
    let backend_failure = std::cell::RefCell::new(None::<BackendError>);
    let evidence = |candidate: &catalog::CandidateRun,
                    metrics: &[omo_protocol::zarr::ZarrMetric],
                    selected_window: ZarrLeadWindow|
     -> Result<(), run::EvidenceError> {
        selected_objects.borrow_mut().clear();
        selected_plans.borrow_mut().take();
        if let Err(error) = cancellation.check() {
            backend_failure.replace(Some(map_series_error(error)));
            return Err(EvidenceError::Failure(EvidenceFailure::Transport));
        }
        let Some(init_index) = zarr_candidate_index(&loaded.metadata, candidate) else {
            backend_failure.replace(Some(BackendError::typed(
                FailKind::Query("Zarr run is absent from its init_time coordinate".into()),
                "Zarr run is absent from its init_time coordinate",
            )));
            return Err(EvidenceError::Failure(EvidenceFailure::Corrupt));
        };
        let layouts = match zarr_metric_layouts(&loaded, metrics, init_index as u64) {
            Ok(layouts) => layouts,
            Err(error) => {
                backend_failure.replace(Some(error));
                return Err(EvidenceError::Failure(EvidenceFailure::Corrupt));
            }
        };
        let leads = zarr_lead_indices(&loaded.metadata, selected_window);
        let lead_indices = leads.iter().map(|(index, _)| *index).collect::<Vec<_>>();
        let plans = match plan_station_read_batches(
            &station_matches,
            &layouts,
            &lead_indices,
            MAX_WORKING_SET_BYTES,
        ) {
            Ok(plans) => plans,
            Err(error) => {
                plan_failure.replace(Some(error));
                return Err(EvidenceError::Failure(EvidenceFailure::Corrupt));
            }
        };
        let mut shard_keys = std::collections::BTreeSet::<String>::new();
        for plan in &plans.batches {
            for chunk in &plan.chunks {
                let relative_key =
                    match loaded.shard_key(group.as_str(), &chunk.key.array_name, &chunk.key.shard)
                    {
                        Ok(key) => key,
                        Err(error) => {
                            backend_failure
                                .replace(Some(zarr_catalog_operation_error(error).into_backend()));
                            return Err(EvidenceError::Failure(EvidenceFailure::Corrupt));
                        }
                    };
                shard_keys.insert(relative_key.trim_start_matches('/').to_owned());
            }
        }
        let shard_keys: Vec<String> = shard_keys.into_iter().collect();
        let evidence_stop = std::sync::atomic::AtomicBool::new(false);
        let evidence_workers = store.concurrency_limit().min(shard_keys.len().max(1));
        let metadata_results = run_parallel_bounded(
            shard_keys.len(),
            evidence_workers,
            &evidence_stop,
            |index| {
                if cancellation.is_cancelled() {
                    return Err(StoreError::Cancelled);
                }
                store.object_metadata(&shard_keys[index])
            },
        );
        let mut objects = std::collections::BTreeMap::new();
        for result in metadata_results {
            let result = result.unwrap_or(Err(StoreError::Cancelled));
            match result {
                Ok(object) => {
                    objects.insert(object.version.key.clone(), object);
                }
                Err(StoreError::NotFound) => return Err(EvidenceError::MissingPublication),
                Err(error @ StoreError::PreconditionFailed) => {
                    store_failure.replace(Some(error));
                    return Err(EvidenceError::Failure(EvidenceFailure::VersionChanged));
                }
                Err(error @ (StoreError::Unauthorized | StoreError::AccessDenied)) => {
                    store_failure.replace(Some(error));
                    return Err(EvidenceError::Failure(EvidenceFailure::Transport));
                }
                Err(
                    error @ (StoreError::InvalidResponse
                    | StoreError::ChecksumMismatch
                    | StoreError::InvalidVersion),
                ) => {
                    store_failure.replace(Some(error));
                    return Err(EvidenceError::Failure(EvidenceFailure::Corrupt));
                }
                Err(error) => {
                    store_failure.replace(Some(error));
                    return Err(EvidenceError::Failure(EvidenceFailure::Transport));
                }
            }
        }
        selected_objects.replace(objects);
        selected_plans.replace(Some(plans));
        Ok(())
    };

    let choice = registered.map_or_else(
        || request.run.clone(),
        |registered| RunSelector::explicit(registered.manifest.reference_time_utc.clone()),
    );
    let resolved_result = run::resolve(
        &selection,
        &choice,
        candidates,
        available_metrics,
        &evidence,
    );
    if let Some(error) = store_failure.borrow_mut().take() {
        return Err(ZarrOperationError::Store(error));
    }
    if let Some(error) = backend_failure.borrow_mut().take() {
        return Err(ZarrOperationError::Backend(error));
    }
    if let Some(error) = plan_failure.borrow_mut().take() {
        return Err(ZarrOperationError::Backend(zarr_plan_operation_error(
            error,
        )));
    }
    let resolved = resolved_result
        .map_err(zarr_resolve_backend_error)
        .map_err(ZarrOperationError::Backend)?;
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.reference_time_utc == resolved.reference_time_utc)
        .ok_or_else(|| {
            ZarrOperationError::Backend(BackendError::typed(
                FailKind::Query("resolved Zarr run disappeared from the catalog".into()),
                "resolved Zarr run disappeared from the catalog",
            ))
        })?;
    let plans = selected_plans.borrow_mut().take().ok_or_else(|| {
        ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("Zarr target coverage produced no read plan".into()),
            "Zarr target coverage produced no read plan",
        ))
    })?;
    let selected_objects = std::mem::take(&mut *selected_objects.borrow_mut());
    if let Some(registered) = registered {
        for current in &loaded.object_versions {
            if !registered
                .manifest
                .objects
                .iter()
                .any(|expected| expected == current)
            {
                return Err(ZarrOperationError::Store(StoreError::PreconditionFailed));
            }
        }
        if registered.manifest.reference_time_utc != candidate.reference_time_utc {
            return Err(ZarrOperationError::Store(StoreError::PreconditionFailed));
        }
    }

    if plans.rows as u64 > request.limits.rows {
        return Err(ZarrOperationError::Backend(BackendError::typed(
            FailKind::BudgetExceeded("Zarr result row limit exceeded".into()),
            "Zarr result row limit exceeded",
        )));
    }
    let lead_coordinates = zarr_lead_indices(&loaded.metadata, selection.window);
    let lead_hours = lead_coordinates
        .iter()
        .map(|(_, lead)| *lead)
        .collect::<Vec<_>>();
    let matched_count = station_matches
        .iter()
        .filter(|matched| {
            matches!(
                &matched.result,
                stations::StationMatchResult::Matched { .. }
            )
        })
        .count();
    let expected_rows = matched_count
        .checked_mul(selection.metrics.len())
        .and_then(|rows| rows.checked_mul(lead_hours.len()))
        .ok_or_else(|| {
            ZarrOperationError::Backend(BackendError::typed(
                FailKind::BudgetExceeded("Zarr result row count overflow".into()),
                "Zarr result row count overflow",
            ))
        })?;
    if expected_rows != plans.rows {
        return Err(ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("Zarr plan and result row counts disagree".into()),
            "Zarr plan and result row counts disagree",
        )));
    }
    let mut station_ordinals: Vec<Option<usize>> = vec![None; station_matches.len()];
    let mut next_ordinal = 0;
    for (index, matched) in station_matches.iter().enumerate() {
        if matches!(
            &matched.result,
            stations::StationMatchResult::Matched { .. }
        ) {
            station_ordinals[index] = Some(next_ordinal);
            next_ordinal += 1;
        }
    }
    let mut output = std::iter::repeat_with(|| None)
        .take(plans.rows)
        .collect::<Vec<Option<omo_engine::series::ZarrStationSeriesSample>>>();
    let resolve_ms = resolve_started.elapsed().as_millis() as u64;
    let mut index_bytes = 0u64;
    let mut payload_bytes = 0u64;
    let mut extra_bytes = 0u64;
    let mut failed_bytes = 0u64;
    let mut range_requests = 0u64;
    let mut unique_blocks = 0u64;
    let mut reused_blocks = 0u64;
    let reader = (match &cache {
        Some(cache) => Reader::with_cache(
            std::sync::Arc::clone(&store),
            std::sync::Arc::clone(cache),
            access,
        ),
        None => Reader::new(std::sync::Arc::clone(&store)),
    })
    .with_shard_index_cache(std::sync::Arc::clone(&shard_index_cache));
    reader.record_verified_objects(
        selected_objects.values().map(|object| object.version.clone()),
    );
    let mut object_cache =
        std::collections::HashMap::<String, omo_worker::zarr::store::ObjectMetadata>::new();

    let chunk_started = Instant::now();
    for plan in &plans.batches {
        cancellation
            .check()
            .map_err(|error| ZarrOperationError::Backend(map_series_error(error)))?;
        let mut plan_jobs = Vec::with_capacity(plan.chunks.len());
        for chunk in &plan.chunks {
            let metric = selection
                .metrics
                .iter()
                .find(|metric| metric.array_name == chunk.key.array_name)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr plan references an unknown metric".into()),
                        "Zarr plan references an unknown metric",
                    ))
                })?;
            let array = loaded.arrays.get(&metric.array_name).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("Zarr metric metadata disappeared".into()),
                    "Zarr metric metadata disappeared",
                ))
            })?;
            let relative_key = loaded
                .shard_key(group.as_str(), &chunk.key.array_name, &chunk.key.shard)
                .map_err(zarr_catalog_operation_error)?;
            let full_key = format!(
                "zarr/predictions.zarr/{}",
                relative_key.trim_start_matches('/')
            );
            let object = if let Some(object) = object_cache.get(&full_key) {
                object.clone()
            } else {
                let object = selected_objects.get(&full_key).cloned().ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("verified Zarr target shard is missing".into()),
                        "verified Zarr target shard is missing",
                    ))
                })?;
                object_cache.insert(full_key, object.clone());
                object
            };
            let read_selection = Selection {
                dimensions: array.dimensions.clone(),
                shape: array.shape.clone(),
                indices: array
                    .dimensions
                    .iter()
                    .map(|dimension| (dimension.clone(), 0))
                    .collect(),
                inner_shape: array.inner_shape.clone(),
            };
            let path = format!("/{}/{}", group.as_str(), metric.array_name);
            plan_jobs.push((
                array.metadata.clone(),
                read_selection,
                path,
                object,
                chunk.key.shard.to_vec(),
                chunk.key.inner.to_vec(),
            ));
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        let workers = store.concurrency_limit().min(plan_jobs.len().max(1));
        let plan_fetched =
            run_parallel_bounded(plan_jobs.len(), workers, &stop, |index| {
                cancellation
                    .check()
                    .map_err(|error| ZarrOperationError::Backend(map_series_error(error)))?;
                let (metadata, read_selection, path, object, shard, inner) =
                    &plan_jobs[index];
                reader
                    .read_inner_chunk(
                        metadata.clone(),
                        read_selection,
                        path,
                        object.clone(),
                        &object.version,
                        shard,
                        inner,
                    )
                    .map_err(zarr_reader_operation_error)
            });
        cancellation
            .check()
            .map_err(|error| ZarrOperationError::Backend(map_series_error(error)))?;
        let mut decoded_chunks = Vec::with_capacity(plan.chunks.len());
        for (index, slot) in plan_fetched.into_iter().enumerate() {
            let (samples, stats) = match slot {
                Some(Ok(value)) => value,
                Some(Err(error)) => return Err(error),
                None => {
                    cancellation.check().map_err(|error| {
                        ZarrOperationError::Backend(map_series_error(error))
                    })?;
                    return Err(ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr parallel chunk read aborted".into()),
                        "Zarr parallel chunk read aborted",
                    )));
                }
            };
            index_bytes = index_bytes.checked_add(stats.index_bytes).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::BudgetExceeded("Zarr byte accounting overflow".into()),
                    "Zarr byte accounting overflow",
                ))
            })?;
            payload_bytes = payload_bytes
                .checked_add(stats.payload_bytes)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::BudgetExceeded("Zarr byte accounting overflow".into()),
                        "Zarr byte accounting overflow",
                    ))
                })?;
            extra_bytes = extra_bytes.checked_add(stats.extra_bytes).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::BudgetExceeded("Zarr byte accounting overflow".into()),
                    "Zarr extra-byte accounting overflow",
                ))
            })?;
            failed_bytes = failed_bytes
                .checked_add(stats.failed_bytes)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::BudgetExceeded("Zarr failed-byte accounting overflow".into()),
                        "Zarr failed-byte accounting overflow",
                    ))
                })?;
            range_requests = range_requests
                .checked_add(stats.range_requests)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::BudgetExceeded("Zarr request accounting overflow".into()),
                        "Zarr request accounting overflow",
                    ))
                })?;
            unique_blocks = unique_blocks.saturating_add(u64::from(stats.reused_blocks == 0));
            reused_blocks = reused_blocks.saturating_add(stats.reused_blocks);
            decoded_chunks.push((samples, plan_jobs[index].3.clone()));
        }

        for scatter in &plan.scatter {
            let ordinal = station_ordinals
                .get(scatter.station_index)
                .and_then(|ordinal| *ordinal)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr scatter references an unmatched station".into()),
                        "Zarr scatter references an unmatched station",
                    ))
                })?;
            let (chunk_samples, object) =
                decoded_chunks.get(scatter.chunk_index).ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr scatter references an unknown chunk".into()),
                        "Zarr scatter references an unknown chunk",
                    ))
                })?;
            let sample = chunk_samples.get(scatter.element_index).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query(
                        "Zarr scatter offset is outside the decoded inner chunk".into(),
                    ),
                    "Zarr scatter offset is outside the decoded inner chunk",
                ))
            })?;
            let value = match sample {
                Sample::Value(value) => Some(*value),
                Sample::Missing | Sample::InvalidNaN => None,
                Sample::InvalidInfinity => {
                    return Err(ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr source contains an infinite value".into()),
                        "Zarr source contains an infinite value",
                    )));
                }
            };
            let lead_h = *lead_hours.get(scatter.lead_index).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("Zarr scatter references an unknown lead".into()),
                    "Zarr scatter references an unknown lead",
                ))
            })?;
            let value = omo_engine::series::ZarrStationSeriesSample {
                valid_time_utc: zarr_valid_time(&candidate.reference_time_utc, lead_h)
                    .map_err(ZarrOperationError::Backend)?,
                value,
                source_object: format!("gs://{}/{}", object.version.bucket, object.version.key),
                object_version: object.version.generation.clone(),
            };
            let row_index = ordinal
                .checked_mul(selection.metrics.len())
                .and_then(|index| index.checked_add(scatter.metric_index))
                .and_then(|index| index.checked_mul(lead_hours.len()))
                .and_then(|index| index.checked_add(scatter.lead_index))
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::BudgetExceeded("Zarr scatter row index overflow".into()),
                        "Zarr scatter row index overflow",
                    ))
                })?;
            let target = output.get_mut(row_index).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("Zarr scatter row is outside the output buffer".into()),
                    "Zarr scatter row is outside the output buffer",
                ))
            })?;
            if target.replace(value).is_some() {
                return Err(ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("Zarr planner produced a duplicate scatter row".into()),
                    "Zarr planner produced a duplicate scatter row",
                )));
            }
        }
    }

    let chunk_read_ms = chunk_started.elapsed().as_millis() as u64;
    let matches_report =
        zarr_match_report(&station_matches, loaded.metadata.longitude.values.len())
            .map_err(ZarrOperationError::Backend)?;
    let mut rows = Vec::with_capacity(plans.rows);
    for (station_index, matched) in station_matches.iter().enumerate() {
        let Some(ordinal) = station_ordinals[station_index] else {
            continue;
        };
        let stations::StationMatchResult::Matched {
            grid_latitude,
            grid_longitude,
            distance_m,
            ..
        } = &matched.result
        else {
            continue;
        };
        for (metric_index, metric) in selection.metrics.iter().enumerate() {
            let start = ordinal
                .checked_mul(selection.metrics.len())
                .and_then(|index| index.checked_add(metric_index))
                .and_then(|index| index.checked_mul(lead_hours.len()))
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::BudgetExceeded("Zarr result row index overflow".into()),
                        "Zarr result row index overflow",
                    ))
                })?;
            let end = start.checked_add(lead_hours.len()).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::BudgetExceeded("Zarr result row index overflow".into()),
                    "Zarr result row index overflow",
                ))
            })?;
            let mut metric_samples = Vec::with_capacity(lead_hours.len());
            for sample in output.get_mut(start..end).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("Zarr result sample range is invalid".into()),
                    "Zarr result sample range is invalid",
                ))
            })? {
                metric_samples.push(sample.take().ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr result has an unread sample position".into()),
                        "Zarr result has an unread sample position",
                    ))
                })?);
            }
            rows.extend(
                omo_engine::series::assemble_zarr_station_series(
                    &matched.station_id,
                    &metric.array_name,
                    metric_samples,
                    Some(*grid_latitude),
                    Some(*grid_longitude),
                    Some(*distance_m),
                )
                .map_err(|error| ZarrOperationError::Backend(map_series_error(error)))?,
            );
        }
    }
    if rows.len() != plans.rows {
        return Err(ZarrOperationError::Backend(BackendError::typed(
            FailKind::Query("Zarr assembled row count does not match the read plan".into()),
            "Zarr assembled row count does not match the read plan",
        )));
    }
    let root_generation = loaded
        .object_versions
        .iter()
        .find(|version| version.key == "zarr/predictions.zarr/zarr.json")
        .map(|version| version.generation.clone());
    let run = zarr_forecast_run(candidate, root_generation).map_err(ZarrOperationError::Backend)?;
    let metric_units = zarr_metric_units(&loaded.metadata, &selection.metrics)
        .map_err(ZarrOperationError::Backend)?;
    let scheduled_after = store.schedule_stats();
    let mut skipped = skipped_arrays
        .iter()
        .map(|array| format!("{}: {}", array.array_name, array.reason))
        .collect::<Vec<_>>();
    skipped.extend(zarr_skipped_candidates(&resolved.skipped));
    let validation_end = store.metadata_traffic_bytes();
    let validation_bytes = validation_end.saturating_sub(metadata_after_load);
    let payload_bytes = payload_bytes.saturating_add(
        store
            .discarded_retry_bytes()
            .saturating_sub(discarded_before),
    );
    Ok(ZarrReadOutput {
        run,
        metrics: selection.metrics.clone(),
        selection,
        metric_units,
        rows,
        matches: matches_report,
        metadata_objects: loaded.object_versions.clone(),
        target_objects: selected_objects.into_values().collect(),
        skipped,
        index_bytes,
        payload_bytes,
        extra_bytes,
        failed_bytes,
        range_requests,
        metadata_bytes: catalog_metadata_bytes,
        validation_bytes,
        unique_blocks,
        reused_blocks,
        scheduler_attempts: scheduled_after.attempts.saturating_sub(scheduled_before.attempts),
        scheduler_retries: scheduled_after.retries.saturating_sub(scheduled_before.retries),
        max_working_set_bytes: plans.max_working_set_bytes,
        catalog_ms,
        group_cache_hit,
        resolve_ms,
        chunk_read_ms,
    })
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

fn bbox_contains_bbox(
    outer: &omo_protocol::map::MapBbox,
    inner: &omo_protocol::map::MapBbox,
) -> bool {
    if !outer.is_valid()
        || !inner.is_valid()
        || inner.lat_min < outer.lat_min
        || inner.lat_max > outer.lat_max
    {
        return false;
    }
    let mut spans = outer.lon_spans.clone();
    spans.sort_by(|a, b| a[0].total_cmp(&b[0]));
    inner.lon_spans.iter().all(|[west, east]| {
        let mut covered_to = *west;
        for [outer_west, outer_east] in &spans {
            if *outer_west > covered_to || *outer_east <= covered_to {
                continue;
            }
            covered_to = *outer_east;
            if covered_to >= *east {
                return true;
            }
        }
        false
    })
}

#[derive(Clone)]
struct QueryInfo {
    sql: String,
    rows: u64,
}

#[derive(Clone)]
struct ZarrSqlContext {
    group: omo_protocol::zarr::ZarrGroup,
    reference_time_utc: String,
    metrics: Vec<omo_protocol::zarr::ZarrMetric>,
    metric_units: Vec<omo_protocol::series::ZarrMetricUnit>,
    window: omo_protocol::zarr::ZarrLeadWindow,
    valid_times_utc: Vec<String>,
    requested_run: String,
}

fn build_zarr_sidecar_json(
    input: omo_worker::zarr::provenance::ZarrProvenanceInput,
) -> Result<serde_json::Value, BackendError> {
    omo_worker::zarr::provenance::build_zarr_sidecar_json(input)
        .map_err(|error| BackendError::typed(FailKind::Query(error.clone()), error))
}

#[derive(Clone)]
struct AcceptedZarrResult {
    generation: u64,
    principal_hash: String,
    run_ref: String,
    manifest_id: String,
    selection_id: String,
    checked_at_utc: String,
    object_versions: Vec<omo_protocol::zarr::ObjectVersion>,
    metric_units: Vec<omo_protocol::series::ZarrMetricUnit>,
    complete: bool,
    sql_context: Option<ZarrSqlContext>,
}

#[derive(Clone)]
struct ZarrDerivedBinding {
    principal_hash: String,
    source: Option<AcceptedZarrResult>,
    transformations: Vec<String>,
}

impl AcceptedZarrResult {
    fn permits(&self, generation: u64, principal_hash: &str) -> bool {
        self.generation == generation
            && self.complete
            && !self.run_ref.is_empty()
            && !self.manifest_id.is_empty()
            && !self.selection_id.is_empty()
            && !self.object_versions.is_empty()
            && self.principal_hash == principal_hash
    }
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
    accepted_zarr_results: HashMap<String, AcceptedZarrResult>,
    accepted_zarr_fields: HashMap<String, AcceptedZarrResult>,
    zarr_derived_results: HashMap<String, ZarrDerivedBinding>,
    active_zarr_sql_binding: Option<AcceptedZarrResult>,
    zarr_parquet_paths: std::collections::HashSet<String>,
    zarr_sql_views_active: bool,
    series_cancel: std::sync::Arc<omo_engine::series::SeriesCancel>,
    stage_reporter: Option<StageReporter>,
    zarr: omo_worker::zarr::ZarrService,
    fields: omo_engine::map::FieldCache,
    sources: omo_engine::source::SourceRegistry,
    tile_proxy: Option<std::sync::Arc<omo_worker::proxy::TileProxy>>,
    local_http: Option<omo_worker::local_http::LocalHttpServer>,
    local_http_handle: Option<omo_worker::local_http::LocalHttpHandle>,
    block_arena: Option<omo_engine::block_arena::BlockArenaWriter>,
    block_sequence: u64,
    pmtiles: HashMap<String, CachedPmtiles>,
    icechunk_grids: Vec<CachedIcechunkGrid>,
    zarr_cache: Option<std::sync::Arc<omo_worker::zarr::cache::BlockCache>>,
    zarr_cache_principal: Option<String>,
    zarr_cache_enabled: bool,
    zarr_cache_capacity_bytes: u64,
    zarr_cache_epoch: u64,
    zarr_loaded_groups: ZarrGroupCache,
    zarr_shard_objects: HashMap<String, omo_worker::zarr::store::ObjectMetadata>,
    zarr_shard_index_cache: std::sync::Arc<omo_worker::zarr::reader::ShardIndexCache>,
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
    fn load_native_zarr_source_field(
        &mut self,
        source_id: &str,
        variable: &str,
        selector_value: &Value,
        bbox: &omo_protocol::map::MapBbox,
    ) -> Result<omo_engine::map::CachedField, BackendError> {
        let selector: omo_protocol::data_source::ZarrStatisticsSelector =
            serde_json::from_value(selector_value.clone()).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument(error.to_string()),
                    "invalid native Zarr selector",
                )
            })?;
        let metric = native_zarr_metric(&selector, variable)?;
        let entry_id = selector.group.entry_id();
        let registered = self
            .zarr
            .resolve_run(&selector.run_ref.0, entry_id)
            .map_err(zarr_backend_error)?
            .clone();
        if !registered
            .selection
            .metrics
            .iter()
            .any(|item| item == &metric)
            || selector.lead_h < registered.selection.window.start_h
            || selector.lead_h > registered.selection.window.end_h
        {
            return Err(zarr_backend_error(
                omo_worker::zarr::service::ZarrServiceError::StaleReference,
            ));
        }
        let catalog = self
            .archive_catalog
            .as_ref()
            .ok_or("engine catalog is unavailable")?;
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == entry_id)
            .cloned()
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("native Zarr catalog entry is unavailable".into()),
                    "native Zarr catalog entry is unavailable",
                )
            })?;
        let request = omo_protocol::map::LoadFieldRequest {
            field_id: source_id.to_owned(),
            catalog_entry: entry,
            catalog_version: catalog.version.clone(),
            run: omo_protocol::map::MapRunSelector::Explicit(selector.reference_time_utc.clone()),
            valid_time_utc: Some(zarr_valid_time(
                &selector.reference_time_utc,
                selector.lead_h,
            )?),
            bbox: bbox.clone(),
            force_data_run: false,
            zarr: Some(omo_protocol::map::ZarrMapRequest {
                active_array: variable.to_owned(),
                metrics: registered.selection.metrics,
                run_ref: Some(selector.run_ref),
                window: registered.selection.window,
            }),
        };
        self.map_load_zarr_field(&request)?;
        self.fields.get(source_id).cloned().ok_or_else(|| {
            BackendError::typed(
                FailKind::SourceChanged,
                "native Zarr field was not retained",
            )
        })
    }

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
                            let canonical = omo_engine::catalog::run::canonicalize_utc(requested)
                                .map_err(|error| {
                                BackendError::typed(
                                    FailKind::ValidTimeUnavailable,
                                    format!("invalid valid_time_utc: {error}"),
                                )
                            })?;
                            let valid_unix = omo_protocol::utc::parse_utc_rfc3339(&canonical)
                                .ok_or_else(|| {
                                    BackendError::typed(
                                        FailKind::ValidTimeUnavailable,
                                        format!("invalid valid_time_utc `{canonical}`"),
                                    )
                                })?;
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
                            let canonical_valid = omo_engine::catalog::run::canonicalize_utc(
                                requested,
                            )
                            .map_err(|error| {
                                BackendError::typed(
                                    FailKind::ValidTimeUnavailable,
                                    format!("invalid valid_time_utc: {error}"),
                                )
                            })?;
                            let valid_unix = omo_protocol::utc::parse_utc_rfc3339(&canonical_valid)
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
            zarr: None,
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
                if store_url == omo_protocol::zarr::ZARR_STATISTICS_ROOT {
                    let field = self.load_native_zarr_source_field(
                        &request.source_id,
                        variable,
                        selector,
                        &request.bbox,
                    )?;
                    let omo_engine::map::field::GridValues::Regular(grid) = &field.values else {
                        return Err(BackendError::typed(
                            FailKind::SourceChanged,
                            "native Zarr field is not a regular grid",
                        ));
                    };
                    payloads.extend(sample_regular_grid_tile_payloads(
                        grid,
                        &request.tiles,
                        provenance,
                        Some(field.source_object.clone()),
                        None,
                    ));
                } else {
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
                                    let kind_label = match field.source_layout {
                                        omo_protocol::map::SourceLayout::Icechunk => "zarr_chunk",
                                        omo_protocol::map::SourceLayout::ZarrStatistics => "zarr_statistics",
                                        _ => "om_field",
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
                            if matches!(
                                field.source_layout,
                                omo_protocol::map::SourceLayout::Icechunk
                                    | omo_protocol::map::SourceLayout::ZarrStatistics
                            ) && let Some(obj) = meta.as_object_mut()
                            {
                                if !field.source_object.is_empty() {
                                    obj.insert(
                                        "source_object".into(),
                                        serde_json::json!(field.source_object),
                                    );
                                }
                                if let Some(version) = &field.object_version {
                                    obj.insert("object_version".into(), serde_json::json!(version));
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
                                if store_url == omo_protocol::zarr::ZARR_STATISTICS_ROOT {
                                    let field = self.load_native_zarr_source_field(
                                        source_id,
                                        &variable,
                                        &selector,
                                        &base.coverage,
                                    )?;
                                    let raw = field.values.as_slice();
                                    let valid_px =
                                        raw.iter().filter(|value| value.is_finite()).count() as u64;
                                    let total_px = raw.len() as u64;
                                    let content_sha = sha256_f32_slice(raw);
                                    let resampled = resample_values_to_base(
                                        &base.values,
                                        &field.values,
                                        *interp,
                                    );
                                    if seen_sources.insert(source_id.clone()) {
                                        source_metadata.push(serde_json::json!({
                                            "source_id": source_id,
                                            "source_hash": desc.source_hash,
                                            "kind": "zarr_statistics",
                                            "provenance": desc.provenance,
                                            "decoder": serde_json::to_value(&desc.decoder)
                                                .unwrap_or_else(|_| serde_json::json!({})),
                                            "source_object": field.source_object,
                                            "object_version": field.object_version,
                                            "snapshot_id": field.object_version,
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
                                } else {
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
                                    let (grid, repo_uri, snapshot_id) = self
                                        .fetch_zarr_chunk_grid(
                                            &desc.source_hash,
                                            &slice,
                                            &padded,
                                        )?;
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
        let mut zarr_export_bindings = Vec::new();
        if field.is_some_and(|field| {
            field.source_layout == omo_protocol::map::SourceLayout::ZarrStatistics
        }) {
            let id = field_id.as_deref().ok_or_else(|| {
                BackendError::typed(
                    FailKind::SourceChanged,
                    "native Zarr map export is missing its field binding",
                )
            })?;
            zarr_export_bindings.push(self.accepted_zarr_fields.get(id).cloned().ok_or_else(
                || BackendError::typed(FailKind::SourceChanged, "native Zarr map binding is stale"),
            )?);
        }
        if let Some(overrides) = source_overrides.as_ref() {
            for source in overrides
                .iter()
                .filter(|source| source["kind"] == "zarr_statistics")
            {
                let id = source["source_id"].as_str().ok_or_else(|| {
                    BackendError::typed(
                        FailKind::SourceChanged,
                        "native Zarr compute source has no worker binding",
                    )
                })?;
                let binding = self.accepted_zarr_fields.get(id).cloned().ok_or_else(|| {
                    BackendError::typed(
                        FailKind::SourceChanged,
                        "native Zarr compute binding is stale",
                    )
                })?;
                if !zarr_export_bindings
                    .iter()
                    .any(|existing: &AcceptedZarrResult| {
                        existing.selection_id == binding.selection_id
                    })
                {
                    zarr_export_bindings.push(binding);
                }
            }
        }
        if !zarr_export_bindings.is_empty() {
            let access = self
                .zarr
                .result_access_context()
                .map_err(zarr_backend_error)?;
            let principal = access.principal_hash.as_deref().ok_or_else(|| {
                BackendError::typed(
                    FailKind::SourceChanged,
                    "native Zarr map authorization is unavailable",
                )
            })?;
            if zarr_export_bindings
                .iter()
                .any(|binding| !binding.permits(self.generation, principal))
            {
                return Err(BackendError::typed(
                    FailKind::SourceChanged,
                    "native Zarr map export is stale or unauthorized",
                ));
            }
        }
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
        let zarr_sidecar_value = if zarr_export_bindings.is_empty() {
            None
        } else {
            let primary = &zarr_export_bindings[0];
            let fid = field_id.as_deref().ok_or_else(|| {
                BackendError::typed(
                    FailKind::SourceChanged,
                    "native Zarr map export is missing its field id",
                )
            })?;
            let (entry_id, field_valid_time) = self
                .fields
                .peek(fid)
                .map(|field| (field.entry_id.clone(), field.valid_time_utc.clone()))
                .ok_or_else(|| {
                    BackendError::typed(
                        FailKind::SourceChanged,
                        "native Zarr map field is no longer retained",
                    )
                })?;
            let (group, metrics, window, reference_time) = {
                let registered = self
                    .zarr
                    .resolve_run(&primary.run_ref, &entry_id)
                    .map_err(zarr_backend_error)?;
                (
                    registered.selection.group,
                    registered.selection.metrics.clone(),
                    registered.selection.window.clone(),
                    registered.manifest.reference_time_utc.clone(),
                )
            };
            let mut unique_objects = std::collections::BTreeMap::new();
            for binding in &zarr_export_bindings {
                for object in &binding.object_versions {
                    unique_objects
                        .entry((object.key.clone(), object.generation.clone()))
                        .or_insert_with(|| object.clone());
                }
            }
            let viewport_json = serde_json::to_value(&req.viewport)
                .map_err(|error| BackendError::new(error.to_string()))?;
            Some(build_zarr_sidecar_json(
                omo_worker::zarr::provenance::ZarrProvenanceInput {
                    manifest_id: primary.manifest_id.clone(),
                    objects: unique_objects.into_values().collect(),
                    group,
                    reference_time_utc: reference_time,
                    window,
                    metrics,
                    metric_units: primary.metric_units.clone(),
                    valid_times_utc: vec![field_valid_time],
                    requested_run: "explicit".to_owned(),
                    checked_at_utc: primary.checked_at_utc.clone(),
                    sampling: serde_json::json!({
                        "kind": "regional_map",
                        "viewport": viewport_json,
                    }),
                    transformations: Vec::new(),
                },
            )?)
        };
        let exported_at = omo_protocol::utc::now_utc_rfc3339();
        let stage_reporter = self.stage_reporter.clone();
        let fault_step = test_export_fault_step()?;
        let sha256 = omo_engine::export::export_map_png_with_zarr(
            &target,
            &composed.png,
            zarr_sidecar_value,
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
            |step| {
                if !zarr_export_bindings.is_empty()
                    && step != omo_engine::export::ExportStep::SidecarMoved
                {
                    let access = self
                        .zarr
                        .cached_offline_context()
                        .map_err(|error| std::io::Error::other(error.to_string()))?;
                    let Some(principal) = access.principal_hash.as_deref() else {
                        return Err(std::io::Error::other(
                            "native Zarr authorization is unavailable",
                        ));
                    };
                    if zarr_export_bindings
                        .iter()
                        .any(|binding| !binding.permits(self.generation, principal))
                    {
                        return Err(std::io::Error::other(
                            "native Zarr export authorization changed",
                        ));
                    }
                }
                terminate_after_export_step(fault_step, step);
                Ok(())
            },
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

    fn sql_references_zarr_data(&self, sql: &str) -> bool {
        let lower = sql.to_ascii_lowercase();
        (self.zarr_sql_views_active && lower.contains("station_series"))
            || self.zarr_parquet_paths.iter().any(|path| {
                sql.contains(path.as_str()) || sql.contains(&path.replace('\'', "''"))
            })
    }

    fn require_zarr_field_display(&mut self, field_id: &str) -> Result<(), BackendError> {
        let is_zarr = self
            .fields
            .peek(field_id)
            .is_some_and(|field| field.source_layout == omo_protocol::map::SourceLayout::ZarrStatistics);
        if !is_zarr {
            return Ok(());
        }
        let access = self.zarr.result_access_context().ok();
        let principal = access
            .as_ref()
            .and_then(|access| access.principal_hash.as_deref());
        let permitted = match (principal, self.accepted_zarr_fields.get(field_id)) {
            (Some(principal), Some(binding)) => binding.permits(self.generation, principal),
            _ => false,
        };
        if !permitted {
            self.fields.remove(field_id);
            self.accepted_zarr_fields.remove(field_id);
            return Err(BackendError::typed(
                FailKind::Capability("reauth_required".into()),
                "Zarr display authorization is no longer valid; verify access online",
            ));
        }
        Ok(())
    }

    fn with_zarr_store<T>(
        &mut self,
        mut operation: impl FnMut(
            std::sync::Arc<omo_worker::zarr::store::GcsStore>,
        ) -> Result<T, ZarrOperationError>,
    ) -> Result<T, BackendError> {
        use omo_worker::zarr::{
            service::RequestAuthState, service::ZarrServiceError, store::StoreError,
        };

        let mut request_auth = RequestAuthState::default();
        loop {
            let store = std::sync::Arc::new(
                self.zarr
                    .store()
                    .map_err(zarr_backend_error)?
                    .with_cancellation(std::sync::Arc::clone(&self.series_cancel)),
            );
            match operation(store) {
                Ok(value) => return Ok(value),
                Err(ZarrOperationError::Store(StoreError::Unauthorized)) => {
                    self.zarr
                        .refresh_after_status(&mut request_auth, 401)
                        .map_err(zarr_backend_error)?;
                }
                Err(ZarrOperationError::Store(StoreError::AccessDenied)) => {
                    return match self.zarr.refresh_after_status(&mut request_auth, 403) {
                        Err(error) => Err(zarr_backend_error(error)),
                        Ok(()) => Err(zarr_backend_error(ZarrServiceError::Store(
                            StoreError::AccessDenied,
                        ))),
                    };
                }
                Err(ZarrOperationError::Store(error)) => {
                    return Err(zarr_backend_error(ZarrServiceError::Store(error)));
                }
                Err(ZarrOperationError::Backend(error)) => return Err(error),
            }
        }
    }

    fn reset_zarr_cache_for_principal(&mut self, principal: &str) {
        if self.zarr_cache_principal.as_deref() != Some(principal) {
            let switching = self.zarr_cache_principal.is_some();
            self.zarr_cache = None;
            self.zarr_cache_principal = Some(principal.to_owned());
            self.zarr_cache_enabled = false;
            self.zarr_cache_capacity_bytes =
                omo_worker::zarr::cache::MAX_CAPACITY_BYTES as u64;
            self.zarr_cache_epoch = 0;
            if switching {
                self.zarr_loaded_groups.clear();
                self.zarr_shard_objects.clear();
            }
            self.zarr_shard_index_cache.clear();
        }
    }

    fn zarr_cache_for(
        &mut self,
        access: &omo_worker::zarr::auth::AccessContext,
    ) -> Option<std::sync::Arc<omo_worker::zarr::cache::BlockCache>> {
        use omo_worker::zarr::cache::BlockCache;

        let data_dir = self.bootstrap_config.as_ref()?.data_dir.clone();
        let principal = access.principal_hash.as_deref()?;
        self.reset_zarr_cache_for_principal(principal);
        if self.zarr_cache.is_none()
            && let Ok((cache, enabled, capacity_bytes)) =
                BlockCache::open_for_principal(&data_dir, principal)
        {
            self.zarr_cache_epoch = cache.epoch();
            self.zarr_cache_enabled = enabled;
            self.zarr_cache_capacity_bytes = capacity_bytes;
            self.zarr_cache = Some(std::sync::Arc::new(cache));
        }
        self.zarr_cache.clone()
    }

    fn series_zarr(
        &mut self,
        request: SeriesRequest,
        stations: &[omo_engine::series::Station],
        started: Instant,
    ) -> Result<Value, BackendError> {
        use omo_protocol::{
            series::{EffectiveWindow, SeriesResultBody, ZarrResultDetails},
            zarr::RunRef,
        };
        use omo_worker::zarr::{manifest::build_manifest, run::derive_selection_id};

        let catalog = self
            .archive_catalog
            .as_ref()
            .ok_or("engine catalog is unavailable")?;
        let catalog_version = catalog.version.clone();
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == request.catalog_entry.id)
            .cloned()
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("unknown Zarr catalog entry".into()),
                    "unknown Zarr catalog entry",
                )
            })?;
        if entry != request.catalog_entry {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "Zarr catalog entry does not match the worker catalog".into(),
                ),
                "Zarr catalog entry does not match the worker catalog",
            ));
        }
        if request.catalog_version != catalog_version {
            return Err(BackendError::typed(
                FailKind::SourceChanged,
                "Zarr catalog version changed before the request",
            ));
        }

        let registered = match request.zarr.as_ref().and_then(|zarr| zarr.run_ref.as_ref()) {
            Some(run_ref) => Some(
                self.zarr
                    .resolve_run(&run_ref.0, &entry.id)
                    .map_err(zarr_backend_error)?
                    .clone(),
            ),
            None => None,
        };
        self.report_stage("planning");
        let cancellation = std::sync::Arc::clone(&self.series_cancel);
        let access = self
            .zarr
            .verified_access_context()
            .map_err(zarr_backend_error)?;
        let cache = self.zarr_cache_for(&access);
        let group = entry
            .zarr_layout
            .as_ref()
            .map(|layout| layout.group)
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("catalog entry is not a Zarr source".into()),
                    "catalog entry is not a Zarr source",
                )
            })?;
        let principal = access.principal_hash.clone().ok_or_else(|| {
            zarr_backend_error(omo_worker::zarr::service::ZarrServiceError::Authentication(
                omo_worker::zarr::auth::AuthError::IdentityUnverified,
            ))
        })?;
        let catalog_store = std::sync::Arc::new(
            self.zarr
                .store()
                .map_err(zarr_backend_error)?
                .with_cancellation(std::sync::Arc::clone(&self.series_cancel)),
        );
        let catalog_started = Instant::now();
        let catalog_metadata_before = catalog_store.metadata_traffic_bytes();
        let (loaded_group, catalog_parts, group_cache_hit) = zarr_session_group(
            &mut self.zarr_loaded_groups,
            &catalog_store,
            group,
            &principal,
        )
        .map_err(ZarrOperationError::into_backend)?;
        let catalog_ms = catalog_started.elapsed().as_millis() as u64;
        let catalog_metadata_bytes = catalog_store
            .metadata_traffic_bytes()
            .saturating_sub(catalog_metadata_before);
        let shard_index_cache = std::sync::Arc::clone(&self.zarr_shard_index_cache);
        let read_result = self.with_zarr_store(|store| {
            read_zarr_series(ZarrSeriesReadContext {
                store,
                request: &request,
                entry: &entry,
                stations,
                registered: registered.as_ref(),
                cancellation: cancellation.as_ref(),
                cache: cache.clone(),
                access: &access,
                loaded_group: std::sync::Arc::clone(&loaded_group),
                catalog_parts: std::sync::Arc::clone(&catalog_parts),
                shard_index_cache: std::sync::Arc::clone(&shard_index_cache),
                group_cache_hit,
                catalog_ms,
                catalog_metadata_bytes,
            })
        });
        if let Err(error) = &read_result {
            if matches!(error.kind, Some(FailKind::SourceChanged)) {
                self.zarr_loaded_groups
                    .remove(&(principal.clone(), group.as_str().to_owned()));
                self.zarr_shard_objects.clear();
                self.zarr_shard_index_cache.clear();
            }
        }
        let read = read_result?;
        self.series_cancel.check().map_err(map_series_error)?;

        let manifest = if let Some(registered) = &registered {
            registered.manifest.clone()
        } else {
            build_manifest(
                read.selection.group,
                read.run.reference_time_utc.clone(),
                read.metrics.clone(),
                read.metadata_objects.clone(),
                omo_protocol::utc::now_utc_rfc3339(),
            )
            .map_err(|error| {
                BackendError::typed(
                    FailKind::Query("cannot build Zarr version manifest".into()),
                    format!("cannot build Zarr version manifest: {error}"),
                )
            })?
        };
        let run_ref_value = match request.zarr.as_ref().and_then(|zarr| zarr.run_ref.as_ref()) {
            Some(run_ref) => run_ref.0.clone(),
            None => self
                .zarr
                .register_run(entry.id.clone(), read.selection.clone(), manifest.clone())
                .map_err(zarr_backend_error)?,
        };
        let target_versions = read
            .target_objects
            .iter()
            .map(|object| &object.version)
            .collect::<Vec<_>>();
        let identity = serde_json::to_vec(&(
            request.stations_sha256.as_str(),
            request.max_distance_m,
            &read.selection,
            target_versions,
        ))
        .map_err(|error| error.to_string())?;
        let selection_id = derive_selection_id(&RunRef(run_ref_value.clone()), &identity);
        let output_rows = read.rows.len();
        let total_bytes = read
            .index_bytes
            .checked_add(read.payload_bytes)
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::BudgetExceeded("Zarr byte accounting overflow".into()),
                    "Zarr byte accounting overflow",
                )
            })?;
        let duration_ms = started.elapsed().as_millis() as u64;

        let accepted_principal = self
            .zarr
            .verified_access_context()
            .map_err(zarr_backend_error)?
            .principal_hash
            .ok_or_else(|| {
                zarr_backend_error(omo_worker::zarr::service::ZarrServiceError::Authentication(
                    omo_worker::zarr::auth::AuthError::IdentityUnverified,
                ))
            })?;
        self.report_stage("writing");
        let result_ref = omo_engine::series::schema::write_series_arrow(
            &read.rows,
            self.generation,
            request.limits,
            &self.result_root,
            &request.result_id,
        )
        .map_err(map_series_error)?;
        let matches_ref = write_matches_arrow(
            &read.matches,
            self.generation,
            request.limits,
            &self.result_root,
            &request.result_id,
        )
        .map_err(map_series_error)?;
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let parquet_path = write_series_parquet(
            conn,
            &read.rows,
            self.generation,
            &self.result_root,
            &request.result_id,
        )
        .map_err(map_series_error)?;
        let parquet_lit = quote_sql_literal(&parquet_path.to_string_lossy());
        self.zarr_parquet_paths
            .insert(parquet_path.to_string_lossy().into_owned());
        self.zarr_derived_results.remove(&request.result_id);
        self.query_by_result.insert(
            request.result_id.clone(),
            QueryInfo {
                sql: format!("SELECT * FROM read_parquet({parquet_lit})"),
                rows: output_rows as u64,
            },
        );
        let valid_times_utc: Vec<String> = {
            let mut times = std::collections::BTreeSet::new();
            for row in &read.rows {
                times.insert(row.valid_time_utc.clone());
            }
            times.into_iter().collect()
        };
        let requested_run = if matches!(
            &request.run,
            omo_protocol::series::RunSelector::Explicit { .. }
        ) {
            "explicit".to_owned()
        } else {
            "latest_complete".to_owned()
        };
        let accepted = AcceptedZarrResult {
            generation: self.generation,
            principal_hash: accepted_principal,
            run_ref: run_ref_value.clone(),
            manifest_id: manifest.manifest_id.clone(),
            selection_id: selection_id.0.clone(),
            checked_at_utc: manifest.checked_at_utc.clone(),
            object_versions: manifest.objects.clone(),
            metric_units: read.metric_units.clone(),
            complete: !result_ref.truncated,
            sql_context: Some(ZarrSqlContext {
                group: read.selection.group.clone(),
                reference_time_utc: read.run.reference_time_utc.clone(),
                metrics: read.metrics.clone(),
                metric_units: read.metric_units.clone(),
                window: read.selection.window.clone(),
                valid_times_utc,
                requested_run,
            }),
        };
        self.accepted_zarr_results
            .insert(request.result_id.clone(), accepted);
        let plot_artifact = create_plot_artifact(&result_ref, &self.result_root)
            .map_err(|error| error.to_string())?;
        let details = ZarrResultDetails {
            run_ref: Some(RunRef(run_ref_value)),
            selection_id: Some(selection_id),
            metrics: read.metrics,
            metric_units: read.metric_units,
            manifest_id: Some(manifest.manifest_id),
            skipped: read.skipped,
        };
        let result_body = SeriesResultBody {
            result_ref: serde_json::to_value(&result_ref).map_err(|error| error.to_string())?,
            parquet_path: parquet_path.to_string_lossy().into_owned(),
            matches_ref: serde_json::to_value(&matches_ref).map_err(|error| error.to_string())?,
            plot_ref: plot_artifact
                .reference
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| error.to_string())?,
            run: read.run,
            effective_window: EffectiveWindow {
                requested: [read.selection.window.start_h, read.selection.window.end_h],
                effective: [read.selection.window.start_h, read.selection.window.end_h],
                truncated: false,
            },
            plan: omo_protocol::series::ZARR_STATISTICS_LAYOUT_KIND.to_owned(),
            zarr: Some(details),
            scan_metrics: serde_json::json!({
                "index_bytes": read.index_bytes,
                "payload_bytes": read.payload_bytes,
                "metadata_bytes": read.metadata_bytes,
                "validation_bytes": read.validation_bytes,
                "extra_bytes": read.extra_bytes,
                "failed_bytes": read.failed_bytes,
                "bytes_read": total_bytes,
                "range_requests": read.range_requests,
                "unique_blocks": read.unique_blocks,
                "reused_blocks": read.reused_blocks,
                "attempts": read.scheduler_attempts,
                "retries": read.scheduler_retries,
                "elapsed_ms": duration_ms,
                "group_cache_hit": read.group_cache_hit,
                "catalog_ms": read.catalog_ms,
                "resolve_ms": read.resolve_ms,
                "chunk_read_ms": read.chunk_read_ms,
                "scheduler_attempts": read.scheduler_attempts,
                "scheduler_retries": read.scheduler_retries,
                "max_working_set_bytes": read.max_working_set_bytes,
                "duration_ms": duration_ms,
                "matched_stations": read.matches.iter().filter(|matched| matched.status == plan_g::MatchStatus::Matched).count(),
                "total_stations": read.matches.len(),
                "rows": output_rows,
                "result_truncated": result_ref.truncated,
            }),
        };
        serde_json::to_value(result_body).map_err(|error| error.to_string().into())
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
        forecast_run.meta_etag =
            (!output.resolved_snapshot_id.is_empty()).then(|| output.resolved_snapshot_id.clone());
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
            zarr: None,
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

impl EngineBackend {
    fn resolve_zarr_run(&mut self, request: ResolveRunRequest) -> Result<Value, BackendError> {
        use omo_protocol::{
            series::{ResolveRunResult, ZarrResultDetails},
            zarr::{ZarrLeadWindow, ZarrSelection},
        };
        use omo_worker::zarr::{
            catalog,
            manifest::build_manifest,
            remote_catalog::load_group,
            run::{self, EvidenceError},
        };

        let catalog = self
            .archive_catalog
            .as_ref()
            .ok_or("engine catalog is unavailable")?;
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == request.entry.id)
            .cloned()
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("unknown Zarr catalog entry".into()),
                    "unknown Zarr catalog entry",
                )
            })?;
        if entry != request.entry {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "Zarr catalog entry does not match the worker catalog".into(),
                ),
                "Zarr catalog entry does not match the worker catalog",
            ));
        }
        let layout = entry.zarr_layout.as_ref().ok_or_else(|| {
            BackendError::typed(
                FailKind::InvalidArgument("catalog entry is not a Zarr statistics source".into()),
                "catalog entry is not a Zarr statistics source",
            )
        })?;
        let zarr_request = request.zarr_selection.ok_or_else(|| {
            BackendError::typed(
                FailKind::InvalidArgument(
                    "Zarr run resolution requires metrics and a lead window".into(),
                ),
                "Zarr run resolution requires metrics and a lead window",
            )
        })?;
        if zarr_request.run != request.run {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("Zarr run selectors disagree".into()),
                "Zarr run selectors disagree",
            ));
        }
        let selection = ZarrSelection {
            group: layout.group,
            metrics: zarr_request.metrics,
            window: zarr_request.window,
        };
        selection.validate(u32::MAX).map_err(|error| {
            BackendError::typed(
                FailKind::InvalidArgument("invalid Zarr run selection".into()),
                format!("invalid Zarr run selection: {error}"),
            )
        })?;
        let group = layout.group;
        let (selection, run, manifest, metric_units, skipped) = self.with_zarr_store(|store| {
            let loaded = load_group(store, group).map_err(zarr_catalog_operation_error)?;
            let (available_metrics, candidates, skipped_arrays) =
                catalog::parse_group(&loaded.metadata).map_err(|error| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr catalog metadata is invalid".into()),
                        format!("Zarr catalog metadata is invalid: {error}"),
                    ))
                })?;
            let evidence = |_: &omo_worker::zarr::catalog::CandidateRun,
                            _: &[omo_protocol::zarr::ZarrMetric],
                            _: ZarrLeadWindow|
             -> Result<(), EvidenceError> { Ok(()) };
            let resolved = run::resolve(
                &selection,
                &request.run,
                &candidates,
                &available_metrics,
                &evidence,
            )
            .map_err(|error| ZarrOperationError::Backend(zarr_resolve_backend_error(error)))?;
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.reference_time_utc == resolved.reference_time_utc)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("resolved Zarr run disappeared from the catalog".into()),
                        "resolved Zarr run disappeared from the catalog",
                    ))
                })?;
            let root_generation = loaded
                .object_versions
                .iter()
                .find(|version| version.key == "zarr/predictions.zarr/zarr.json")
                .map(|version| version.generation.clone());
            let run = zarr_forecast_run(candidate, root_generation)
                .map_err(ZarrOperationError::Backend)?;
            let manifest = build_manifest(
                selection.group,
                run.reference_time_utc.clone(),
                selection.metrics.clone(),
                loaded.object_versions.clone(),
                omo_protocol::utc::now_utc_rfc3339(),
            )
            .map_err(|error| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("cannot build Zarr version manifest".into()),
                    format!("cannot build Zarr version manifest: {error}"),
                ))
            })?;
            let metric_units = zarr_metric_units(&loaded.metadata, &selection.metrics)
                .map_err(ZarrOperationError::Backend)?;
            let skipped = skipped_arrays
                .iter()
                .map(|array| format!("{}: {}", array.array_name, array.reason))
                .chain(resolved.skipped.iter().map(|candidate| {
                    format!("{}: {:?}", candidate.reference_time_utc, candidate.reason)
                }))
                .collect::<Vec<_>>();
            Ok((selection.clone(), run, manifest, metric_units, skipped))
        })?;
        let run_ref = omo_protocol::zarr::RunRef(
            self.zarr
                .register_run(entry.id.clone(), selection.clone(), manifest.clone())
                .map_err(zarr_backend_error)?,
        );
        let result = ResolveRunResult {
            run,
            zarr: Some(ZarrResultDetails {
                run_ref: Some(run_ref),
                selection_id: None,
                metrics: selection.metrics,
                metric_units,
                manifest_id: Some(manifest.manifest_id),
                skipped,
            }),
        };
        serde_json::to_value(result).map_err(|error| error.to_string().into())
    }

    fn catalog_check_zarr(&mut self, request: CatalogCheckRequest) -> Result<Value, BackendError> {
        use omo_protocol::series::{
            CatalogCheckResult, Readiness, ResolveRunRequest, ResolveRunResult,
            ZarrDiscoverRequest, ZarrDiscoverResult, ZarrResultDetails,
        };

        let entry_id = request.entry.id.clone();
        let catalog = self
            .archive_catalog
            .as_ref()
            .ok_or("engine catalog is unavailable")?;
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == entry_id)
            .cloned()
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("unknown Zarr catalog entry".into()),
                    "unknown Zarr catalog entry",
                )
            })?;
        if entry != request.entry {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "Zarr catalog entry does not match the worker catalog".into(),
                ),
                "Zarr catalog entry does not match the worker catalog",
            ));
        }

        let (readiness, details) = if let Some(selection) = request.zarr_selection {
            let resolved: ResolveRunResult =
                serde_json::from_value(self.resolve_zarr_run(ResolveRunRequest {
                    entry,
                    run: selection.run.clone(),
                    zarr_selection: Some(selection),
                })?)
                .map_err(|error| {
                    BackendError::typed(
                        FailKind::Query("Zarr run resolution response is invalid".into()),
                        format!("Zarr run resolution response is invalid: {error}"),
                    )
                })?;
            (
                Readiness::Ready { run: resolved.run },
                resolved.zarr.unwrap_or(ZarrResultDetails {
                    run_ref: None,
                    selection_id: None,
                    metrics: Vec::new(),
                    metric_units: Vec::new(),
                    manifest_id: None,
                    skipped: Vec::new(),
                }),
            )
        } else {
            let discovery: ZarrDiscoverResult = serde_json::from_value(
                self.zarr_discover(
                    &serde_json::to_value(ZarrDiscoverRequest {
                        entry_id: entry_id.clone(),
                        run: None,
                        window: None,
                        metrics: None,
                        cursor: None,
                    })
                    .map_err(|error| error.to_string())?,
                )?,
            )
            .map_err(|error| {
                BackendError::typed(
                    FailKind::Query("Zarr catalog response is invalid".into()),
                    format!("Zarr catalog response is invalid: {error}"),
                )
            })?;
            let readiness = discovery
                .runs
                .first()
                .map(|candidate| Readiness::Ready {
                    run: candidate.run.clone(),
                })
                .unwrap_or_else(|| Readiness::NotReady {
                    reason: omo_protocol::series::NotReadyReason::NoCompleteRun,
                    detail: "no processed Zarr run with valid metadata is available".into(),
                });
            let details = ZarrResultDetails {
                run_ref: None,
                selection_id: None,
                metrics: discovery.metrics,
                metric_units: discovery.metric_units,
                manifest_id: None,
                skipped: discovery.skipped,
            };
            (readiness, details)
        };
        serde_json::to_value(CatalogCheckResult {
            entry_id,
            readiness,
            zarr: Some(details),
        })
        .map_err(|error| error.to_string().into())
    }
}

impl WorkerBackend for EngineBackend {
    fn set_generation(&mut self, generation: u64) {
        if self.generation != generation
            && let Some(conn) = self.conn.as_ref()
        {
            clear_sql_views(conn);
        }
        self.local_http = None;
        self.local_http_handle = None;
        self.generation = generation;
        self.query_by_result.clear();
        self.accepted_zarr_results.clear();
        self.accepted_zarr_fields.clear();
        self.zarr_derived_results.clear();
        self.active_zarr_sql_binding = None;
        self.zarr_sql_views_active = false;
        self.zarr_loaded_groups.clear();
        self.zarr_shard_objects.clear();
        self.zarr_shard_index_cache.clear();
        self.zarr.set_generation(generation);
        self.block_arena = None;
        self.block_sequence = 0;
    }

    fn ready_capabilities(&self) -> Value {
        self.zarr.ready_capabilities()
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
        self.stage_reporter = reporter.clone();
        let listener = reporter.map(|reporter| {
            std::sync::Arc::new(move |notice| {
                use omo_worker::zarr::scheduler::SchedulerNotice;
                let stage = reporter.current_stage();
                match notice {
                    SchedulerNotice::RateLimited { retry_after_ms } => reporter.set_details(
                        stage,
                        serde_json::json!({
                            "zarr_state": "rate_limited",
                            "retry_after_ms": retry_after_ms,
                        }),
                    ),
                    SchedulerNotice::Retrying => reporter.set_details(
                        stage,
                        serde_json::json!({ "zarr_state": "retrying" }),
                    ),
                    SchedulerNotice::Resumed => reporter.set_stage(stage),
                }
            }) as std::sync::Arc<
                dyn Fn(omo_worker::zarr::scheduler::SchedulerNotice) + Send + Sync,
            >
        });
        omo_worker::zarr::store::shared_scheduler().set_listener(listener);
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
        self.zarr.set_network_enabled(false);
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
        self.zarr
            .set_network_enabled(!offline && conn.capabilities().remote);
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
        if self.conn.is_none() {
            return Err("engine is not bootstrapped".into());
        }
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
        if self.accepted_zarr_results.contains_key(id)
            || self.zarr_derived_results.contains_key(id)
        {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("result_id belongs to a protected result".into()),
                "result_id collision with a bound result",
            ));
        }
        let references_zarr = self.sql_references_zarr_data(sql);
        let zarr_principal = if references_zarr {
            match self.zarr.result_access_context() {
                Ok(access) => match access.principal_hash.clone() {
                    Some(principal) => Some(principal),
                    None => {
                        self.invalidate_zarr_bindings();
                        return Err(zarr_backend_error(
                            omo_worker::zarr::service::ZarrServiceError::Authentication(
                                omo_worker::zarr::auth::AuthError::IdentityUnverified,
                            ),
                        ));
                    }
                },
                Err(error) => {
                    self.invalidate_zarr_bindings();
                    return Err(zarr_backend_error(error));
                }
            }
        } else {
            None
        };
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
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
        let result_path_string = result.path.to_string_lossy().into_owned();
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
        if let Some(principal) = zarr_principal {
            let source = self
                .active_zarr_sql_binding
                .clone()
                .filter(|binding| binding.permits(self.generation, &principal));
            self.zarr_derived_results.insert(
                id.to_owned(),
                ZarrDerivedBinding {
                    principal_hash: principal,
                    source,
                    transformations: vec!["SQL query over local Zarr station_series".to_owned()],
                },
            );
            self.zarr_parquet_paths.insert(result_path_string);
        }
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

    fn zarr_discover(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::series::{ZarrCandidateRun, ZarrDiscoverRequest, ZarrDiscoverResult};
        use omo_worker::zarr::catalog;

        let request: ZarrDiscoverRequest =
            serde_json::from_value(body.clone()).map_err(|error| {
                BackendError::typed(
                    FailKind::InvalidArgument("invalid Zarr discovery request".into()),
                    format!("invalid Zarr discovery request: {error}"),
                )
            })?;
        let catalog = self
            .archive_catalog
            .as_ref()
            .ok_or("engine catalog is unavailable")?;
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == request.entry_id)
            .cloned()
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("unknown Zarr catalog entry".into()),
                    "unknown Zarr catalog entry",
                )
            })?;
        let group = entry
            .zarr_layout
            .as_ref()
            .map(|layout| layout.group)
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument(
                        "catalog entry is not a Zarr statistics source".into(),
                    ),
                    "catalog entry is not a Zarr statistics source",
                )
            })?;
        let catalog_version = catalog.version.clone();

        let (discovery, loaded, catalog_parts) = self.with_zarr_store(|store| {
            let loaded = std::sync::Arc::new(
                omo_worker::zarr::remote_catalog::load_group(store, group)
                    .map_err(zarr_catalog_operation_error)?,
            );
            let (available_metrics, candidates, skipped_arrays) =
                catalog::parse_group(&loaded.metadata).map_err(|error| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::Query("Zarr catalog metadata is invalid".into()),
                        format!("Zarr catalog metadata is invalid: {error}"),
                    ))
                })?;
            let selection = request
                .validate_for_entry(&entry, &available_metrics)
                .map_err(|error| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::InvalidArgument("invalid Zarr discovery selection".into()),
                        format!("invalid Zarr discovery selection: {error}"),
                    ))
                })?;
            let page = catalog::paginate(
                group,
                selection.as_ref().map(|selected| &selected.selection),
                &catalog_version,
                &available_metrics,
                &skipped_arrays,
                &candidates,
                request.cursor.as_deref(),
                catalog::MAX_RUNS_PER_PAGE,
            )
            .map_err(|error| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::InvalidArgument("invalid Zarr catalog cursor or selection".into()),
                    format!("invalid Zarr catalog cursor or selection: {error}"),
                ))
            })?;
            let root_generation = loaded
                .object_versions
                .iter()
                .find(|version| version.key == "zarr/predictions.zarr/zarr.json")
                .map(|version| version.generation.clone());
            let runs = page
                .runs
                .iter()
                .map(|candidate| {
                    Ok(ZarrCandidateRun {
                        run: zarr_forecast_run(candidate, root_generation.clone())
                            .map_err(ZarrOperationError::Backend)?,
                        run_ref: None,
                    })
                })
                .collect::<Result<Vec<_>, ZarrOperationError>>()?;
            let metric_units = zarr_metric_units(&loaded.metadata, &page.metrics)
                .map_err(ZarrOperationError::Backend)?;
            let mut skipped = page
                .skipped_arrays
                .iter()
                .map(|array| format!("{}: {}", array.array_name, array.reason))
                .collect::<Vec<_>>();
            let readiness = if let Some(selected) = selection.as_ref() {
                use omo_protocol::series::{NotReadyReason, Readiness};
                use omo_worker::zarr::run::{self, EvidenceError, ResolveError};
                let evidence = |_: &omo_worker::zarr::catalog::CandidateRun,
                                _: &[omo_protocol::zarr::ZarrMetric],
                                _: omo_protocol::zarr::ZarrLeadWindow|
                 -> Result<(), EvidenceError> { Ok(()) };
                match run::resolve(
                    &selected.selection,
                    &selected.run,
                    &candidates,
                    &available_metrics,
                    &evidence,
                ) {
                    Ok(resolved) => {
                        skipped.extend(resolved.skipped.iter().map(|candidate| {
                            format!("{}: {:?}", candidate.reference_time_utc, candidate.reason)
                        }));
                        let Some(candidate) = candidates.iter().find(|candidate| {
                            candidate.reference_time_utc == resolved.reference_time_utc
                        }) else {
                            return Err(ZarrOperationError::Backend(BackendError::typed(
                                FailKind::Query(
                                    "resolved Zarr run disappeared from the catalog".into(),
                                ),
                                "resolved Zarr run disappeared from the catalog",
                            )));
                        };
                        let run = zarr_forecast_run(candidate, root_generation.clone())
                            .map_err(ZarrOperationError::Backend)?;
                        Some(Readiness::Ready { run })
                    }
                    Err(ResolveError::NoCompleteRun) => Some(Readiness::NotReady {
                        reason: NotReadyReason::NoCompleteRun,
                        detail: "no complete Zarr run covers the request".into(),
                    }),
                    Err(ResolveError::ExplicitRunNotFound) => Some(Readiness::NotReady {
                        reason: NotReadyReason::LatestMissing,
                        detail: "requested Zarr run was not found".into(),
                    }),
                    Err(ResolveError::RunIncomplete) => Some(Readiness::NotReady {
                        reason: NotReadyReason::NoCompleteRun,
                        detail: "requested Zarr run is incomplete".into(),
                    }),
                    Err(ResolveError::MetricUnavailable) => Some(Readiness::NotReady {
                        reason: NotReadyReason::VariableMissing,
                        detail: "selected Zarr metric is unavailable".into(),
                    }),
                    Err(error) => {
                        return Err(ZarrOperationError::Backend(zarr_resolve_backend_error(
                            error,
                        )));
                    }
                }
            } else {
                None
            };
            Ok((
                ZarrDiscoverResult {
                    entry_id: request.entry_id.clone(),
                    group,
                    catalog_version: catalog_version.clone(),
                    metrics: page.metrics,
                    metric_units,
                    runs,
                    next_cursor: page.next_cursor,
                    checked_at_utc: omo_protocol::utc::now_utc_rfc3339(),
                    readiness,
                    skipped,
                },
                loaded,
                std::sync::Arc::new((available_metrics, candidates, skipped_arrays)),
            ))
        })?;
        // `zarr_discover` always loads fresh catalog/coordinate metadata online; publish that
        // freshly verified result as the session group so an immediately following series/map
        // query reuses the catalog and coordinates it just verified rather than re-fetching them.
        let access = self
            .zarr
            .verified_access_context()
            .map_err(zarr_backend_error)?;
        if let Some(principal) = access.principal_hash {
            self.zarr_loaded_groups.insert(
                (principal, group.as_str().to_owned()),
                SessionGroupCacheEntry {
                    loaded,
                    catalog: catalog_parts,
                },
            );
        }
        serde_json::to_value(discovery).map_err(|error| error.to_string().into())
    }

    fn catalog_check(&mut self, body: &Value) -> Result<Value, BackendError> {
        let req: CatalogCheckRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        if req.entry.zarr_layout.is_some() {
            return self.catalog_check_zarr(req);
        }
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let readiness = if req.entry.layout.kind == ICECHUNK_LAYOUT_KIND {
            omo_engine::icechunk::check_icechunk_readiness(conn, &req.entry)
        } else {
            check_readiness(conn, &req.entry)
        };
        let result = CatalogCheckResult {
            entry_id: req.entry.id,
            readiness,
            zarr: None,
        };
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    fn resolve_run(&mut self, body: &Value) -> Result<Value, BackendError> {
        let req: ResolveRunRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        if req.entry.zarr_layout.is_some() {
            return self.resolve_zarr_run(req);
        }
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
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
        serde_json::to_value(ResolveRunResult { run, zarr: None }).map_err(|e| e.to_string().into())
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
        let result =
            omo_engine::icechunk::list_stac_variables(conn, &req.catalog_url, &req.collection_id)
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
                if store_url == omo_protocol::zarr::ZARR_STATISTICS_ROOT {
                    let native: omo_protocol::data_source::ZarrStatisticsSelector =
                        serde_json::from_value(selector.clone()).map_err(|error| {
                            BackendError::typed(
                                FailKind::InvalidArgument(error.to_string()),
                                "invalid native Zarr selector",
                            )
                        })?;
                    native.validate(variable).map_err(|error| {
                        BackendError::typed(
                            FailKind::InvalidArgument(error),
                            "invalid native Zarr selector",
                        )
                    })?;
                    if !self.zarr.ready_capabilities()["zarr_statistics"]
                        .as_bool()
                        .unwrap_or(false)
                    {
                        return Err(BackendError::typed(
                            FailKind::Capability("native Zarr statistics is unavailable".into()),
                            "native Zarr statistics is unavailable",
                        ));
                    }
                    let run = self
                        .zarr
                        .resolve_run(&native.run_ref.0, native.group.entry_id())
                        .map_err(zarr_backend_error)?;
                    if run.manifest.group != native.group
                        || run.manifest.reference_time_utc != native.reference_time_utc
                        || !run
                            .manifest
                            .metrics
                            .iter()
                            .any(|metric| metric.array_name == *variable)
                        || native.lead_h < run.selection.window.start_h
                        || native.lead_h > run.selection.window.end_h
                    {
                        return Err(zarr_backend_error(
                            omo_worker::zarr::service::ZarrServiceError::StaleReference,
                        ));
                    }
                } else {
                    omo_engine::icechunk::IcechunkZarrSlice::parse(store_url, variable, selector)
                        .map_err(|error| {
                        BackendError::typed(
                            FailKind::InvalidArgument(error.to_string()),
                            "invalid ZarrChunk Icechunk selector",
                        )
                    })?;
                }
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
            if store_url == omo_protocol::zarr::ZARR_STATISTICS_ROOT {
                let native: omo_protocol::data_source::ZarrStatisticsSelector =
                    serde_json::from_value(selector.clone()).map_err(|error| {
                        BackendError::typed(
                            FailKind::InvalidArgument(error.to_string()),
                            "invalid native Zarr selector",
                        )
                    })?;
                let _metric = native_zarr_metric(&native, variable)?;
                if let Some(binding) = self.accepted_zarr_fields.get(&request.source_id) {
                    let field = self.fields.peek(&request.source_id).ok_or_else(|| {
                        BackendError::typed(
                            FailKind::SourceChanged,
                            "native Zarr field binding is stale",
                        )
                    })?;
                    if binding.generation != self.generation
                        || binding.run_ref != native.run_ref.0
                        || field.source_layout != omo_protocol::map::SourceLayout::ZarrStatistics
                        || !bbox_contains_bbox(&field.coverage, &request.roi_bbox)
                    {
                        return Err(BackendError::typed(
                            FailKind::InvalidArgument(
                                "native Zarr export range is outside the registered selection"
                                    .into(),
                            ),
                            "native Zarr export range is outside the registered selection",
                        ));
                    }
                }
                let field = self.load_native_zarr_source_field(
                    &request.source_id,
                    variable,
                    selector,
                    &request.roi_bbox,
                )?;
                let omo_engine::map::field::GridValues::Regular(grid) = &field.values else {
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "native Zarr source did not produce a regular numeric grid",
                    ));
                };
                for row in 0..grid.ny {
                    let lat = grid.lat_top - row as f64 * grid.dlat;
                    for col in 0..grid.nx {
                        let lon = grid.lon_west + col as f64 * grid.dlon;
                        if !bbox_contains(&request.roi_bbox, lon, lat) {
                            continue;
                        }
                        let value = grid.values[row * grid.nx + col];
                        stats.total_px = stats.total_px.saturating_add(1);
                        stats.valid_px =
                            stats.valid_px.saturating_add(u64::from(value.is_finite()));
                        rows.push((lon, lat, value));
                        if rows.len() > max_rows {
                            break;
                        }
                    }
                    if rows.len() > max_rows {
                        break;
                    }
                }
            } else {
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
        let field_source_object = (matches!(
            field.source_layout,
            omo_protocol::map::SourceLayout::Icechunk
                | omo_protocol::map::SourceLayout::ZarrStatistics
        ) && !field.source_object.is_empty())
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
        if req.zarr.is_some() {
            return WorkerBackend::map_load_zarr_field(self, &req);
        }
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
            zarr: None,
        };
        self.fields.insert(field);
        serde_json::to_value(result).map_err(|e| e.to_string().into())
    }

    fn map_load_zarr_field(
        &mut self,
        req: &omo_protocol::map::LoadFieldRequest,
    ) -> Result<Value, BackendError> {
        let started = Instant::now();
        use omo_protocol::{
            map::{LoadFieldResult, SourceLayout, ZarrMapIdentity},
            series::{ForecastRun, RunSelector},
            zarr::{RunRef, ZarrSelection},
        };
        use omo_worker::zarr::{
            catalog as zarr_catalog,
            manifest::build_manifest,
            reader::{Reader, Sample, Selection, run_parallel_bounded},
            run::{self, EvidenceError},
            store::RangeStore,
        };

        let catalog = self
            .archive_catalog
            .as_ref()
            .ok_or("engine catalog is unavailable")?;
        if req.catalog_version != catalog.version {
            return Err(BackendError::typed(
                FailKind::SourceChanged,
                "Zarr catalog version changed before the request",
            ));
        }
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.id == req.catalog_entry.id)
            .cloned()
            .ok_or_else(|| {
                BackendError::typed(
                    FailKind::InvalidArgument("unknown Zarr catalog entry".into()),
                    "unknown Zarr catalog entry",
                )
            })?;
        if entry != req.catalog_entry {
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "Zarr catalog entry does not match the worker catalog".into(),
                ),
                "Zarr catalog entry does not match the worker catalog",
            ));
        }
        let layout = entry.zarr_layout.as_ref().ok_or_else(|| {
            BackendError::typed(
                FailKind::InvalidArgument("catalog entry is not a Zarr statistics source".into()),
                "catalog entry is not a Zarr statistics source",
            )
        })?;
        let map = req.zarr.as_ref().expect("native Zarr branch");
        let selection = ZarrSelection {
            group: layout.group,
            metrics: map.metrics.clone(),
            window: map.window,
        };
        req.validate_zarr(layout.group, u32::MAX).map_err(|error| {
            BackendError::typed(
                FailKind::InvalidArgument(error),
                "invalid native Zarr map selection",
            )
        })?;
        let registered = map
            .run_ref
            .as_ref()
            .map(|run_ref| {
                self.zarr
                    .resolve_run(&run_ref.0, &entry.id)
                    .map(Clone::clone)
                    .map_err(zarr_backend_error)
            })
            .transpose()?;
        if let Some(run) = &registered {
            let explicit_ref = match &req.run {
                omo_protocol::map::MapRunSelector::Explicit(reference) => Some(reference.as_str()),
                omo_protocol::map::MapRunSelector::LatestComplete => None,
            };
            run.validate_derived_selection(&selection, explicit_ref)
                .map_err(zarr_backend_error)?;
        }

        let access = self
            .zarr
            .verified_access_context()
            .map_err(zarr_backend_error)?;
        let cache = self.zarr_cache_for(&access);
        let cancel = std::sync::Arc::clone(&self.series_cancel);
        let group = layout.group;
        let principal = access.principal_hash.clone().ok_or_else(|| {
            zarr_backend_error(omo_worker::zarr::service::ZarrServiceError::Authentication(
                omo_worker::zarr::auth::AuthError::IdentityUnverified,
            ))
        })?;
        let catalog_store = std::sync::Arc::new(
            self.zarr
                .store()
                .map_err(zarr_backend_error)?
                .with_cancellation(std::sync::Arc::clone(&self.series_cancel)),
        );
        let catalog_started = Instant::now();
        let catalog_metadata_before = catalog_store.metadata_traffic_bytes();
        let (loaded_group, catalog_parts, group_cache_hit) = zarr_session_group(
            &mut self.zarr_loaded_groups,
            &catalog_store,
            group,
            &principal,
        )
        .map_err(ZarrOperationError::into_backend)?;
        let catalog_ms = catalog_started.elapsed().as_millis() as u64;
        let catalog_metadata_bytes = catalog_store
            .metadata_traffic_bytes()
            .saturating_sub(catalog_metadata_before);
        let shard_objects_snapshot = self.zarr_shard_objects.clone();
        let shard_index_cache = std::sync::Arc::clone(&self.zarr_shard_index_cache);
        let requested_bbox = req.bbox.clone();
        let active_array = map.active_array.clone();
        let result = self.with_zarr_store(|store| {
            let scheduled_before = store.schedule_stats();
            let discarded_before = store.discarded_retry_bytes();
            let loaded = loaded_group.as_ref();
            let resolve_started = Instant::now();
            let validation_start = store.metadata_traffic_bytes();
            let (available_metrics, candidates, _) = catalog_parts.as_ref();
            let candidate_ref = if let Some(run) = &registered {
                if run.manifest.metrics != selection.metrics
                    || run.manifest.group != group
                    || loaded.object_versions.iter().any(|current| {
                        !run.manifest
                            .objects
                            .iter()
                            .any(|expected| expected == current)
                    })
                {
                    return Err(ZarrOperationError::Backend(zarr_backend_error(
                        omo_worker::zarr::service::ZarrServiceError::StaleReference,
                    )));
                }
                run.manifest.reference_time_utc.as_str()
            } else {
                let evidence = |candidate: &zarr_catalog::CandidateRun,
                                metrics: &[omo_protocol::zarr::ZarrMetric],
                                selected_window: omo_protocol::zarr::ZarrLeadWindow|
                 -> Result<(), EvidenceError> {
                    use omo_worker::zarr::store::StoreError;
                    if cancel.is_cancelled() {
                        return Err(EvidenceError::Failure(run::EvidenceFailure::Transport));
                    }
                    let Some(init_index) = loaded
                        .metadata
                        .init_time
                        .values
                        .iter()
                        .position(|t| t == &candidate.reference_time_utc)
                    else {
                        return Err(EvidenceError::MissingPublication);
                    };
                    let leads = zarr_lead_indices(&loaded.metadata, selected_window);
                    let Some(&lead_min) = leads.first().map(|(index, _)| index) else {
                        return Err(EvidenceError::MissingPublication);
                    };
                    let lead_max = leads.last().map(|(index, _)| *index).unwrap_or(lead_min);
                    let lats = &loaded.metadata.latitude.values;
                    let lons = &loaded.metadata.longitude.values;
                    let (mut lat_idxs, col_pairs) =
                        omo_worker::zarr::region::select_bbox_axes(lats, lons, &requested_bbox);
                    lat_idxs.sort_unstable();
                    let lon_idxs: Vec<usize> = col_pairs.into_iter().map(|(i, _)| i).collect();
                    if lat_idxs.is_empty() || lon_idxs.is_empty() {
                        return Err(EvidenceError::MissingPublication);
                    }
                    let (lat_min_i, lat_max_i) = (lat_idxs[0], *lat_idxs.last().unwrap());
                    let (lon_min_i, lon_max_i) = (lon_idxs[0], *lon_idxs.last().unwrap());
                    for metric in metrics {
                        let Some(array) = loaded.arrays.get(&metric.array_name) else {
                            return Err(EvidenceError::Failure(run::EvidenceFailure::Corrupt));
                        };
                        let axis_pos = |name: &str| array.dimensions.iter().position(|d| d == name);
                        let (Some(init_axis), Some(lead_axis), Some(lat_axis), Some(lon_axis)) = (
                            axis_pos("init_time"),
                            axis_pos("lead_time"),
                            axis_pos("lat"),
                            axis_pos("lon"),
                        ) else {
                            return Err(EvidenceError::Failure(run::EvidenceFailure::Corrupt));
                        };
                        let mut shards = std::collections::BTreeSet::<Vec<u64>>::new();
                        for row in [lat_min_i, lat_max_i] {
                            for col in [lon_min_i, lon_max_i] {
                                for lead in [lead_min, lead_max] {
                                    let mut idx = vec![0u64; array.shard_shape.len()];
                                    idx[init_axis] = init_index as u64;
                                    idx[lead_axis] = lead;
                                    idx[lat_axis] = row as u64;
                                    idx[lon_axis] = col as u64;
                                    let shard: Vec<u64> = idx
                                        .iter()
                                        .zip(&array.shard_shape)
                                        .map(|(i, size)| i / size)
                                        .collect();
                                    shards.insert(shard);
                                }
                            }
                        }
                        for shard in shards {
                            let relative_key = match loaded.shard_key(
                                group.as_str(),
                                &metric.array_name,
                                &shard,
                            ) {
                                Ok(key) => key,
                                Err(_) => {
                                    return Err(EvidenceError::Failure(
                                        run::EvidenceFailure::Corrupt,
                                    ));
                                }
                            };
                            let object_key = relative_key.trim_start_matches('/').to_owned();
                            match store.object_metadata(&object_key) {
                                Ok(_) => {}
                                Err(StoreError::NotFound) => {
                                    return Err(EvidenceError::MissingPublication);
                                }
                                Err(StoreError::PreconditionFailed)
                                | Err(StoreError::InvalidVersion) => {
                                    return Err(EvidenceError::Failure(
                                        run::EvidenceFailure::VersionChanged,
                                    ));
                                }
                                Err(_) => {
                                    return Err(EvidenceError::Failure(
                                        run::EvidenceFailure::Transport,
                                    ));
                                }
                            }
                        }
                    }
                    Ok(())
                };
                let resolved = run::resolve(
                    &selection,
                    &match &req.run {
                        omo_protocol::map::MapRunSelector::LatestComplete => {
                            RunSelector::latest_complete()
                        }
                        omo_protocol::map::MapRunSelector::Explicit(reference_time_utc) => {
                            RunSelector::explicit(reference_time_utc.clone())
                        }
                    },
                    candidates,
                    available_metrics,
                    &evidence,
                )
                .map_err(|error| ZarrOperationError::Backend(zarr_resolve_backend_error(error)))?;
                // Use a candidate-owned string so no borrowed temporary escapes this closure.
                let candidate = candidates
                    .iter()
                    .find(|candidate| candidate.reference_time_utc == resolved.reference_time_utc)
                    .ok_or_else(|| {
                        ZarrOperationError::Backend(BackendError::typed(
                            FailKind::Query(
                                "resolved Zarr run disappeared from the catalog".into(),
                            ),
                            "resolved Zarr run disappeared from the catalog",
                        ))
                    })?;
                candidate.reference_time_utc.as_str()
            };
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.reference_time_utc == candidate_ref)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(zarr_backend_error(
                        omo_worker::zarr::service::ZarrServiceError::StaleReference,
                    ))
                })?;
            let init_index = loaded
                .metadata
                .init_time
                .values
                .iter()
                .position(|time| time == candidate_ref)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::SourceChanged,
                        "resolved Zarr init coordinate is unavailable",
                    ))
                })? as u64;
            selection
                .validate(candidate.max_lead_hours)
                .map_err(|error| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::InvalidArgument(format!(
                            "invalid native Zarr selection: {error}"
                        )),
                        "invalid native Zarr selection",
                    ))
                })?;
            let (lead_index, _, valid_time) = select_zarr_map_lead(
                &loaded.metadata.lead_hours.values,
                &candidate.lead_hours,
                selection.window,
                candidate_ref,
                req.valid_time_utc.as_deref(),
            )
            .map_err(ZarrOperationError::Backend)?;
            let metric = selection
                .metrics
                .iter()
                .find(|metric| metric.array_name == active_array)
                .ok_or_else(|| {
                    ZarrOperationError::Backend(BackendError::typed(
                        FailKind::InvalidArgument("active Zarr metric is not selected".into()),
                        "active Zarr metric is not selected",
                    ))
                })?;
            let array = loaded.arrays.get(&metric.array_name).ok_or_else(|| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("selected Zarr array is not decodable".into()),
                    "selected Zarr array is not decodable",
                ))
            })?;
            let axis = |name: &str| {
                array
                    .dimensions
                    .iter()
                    .position(|dimension| dimension == name)
            };
            let invalid_array = || {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("selected Zarr metric has invalid dimension metadata".into()),
                    "selected Zarr metric has invalid dimension metadata",
                ))
            };
            let init_axis = axis("init_time").ok_or_else(invalid_array)?;
            let lead_axis = axis("lead_time").ok_or_else(invalid_array)?;
            let lat_axis = axis("lat").ok_or_else(invalid_array)?;
            let lon_axis = axis("lon").ok_or_else(invalid_array)?;
            if array.dimensions.len() != 4
                || [init_axis, lead_axis, lat_axis, lon_axis]
                    .into_iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    != 4
            {
                return Err(invalid_array());
            }
            let lats = &loaded.metadata.latitude.values;
            let lons = &loaded.metadata.longitude.values;
            if array.shape[init_axis] != loaded.metadata.init_time.values.len() as u64
                || array.shape[lead_axis] != loaded.metadata.lead_hours.values.len() as u64
                || array.shape[lat_axis] != lats.len() as u64
                || array.shape[lon_axis] != lons.len() as u64
            {
                return Err(invalid_array());
            }
            let (rows, cols) =
                omo_worker::zarr::region::select_bbox_axes(lats, lons, &requested_bbox);
            const MAX_MAP_CELLS: usize = 4_000_000;
            if rows
                .len()
                .checked_mul(cols.len())
                .is_none_or(|cells| cells > MAX_MAP_CELLS)
            {
                return Err(ZarrOperationError::Backend(BackendError::typed(
                    FailKind::BudgetExceeded(
                        "native Zarr map region exceeds the working-set budget".into(),
                    ),
                    "native Zarr map region exceeds the working-set budget",
                )));
            }
            let mut region_source = vec![None; rows.len().saturating_mul(cols.len())];
            let mut target_objects = loaded.object_versions.clone();
            let reader = (if let Some(cache) = &cache {
                Reader::with_cache(
                    std::sync::Arc::clone(&store),
                    std::sync::Arc::clone(cache),
                    &access,
                )
            } else {
                Reader::new(std::sync::Arc::clone(&store))
            })
            .with_shard_index_cache(std::sync::Arc::clone(&shard_index_cache));
            let mut chunk_points =
                std::collections::BTreeMap::<(Vec<u64>, Vec<u64>), Vec<(usize, usize)>>::new();
            for (row_pos, &lat_index) in rows.iter().enumerate() {
                for (col_pos, &(lon_index, _)) in cols.iter().enumerate() {
                    let mut indices = vec![0; array.shape.len()];
                    indices[init_axis] = init_index;
                    indices[lead_axis] = lead_index;
                    indices[lat_axis] = lat_index as u64;
                    indices[lon_axis] = lon_index as u64;
                    let shard = indices
                        .iter()
                        .zip(&array.shard_shape)
                        .map(|(index, size)| index / size)
                        .collect::<Vec<_>>();
                    let inner = indices
                        .iter()
                        .zip(&array.shard_shape)
                        .zip(&array.inner_shape)
                        .map(|((index, shard_size), inner_size)| (index % shard_size) / inner_size)
                        .collect::<Vec<_>>();
                    chunk_points
                        .entry((shard, inner))
                        .or_default()
                        .push((row_pos, col_pos));
                }
            }
            let selection_reader = Selection {
                dimensions: array.dimensions.clone(),
                shape: array.shape.clone(),
                indices: array
                    .dimensions
                    .iter()
                    .map(|name| (name.clone(), 0))
                    .collect(),
                inner_shape: array.inner_shape.clone(),
            };
            let mut object_versions = std::collections::BTreeMap::new();
            let (
                mut index_bytes,
                mut payload_bytes,
                mut extra_bytes,
                mut failed_bytes,
                mut range_requests,
            ) = (0u64, 0u64, 0u64, 0u64, 0u64);
            let mut unique_blocks = 0u64;
            let mut reused_blocks = 0u64;

            let mut map_jobs = Vec::with_capacity(chunk_points.len());
            for ((shard, inner), points) in chunk_points {
                let key = loaded
                    .shard_key(group.as_str(), &metric.array_name, &shard)
                    .map_err(zarr_catalog_operation_error)?;
                let full_key = format!("zarr/predictions.zarr/{}", key.trim_start_matches('/'));
                let known_object = shard_objects_snapshot.get(&full_key).cloned();
                map_jobs.push((key, full_key, shard, inner, points, known_object));
            }
            let resolve_ms = resolve_started.elapsed().as_millis() as u64;
            let mut window_objects: Vec<omo_worker::zarr::store::ObjectMetadata> = Vec::new();
            let mut verified_versions = Vec::new();
            if let Some(run) = &registered {
                // Derived requests on a bound `run_ref`: reuse session-held object metadata
                // only when its exact generation matches the run's verified manifest.
                for (_, _, _, _, _, known_object) in &map_jobs {
                    if let Some(object) = known_object {
                        if run
                            .manifest
                            .objects
                            .iter()
                            .any(|expected| expected == &object.version)
                        {
                            verified_versions.push(object.version.clone());
                        }
                    }
                }
            } else {
                // A new `run_ref` covers the whole selected window: fetch and pin every
                // data shard touched by that window so derived hour switches (including
                // crossing the outer shard boundary, e.g. 48 -> 49) stay bound to the
                // exact versions verified here.
                let mut window_shard_keys = std::collections::BTreeSet::<String>::new();
                let window_leads = zarr_lead_indices(&loaded.metadata, selection.window)
                    .into_iter()
                    .map(|(index, _)| index)
                    .collect::<Vec<u64>>();
                for selected_metric in &selection.metrics {
                    let m_array = loaded
                        .arrays
                        .get(&selected_metric.array_name)
                        .ok_or_else(|| {
                            ZarrOperationError::Backend(BackendError::typed(
                                FailKind::Query("Zarr window metric layout is unavailable".into()),
                                "Zarr window metric layout is unavailable",
                            ))
                        })?;
                    let axis_pos = |name: &str, fallback: usize| {
                        m_array
                            .dimensions
                            .iter()
                            .position(|dim| dim == name)
                            .unwrap_or(fallback)
                    };
                    let m_init = axis_pos("init_time", init_axis);
                    let m_lead = axis_pos("lead_time", lead_axis);
                    let m_lat = axis_pos("lat", lat_axis);
                    let m_lon = axis_pos("lon", lon_axis);
                    let lead_shards = window_leads
                        .iter()
                        .map(|lead| lead / m_array.shard_shape[m_lead])
                        .collect::<std::collections::BTreeSet<_>>();
                    let lat_shards = rows
                        .iter()
                        .map(|row| (*row as u64) / m_array.shard_shape[m_lat])
                        .collect::<std::collections::BTreeSet<_>>();
                    let lon_shards = cols
                        .iter()
                        .map(|(col, _)| (*col as u64) / m_array.shard_shape[m_lon])
                        .collect::<std::collections::BTreeSet<_>>();
                    let init_shard = init_index / m_array.shard_shape[m_init];
                    for lead_shard in &lead_shards {
                        for lat_shard in &lat_shards {
                            for lon_shard in &lon_shards {
                                let mut shard = vec![0u64; m_array.dimensions.len()];
                                shard[m_init] = init_shard;
                                shard[m_lead] = *lead_shard;
                                shard[m_lat] = *lat_shard;
                                shard[m_lon] = *lon_shard;
                                let relative_key = loaded
                                    .shard_key(
                                        group.as_str(),
                                        &selected_metric.array_name,
                                        &shard,
                                    )
                                    .map_err(zarr_catalog_operation_error)?;
                                window_shard_keys
                                    .insert(relative_key.trim_start_matches('/').to_owned());
                            }
                        }
                    }
                }
                let window_keys: Vec<String> =
                    window_shard_keys.into_iter().collect();
                let window_stop = std::sync::atomic::AtomicBool::new(false);
                let window_workers =
                    store.concurrency_limit().min(window_keys.len().max(1));
                let window_results = run_parallel_bounded(
                    window_keys.len(),
                    window_workers,
                    &window_stop,
                    |index| store.object_metadata(&window_keys[index]),
                );
                for result in window_results {
                    let object = result
                        .ok_or(ZarrOperationError::Store(
                            omo_worker::zarr::store::StoreError::Cancelled,
                        ))?
                        .map_err(ZarrOperationError::Store)?;
                    verified_versions.push(object.version.clone());
                    window_objects.push(object);
                }
            }
            reader.record_verified_objects(verified_versions);
            let stop = std::sync::atomic::AtomicBool::new(false);
            let map_path = format!("/{}/{}", group.as_str(), metric.array_name);
            let workers = store.concurrency_limit().min(map_jobs.len().max(1));
            let chunk_started = Instant::now();
            let map_fetched =
                run_parallel_bounded(map_jobs.len(), workers, &stop, |index| {
                    cancel.check().map_err(|error| {
                        ZarrOperationError::Backend(map_series_error(error))
                    })?;
                    let (key, full_key, shard, inner, points, known_object) = &map_jobs[index];
                    let object = match known_object {
                        Some(object) => object.clone(),
                        None => store
                            .object_metadata(key)
                            .map_err(ZarrOperationError::Store)?,
                    };
                    let (samples, read_stats) = reader
                        .read_inner_chunk(
                            array.metadata.clone(),
                            &selection_reader,
                            &map_path,
                            object.clone(),
                            &object.version,
                            shard,
                            inner,
                        )
                        .map_err(zarr_reader_operation_error)?;
                    let extents = (0..array.shape.len())
                        .map(|dim| {
                            let shard_origin = shard[dim] * array.shard_shape[dim];
                            let inner_origin = inner[dim] * array.inner_shape[dim];
                            array.shape[dim]
                                .min(shard_origin + array.shard_shape[dim])
                                .min(shard_origin + inner_origin + array.inner_shape[dim])
                                - (shard_origin + inner_origin)
                        })
                        .collect::<Vec<_>>();
                    let mut cells = Vec::with_capacity(points.len());
                    for (row_pos, col_pos) in points {
                        let mut indices = vec![0; array.shape.len()];
                        indices[init_axis] = init_index;
                        indices[lead_axis] = lead_index;
                        indices[lat_axis] = rows[*row_pos] as u64;
                        indices[lon_axis] = cols[*col_pos].0 as u64;
                        let local = indices
                            .iter()
                            .enumerate()
                            .fold(0usize, |flat, (dim, value)| {
                                flat * extents[dim] as usize
                                    + (value
                                        - shard[dim] * array.shard_shape[dim]
                                        - inner[dim] * array.inner_shape[dim])
                                        as usize
                            });
                        let value = match samples.get(local) {
                            Some(Sample::Value(value)) => Some(*value),
                            Some(Sample::Missing | Sample::InvalidNaN) => None,
                            Some(Sample::InvalidInfinity) => {
                                return Err(ZarrOperationError::Backend(BackendError::typed(
                                    FailKind::Query("Zarr map source contains infinity".into()),
                                    "Zarr map source contains infinity",
                                )));
                            }
                            None => {
                                return Err(ZarrOperationError::Backend(BackendError::typed(
                                    FailKind::Query(
                                        "Zarr chunk did not cover a requested region cell".into(),
                                    ),
                                    "Zarr chunk did not cover a requested region cell",
                                )));
                            }
                        };
                        cells.push((*row_pos * cols.len() + *col_pos, value));
                    }
                    Ok((read_stats, cells, object, full_key.clone()))
                });
            cancel
                .check()
                .map_err(|error| ZarrOperationError::Backend(map_series_error(error)))?;
            let mut fetched_metadata = Vec::with_capacity(map_fetched.len());
            for slot in map_fetched {
                let (read_stats, cells, object, full_key) = match slot {
                    Some(Ok(value)) => value,
                    Some(Err(error)) => return Err(error),
                    None => {
                        cancel.check().map_err(|error| {
                            ZarrOperationError::Backend(map_series_error(error))
                        })?;
                        return Err(ZarrOperationError::Backend(BackendError::typed(
                            FailKind::Query("Zarr map parallel read aborted".into()),
                            "Zarr map parallel chunk read aborted",
                        )));
                    }
                };
                index_bytes = index_bytes.saturating_add(read_stats.index_bytes);
                payload_bytes = payload_bytes.saturating_add(read_stats.payload_bytes);
                extra_bytes = extra_bytes.saturating_add(read_stats.extra_bytes);
                failed_bytes = failed_bytes.saturating_add(read_stats.failed_bytes);
                range_requests = range_requests.saturating_add(read_stats.range_requests);
                unique_blocks = unique_blocks.saturating_add(u64::from(read_stats.reused_blocks == 0));
                reused_blocks = reused_blocks.saturating_add(read_stats.reused_blocks);
                object_versions.insert(full_key, object.version.clone());
                for (cell_index, value) in cells {
                    region_source[cell_index] = value;
                }
                fetched_metadata.push(object);
            }
            let chunk_read_ms = chunk_started.elapsed().as_millis() as u64;
            let latitudes = rows.iter().map(|index| lats[*index]).collect::<Vec<_>>();
            let longitudes = cols
                .iter()
                .map(|(_, longitude)| *longitude)
                .collect::<Vec<_>>();
            let region = omo_worker::zarr::region::extract_region(
                &[1, 1, latitudes.len(), longitudes.len()],
                2,
                3,
                &latitudes,
                &longitudes,
                &region_source,
                &requested_bbox,
                4_000_000,
            )
            .map_err(|error| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::InvalidArgument(format!("invalid native Zarr map region: {error}")),
                    "invalid native Zarr map region",
                ))
            })?;
            let unit = loaded
                .metadata
                .arrays
                .iter()
                .find(|array| array.name == metric.array_name)
                .and_then(|array| array.units.as_deref())
                .unwrap_or("");
            let (grid, stats) = omo_engine::map::field::GridValues::from_region_axes(
                &region.latitudes,
                &region.longitudes,
                &region.values,
                unit,
            )
            .map_err(|message| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query(message.into()),
                    "native Zarr region axes are not a regular map grid",
                ))
            })?;
            target_objects.extend(window_objects.into_iter().map(|object| object.version));
            target_objects.extend(object_versions.into_values());
            target_objects.sort_by(|a, b| a.key.cmp(&b.key));
            if target_objects
                .windows(2)
                .any(|pair| pair[0].key == pair[1].key && pair[0] != pair[1])
            {
                return Err(ZarrOperationError::Backend(BackendError::typed(
                    FailKind::SourceChanged,
                    "Zarr object version changed during the regional map read",
                )));
            }
            target_objects.dedup_by(|a, b| a.key == b.key);
            if let Some(registered) = &registered {
                let stale = loaded.object_versions.iter().any(|current| {
                    !registered
                        .manifest
                        .objects
                        .iter()
                        .any(|expected| expected == current)
                }) || target_objects.iter().any(|current| {
                    registered
                        .manifest
                        .objects
                        .iter()
                        .find(|expected| expected.key == current.key)
                        .is_some_and(|expected| expected != current)
                });
                if stale {
                    return Err(ZarrOperationError::Backend(zarr_backend_error(
                        omo_worker::zarr::service::ZarrServiceError::StaleReference,
                    )));
                }
            }
            let manifest = build_manifest(
                group,
                candidate_ref.to_owned(),
                selection.metrics.clone(),
                target_objects.clone(),
                omo_protocol::utc::now_utc_rfc3339(),
            )
            .map_err(|error| {
                ZarrOperationError::Backend(BackendError::typed(
                    FailKind::Query("cannot build Zarr version manifest".into()),
                    format!("cannot build Zarr version manifest: {error}"),
                ))
            })?;
            let validation_end = store.metadata_traffic_bytes();
            let scheduled_after = store.schedule_stats();
            let duration_ms = started.elapsed().as_millis() as u64;
            let payload_bytes = payload_bytes.saturating_add(
                store
                    .discarded_retry_bytes()
                    .saturating_sub(discarded_before),
            );
            let bytes_read = index_bytes.saturating_add(payload_bytes);
            let scan_metrics = serde_json::json!({
                "source": "zarr_statistics",
                "region_cells": region.values.len(),
                "index_bytes": index_bytes,
                "payload_bytes": payload_bytes,
                "metadata_bytes": catalog_metadata_bytes,
                "validation_bytes": validation_end.saturating_sub(validation_start),
                "group_cache_hit": group_cache_hit,
                "catalog_ms": catalog_ms,
                "resolve_ms": resolve_ms,
                "chunk_read_ms": chunk_read_ms,
                "extra_bytes": extra_bytes,
                "failed_bytes": failed_bytes,
                "bytes_read": bytes_read,
                "range_requests": range_requests,
                "unique_blocks": unique_blocks,
                "reused_blocks": reused_blocks,
                "attempts": scheduled_after.attempts.saturating_sub(scheduled_before.attempts),
                "retries": scheduled_after.retries.saturating_sub(scheduled_before.retries),
                "elapsed_ms": duration_ms,
                "scheduler_attempts": scheduled_after.attempts.saturating_sub(scheduled_before.attempts),
                "scheduler_retries": scheduled_after.retries.saturating_sub(scheduled_before.retries),
                "duration_ms": duration_ms,
                "object_count": target_objects.len(),
                "manifest_id": manifest.manifest_id,
            });
            let metric_units = zarr_metric_units(&loaded.metadata, &selection.metrics)
                .map_err(ZarrOperationError::Backend)?;
            Ok((
                candidate_ref.to_owned(),
                candidate.max_lead_hours,
                candidate.lead_hours.clone(),
                valid_time,
                metric.variable.clone(),
                loaded
                    .metadata
                    .arrays
                    .iter()
                    .find(|array| array.name == metric.array_name)
                    .and_then(|array| array.units.clone())
                    .unwrap_or_default(),
                grid,
                stats,
                target_objects,
                manifest,
                metric_units,
                scan_metrics,
                fetched_metadata,
            ))
        });
        if let Err(error) = &result {
            if matches!(error.kind, Some(FailKind::SourceChanged)) {
                self.zarr_loaded_groups
                    .remove(&(principal.clone(), group.as_str().to_owned()));
                self.zarr_shard_objects.clear();
                self.zarr_shard_index_cache.clear();
            }
        }
        let result = result?;
        self.series_cancel.check().map_err(map_series_error)?;
        let (
            reference_time,
            max_lead,
            lead_hours,
            valid_time,
            variable,
            unit,
            grid,
            stats,
            target_objects,
            manifest,
            metric_units,
            scan_metrics,
            fetched_metadata,
        ) = result;
        for object in fetched_metadata {
            self.zarr_shard_objects
                .insert(object.version.key.clone(), object);
        }
        let run_ref = if registered.is_some() {
            map.run_ref
                .as_ref()
                .expect("registered run reference")
                .clone()
        } else {
            RunRef(
                self.zarr
                    .register_run(entry.id.clone(), selection.clone(), manifest.clone())
                    .map_err(zarr_backend_error)?,
            )
        };
        let identity = serde_json::to_vec(&(
            &selection,
            &reference_time,
            &valid_time,
            &active_array,
            &requested_bbox,
            &target_objects,
        ))
        .map_err(|error| BackendError::new(error.to_string()))?;
        let selection_id = run::derive_selection_id(&run_ref, &identity);
        let region_version = manifest.manifest_id.clone();
        let run = ForecastRun {
            reference_time_utc: reference_time.clone(),
            cycle: reference_time.get(11..13).unwrap_or("00").to_owned(),
            horizon_h: max_lead,
            valid_times: lead_hours
                .iter()
                .map(|lead| zarr_valid_time(&reference_time, *lead))
                .collect::<Result<Vec<_>, _>>()?,
            object_url: omo_protocol::zarr::ZARR_STATISTICS_ROOT.to_owned(),
            meta_etag: None,
        };
        let source_object = format!(
            "{}/{}",
            omo_protocol::zarr::ZARR_STATISTICS_ROOT,
            active_array
        );
        let field = omo_engine::map::field::CachedField {
            field_id: req.field_id.clone(),
            entry_id: entry.id.clone(),
            reference_time_utc: reference_time,
            valid_time_utc: valid_time.clone(),
            variable,
            unit: unit.clone(),
            source_layout: SourceLayout::ZarrStatistics,
            source_object: source_object.clone(),
            object_version: Some(region_version.clone()),
            coverage: requested_bbox.clone(),
            values: grid,
            stats: stats.clone(),
        };
        let accepted_binding = AcceptedZarrResult {
            generation: self.generation,
            principal_hash: access.principal_hash.clone().ok_or_else(|| {
                zarr_backend_error(omo_worker::zarr::service::ZarrServiceError::Authentication(
                    omo_worker::zarr::auth::AuthError::IdentityUnverified,
                ))
            })?,
            run_ref: run_ref.0.clone(),
            manifest_id: manifest.manifest_id.clone(),
            selection_id: selection_id.0.clone(),
            checked_at_utc: manifest.checked_at_utc.clone(),
            object_versions: target_objects.clone(),
            metric_units,
            complete: true,
            sql_context: None,
        };
        let result = LoadFieldResult {
            field_id: req.field_id.clone(),
            run,
            valid_time_utc: valid_time,
            source_layout: SourceLayout::ZarrStatistics,
            fallback_notice: None,
            source_object,
            object_version: Some(region_version.clone()),
            stats,
            coverage_bbox: requested_bbox,
            scan_metrics,
            readout_path: None,
            zarr: Some(ZarrMapIdentity {
                active_array,
                run_ref,
                selection_id,
                region_version,
            }),
        };
        self.accepted_zarr_fields
            .insert(req.field_id.clone(), accepted_binding);
        self.fields.insert(field);
        serde_json::to_value(result).map_err(|error| error.to_string().into())
    }

    fn zarr_cache(&mut self, body: &Value) -> Result<Value, BackendError> {
        use omo_protocol::zarr::{ZarrCacheAction, ZarrCacheRequest, ZarrCacheUsage};
        use omo_worker::zarr::cache::BlockCache;

        let request: ZarrCacheRequest = serde_json::from_value(body.clone()).map_err(|error| {
            BackendError::typed(
                FailKind::InvalidArgument(error.to_string()),
                "invalid zarr_cache request",
            )
        })?;
        request.validate().map_err(|error| {
            BackendError::typed(
                FailKind::InvalidArgument(error.to_string()),
                "invalid zarr_cache request",
            )
        })?;
        let data_dir = self
            .bootstrap_config
            .as_ref()
            .ok_or("engine is not bootstrapped")?
            .data_dir
            .clone();
        let access = self
            .zarr
            .verified_access_context()
            .map_err(zarr_backend_error)?;
        let principal = access.principal_hash.as_deref().ok_or_else(|| {
            BackendError::typed(
                FailKind::Capability("verified Zarr subject is unavailable".into()),
                "verified Zarr subject is unavailable",
            )
        })?;
        let retention_allowed = self
            .zarr
            .cache_retention_allowed()
            .map_err(zarr_backend_error)?;
        self.reset_zarr_cache_for_principal(principal);
        match request.action {
            ZarrCacheAction::Status => {
                self.zarr_cache_for(&access);
            }
            ZarrCacheAction::Configure => {
                let enabled = request.enabled.expect("validated cache configuration");
                let requested_capacity = request
                    .capacity_bytes
                    .expect("validated cache configuration");
                let capacity = requested_capacity
                    .min(omo_worker::zarr::cache::MAX_PERSISTENT_CAPACITY_BYTES);
                if !enabled {
                    self.zarr_shard_index_cache.clear();
                }
                let cache = BlockCache::configure_for_principal(
                    &data_dir,
                    principal,
                    enabled,
                    capacity,
                )
                .map_err(|error| {
                    BackendError::typed(
                        FailKind::Query("private Zarr cache is unavailable".into()),
                        format!("private Zarr cache is unavailable: {error}"),
                    )
                })?;
                self.zarr_cache_epoch = cache.epoch();
                self.zarr_cache = Some(std::sync::Arc::new(cache));
                self.zarr_cache_enabled = enabled;
                self.zarr_cache_capacity_bytes = capacity;
            }
            ZarrCacheAction::Clear => {
                self.zarr_shard_index_cache.clear();
                let _ = self.zarr_cache_for(&access);
                if let Some(cache) = self.zarr_cache.as_ref() {
                    self.zarr_cache_epoch = cache.clear().map_err(|error| {
                        BackendError::typed(
                            FailKind::Query("private Zarr cache clear failed".into()),
                            format!("private Zarr cache clear failed: {error}"),
                        )
                    })?;
                } else {
                    self.zarr_cache_epoch = self.zarr_cache_epoch.wrapping_add(1);
                }
            }
        }
        let cache = self.zarr_cache.as_ref();
        let last_checked_at = access
            .last_verified_at()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| omo_protocol::utc::format_utc_rfc3339(duration.as_secs() as i64));
        let result = ZarrCacheUsage {
            enabled: self.zarr_cache_enabled,
            capacity_bytes: self.zarr_cache_capacity_bytes,
            used_bytes: cache.map_or(0, |cache| cache.used_bytes() as u64),
            disk_bytes: cache.map_or(0, |cache| cache.disk_bytes()),
            cache_epoch: cache.map_or(self.zarr_cache_epoch, |cache| cache.epoch()),
            last_checked_at,
            retention_allowed,
        };
        serde_json::to_value(result).map_err(|error| error.to_string().into())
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
                    self.require_zarr_field_display(field_id)?;
                    let Some(field) = self.fields.get(field_id) else {
                        layer_errors.push(LayerError {
                            layer_id: layer.layer_id.clone(),
                            message: format!("field `{field_id}` is not loaded"),
                        });
                        continue;
                    };
                    let field_source_object = (matches!(
                        field.source_layout,
                        omo_protocol::map::SourceLayout::Icechunk
                            | omo_protocol::map::SourceLayout::ZarrStatistics
                    ) && !field.source_object.is_empty())
                    .then(|| field.source_object.clone());
                    let field_snapshot_id = (field.source_layout
                        == omo_protocol::map::SourceLayout::Icechunk)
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
        self.require_zarr_field_display(&req.field_id)?;
        let field = self.fields.peek(&req.field_id);
        let sample = match field {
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
            source_layout: field.map(|field| field.source_layout),
            source_object: field.map(|field| field.source_object.clone()),
            object_version: field.and_then(|field| field.object_version.clone()),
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
        if req.zarr.is_some() {
            return self.series_zarr(req, &stations, started);
        }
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
            zarr: None,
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
        if self.conn.is_none() {
            return Err("engine is not bootstrapped".into());
        }
        let req: SqlSessionRequest =
            serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
        if req.series_parquet.is_some() {
            if let Some(conn) = self.conn.as_ref() {
                clear_sql_views(conn);
            }
            self.zarr_sql_views_active = false;
            self.active_zarr_sql_binding = None;
            return Err(BackendError::typed(
                FailKind::InvalidArgument(
                    "SQL session accepts result ids, not caller-supplied result paths".into(),
                ),
                "SQL session accepts result ids, not caller-supplied result paths",
            ));
        }
        let mut series_parquet = None;
        let mut zarr_stats_context: Option<ZarrSqlContext> = None;
        let mut zarr_views_active = false;
        if let Some(result_id) = body.get("result_id").and_then(Value::as_str) {
            let generation = body
                .get("generation")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    BackendError::typed(
                        FailKind::InvalidArgument("SQL result generation is required".into()),
                        "SQL result generation is required",
                    )
                })?;
            let query = self
                .query_by_result
                .get(result_id)
                .cloned()
                .ok_or_else(|| {
                    BackendError::typed(
                        FailKind::SourceChanged,
                        "SQL result is no longer available",
                    )
                })?;
            if let Some(accepted) = self.accepted_zarr_results.get(result_id).cloned() {
                if !accepted.permits(generation, &accepted.principal_hash)
                    || generation != self.generation
                {
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "SQL binding is stale or incomplete",
                    ));
                }
                let access = match self.zarr.result_access_context() {
                    Ok(access) => access,
                    Err(error) => {
                        self.invalidate_zarr_bindings();
                        return Err(zarr_backend_error(error));
                    }
                };
                if !access
                    .principal_hash
                    .as_deref()
                    .is_some_and(|principal| accepted.permits(generation, principal))
                {
                    self.invalidate_zarr_bindings();
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "SQL binding belongs to a different or revoked subject",
                    ));
                }
                series_parquet = trusted_parquet_path(&query.sql);
                zarr_context_or_source_error(&series_parquet)?;
                zarr_stats_context = accepted.sql_context.clone();
                self.active_zarr_sql_binding = Some(accepted);
                zarr_views_active = true;
            } else if let Some(derived) = self.zarr_derived_results.get(result_id).cloned() {
                let access = if generation == self.generation {
                    self.zarr.result_access_context().ok()
                } else {
                    None
                };
                let matches_principal = access
                    .as_ref()
                    .and_then(|access| access.principal_hash.as_deref())
                    == Some(derived.principal_hash.as_str());
                if !matches_principal {
                    self.invalidate_zarr_bindings();
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "Derived SQL binding belongs to a different or revoked subject",
                    ));
                }
                series_parquet = trusted_parquet_path(&query.sql);
                zarr_context_or_source_error(&series_parquet)?;
                self.active_zarr_sql_binding = derived.source;
                zarr_views_active = true;
            } else if generation != self.generation {
                return Err(BackendError::typed(
                    FailKind::SourceChanged,
                    "SQL result generation is stale",
                ));
            } else {
                self.invalidate_zarr_bindings();
                series_parquet = trusted_parquet_path(&query.sql);
                if series_parquet.is_none() {
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "SQL result has no trusted local data binding",
                    ));
                }
            }
        } else {
            self.invalidate_zarr_bindings();
        }
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
        let result_id_ref = body.get("result_id").and_then(Value::as_str);
        let views = build_sql_session_views(
            conn,
            &req.stations_ref,
            series_parquet.as_deref(),
            conn.generation(),
            result_id_ref.zip(zarr_stats_context.as_ref()),
        )
        .map_err(BackendError::from)?;
        self.zarr_sql_views_active = zarr_views_active && series_parquet.is_some();
        if !self.zarr_sql_views_active {
            self.active_zarr_sql_binding = None;
        }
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
        if self.conn.is_none() {
            return Err("engine is not bootstrapped".into());
        }
        let mut accepted_export_binding = None;
        let mut export_transformations: Vec<String> = Vec::new();
        let (sql, known_rows) = if let Some(id) = body.get("result_id").and_then(Value::as_str) {
            let query = self.query_by_result.get(id).cloned().ok_or_else(|| {
                BackendError::typed(
                    FailKind::SourceChanged,
                    "export result is no longer available",
                )
            })?;
            if let Some(accepted) = self.accepted_zarr_results.get(id).cloned() {
                if !accepted.permits(self.generation, &accepted.principal_hash) {
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "Zarr export result is incomplete or stale",
                    ));
                }
                let access = match self.zarr.result_access_context() {
                    Ok(access) => access,
                    Err(error) => {
                        self.invalidate_zarr_bindings();
                        return Err(zarr_backend_error(error));
                    }
                };
                if !access
                    .principal_hash
                    .as_deref()
                    .is_some_and(|principal| accepted.permits(self.generation, principal))
                {
                    self.invalidate_zarr_bindings();
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "Zarr export authorization is revoked or belongs to another subject",
                    ));
                }
                accepted_export_binding = Some(accepted);
            } else if let Some(derived) = self.zarr_derived_results.get(id).cloned() {
                let access = self.zarr.result_access_context().ok();
                let matches_principal = access
                    .as_ref()
                    .and_then(|access| access.principal_hash.as_deref())
                    == Some(derived.principal_hash.as_str());
                if !matches_principal {
                    self.invalidate_zarr_bindings();
                    return Err(BackendError::typed(
                        FailKind::SourceChanged,
                        "Derived result export authorization is revoked or belongs to another subject",
                    ));
                }
                let source = derived
                    .source
                    .or_else(|| self.active_zarr_sql_binding.clone())
                    .filter(|binding| binding.permits(self.generation, &derived.principal_hash))
                    .ok_or_else(|| {
                        BackendError::typed(
                            FailKind::SourceChanged,
                            "Derived Zarr result is missing its trusted provenance binding",
                        )
                    })?;
                accepted_export_binding = Some(source);
                export_transformations = derived.transformations;
            }
            (query.sql.clone(), Some(query.rows))
        } else if let Some(sql) = body.get("sql").and_then(Value::as_str) {
            if self.sql_references_zarr_data(sql) {
                let Some(principal) = self
                    .zarr
                    .result_access_context()
                    .ok()
                    .and_then(|access| access.principal_hash)
                else {
                    self.invalidate_zarr_bindings();
                    return Err(zarr_backend_error(
                        omo_worker::zarr::service::ZarrServiceError::RemoteUnavailable,
                    ));
                };
                let source = self
                    .active_zarr_sql_binding
                    .clone()
                    .filter(|binding| binding.permits(self.generation, &principal))
                    .ok_or_else(|| {
                        BackendError::typed(
                            FailKind::SourceChanged,
                            "SQL Zarr export is missing its trusted provenance binding",
                        )
                    })?;
                accepted_export_binding = Some(source);
                export_transformations.push("SQL query over local Zarr station_series".to_owned());
            }
            (
                sql.to_owned(),
                body.get("row_count").and_then(Value::as_u64),
            )
        } else {
            return Err(BackendError::typed(
                FailKind::InvalidArgument("export sql or result_id is required".into()),
                "export sql or result_id is required",
            ));
        };
        let conn = self.conn.as_ref().ok_or("engine is not bootstrapped")?;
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
        let mut snapshot = body
            .get("job_snapshot")
            .cloned()
            .ok_or("export job snapshot is required")?;
        let confirmed = body
            .get("overwrite_confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(binding) = accepted_export_binding.as_ref() {
            if let Some(ctx) = binding.sql_context.as_ref() {
                let sampling = serde_json::json!({
                    "kind": "station_series",
                    "stations_sha256": snapshot.get("stations_hash").cloned().unwrap_or(Value::Null),
                    "max_distance_m": snapshot.get("max_distance_m").cloned().unwrap_or(Value::Null),
                });
                let zarr_value = build_zarr_sidecar_json(
                    omo_worker::zarr::provenance::ZarrProvenanceInput {
                        manifest_id: binding.manifest_id.clone(),
                        objects: binding.object_versions.clone(),
                        group: ctx.group,
                        reference_time_utc: ctx.reference_time_utc.clone(),
                        window: ctx.window.clone(),
                        metrics: ctx.metrics.clone(),
                        metric_units: ctx.metric_units.clone(),
                        valid_times_utc: ctx.valid_times_utc.clone(),
                        requested_run: ctx.requested_run.clone(),
                        checked_at_utc: binding.checked_at_utc.clone(),
                        sampling,
                        transformations: export_transformations,
                    },
                )?;
                let obj = snapshot.as_object_mut().ok_or_else(|| {
                    BackendError::typed(
                        FailKind::InvalidArgument("export job snapshot must be an object".into()),
                        "export job snapshot must be an object",
                    )
                })?;
                obj.insert("zarr".to_owned(), zarr_value);
                if obj.get("m1_sidecar").is_none_or(Value::is_null) {
                    obj.insert(
                        "m1_sidecar".to_owned(),
                        serde_json::json!({
                            "run": {"reference_time_utc": ctx.reference_time_utc},
                            "window": ctx.window,
                            "plan": omo_protocol::series::ZARR_STATISTICS_LAYOUT_KIND,
                            "attribution": [omo_protocol::attribution::ZARR_ATTRIBUTION],
                        }),
                    );
                }
            }
        }
        let stage_reporter = self.stage_reporter.clone();
        let fault_step = test_export_fault_step()?;
        let zarr_service = &self.zarr;
        let generation = self.generation;
        let hash = omo_engine::export::export_sql_with_progress_and_commit(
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
            |step| {
                if let Some(binding) = accepted_export_binding.as_ref() {
                    if step != omo_engine::export::ExportStep::SidecarMoved {
                        let access = zarr_service
                            .cached_offline_context()
                            .map_err(|error| std::io::Error::other(error.to_string()))?;
                        let Some(principal) = access.principal_hash.as_deref() else {
                            return Err(std::io::Error::other(
                                "Zarr export authorization is unavailable",
                            ));
                        };
                        if !binding.permits(generation, principal) {
                            return Err(std::io::Error::other("Zarr export authorization changed"));
                        }
                    }
                }
                terminate_after_export_step(fault_step, step);
                Ok(())
            },
        )
        .map_err(|e| e.to_string())?;
        let sidecar: Value = serde_json::from_slice(&std::fs::read(
            omo_engine::export::sidecar_path(&target),
        ).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
        let expected_hash = sidecar.pointer("/data/sha256").and_then(Value::as_str);
        if expected_hash != Some(hash.as_str())
            || sha256_file(&target).map_err(|error| error.to_string())? != hash
        {
            return Err("export integrity check failed after commit".into());
        }
        Ok(
            serde_json::json!({"request_id":body.get("request_id"),"target":target,"sidecar":omo_engine::export::sidecar_path(&target),"data_sha256":hash,"saved":true}),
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
fn native_zarr_metric(
    selector: &omo_protocol::data_source::ZarrStatisticsSelector,
    array_name: &str,
) -> Result<omo_protocol::zarr::ZarrMetric, BackendError> {
    use omo_protocol::zarr::{ZarrMetric, ZarrStatistic};
    let (variable, statistic) = [
        ("_mean", ZarrStatistic::Mean),
        ("_p10", ZarrStatistic::P10),
        ("_p25", ZarrStatistic::P25),
        ("_p50", ZarrStatistic::P50),
        ("_p75", ZarrStatistic::P75),
        ("_p90", ZarrStatistic::P90),
    ]
    .into_iter()
    .find_map(|(suffix, statistic)| {
        array_name
            .strip_suffix(suffix)
            .filter(|variable| !variable.is_empty())
            .map(|variable| (variable.to_owned(), statistic))
    })
    .ok_or_else(|| {
        BackendError::typed(
            FailKind::InvalidArgument("native Zarr metric has an unsupported statistic".into()),
            "native Zarr metric has an unsupported statistic",
        )
    })?;
    Ok(ZarrMetric {
        group: selector.group,
        array_name: array_name.to_owned(),
        variable,
        statistic,
    })
}

fn clear_sql_views(conn: &BootstrappedConn) {
    let _ = omo_engine::query::clear_sql_series_views(conn);
}
fn clear_zarr_display_bindings(
    fields: &mut omo_engine::map::FieldCache,
    accepted_zarr_fields: &mut HashMap<String, AcceptedZarrResult>,
) {
    for field_id in accepted_zarr_fields.keys() {
        fields.remove(field_id);
    }
    accepted_zarr_fields.clear();
}

impl EngineBackend {
    fn invalidate_zarr_bindings(&mut self) {
        for result_id in self.accepted_zarr_results.keys() {
            self.query_by_result.remove(result_id);
        }
        for result_id in self.zarr_derived_results.keys() {
            self.query_by_result.remove(result_id);
        }
        self.accepted_zarr_results.clear();
        self.zarr_derived_results.clear();
        self.active_zarr_sql_binding = None;
        clear_zarr_display_bindings(&mut self.fields, &mut self.accepted_zarr_fields);
        if let Some(conn) = self.conn.as_ref() {
            clear_sql_views(conn);
        }
        self.zarr_sql_views_active = false;
    }
}

fn zarr_context_or_source_error(
    series_parquet: &Option<String>,
) -> Result<(), BackendError> {
    if series_parquet.is_none() {
        return Err(BackendError::typed(
            FailKind::SourceChanged,
            "Zarr result has no trusted local data binding",
        ));
    }
    Ok(())
}

fn build_sql_session_views(
    conn: &BootstrappedConn,
    stations_ref: &str,
    series_parquet: Option<&str>,
    generation: u64,
    zarr_stats: Option<(&str, &ZarrSqlContext)>,
) -> Result<Vec<String>, String> {
    let mut views = omo_engine::query::setup_sql_session(conn, stations_ref, series_parquet)
        .map_err(|e| e.to_string())?;
    if let Some((result_id, context)) = zarr_stats {
        if let Err(error) = omo_engine::query::setup_zarr_sql_session(
            conn,
            result_id,
            generation,
            &context.metrics,
            &context.metric_units,
            context.group,
            &context.reference_time_utc,
        ) {
            clear_sql_views(conn);
            return Err(error.to_string());
        }
        views.push("station_series_stats".to_owned());
    }
    Ok(views)
}

fn sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    use sha2::Digest;
    let mut file = std::fs::File::open(path)?;
    let mut digest = sha2::Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        sha2::Digest::update(&mut digest, &buffer[..count]);
    }
    Ok(format!("{:x}", sha2::Digest::finalize(digest)))
}

fn trusted_parquet_path(sql: &str) -> Option<String> {
    sql.strip_prefix("SELECT * FROM read_parquet(")
        .and_then(|query| query.strip_suffix(')'))
        .and_then(|literal| {
            literal
                .strip_prefix('\'')?
                .strip_suffix('\'')
                .map(|path| path.replace("''", "'"))
        })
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
        AcceptedZarrResult, EngineBackend, parse_fault_commit_step, parse_window_utc,
        regular_grid_from_points, snapshot_query_backend_error,
    };

    #[test]
    fn zarr_forecast_run_accepts_every_hourly_cycle() {
        use omo_worker::zarr::catalog::CandidateRun;

        let candidate = CandidateRun {
            reference_time_utc: "2026-01-01T13:00:00Z".into(),
            is_processed: true,
            max_lead_hours: 1,
            lead_hours: vec![1],
        };
        let run = super::zarr_forecast_run(&candidate, None).unwrap();
        assert_eq!(run.cycle, "13");
        assert_eq!(run.valid_times, vec!["2026-01-01T14:00:00Z"]);

        let invalid = CandidateRun {
            reference_time_utc: "2026-01-01T24:00:00Z".into(),
            ..candidate
        };
        assert!(super::zarr_forecast_run(&invalid, None).is_err());
    }

    #[test]
    fn zarr_map_lead_requires_published_window_coordinate_and_valid_time() {
        let window = omo_protocol::zarr::ZarrLeadWindow {
            start_h: 6,
            end_h: 12,
        };
        let selected = super::select_zarr_map_lead(
            &[0.0, 6.0, 12.0, 18.0],
            &[6, 12],
            window,
            "2026-01-01T00:00:00Z",
            Some("2026-01-01T06:00:00Z"),
        )
        .unwrap();
        assert_eq!(selected, (1, 6, "2026-01-01T06:00:00Z".into()));

        assert!(
            super::select_zarr_map_lead(
                &[0.0, 6.0, 12.0, 18.0],
                &[6],
                window,
                "2026-01-01T00:00:00Z",
                Some("2026-01-01T12:00:00Z"),
            )
            .is_err()
        );
        assert!(
            super::select_zarr_map_lead(
                &[0.0, 6.0, 12.0, 18.0],
                &[6, 12],
                window,
                "2026-01-01T00:00:00Z",
                Some("2026-01-01T18:00:00Z"),
            )
            .is_err()
        );
    }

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
        assert!(matches!(
            bad_selector.kind,
            Some(FailKind::InvalidArgument(_))
        ));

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

    #[test]
    fn native_zarr_arrow_export_rejects_roi_outside_registered_map_selection() {
        use omo_protocol::data_source::{DataSourceSpec, ZarrStatisticsSelector};
        use omo_protocol::zarr::{RunRef, ZarrGroup};

        let dir = tempfile::tempdir().unwrap();
        let mut backend = EngineBackend::default();
        backend.bootstrap_config = Some(test_bootstrap_config(dir.path().to_path_buf(), true));
        backend.result_root = dir.path().join("results");
        backend.generation = 6;
        let source_id = "native-export";
        let run_ref = "registered-run";
        backend
            .sources
            .register(
                source_id,
                DataSourceSpec::ZarrChunk {
                    store_url: omo_protocol::zarr::ZARR_STATISTICS_ROOT.into(),
                    variable: "temperature_2m_mean".into(),
                    selector: serde_json::to_value(ZarrStatisticsSelector {
                        kind: "wn3_statistics".into(),
                        group: ZarrGroup::Res0p1,
                        reference_time_utc: "2026-01-01T00:00:00Z".into(),
                        lead_h: 1,
                        run_ref: RunRef(run_ref.into()),
                    })
                    .unwrap(),
                },
            )
            .unwrap();
        let mut field = test_field();
        field.field_id = source_id.into();
        field.source_layout = omo_protocol::map::SourceLayout::ZarrStatistics;
        field.coverage = omo_protocol::map::MapBbox {
            lat_min: 30.0,
            lat_max: 40.0,
            lon_spans: vec![[100.0, 110.0]],
        };
        backend.fields.insert(field);
        backend.accepted_zarr_fields.insert(
            source_id.into(),
            AcceptedZarrResult {
                generation: 6,
                principal_hash: "principal".into(),
                run_ref: run_ref.into(),
                manifest_id: "a".repeat(64),
                selection_id: "selection".into(),
                checked_at_utc: "2026-12-22T00:01:00Z".into(),
                object_versions: vec![omo_protocol::zarr::ObjectVersion {
                    bucket: "bucket".into(),
                    key: "key".into(),
                    generation: "1".into(),
                    size: 1,
                }],
                metric_units: Vec::new(),
                complete: true,
                sql_context: None,
            },
        );

        let error = backend
            .source_export_arrow(&json!({
                "request_id": 71,
                "source_id": source_id,
                "roi_bbox": {"lat_min": 31.0, "lat_max": 39.0, "lon_spans": [[111.0, 120.0]]},
                "zoom": 1,
                "max_rows": 100
            }))
            .unwrap_err();
        assert!(matches!(error.kind, Some(FailKind::InvalidArgument(_))));
        assert!(
            !dir.path()
                .join("results/g6/source-native-export-71.arrow")
                .exists()
        );
    }

    #[test]
    fn zarr_result_binding_rejects_forged_subject_stale_generation_and_partial_export() {
        let binding = AcceptedZarrResult {
            generation: 7,
            principal_hash: "verified-subject".into(),
            run_ref: "worker-run".into(),
            manifest_id: "manifest".into(),
            selection_id: "selection".into(),
            checked_at_utc: "2026-12-22T00:01:00Z".into(),
            object_versions: vec![omo_protocol::zarr::ObjectVersion {
                bucket: "bucket".into(),
                key: "array/chunk".into(),
                generation: "12".into(),
                size: 128,
            }],
            metric_units: Vec::new(),
            complete: true,
            sql_context: None,
        };
        assert!(binding.permits(7, "verified-subject"));
        assert!(!binding.permits(7, "forged-subject"));
        assert!(!binding.permits(6, "verified-subject"));

        let mut partial = binding;
        partial.complete = false;
        assert!(!partial.permits(7, "verified-subject"));
    }

    #[test]
    fn revoking_a_zarr_subject_removes_all_sql_and_display_bindings() {
        let mut backend = EngineBackend::default();
        backend.conn = Some(omo_engine::conn::BootstrappedConn::from_test_connection(
            duckdb::Connection::open_in_memory().unwrap(),
        ));
        backend.query_by_result = std::collections::HashMap::from([
            ("zarr-1".to_owned(), QueryInfo { sql: "select 1".into(), rows: 1 }),
            ("zarr-2".to_owned(), QueryInfo { sql: "select 2".into(), rows: 1 }),
            ("derived-1".to_owned(), QueryInfo { sql: "select 3".into(), rows: 1 }),
            ("plain-1".to_owned(), QueryInfo { sql: "select 4".into(), rows: 1 }),
        ]);
        let accepted_result = test_accepted_binding(1);
        backend.accepted_zarr_results = std::collections::HashMap::from([
            ("zarr-1".to_owned(), accepted_result.clone()),
            ("zarr-2".to_owned(), accepted_result.clone()),
        ]);
        backend.zarr_derived_results = std::collections::HashMap::from([(
            "derived-1".to_owned(),
            super::ZarrDerivedBinding {
                principal_hash: "principal".to_owned(),
                source: Some(accepted_result),
                transformations: Vec::new(),
            },
        )]);
        backend.zarr_sql_views_active = true;
        backend.invalidate_zarr_bindings();
        assert_eq!(backend.query_by_result.len(), 1);
        assert!(backend.query_by_result.contains_key("plain-1"));
        assert!(backend.accepted_zarr_results.is_empty());
        assert!(backend.zarr_derived_results.is_empty());
        assert!(backend.accepted_zarr_fields.is_empty());
        assert!(backend.active_zarr_sql_binding.is_none());
        assert!(!backend.zarr_sql_views_active);
    }

    #[test]
    fn committed_export_digest_matches_the_published_file() {
        use sha2::Digest;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.csv");
        std::fs::write(&path, b"station,value\nA1,1\n").unwrap();
        assert_eq!(
            super::sha256_file(&path).unwrap(),
            format!("{:x}", sha2::Sha256::digest(b"station,value\nA1,1\n"))
        );
        std::fs::write(&path, b"modified after commit").unwrap();
        assert_ne!(
            super::sha256_file(&path).unwrap(),
            format!("{:x}", sha2::Sha256::digest(b"station,value\nA1,1\n"))
        );
    }

    #[test]
    fn zarr_worker_errors_emit_contract_stable_kinds_and_details() {
        use omo_worker::zarr::{reader::ReaderError, service::ZarrServiceError, store::StoreError};

        let cases = [
            (
                ZarrServiceError::Store(StoreError::Timeout),
                FailKind::Timeout,
            ),
            (
                ZarrServiceError::Store(StoreError::RetryExhausted),
                FailKind::Query("retry_exhausted".into()),
            ),
            (
                ZarrServiceError::Store(StoreError::OfflineUnavailable),
                FailKind::Capability("remote_unavailable".into()),
            ),
            (
                ZarrServiceError::Store(StoreError::NetworkUnreachable),
                FailKind::Capability("remote_unavailable".into()),
            ),
            (
                ZarrServiceError::Store(StoreError::ChecksumMismatch),
                FailKind::Query("corrupt_range".into()),
            ),
            (
                ZarrServiceError::Store(StoreError::InvalidVersion),
                FailKind::SourceChanged,
            ),
            (
                ZarrServiceError::Store(StoreError::Unauthorized),
                FailKind::Capability("reauth_required".into()),
            ),
            (
                ZarrServiceError::Store(StoreError::AccessDenied),
                FailKind::Capability("access_denied".into()),
            ),
            (
                ZarrServiceError::Authentication(
                    omo_worker::zarr::auth::AuthError::CredentialsUnavailable,
                ),
                FailKind::Capability("login_required".into()),
            ),
            (
                ZarrServiceError::Store(StoreError::Cancelled),
                FailKind::Cancelled(omo_protocol::state::CancelLevel::Interrupt),
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(super::zarr_backend_error(error).kind, Some(expected));
        }

        for (error, detail) in [
            (ReaderError::CorruptRange, "corrupt_range"),
            (ReaderError::Decode, "decode_error"),
        ] {
            let backend = super::zarr_reader_operation_error(error).into_backend();
            assert_eq!(backend.kind, Some(FailKind::Query(detail.into())));
        }
    }

    #[test]
    fn zarr_tiles_and_inspect_refuse_and_purge_unauthorized_local_fields() {
        use omo_protocol::map::SourceLayout;

        let zarr_binding = |generation: u64| AcceptedZarrResult {
            generation,
            principal_hash: "principal".into(),
            run_ref: "run".into(),
            manifest_id: "manifest".into(),
            selection_id: "selection".into(),
            checked_at_utc: "2026-12-22T00:01:00Z".into(),
            object_versions: vec![omo_protocol::zarr::ObjectVersion {
                bucket: "bucket".into(),
                key: "key".into(),
                generation: "1".into(),
                size: 128,
            }],
            metric_units: Vec::new(),
            complete: true,
            sql_context: None,
        };
        let make_zarr_field = || {
            let mut field = test_field();
            field.source_layout = SourceLayout::ZarrStatistics;
            field
        };

        let dir = tempfile::tempdir().unwrap();
        let tiles_body = json!({
            "request_id": 91,
            "result_id": "tiles-zarr",
            "field_id": "field-1",
            "revision": 1,
            "color_scale": {"palette": "viridis", "min": 1.0, "max": 4.0},
            "layers": [{"layer_id": "forecast", "kind": "forecast_field", "path": null}],
            "tiles": [{"z": 1, "x": 0, "y": 0}]
        });
        let inspect_body = serde_json::to_value(omo_protocol::map::InspectRequest {
            field_id: "field-1".into(),
            latitude: 0.0,
            longitude: 0.0,
            max_distance_m: 10_000,
        })
        .unwrap();

        // map_render_tiles must refuse and remove a Zarr field without a live authorized session.
        {
            let mut backend = EngineBackend::default();
            backend.result_root = dir.path().join("results-a");
            backend.generation = 9;
            backend.fields.insert(make_zarr_field());
            let binding = zarr_binding(9);
            backend
                .accepted_zarr_fields
                .insert("field-1".into(), binding);
            let error = backend.map_render_tiles(&tiles_body).unwrap_err();
            assert_eq!(
                error.kind,
                Some(FailKind::Capability("reauth_required".into()))
            );
            assert!(backend.fields.peek("field-1").is_none());
            assert!(!backend.accepted_zarr_fields.contains_key("field-1"));
        }

        // map_inspect must refuse and remove it too.
        {
            let mut backend = EngineBackend::default();
            backend.result_root = dir.path().join("results-b");
            backend.generation = 9;
            backend.fields.insert(make_zarr_field());
            let binding = zarr_binding(9);
            backend
                .accepted_zarr_fields
                .insert("field-1".into(), binding);
            let error = backend.map_inspect(&inspect_body).unwrap_err();
            assert_eq!(
                error.kind,
                Some(FailKind::Capability("reauth_required".into()))
            );
            assert!(backend.fields.peek("field-1").is_none());
            assert!(!backend.accepted_zarr_fields.contains_key("field-1"));
        }

        // Non-Zarr fields are unaffected by Zarr session state.
        {
            let mut backend = EngineBackend::default();
            backend.result_root = dir.path().join("results-c");
            backend.generation = 9;
            backend.fields.insert(test_field());
            let value = backend.map_inspect(&inspect_body).unwrap();
            let parsed: omo_protocol::map::InspectResult =
                serde_json::from_value(value).unwrap();
            assert_eq!(parsed.source_layout, Some(SourceLayout::DataSpatial));
        }
    }

    use super::{QueryInfo, ZarrSqlContext};

    fn test_zarr_sql_context() -> ZarrSqlContext {
        ZarrSqlContext {
            group: omo_protocol::zarr::ZarrGroup::Res0p1,
            reference_time_utc: "2026-12-22T00:00:00Z".into(),
            metrics: vec![omo_protocol::zarr::ZarrMetric {
                group: omo_protocol::zarr::ZarrGroup::Res0p1,
                array_name: "temperature_2m_mean".into(),
                variable: "temperature_2m".into(),
                statistic: omo_protocol::zarr::ZarrStatistic::Mean,
            }],
            metric_units: vec![omo_protocol::series::ZarrMetricUnit {
                array_name: "temperature_2m_mean".into(),
                source_unit: "K".into(),
                display_unit: "°C".into(),
                conversion: Some("K_to_C".into()),
            }],
            window: omo_protocol::zarr::ZarrLeadWindow {
                start_h: 1,
                end_h: 1,
            },
            valid_times_utc: vec!["2026-12-22T01:00:00Z".to_owned()],
            requested_run: "explicit".to_owned(),
        }
    }

    #[test]
    fn zarr_sidecar_provenance_builder_passes_strict_engine_validation() {
        use omo_protocol::attribution::ZarrLicenseKind;
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let past = omo_protocol::utc::format_utc_rfc3339(now_sec - 3 * 3600);
        let future = omo_protocol::utc::format_utc_rfc3339(now_sec + 3 * 3600);
        let group = omo_protocol::zarr::ZarrGroup::Res0p1;
        let metric = omo_protocol::zarr::ZarrMetric {
            group,
            array_name: "temperature_2m_mean".into(),
            variable: "temperature_2m".into(),
            statistic: omo_protocol::zarr::ZarrStatistic::Mean,
        };
        let object = omo_protocol::zarr::ObjectVersion {
            bucket: "weathernext_3_0_0_statistics".into(),
            key: "zarr/predictions.zarr/res_0p1/temperature_2m_mean/c/0/0/0/0".into(),
            generation: "123456".into(),
            size: 4096,
        };
        let value = super::build_zarr_sidecar_json(
            omo_worker::zarr::provenance::ZarrProvenanceInput {
                manifest_id: "a".repeat(64),
                objects: vec![object],
                group,
                reference_time_utc: "2026-12-22T00:00:00Z".into(),
                window: omo_protocol::zarr::ZarrLeadWindow {
                    start_h: 1,
                    end_h: 24,
                },
                metrics: vec![metric.clone()],
                metric_units: vec![omo_protocol::series::ZarrMetricUnit {
                    array_name: metric.array_name,
                    source_unit: "K".into(),
                    display_unit: "K".into(),
                    conversion: None,
                }],
                valid_times_utc: vec![past, future],
                requested_run: "explicit".to_owned(),
                checked_at_utc: "2026-12-22T00:05:00Z".to_owned(),
                sampling: serde_json::json!({"kind": "test"}),
                transformations: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(value["metrics"][0]["source_unit"], "K");
        assert_eq!(value["metrics"][0]["display_unit"], "K");
        assert_eq!(value["checked_at_utc"], "2026-12-22T00:05:00Z");
        assert!(
            value["terms"]
                .as_str()
                .unwrap()
                .contains(omo_protocol::attribution::ZARR_REALTIME_TERMS)
        );
        let parsed = omo_engine::export::parse_zarr_attribution(&value).unwrap();
        assert_eq!(parsed.terms_segments.len(), 2);
        assert_eq!(parsed.terms_segments[0].kind, ZarrLicenseKind::Historical);
        assert_eq!(parsed.terms_segments[1].kind, ZarrLicenseKind::Realtime);
    }

    #[test]
    fn zarr_fault_sql_session_registers_stats_view_and_revokes_on_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let stations = dir.path().join("stations.csv");
        let parquet = dir.path().join("series.parquet");
        std::fs::write(&stations, "station_id,latitude,longitude\nS1,34.3,108.9\n").unwrap();
        let conn = omo_engine::conn::BootstrappedConn::from_test_connection(
            duckdb::Connection::open_in_memory().unwrap(),
        );
        {
            let db = conn.connection_for_test().unwrap();
            db.execute_batch(&format!(
                "COPY (SELECT * FROM (VALUES \
                 ('S1', 'temperature_2m_mean', '2026-12-22T01:00:00Z'::TIMESTAMPTZ, 273.5, 34.3, 108.9, 0.0, 'obj', 'v1'), \
                 ('S1', 'temperature_2m_mean', '2026-12-22T02:00:00Z'::TIMESTAMPTZ, 275.0, 34.3, 108.9, 0.0, 'obj', 'v1')) \
                 AS t(station_id, variable, valid_time, value, grid_lat, grid_lon, distance_m, source_object, object_version)) \
                 TO '{}' (FORMAT PARQUET)",
                parquet.to_string_lossy().replace('\'', "''")
            ))
            .unwrap();
        }
        let parquet_str = parquet.to_string_lossy().to_string();
        let stations_str = stations.to_string_lossy().to_string();
        let context = test_zarr_sql_context();
        let generation = conn.generation();
        let views = super::build_sql_session_views(
            &conn,
            &stations_str,
            Some(&parquet_str),
            generation,
            Some(("zarr-sql-1", &context)),
        )
        .unwrap();
        assert_eq!(views, vec!["stations", "station_series", "station_series_stats"]);

        // Exact sample query from contracts/workbench.md.
        let db = conn.connection_for_test().unwrap();
        {
            let mut stmt = db
                .prepare(
                    "SELECT station_id, physical_variable, statistic, source_unit, \
                     count(*) AS positions, count(value) AS observed, avg(value) AS average_value \
                     FROM station_series_stats \
                     GROUP BY station_id, physical_variable, statistic, source_unit \
                     ORDER BY station_id, physical_variable, statistic, source_unit",
                )
                .unwrap();
            let row = stmt
                .query_row([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, f64>(6)?,
                    ))
                })
                .unwrap();
            assert_eq!(row.0, "S1");
            assert_eq!(row.1, "temperature_2m");
            assert_eq!(row.2, "mean");
            assert_eq!(row.3, "K");
            assert_eq!((row.4, row.5), (2, 2));
            assert!((row.6 - 274.25).abs() < 1e-9);
        }
        let leads: Vec<i64> = db
            .prepare("SELECT lead_h FROM station_series_stats ORDER BY lead_h")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(leads, vec![1, 2]);

        // Switching to a non-Zarr result must drop the extended stats view.
        super::build_sql_session_views(&conn, &stations_str, None, generation, None).unwrap();
        let db = conn.connection_for_test().unwrap();
        let stats_exists: bool = db
            .query_row(
                "SELECT count(*) > 0 FROM duckdb_views() WHERE view_name = 'station_series_stats'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!stats_exists);

        // Rebuild Zarr views, then verify revocation removes both views and bindings.
        super::build_sql_session_views(
            &conn,
            &stations_str,
            Some(&parquet_str),
            generation,
            Some(("zarr-sql-1", &context)),
        )
        .unwrap();
        let mut backend = EngineBackend::default();
        backend.conn = Some(conn);
        backend.zarr_parquet_paths.insert(parquet_str.clone());
        backend.zarr_sql_views_active = true;
        backend.query_by_result.insert(
            "zarr-sql-1".into(),
            QueryInfo { sql: format!("SELECT * FROM read_parquet('{parquet_str}')"), rows: 2 },
        );
        backend.query_by_result.insert(
            "derived-1".into(),
            QueryInfo { sql: format!("SELECT * FROM read_parquet('{parquet_str}') WHERE value > 1"), rows: 1 },
        );
        backend.zarr_derived_results.insert(
            "derived-1".into(),
            super::ZarrDerivedBinding {
                principal_hash: "principal".into(),
                source: None,
                transformations: Vec::new(),
            },
        );
        {
            let mut binding = test_accepted_binding(9);
            binding.sql_context = Some(context);
            backend.accepted_zarr_results.insert("zarr-sql-1".into(), binding);
        }
        assert!(backend.sql_references_zarr_data(&format!("SELECT * FROM read_parquet('{parquet_str}')")));

        backend.invalidate_zarr_bindings();
        assert!(backend.query_by_result.is_empty());
        assert!(backend.accepted_zarr_results.is_empty());
        assert!(backend.zarr_derived_results.is_empty());
        assert!(backend.active_zarr_sql_binding.is_none());
        assert!(!backend.zarr_sql_views_active);
        // Physical Zarr parquet paths remain blocklisted so raw SQL cannot bypass auth later.
        assert!(backend.sql_references_zarr_data(&format!("SELECT * FROM read_parquet('{parquet_str}')")));
        let db = backend.conn.as_ref().unwrap().connection_for_test().unwrap();
        let remaining: i64 = db
            .query_row(
                "SELECT count(*) FROM duckdb_views() WHERE view_name IN ('station_series', 'station_series_stats')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn zarr_fault_query_and_export_cannot_bypass_zarr_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let parquet = dir.path().join("zarr-secret.parquet");
        let parquet_str = parquet.to_string_lossy().to_string();
        let mut backend = EngineBackend::default();
        backend.conn = Some(omo_engine::conn::BootstrappedConn::from_test_connection(
            duckdb::Connection::open_in_memory().unwrap(),
        ));
        backend.result_root = dir.path().join("results");
        backend.generation = 9;
        backend.zarr_parquet_paths.insert(parquet_str.clone());
        backend.query_by_result.insert(
            "protected".into(),
            QueryInfo { sql: format!("SELECT * FROM read_parquet('{parquet_str}')"), rows: 3 },
        );
        let mut binding = test_accepted_binding(9);
        binding.sql_context = Some(test_zarr_sql_context());
        backend.accepted_zarr_results.insert("protected".into(), binding);

        // Caller query must not overwrite the SQL behind an accepted Zarr result_id.
        let collision = backend.query(&json!({
            "sql": "SELECT 999 AS value",
            "result_id": "protected",
            "purpose": "preview",
            "limits": {"rows": 10, "bytes": 10000}
        }));
        assert!(matches!(
            collision.unwrap_err().kind,
            Some(FailKind::InvalidArgument(_))
        ));
        assert!(backend
            .query_by_result
            .get("protected")
            .unwrap()
            .sql
            .contains("zarr-secret.parquet"));

        // Raw SQL against a known Zarr parquet without verified access is refused.
        let raw_sql = format!("SELECT * FROM read_parquet('{parquet_str}')");
        let query_error = backend.query(&json!({
            "sql": raw_sql,
            "result_id": "derived-unauth",
            "purpose": "preview",
            "limits": {"rows": 10, "bytes": 10000}
        })).unwrap_err();
        assert_eq!(
            query_error.kind,
            Some(FailKind::Capability("remote_unavailable".into()))
        );
        assert!(!backend.query_by_result.contains_key("derived-unauth"));

        // Raw SQL export against a Zarr parquet without verified access is refused before writing.
        let target = dir.path().join("unauthorized.csv");
        let export_error = backend.export(&json!({
            "sql": raw_sql,
            "target": target.to_string_lossy(),
            "format": "csv",
            "job_snapshot": {}
        })).unwrap_err();
        assert!(matches!(export_error.kind, Some(FailKind::Capability(_))));
        assert!(!target.exists());
        assert!(backend.accepted_zarr_results.is_empty());

        // Bound result_id export also refuses once bindings were invalidated.
        let export_bound = backend.export(&json!({
            "result_id": "protected",
            "target": target.to_string_lossy(),
            "format": "csv",
            "job_snapshot": {}
        }));
        assert!(export_bound.is_err());
        assert!(!target.exists());
    }

    fn test_accepted_binding(generation: u64) -> AcceptedZarrResult {
        AcceptedZarrResult {
            generation,
            principal_hash: "principal".into(),
            run_ref: "run".into(),
            manifest_id: "a".repeat(64),
            selection_id: "selection".into(),
            checked_at_utc: "2026-12-22T00:01:00Z".into(),
            object_versions: vec![omo_protocol::zarr::ObjectVersion {
                bucket: "bucket".into(),
                key: "key".into(),
                generation: "1".into(),
                size: 1,
            }],
            metric_units: Vec::new(),
            complete: true,
            sql_context: None,
        }
    }
}
