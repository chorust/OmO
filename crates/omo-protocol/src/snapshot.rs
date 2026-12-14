//! Materialized snapshot store schemas and worker messages (feature 004).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    ArchiveStationSeries,
    ArchiveStationRollup,
    ArchiveGridHourly,
    ArchiveGridRollup,
    PolygonAggregate,
    EventComposite,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSnapshotKey {
    pub key_version: u32,
    pub kind: SnapshotKind,
    /// Canonicalized request-specific values. Producers must sort keys and normalize floats.
    pub values: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotParent {
    pub snapshot_id: String,
    pub parquet_sha256: String,
    pub canonical_request_hash: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotLineage {
    #[serde(default)]
    pub parent_snapshots: Vec<SnapshotParent>,
    #[serde(default)]
    pub stations: Option<serde_json::Value>,
    #[serde(default)]
    pub boundary: Option<serde_json::Value>,
    #[serde(default)]
    pub auxiliary_table: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotData {
    pub file: String,
    pub format: String,
    pub sha256: String,
    pub bytes: u64,
    pub rows: u64,
    pub columns: Vec<SnapshotColumn>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSidecarV1 {
    pub schema: String,
    pub snapshot_id: String,
    pub revision: u64,
    pub snapshot_kind: SnapshotKind,
    pub canonical_request_hash: String,
    pub created_at: String,
    pub data: SnapshotData,
    #[serde(default)]
    pub time_coverage: Option<serde_json::Value>,
    #[serde(default)]
    pub catalog: Option<serde_json::Value>,
    #[serde(default)]
    pub spatial_scope: Option<serde_json::Value>,
    #[serde(default)]
    pub sources: Option<serde_json::Value>,
    #[serde(default)]
    pub scan_metrics: Option<serde_json::Value>,
    #[serde(default)]
    pub lineage: SnapshotLineage,
    #[serde(default)]
    pub parameters: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub diagnostics: Vec<String>,
    #[serde(default)]
    pub engine: Option<serde_json::Value>,
    #[serde(default)]
    pub attribution: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaterializedSnapshotSummary {
    pub snapshot_id: String,
    pub revision: u64,
    pub snapshot_kind: SnapshotKind,
    pub canonical_request_hash: String,
    pub created_at: String,
    pub rows: u64,
    pub bytes: u64,
    pub parquet_sha256: String,
}

impl From<SnapshotSidecarV1> for MaterializedSnapshotSummary {
    fn from(sidecar: SnapshotSidecarV1) -> Self {
        Self {
            snapshot_id: sidecar.snapshot_id,
            revision: sidecar.revision,
            snapshot_kind: sidecar.snapshot_kind,
            canonical_request_hash: sidecar.canonical_request_hash,
            created_at: sidecar.created_at,
            rows: sidecar.data.rows,
            bytes: sidecar.data.bytes,
            parquet_sha256: sidecar.data.sha256,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotListRequest {
    #[serde(default)]
    pub include_recovery: bool,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotListResult {
    pub request_id: String,
    pub snapshots: Vec<MaterializedSnapshotSummary>,
    #[serde(default)]
    pub recovery: Vec<serde_json::Value>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotInspectRequest {
    pub snapshot_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotInspectResult {
    pub request_id: String,
    pub sidecar: serde_json::Value,
    pub parquet_path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotVerifyRequest {
    #[serde(default)]
    pub snapshot_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotVerifyEntry {
    pub snapshot_id: String,
    pub status: String,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotVerifyResult {
    pub request_id: String,
    pub results: Vec<SnapshotVerifyEntry>,
    pub all_ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotExportRequest {
    pub snapshot_id: String,
    pub target: String,
    pub overwrite_confirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotGcRequest {
    #[serde(default)]
    pub snapshot_ids: Option<Vec<String>>,
    #[serde(default)]
    pub remove_incomplete: bool,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotQueryRequest {
    pub snapshot_id: String,
    #[serde(default)]
    pub columns: Option<Vec<String>>,
    #[serde(default)]
    pub offset: u64,
    pub limits: crate::result_ref::ResultLimits,
}
