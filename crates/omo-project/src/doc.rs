use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::map::{MapStateError, MapViewState};
use crate::preview_key::PreviewWindow;
use crate::stations::{StationSnapshot, import::canonical_bytes};
use omo_protocol::{
    utc::{format_utc_rfc3339, parse_utc_rfc3339},
    zarr::{ZarrGroup, ZarrMetric, ZarrStatistic},
};

pub const PROJECT_SCHEMA_V1: &str = "omo-project/1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogSelection {
    pub entry_id: String,
    pub catalog_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlTab {
    pub title: String,
    pub sql: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartViewSettings {
    pub show_legend: bool,
    pub y_auto: bool,
}

impl Default for ChartViewSettings {
    fn default() -> Self {
        Self {
            show_legend: true,
            y_auto: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProjectViewState {
    #[serde(default)]
    pub selected_station_ids: Vec<String>,
    #[serde(default)]
    pub chart: ChartViewSettings,
}

/// Persisted Zarr metric identity (`contracts/workbench.md`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZarrMetricChoice {
    pub variable: String,
    pub statistic: ZarrStatistic,
}

impl ZarrMetricChoice {
    pub fn array_name(&self) -> String {
        format!("{}_{}", self.variable, self.statistic.as_str())
    }

    pub fn from_metric(metric: &ZarrMetric) -> Self {
        Self {
            variable: metric.variable.clone(),
            statistic: metric.statistic,
        }
    }

    pub fn parse_array_name(array_name: &str) -> Option<Self> {
        for statistic in ZarrStatistic::ALL {
            if let Some(variable) = array_name
                .strip_suffix(statistic.suffix())
                .filter(|v| !v.trim().is_empty())
            {
                return Some(Self {
                    variable: variable.to_owned(),
                    statistic,
                });
            }
        }
        None
    }
}

/// Persisted Zarr choices matching `contracts/workbench.md` (`run`, `active_array`).
/// Resolution and authorization handles are deliberately absent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, try_from = "ZarrProjectSelectionWire")]
pub struct ZarrProjectSelection {
    pub group: ZarrGroup,
    #[serde(default)]
    pub run: ZarrBatchChoice,
    #[serde(default)]
    pub metrics: Vec<ZarrMetricChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_array: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ZarrProjectSelectionWire {
    group: ZarrGroup,
    #[serde(default)]
    run: ZarrBatchChoice,
    #[serde(default)]
    metrics: Vec<ZarrMetricChoice>,
    #[serde(default)]
    active_array: Option<String>,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ZarrProjectSelectionError {
    #[error("at least one Zarr metric is required")]
    EmptyMetrics,
    #[error("invalid Zarr variable `{0}`")]
    InvalidMetric(String),
    #[error("duplicate Zarr metric `{0}`")]
    DuplicateMetric(String),
    #[error("active array `{0}` is not in the metric list")]
    ActiveArrayNotSelected(String),
    #[error("explicit run time must be canonical UTC")]
    InvalidBatchTime,
}

impl TryFrom<ZarrProjectSelectionWire> for ZarrProjectSelection {
    type Error = ZarrProjectSelectionError;

    fn try_from(wire: ZarrProjectSelectionWire) -> Result<Self, Self::Error> {
        let selection = Self {
            group: wire.group,
            run: wire.run,
            metrics: wire.metrics,
            active_array: wire.active_array,
        };
        selection.validate()?;
        Ok(selection)
    }
}

/// Wire format matches `contracts/workbench.md`: `"latest_complete"` or `{"reference_time_utc":"..."}`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ZarrBatchChoice {
    LatestComplete,
    Explicit(String),
}

impl Default for ZarrBatchChoice {
    fn default() -> Self {
        Self::LatestComplete
    }
}

impl Serialize for ZarrBatchChoice {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::LatestComplete => serializer.serialize_str("latest_complete"),
            Self::Explicit(reference_time_utc) => {
                use serde::ser::SerializeStruct;
                let mut state = serializer.serialize_struct("ExplicitRun", 1)?;
                state.serialize_field("reference_time_utc", reference_time_utc)?;
                state.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ZarrBatchChoice {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(text) if text == "latest_complete" => {
                Ok(Self::LatestComplete)
            }
            serde_json::Value::Object(mut map)
                if map.len() == 1 && map.contains_key("reference_time_utc") =>
            {
                let Some(serde_json::Value::String(reference_time_utc)) =
                    map.remove("reference_time_utc")
                else {
                    return Err(serde::de::Error::custom(
                        "reference_time_utc must be a string",
                    ));
                };
                Ok(Self::Explicit(reference_time_utc))
            }
            _ => Err(serde::de::Error::custom(
                "run must be \"latest_complete\" or {\"reference_time_utc\": \"...\"}",
            )),
        }
    }
}

impl ZarrProjectSelection {
    pub fn validate(&self) -> Result<(), ZarrProjectSelectionError> {
        if self.metrics.is_empty() {
            return Err(ZarrProjectSelectionError::EmptyMetrics);
        }
        let mut seen = std::collections::BTreeSet::new();
        for metric in &self.metrics {
            if metric.variable.trim().is_empty()
                || metric.variable.trim() != metric.variable
                || metric.variable.contains('/')
                || metric.variable.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(ZarrProjectSelectionError::InvalidMetric(
                    metric.variable.clone(),
                ));
            }
            let array_name = metric.array_name();
            if !seen.insert(array_name.clone()) {
                return Err(ZarrProjectSelectionError::DuplicateMetric(array_name));
            }
        }
        if let Some(active) = &self.active_array
            && !seen.contains(active)
        {
            return Err(ZarrProjectSelectionError::ActiveArrayNotSelected(
                active.clone(),
            ));
        }
        if let ZarrBatchChoice::Explicit(reference_time_utc) = &self.run {
            let canonical = reference_time_utc.ends_with('Z')
                && parse_utc_rfc3339(reference_time_utc)
                    .is_some_and(|timestamp| format_utc_rfc3339(timestamp) == *reference_time_utc);
            if !canonical {
                return Err(ZarrProjectSelectionError::InvalidBatchTime);
            }
        }
        Ok(())
    }

    /// Stable identity of ordered choices, including the active array.
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("Zarr selection serialization is infallible");
        format!("{:x}", Sha256::digest(bytes))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectDoc {
    #[serde(default = "default_schema")]
    pub schema: String,
    doc_id: String,
    #[serde(skip)]
    revision: u64,
    #[serde(skip)]
    saved_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stations: Option<StationSnapshot>,
    pub catalog_selection: CatalogSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zarr_selection: Option<ZarrProjectSelection>,
    pub window: PreviewWindow,
    pub max_distance_m: u32,
    #[serde(default)]
    pub sql_tabs: Vec<SqlTab>,
    #[serde(default)]
    pub view: ProjectViewState,
    #[serde(default, skip_serializing_if = "MapViewState::is_default")]
    pub map: MapViewState,
    #[serde(skip)]
    path: Option<PathBuf>,
}

fn default_schema() -> String {
    PROJECT_SCHEMA_V1.to_owned()
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("project revision overflow")]
pub struct RevisionOverflow;

#[derive(Debug, Error)]
pub enum ProjectFileError {
    #[error("unsupported project schema `{0}` (expected `{PROJECT_SCHEMA_V1}`)")]
    UnsupportedSchema(String),
    #[error(
        "CorruptSnapshot: stations snapshot hash mismatch (expected {expected}, computed {actual})"
    )]
    CorruptSnapshot { expected: String, actual: String },
    #[error("invalid map view state: {0}")]
    InvalidMapState(#[from] MapStateError),
    #[error("project JSON is invalid: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("project file I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenOutcome {
    pub doc: ProjectDoc,
    pub source_changed_notice: Option<String>,
}

impl ProjectDoc {
    pub fn new(doc_id: impl Into<String>) -> Self {
        Self {
            schema: PROJECT_SCHEMA_V1.to_owned(),
            doc_id: doc_id.into(),
            revision: 0,
            saved_revision: Some(0),
            stations: None,
            catalog_selection: CatalogSelection {
                entry_id: "ecmwf_ifs.temperature_2m".into(),
                catalog_version: "2026-11-23.1".into(),
            },
            zarr_selection: None,
            window: PreviewWindow::default(),
            max_distance_m: 7200,
            sql_tabs: Vec::new(),
            view: ProjectViewState::default(),
            map: MapViewState::default(),
            path: None,
        }
    }

    /// Change the source catalog and discard source-specific Zarr choices when leaving Zarr.
    pub fn set_catalog_selection(&mut self, selection: CatalogSelection, is_zarr: bool) {
        self.catalog_selection = selection;
        if !is_zarr {
            self.zarr_selection = None;
        }
    }

    pub fn set_zarr_selection(
        &mut self,
        selection: Option<ZarrProjectSelection>,
    ) -> Result<(), ZarrProjectSelectionError> {
        if let Some(selection) = &selection {
            selection.validate()?;
        }
        self.zarr_selection = selection;
        Ok(())
    }

    pub fn doc_id(&self) -> &str {
        &self.doc_id
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn saved_revision(&self) -> Option<u64> {
        self.saved_revision
    }

    pub fn is_dirty(&self) -> bool {
        self.saved_revision != Some(self.revision)
    }

    pub fn record_edit(&mut self) -> Result<u64, RevisionOverflow> {
        self.revision = self.revision.checked_add(1).ok_or(RevisionOverflow)?;
        Ok(self.revision)
    }

    pub fn mark_saved(&mut self) {
        self.saved_revision = Some(self.revision);
    }

    pub fn save_to_path(
        &mut self,
        target: &Path,
        app_data: Option<&Path>,
    ) -> Result<(), ProjectFileError> {
        self.schema = PROJECT_SCHEMA_V1.to_owned();
        self.map = self.map.clone().canonical()?;
        let bytes = serde_json::to_vec_pretty(self)?;
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let file_name = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project.omoproj");
        let tmp_path = parent.join(format!(".{file_name}.tmp"));
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp_path, target)?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        self.path = Some(target.to_path_buf());
        self.mark_saved();
        if let Some(app_data) = app_data {
            let _ = crate::draft::discard(app_data, &self.doc_id);
        }
        Ok(())
    }

    pub fn open_from_path(target: &Path) -> Result<OpenOutcome, ProjectFileError> {
        let bytes = std::fs::read(target)?;
        // Peek at the schema before full deserialization so a future major version with
        // altered field types is reported as unsupported, not as invalid JSON.
        let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
        let schema = raw
            .get("schema")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let major = schema
            .as_deref()
            .and_then(|s| s.strip_prefix("omo-project/"))
            .and_then(|v| v.split('.').next())
            .and_then(|v| v.parse::<u32>().ok());
        if major != Some(1) {
            return Err(ProjectFileError::UnsupportedSchema(
                schema.unwrap_or_default(),
            ));
        }
        let mut doc: ProjectDoc = serde_json::from_value(raw)?;
        doc.map = doc.map.clone().canonical()?;
        let mut notice = None;
        if let Some(snapshot) = &doc.stations {
            let actual = format!("{:x}", Sha256::digest(canonical_bytes(&snapshot.rows)));
            if actual != snapshot.content_sha256 {
                return Err(ProjectFileError::CorruptSnapshot {
                    expected: snapshot.content_sha256.clone(),
                    actual,
                });
            }
            if let Ok(orig_bytes) = std::fs::read(&snapshot.source.orig_path) {
                let orig_sha = format!("{:x}", Sha256::digest(&orig_bytes));
                if orig_sha != snapshot.source.orig_sha256 {
                    notice = Some(format!(
                        "Original station CSV `{}` changed on disk; keeping saved snapshot.",
                        snapshot.source.orig_path
                    ));
                }
            }
        }
        doc.revision = 0;
        doc.saved_revision = Some(0);
        doc.path = Some(target.to_path_buf());
        Ok(OpenOutcome {
            doc,
            source_changed_notice: notice,
        })
    }
}
