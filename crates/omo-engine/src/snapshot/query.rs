//! Bounded, verified local snapshot paging to generation-scoped Arrow IPC.

use std::path::Path;

use omo_protocol::{
    result_ref::{ResultLimits, ResultRef},
    snapshot::SnapshotKind,
};
use thiserror::Error;

use super::{SnapshotError, SnapshotRequestLock, inspect_snapshot, parquet_path};
use crate::{
    conn::BootstrappedConn,
    query::{QueryError, QueryPurpose, execute_query},
};

#[derive(Debug, Error)]
pub enum SnapshotQueryError {
    #[error(transparent)]
    Store(#[from] SnapshotError),
    #[error(transparent)]
    Query(#[from] QueryError),
    #[error("snapshot query offset is outside the supported range")]
    Offset,
    #[error("unknown snapshot column `{0}`")]
    UnknownColumn(String),
}

pub fn query_snapshot(
    conn: &BootstrappedConn,
    data_dir: &Path,
    result_dir: &Path,
    snapshot_id: &str,
    columns: Option<&[String]>,
    offset: u64,
    limits: ResultLimits,
    result_id: &str,
) -> Result<ResultRef, SnapshotQueryError> {
    let _store_lock = super::SnapshotStoreLock::acquire(data_dir)?;
    let sidecar = inspect_snapshot(data_dir, snapshot_id)?;
    let _lock = SnapshotRequestLock::acquire(data_dir, &sidecar.canonical_request_hash)?;
    let data = parquet_path(data_dir, snapshot_id);
    let digest = super::file_sha256(&data)?;
    if digest != sidecar.data.sha256 {
        return Err(SnapshotError::Corrupt {
            snapshot_id: snapshot_id.into(),
            detail: "Parquet digest mismatch".into(),
        }
        .into());
    }
    let selected = match columns {
        Some(cols) => {
            let mut quoted = Vec::new();
            for col in cols {
                if !sidecar.data.columns.iter().any(|c| c.name == *col) {
                    return Err(SnapshotQueryError::UnknownColumn(col.clone()));
                }
                quoted.push(quote_identifier(col));
            }
            if quoted.is_empty() {
                return Err(SnapshotQueryError::UnknownColumn(
                    "<empty projection>".into(),
                ));
            }
            quoted.join(", ")
        }
        None => "*".to_owned(),
    };
    let order = order_key(sidecar.snapshot_kind, &sidecar.data.columns);
    let path = crate::series::quote_sql_literal(&data.to_string_lossy());
    let offset = i64::try_from(offset).map_err(|_| SnapshotQueryError::Offset)?;
    let sql = format!(
        "SELECT {selected} FROM read_parquet({path}) ORDER BY {order} LIMIT {} OFFSET {offset}",
        limits.rows
    );
    Ok(execute_query(
        conn,
        &sql,
        QueryPurpose::Job,
        limits,
        result_dir,
        result_id,
    )?)
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn order_key(
    kind: SnapshotKind,
    columns: &[omo_protocol::snapshot::SnapshotColumn],
) -> &'static str {
    match kind {
        SnapshotKind::ArchiveStationSeries => "variable, station_id, valid_time",
        SnapshotKind::ArchiveStationRollup => "variable, station_id, time_bucket",
        SnapshotKind::ArchiveGridHourly => "variable, lat, lon, valid_time",
        SnapshotKind::ArchiveGridRollup => "variable, lat, lon, time_bucket",
        SnapshotKind::PolygonAggregate => "variable, feature_id, time_bucket",
        SnapshotKind::EventComposite if columns.iter().any(|c| c.name == "feature_id") => {
            "slice_key, feature_id"
        }
        SnapshotKind::EventComposite => "slice_key, lat, lon",
    }
}
