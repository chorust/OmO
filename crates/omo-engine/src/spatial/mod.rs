//! Local-only polygon and event statistical operators over verified snapshots.

pub mod aggregate;
pub mod composite;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum SpatialError {
    #[error(transparent)]
    Snapshot(#[from] crate::snapshot::SnapshotError),
    #[error("spatial capability unavailable: {0}")]
    Capability(String),
    #[error("invalid spatial input: {0}")]
    Invalid(String),
    #[error("local spatial query failed: {0}")]
    Query(String),
}
