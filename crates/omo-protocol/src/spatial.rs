//! Local polygon and event-composite request schemas (feature 004).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmallPolygonPolicy {
    #[default]
    NearestCentroid,
    StrictEmpty,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvalidGeometryPolicy {
    #[default]
    MakeValid,
    Reject,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolygonBoundarySpec {
    pub path: String,
    pub id_column: String,
    #[serde(default)]
    pub name_column: Option<String>,
    #[serde(default)]
    pub invalid_geometry_policy: InvalidGeometryPolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuxTableFormat {
    Csv,
    Parquet,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuxiliaryColumn {
    pub name: String,
    pub data_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuxiliaryTableRef {
    pub table_id: String,
    pub staged_path: String,
    pub source_path: String,
    pub format: AuxTableFormat,
    pub sha256: String,
    pub row_count: u64,
    pub columns: Vec<AuxiliaryColumn>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialAggregateRequest {
    pub source_snapshot_id: String,
    pub boundary: PolygonBoundarySpec,
    #[serde(default)]
    pub small_polygon_policy: SmallPolygonPolicy,
    #[serde(default)]
    pub force_refresh: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BaselineMode {
    FixedPeriod {
        start_year: i32,
        end_year: i32,
    },
    CenteredRollingWindow {
        half_window_years: u32,
        exclude_event_year: bool,
        min_baseline_years: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ColumnFilter {
    Eq {
        column: String,
        value: serde_json::Value,
    },
    In {
        column: String,
        values: Vec<serde_json::Value>,
    },
    Gte {
        column: String,
        value: f64,
    },
    Lte {
        column: String,
        value: f64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventTableSelector {
    pub path_or_table_id: String,
    pub year_column: String,
    #[serde(default)]
    pub slice_column: Option<String>,
    #[serde(default)]
    pub filter: Vec<ColumnFilter>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConsistencyThresholds {
    pub consistent_min_ratio: f64,
    pub leaning_min_ratio: f64,
    #[serde(default)]
    pub consistent_min_count: Option<u64>,
    pub min_valid_events: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventCompositeSpec {
    pub source_snapshot_id: String,
    pub value_column: String,
    #[serde(default)]
    pub slice_column: Option<String>,
    #[serde(default)]
    pub slice_filter: Option<Vec<String>>,
    pub event_table: EventTableSelector,
    pub baseline: BaselineMode,
    #[serde(default)]
    pub compute_rel_pct: bool,
    #[serde(default)]
    pub min_baseline_abs: Option<f64>,
    #[serde(default)]
    pub zero_epsilon: f64,
    pub consistency: ConsistencyThresholds,
    #[serde(default)]
    pub force_refresh: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuxRegisterRequest {
    pub path: String,
}
