//! Typed archive planning and materialization messages (feature 004).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArchiveVariableSpec {
    Single {
        entry_id: String,
    },
    VectorMagnitude {
        u_entry_id: String,
        v_entry_id: String,
        output_name: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArchiveSpatialScope {
    Stations {
        stations_ref: String,
        stations_sha256: String,
        max_distance_m: u32,
    },
    RegionalBbox {
        lat_min: f64,
        lat_max: f64,
        lon_min: f64,
        lon_max: f64,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollupOp {
    #[default]
    Mean,
    Sum,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Season {
    Djf,
    Mam,
    Jja,
    Son,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DjfYearConvention {
    #[default]
    JanFebYear,
    DecYear,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TemporalRollup {
    Hourly,
    Daily {
        #[serde(default)]
        op: Option<RollupOp>,
    },
    Monthly {
        #[serde(default)]
        op: Option<RollupOp>,
    },
    Seasonal {
        #[serde(default)]
        op: Option<RollupOp>,
        #[serde(default)]
        seasons: Option<Vec<Season>>,
        #[serde(default)]
        djf_year_convention: DjfYearConvention,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReadBudget {
    pub max_objects: u32,
    pub max_remote_bytes: u64,
    pub max_duration_s: u64,
    pub max_output_rows: u64,
}

impl Default for ReadBudget {
    fn default() -> Self {
        Self {
            max_objects: 24,
            max_remote_bytes: 512 * 1024 * 1024,
            max_duration_s: 300,
            max_output_rows: 5_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveObjectKind {
    Year,
    Chunk,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterRoute {
    ReadOm,
    ReadOmRegions,
    ReadOmSeries,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlannedObjectSegment {
    pub kind: ArchiveObjectKind,
    pub adapter_route: AdapterRoute,
    pub variable_name: String,
    pub object_url: String,
    pub object_origin_utc: String,
    pub object_slot_count: u32,
    pub clamped_start_utc: String,
    pub clamped_end_utc: String,
    pub selected_slots: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BudgetVerdict {
    Pass,
    Exceeded {
        limit: String,
        estimated: u64,
        allowed: u64,
        detail: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArchiveWindowPlan {
    pub canonical_request_hash: String,
    pub normalized_lon_spans: Vec<[f64; 2]>,
    pub cutover_utc: String,
    pub available_start_utc: String,
    #[serde(default)]
    pub available_end_utc: Option<String>,
    pub segments: Vec<PlannedObjectSegment>,
    pub total_objects: u32,
    pub total_time_slots: u64,
    pub spatial_cell_count: u64,
    pub estimated_output_rows: u64,
    pub estimated_selected_value_bytes: u64,
    pub budget_check: BudgetVerdict,
    #[serde(default)]
    pub cache_candidate: Option<String>,
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivePlanRequest {
    pub catalog_entry_id: String,
    pub catalog_version: String,
    pub variable: ArchiveVariableSpec,
    pub spatial_scope: ArchiveSpatialScope,
    pub start_utc: String,
    pub end_utc: String,
    pub rollup: TemporalRollup,
    #[serde(default)]
    pub budget: Option<ReadBudget>,
    #[serde(default)]
    pub probe_remote_meta: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArchivePlanResult {
    pub request_id: u64,
    pub plan: ArchiveWindowPlan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveMaterializeRequest {
    pub catalog_entry_id: String,
    pub catalog_version: String,
    pub variable: ArchiveVariableSpec,
    pub spatial_scope: ArchiveSpatialScope,
    pub start_utc: String,
    pub end_utc: String,
    pub rollup: TemporalRollup,
    #[serde(default)]
    pub budget: Option<ReadBudget>,
    #[serde(default)]
    pub force_refresh: bool,
    #[serde(default)]
    pub fault_inject_commit_step: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArchiveMaterializeResult {
    pub request_id: String,
    pub snapshot: super::snapshot::MaterializedSnapshotSummary,
    pub cache_hit: bool,
    pub scan_metrics: serde_json::Value,
}
