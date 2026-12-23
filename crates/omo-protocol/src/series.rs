//! M1 worker bodies: catalog entries, series requests, and readiness.
//!
//! These types extend protocol v1. The envelope, framing, and M0 bodies are unchanged.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::result_ref::ResultLimits;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Product {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub open_meteo_domain: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    pub unit: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DataLayout {
    pub kind: String,
    pub base: String,
    #[serde(default)]
    pub latest: String,
    #[serde(default)]
    pub object: String,
    #[serde(default)]
    pub meta: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YearArchiveSpec {
    pub start_year: i32,
    pub end_year: i32,
    pub object: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChunkArchiveSpec {
    pub cutover_utc: String,
    pub min_chunk_index: u64,
    pub object: String,
    pub index_pad: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArchiveLayout {
    pub static_meta_path: String,
    #[serde(default)]
    pub static_elevation_path: Option<String>,
    pub dimensions: Vec<String>,
    pub temporal_resolution_seconds: u32,
    pub chunk_time_length: u32,
    #[serde(default)]
    pub year_archive: Option<YearArchiveSpec>,
    pub chunk_archive: ChunkArchiveSpec,
    pub default_rollup_op: crate::archive::RollupOp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegularGridParams {
    pub nx: u32,
    pub ny: u32,
    pub lat0: f64,
    pub lon0: f64,
    pub dlat: f64,
    pub dlon: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridSpec {
    pub kind: String,
    #[serde(default)]
    pub duckomo_domain: String,
    pub points: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nx: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ny: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lat0: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lon0: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlat: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlon: Option<f64>,
}

/// Optional Open-Meteo `data_spatial` single-timestep layout (feature 003, `contracts/catalog-m2.md`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialLayout {
    pub kind: String,
    pub base: String,
    pub object: String,
}

pub const SPATIAL_LAYOUT_KIND: &str = "data_spatial";
const SPATIAL_OBJECT_TOKENS: &[&str] = &[
    "{YYYY}",
    "{MM}",
    "{DD}",
    "{HH}",
    "{valid_YYYY}",
    "{valid_MM}",
    "{valid_DD}",
    "{valid_HH}",
    "{valid_mm}",
];

impl SpatialLayout {
    /// Returns a human-readable reason when the layout is invalid. The `kind` is checked
    /// separately so callers can report `UnknownLayout`.
    pub fn validate_shape(&self) -> Result<(), String> {
        let base = self.base.as_str();
        if base.is_empty()
            || !(base.starts_with("s3://") || base.starts_with("https://"))
            || !base.ends_with('/')
        {
            return Err(format!(
                "spatial_layout.base `{base}` must be a non-empty s3:// or https:// URL ending with `/`"
            ));
        }
        for token in SPATIAL_OBJECT_TOKENS {
            if !self.object.contains(token) {
                return Err(format!("spatial_layout.object is missing token `{token}`"));
            }
        }
        Ok(())
    }
}

/// One piecewise lead-time stride segment (`until_h` inclusive, step `step_h` hours).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LeadStepSpec {
    pub until_h: u32,
    pub step_h: u32,
}

/// Read-only Icechunk v2 forecast source layout served via `duckice`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IcechunkLayout {
    /// Direct anonymous HTTPS Icechunk v2 repository URI (mutually exclusive with STAC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_uri: Option<String>,
    /// Explicit STAC catalog root URL paired with `collection_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_url: Option<String>,
    /// STAC collection ID paired with `catalog_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<String>,
    /// Optional pinned Icechunk snapshot ID; `None` resolves `main` once per execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    /// Required for 5D statistical forecasts (e.g. WeatherNext 3 `mean`, `p50`); `None` for 4D.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statistic: Option<String>,
    /// Advisory statistic labels supported by this 5D product.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_statistics: Vec<String>,
    /// First published lead hour (`0` for GFS, `1` for WeatherNext 3).
    #[serde(default)]
    pub first_lead_h: u32,
    /// Optional piecewise lead-time step schedule; empty defaults to uniform 1-hour steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lead_steps: Vec<LeadStepSpec>,
    /// Optional pinned default UTC initialization time (RFC 3339 ending in `Z`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_init_time_utc: Option<String>,
}

/// One `omo-catalog/1` entry. Field names match `contracts/catalog.md`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub is_default: bool,
    pub product: Product,
    pub variable: Variable,
    pub layout: DataLayout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_layout: Option<ArchiveLayout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icechunk_layout: Option<IcechunkLayout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spatial_layout: Option<SpatialLayout>,
    pub grid: GridSpec,
    #[serde(default)]
    pub cycles: BTreeMap<String, u32>,
    #[serde(default)]
    pub default_window_h: [u32; 2],
    pub max_distance_m: u32,
    pub attribution: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LeadWindow {
    pub start_h: u32,
    pub end_h: u32,
}

impl LeadWindow {
    pub fn new(start_h: u32, end_h: u32) -> Self {
        Self { start_h, end_h }
    }
}

/// `"latest_complete"` or an explicit reference time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RunSelector {
    LatestComplete(String),
    Explicit { reference_time_utc: String },
}

impl RunSelector {
    pub fn latest_complete() -> Self {
        Self::LatestComplete("latest_complete".to_owned())
    }

    pub fn explicit(reference_time_utc: impl Into<String>) -> Self {
        Self::Explicit {
            reference_time_utc: reference_time_utc.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeriesRequest {
    pub stations_ref: String,
    pub stations_sha256: String,
    pub catalog_entry: CatalogEntry,
    pub catalog_version: String,
    pub run: RunSelector,
    pub window: LeadWindow,
    pub max_distance_m: u32,
    pub result_id: String,
    pub limits: ResultLimits,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForecastRun {
    pub reference_time_utc: String,
    pub cycle: String,
    pub horizon_h: u32,
    pub valid_times: Vec<String>,
    pub object_url: String,
    pub meta_etag: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectiveWindow {
    pub requested: [u32; 2],
    pub effective: [u32; 2],
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Readiness {
    Ready {
        run: ForecastRun,
    },
    NotReady {
        reason: NotReadyReason,
        detail: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotReadyReason {
    RemoteUnavailable,
    LatestMissing,
    VariableMissing,
    NoCompleteRun,
    GridMismatch,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogCheckRequest {
    pub entry: CatalogEntry,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogCheckResult {
    pub entry_id: String,
    pub readiness: Readiness,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveRunRequest {
    pub entry: CatalogEntry,
    pub run: RunSelector,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveRunResult {
    pub run: ForecastRun,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeriesResultBody {
    pub result_ref: serde_json::Value,
    pub parquet_path: String,
    pub matches_ref: serde_json::Value,
    #[serde(default)]
    pub plot_ref: Option<serde_json::Value>,
    pub run: ForecastRun,
    pub effective_window: EffectiveWindow,
    pub plan: String,
    pub scan_metrics: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SqlSessionRequest {
    pub stations_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_parquet: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SqlSessionResult {
    pub views: Vec<String>,
}

/// Request STAC catalog discovery via `icechunk_catalog(catalog_url)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IcechunkCatalogListRequest {
    pub catalog_url: String,
}

/// One discovered STAC collection row from `icechunk_catalog`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IcechunkCatalogItem {
    pub catalog_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_hint: Option<String>,
    #[serde(default)]
    pub time_axes: Vec<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IcechunkCatalogListResult {
    pub catalog_url: String,
    pub entries: Vec<IcechunkCatalogItem>,
}

/// Request variable hints for one STAC collection via `icechunk_variables`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IcechunkVariablesListRequest {
    pub catalog_url: String,
    pub collection_id: String,
}

/// One discovered variable row from `icechunk_variables`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IcechunkVariableItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variable: Option<String>,
    #[serde(default)]
    pub dimensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IcechunkVariablesListResult {
    pub catalog_url: String,
    pub collection_id: String,
    pub variables: Vec<IcechunkVariableItem>,
}

pub const CATALOG_SCHEMA: &str = "omo-catalog/1";
pub const ICECHUNK_LAYOUT_KIND: &str = "icechunk_forecast";
const KNOWN_LAYOUTS: &[&str] = &["data_run", "archive_om", ICECHUNK_LAYOUT_KIND];
const KNOWN_GRIDS: &[&str] = &["reduced_gaussian_o1280", "regular_latlon"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogDocument {
    pub schema: String,
    pub version: String,
    pub entries: Vec<CatalogEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CatalogValidationError {
    #[error("catalog JSON is invalid: {0}")]
    Json(String),
    #[error("unsupported catalog schema `{schema}`")]
    UnsupportedSchema { schema: String },
    #[error("catalog version is missing")]
    MissingVersion,
    #[error("catalog must contain exactly one default entry, found {count}")]
    DefaultCount { count: usize },
    #[error("unknown layout kind `{kind}`")]
    UnknownLayout { kind: String },
    #[error("unknown grid kind `{kind}`")]
    UnknownGrid { kind: String },
    #[error("invalid spatial_layout: {detail}")]
    InvalidSpatialLayout { detail: String },
    #[error("invalid archive_layout: {detail}")]
    InvalidArchiveLayout { detail: String },
    #[error("invalid icechunk_layout: {detail}")]
    InvalidIcechunkLayout { detail: String },
    #[error("default window {start}–{end} h is outside the declared cycle horizons")]
    WindowOutsideHorizons { start: u32, end: u32 },
    #[error("catalog has no entries")]
    Empty,
}

#[derive(Deserialize)]
struct RawCatalogDocument {
    schema: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    entries: Vec<CatalogEntry>,
}

fn validate_archive_entry(
    entry: &CatalogEntry,
    archive: &ArchiveLayout,
) -> Result<(), CatalogValidationError> {
    let invalid = |detail: String| CatalogValidationError::InvalidArchiveLayout { detail };
    let base = entry.layout.base.as_str();
    let local_absolute = std::path::Path::new(base).is_absolute();
    if base.is_empty()
        || !(base.starts_with("s3://") || base.starts_with("https://") || local_absolute)
        || !base.ends_with('/')
    {
        return Err(invalid(format!(
            "{} has invalid archive base `{base}`",
            entry.id
        )));
    }
    if archive.static_meta_path.is_empty() || archive.static_meta_path.split('/').any(|p| p == "..")
    {
        return Err(invalid(
            "static_meta_path must be a safe relative path".into(),
        ));
    }
    let mut dimensions = std::collections::BTreeSet::new();
    if archive
        .dimensions
        .iter()
        .any(|dimension| !dimensions.insert(dimension.as_str()))
        || !["lat", "lon", "time"]
            .iter()
            .all(|axis| dimensions.contains(*axis))
    {
        return Err(invalid(
            "dimensions must contain unique lat, lon, and time axes".into(),
        ));
    }
    if archive.temporal_resolution_seconds == 0 || archive.chunk_time_length == 0 {
        return Err(invalid(
            "temporal resolution and chunk length must be positive".into(),
        ));
    }
    let chunk = &archive.chunk_archive;
    let Some(cutover) = chunk
        .cutover_utc
        .strip_suffix('Z')
        .and_then(|_| crate::utc::parse_utc_rfc3339(&chunk.cutover_utc))
    else {
        return Err(invalid(
            "cutover_utc must be an RFC 3339 UTC timestamp ending in Z".into(),
        ));
    };
    if !chunk.object.contains("{chunk_index}") {
        return Err(invalid(
            "chunk object template must contain {chunk_index}".into(),
        ));
    }
    let step = i64::from(archive.temporal_resolution_seconds);
    let first_chunk = chunk
        .min_chunk_index
        .checked_mul(u64::from(archive.chunk_time_length))
        .and_then(|slots| slots.checked_mul(u64::from(archive.temporal_resolution_seconds)))
        .and_then(|seconds| i64::try_from(seconds).ok())
        .ok_or_else(|| invalid("first chunk time overflows UTC range".into()))?;
    if cutover < first_chunk || (cutover - first_chunk) % step != 0 {
        return Err(invalid(
            "cutover must align to the chunk time grid and not precede its first slot".into(),
        ));
    }
    if let Some(years) = &archive.year_archive {
        if years.start_year > years.end_year || !years.object.contains("{YYYY}") {
            return Err(invalid(
                "year archive range or object template is invalid".into(),
            ));
        }
        let first_year =
            crate::utc::parse_utc_rfc3339(&format!("{:04}-01-01T00:00:00Z", years.start_year))
                .ok_or_else(|| {
                    invalid("year archive start is outside the supported UTC range".into())
                })?;
        let after_last_year =
            crate::utc::parse_utc_rfc3339(&format!("{:04}-01-01T00:00:00Z", years.end_year + 1))
                .ok_or_else(|| {
                    invalid("year archive end is outside the supported UTC range".into())
                })?;
        if cutover <= first_year || cutover > after_last_year || (cutover - first_year) % step != 0
        {
            return Err(invalid("cutover must follow the first annual slot, be no later than the last year boundary, and align to the time grid".into()));
        }
    }
    let (Some(nx), Some(ny), Some(lat0), Some(lon0), Some(dlat), Some(dlon)) = (
        entry.grid.nx,
        entry.grid.ny,
        entry.grid.lat0,
        entry.grid.lon0,
        entry.grid.dlat,
        entry.grid.dlon,
    ) else {
        return Err(invalid(
            "archive grid is missing regular_latlon parameters".into(),
        ));
    };
    let points = u64::from(nx).checked_mul(u64::from(ny));
    if entry.grid.kind != "regular_latlon"
        || nx == 0
        || ny == 0
        || !lat0.is_finite()
        || !lon0.is_finite()
        || !dlat.is_finite()
        || dlat <= 0.0
        || !dlon.is_finite()
        || dlon <= 0.0
        || points != Some(entry.grid.points)
    {
        return Err(invalid(
            "regular_latlon parameters are invalid or nx * ny differs from points".into(),
        ));
    }
    if entry.attribution.is_empty() {
        return Err(invalid(
            "archive entry attribution must not be empty".into(),
        ));
    }
    Ok(())
}

/// Validate an anonymous `https://` URL: rejects empty/whitespace/control characters,
/// URL fragments (`#`), embedded authority credentials (`@`), and common secret query parameters.
pub fn validate_anonymous_https_url(url: &str, field: &str) -> Result<(), String> {
    if url.trim().is_empty()
        || url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!(
            "{field} must not be empty or contain whitespace/control characters"
        ));
    }
    if url.contains('#') {
        return Err(format!("{field} must not contain a URL fragment (#)"));
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(format!("{field} must use https://"));
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(format!(
            "{field} must have a host and must not embed credentials"
        ));
    }
    if crate::data_source::has_secret_query_parameter(url) {
        return Err(format!("{field} must not contain secret query parameters"));
    }
    Ok(())
}

impl CatalogEntry {
    /// Validate a dynamically constructed Icechunk entry (STAC discovery or direct HTTPS URI).
    ///
    /// Unlike static entries in `catalog/products.json`, dynamically discovered Icechunk entries
    /// may omit static grid dimensions (`points == 0` with all `nx..dlon` set to `None`) because
    /// coordinates are discovered from the store at read time.
    pub fn validate_icechunk_dynamic(&self) -> Result<(), CatalogValidationError> {
        if self.layout.kind != ICECHUNK_LAYOUT_KIND {
            return Err(CatalogValidationError::UnknownLayout {
                kind: self.layout.kind.clone(),
            });
        }
        let icechunk = self.icechunk_layout.as_ref().ok_or_else(|| {
            CatalogValidationError::InvalidIcechunkLayout {
                detail: format!("{} is missing icechunk_layout", self.id),
            }
        })?;
        validate_icechunk_entry(self, icechunk, false)
    }
}

fn validate_icechunk_entry(
    entry: &CatalogEntry,
    icechunk: &IcechunkLayout,
    require_static_grid: bool,
) -> Result<(), CatalogValidationError> {
    let invalid = |detail: String| CatalogValidationError::InvalidIcechunkLayout { detail };
    let has_repo = icechunk.repo_uri.as_deref().is_some();
    let has_catalog = icechunk.catalog_url.as_deref().is_some();
    let has_collection = icechunk.collection_id.as_deref().is_some();
    match (has_repo, has_catalog, has_collection) {
        (true, false, false) => {
            let repo = icechunk.repo_uri.as_deref().unwrap_or_default();
            validate_anonymous_https_url(repo, &format!("{} icechunk_layout.repo_uri", entry.id))
                .map_err(invalid)?;
        }
        (false, true, true) => {
            let catalog_url = icechunk.catalog_url.as_deref().unwrap_or_default();
            let collection_id = icechunk.collection_id.as_deref().unwrap_or_default();
            validate_anonymous_https_url(
                catalog_url,
                &format!("{} icechunk_layout.catalog_url", entry.id),
            )
            .map_err(invalid)?;
            if collection_id.trim().is_empty() {
                return Err(invalid(format!(
                    "{} icechunk_layout.collection_id must not be blank",
                    entry.id
                )));
            }
        }
        _ => {
            return Err(invalid(format!(
                "{} icechunk_layout must specify either repo_uri or both catalog_url and collection_id",
                entry.id
            )));
        }
    }
    if let Some(snapshot_id) = &icechunk.snapshot_id
        && snapshot_id.trim().is_empty()
    {
        return Err(invalid(format!(
            "{} icechunk_layout.snapshot_id must not be blank",
            entry.id
        )));
    }
    if let Some(statistic) = &icechunk.statistic {
        if statistic.trim().is_empty() {
            return Err(invalid(format!(
                "{} icechunk_layout.statistic must not be blank",
                entry.id
            )));
        }
        if !icechunk.available_statistics.is_empty()
            && !icechunk
                .available_statistics
                .iter()
                .any(|item| item == statistic)
        {
            return Err(invalid(format!(
                "{} icechunk_layout.statistic `{statistic}` is not listed in available_statistics",
                entry.id
            )));
        }
    } else if !icechunk.available_statistics.is_empty() {
        return Err(invalid(format!(
            "{} declares available_statistics without a default statistic",
            entry.id
        )));
    }
    if let Some(default_init) = &icechunk.default_init_time_utc
        && (!default_init.ends_with('Z') || crate::utc::parse_utc_rfc3339(default_init).is_none())
    {
        return Err(invalid(format!(
            "{} icechunk_layout.default_init_time_utc must be RFC 3339 UTC ending in Z",
            entry.id
        )));
    }
    if !icechunk.lead_steps.is_empty() {
        let mut prev_until = None;
        for step in &icechunk.lead_steps {
            if step.step_h == 0 {
                return Err(invalid(format!(
                    "{} icechunk_layout.lead_steps step_h must be positive",
                    entry.id
                )));
            }
            if let Some(prev) = prev_until
                && step.until_h <= prev
            {
                return Err(invalid(format!(
                    "{} icechunk_layout.lead_steps until_h must be strictly increasing",
                    entry.id
                )));
            }
            prev_until = Some(step.until_h);
        }
        if prev_until.is_some_and(|last| last < icechunk.first_lead_h) {
            return Err(invalid(format!(
                "{} icechunk_layout.lead_steps must cover first_lead_h",
                entry.id
            )));
        }
    }
    let max_horizon = entry.cycles.values().copied().max().unwrap_or(0);
    let [start, end] = entry.default_window_h;
    if entry.cycles.is_empty()
        || start < icechunk.first_lead_h
        || start > end
        || end > max_horizon
    {
        return Err(CatalogValidationError::WindowOutsideHorizons { start, end });
    }
    if entry.grid.kind != "regular_latlon" {
        return Err(invalid(format!(
            "{} icechunk grid kind must be regular_latlon",
            entry.id
        )));
    }
    match (
        entry.grid.nx,
        entry.grid.ny,
        entry.grid.lat0,
        entry.grid.lon0,
        entry.grid.dlat,
        entry.grid.dlon,
    ) {
        (Some(nx), Some(ny), Some(lat0), Some(lon0), Some(dlat), Some(dlon)) => {
            let points = u64::from(nx).checked_mul(u64::from(ny));
            if nx == 0
                || ny == 0
                || !lat0.is_finite()
                || !lon0.is_finite()
                || !dlat.is_finite()
                || dlat <= 0.0
                || !dlon.is_finite()
                || dlon <= 0.0
                || points != Some(entry.grid.points)
            {
                return Err(invalid(format!(
                    "{} regular_latlon parameters are invalid or nx * ny differs from points",
                    entry.id
                )));
            }
        }
        (None, None, None, None, None, None) if !require_static_grid && entry.grid.points == 0 => {}
        _ => {
            return Err(invalid(format!(
                "{} icechunk grid is missing regular_latlon parameters",
                entry.id
            )));
        }
    }
    if entry.attribution.is_empty() {
        return Err(invalid(format!(
            "{} icechunk entry attribution must not be empty",
            entry.id
        )));
    }
    Ok(())
}

impl CatalogDocument {
    pub fn parse(text: &str) -> Result<Self, CatalogValidationError> {
        let raw: RawCatalogDocument = serde_json::from_str(text)
            .map_err(|error| CatalogValidationError::Json(error.to_string()))?;
        if raw.schema != CATALOG_SCHEMA {
            return Err(CatalogValidationError::UnsupportedSchema { schema: raw.schema });
        }
        let version = raw
            .version
            .filter(|version| !version.is_empty())
            .ok_or(CatalogValidationError::MissingVersion)?;
        if raw.entries.is_empty() {
            return Err(CatalogValidationError::Empty);
        }
        let defaults: Vec<_> = raw
            .entries
            .iter()
            .filter(|entry| entry.is_default)
            .collect();
        if defaults.len() != 1 {
            return Err(CatalogValidationError::DefaultCount {
                count: defaults.len(),
            });
        }
        if defaults[0].layout.kind == "archive_om" {
            return Err(CatalogValidationError::InvalidArchiveLayout {
                detail: "the default catalog entry must use data_run".to_owned(),
            });
        }
        if defaults[0].layout.kind == ICECHUNK_LAYOUT_KIND {
            return Err(CatalogValidationError::InvalidIcechunkLayout {
                detail: "the default catalog entry must use data_run".to_owned(),
            });
        }
        for entry in &raw.entries {
            if !KNOWN_LAYOUTS.contains(&entry.layout.kind.as_str()) {
                return Err(CatalogValidationError::UnknownLayout {
                    kind: entry.layout.kind.clone(),
                });
            }
            if entry.layout.kind == "archive_om" {
                let archive = entry.archive_layout.as_ref().ok_or_else(|| {
                    CatalogValidationError::InvalidArchiveLayout {
                        detail: format!("{} is missing archive_layout", entry.id),
                    }
                })?;
                validate_archive_entry(entry, archive)?;
            }
            if entry.layout.kind == ICECHUNK_LAYOUT_KIND {
                let icechunk = entry.icechunk_layout.as_ref().ok_or_else(|| {
                    CatalogValidationError::InvalidIcechunkLayout {
                        detail: format!("{} is missing icechunk_layout", entry.id),
                    }
                })?;
                validate_icechunk_entry(entry, icechunk, true)?;
            }
            if let Some(spatial) = &entry.spatial_layout {
                if spatial.kind != SPATIAL_LAYOUT_KIND {
                    return Err(CatalogValidationError::UnknownLayout {
                        kind: spatial.kind.clone(),
                    });
                }
                spatial
                    .validate_shape()
                    .map_err(|detail| CatalogValidationError::InvalidSpatialLayout { detail })?;
            }
            if !KNOWN_GRIDS.contains(&entry.grid.kind.as_str()) {
                return Err(CatalogValidationError::UnknownGrid {
                    kind: entry.grid.kind.clone(),
                });
            }
            if entry.layout.kind == "data_run" {
                let max_horizon = entry.cycles.values().copied().max().unwrap_or(0);
                let [start, end] = entry.default_window_h;
                if entry.cycles.is_empty() || start > end || end > max_horizon {
                    return Err(CatalogValidationError::WindowOutsideHorizons { start, end });
                }
            }
        }
        Ok(Self {
            schema: raw.schema,
            version,
            entries: raw.entries,
        })
    }

    pub fn default_entry(&self) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.is_default)
    }

    pub fn entry_by_id(&self, id: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }
}
