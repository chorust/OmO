//! Immutable, content-verified local Parquet snapshot publication.

pub mod inputs;
pub mod query;

use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use omo_protocol::{
    export::{SNAPSHOT_SIDECAR_SCHEMA, STAGING_OWNER_MARKER, sidecar_path},
    snapshot::{
        CanonicalSnapshotKey, MaterializedSnapshotSummary, SnapshotGcRequest, SnapshotSidecarV1,
        SnapshotVerifyEntry,
    },
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    conn::BootstrappedConn,
    export::{ExportError, ExportStep, commit_staged},
};

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("snapshot I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("snapshot metadata is invalid: {0}")]
    Metadata(String),
    #[error("snapshot key contains a non-finite number")]
    NonFiniteKey,
    #[error(transparent)]
    Export(#[from] ExportError),
    #[error("DuckDB UUID generation failed: {0}")]
    Uuid(String),
    #[error("snapshot `{0}` was not found")]
    NotFound(String),
    #[error("snapshot `{snapshot_id}` is corrupt: {detail}")]
    Corrupt { snapshot_id: String, detail: String },
}

/// Serialize a snapshot key deterministically, normalize negative zero, then hash its bytes.
pub fn canonical_request_hash(key: &CanonicalSnapshotKey) -> Result<String, SnapshotError> {
    let mut value =
        serde_json::to_value(key).map_err(|error| SnapshotError::Metadata(error.to_string()))?;
    normalize_value(&mut value)?;
    remove_controls(&mut value);
    let value = sort_json_keys(value);
    let bytes =
        serde_json::to_vec(&value).map_err(|error| SnapshotError::Metadata(error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn sort_json_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(sort_json_keys).collect())
        }
        serde_json::Value::Object(values) => {
            let mut entries: Vec<(String, serde_json::Value)> = values
                .into_iter()
                .map(|(k, v)| (k, sort_json_keys(v)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut sorted = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                sorted.insert(k, v);
            }
            serde_json::Value::Object(sorted)
        }
        other => other,
    }
}

fn remove_controls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                remove_controls(value)
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                remove_controls(value)
            }
            for control in ["budget", "read_budget", "force_refresh", "refresh"] {
                values.remove(control);
            }
        }
        _ => {}
    }
}

fn normalize_value(value: &mut serde_json::Value) -> Result<(), SnapshotError> {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                normalize_value(value)?;
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                normalize_value(value)?;
            }
        }
        serde_json::Value::Number(number) => {
            if let Some(float) = number.as_f64() {
                if !float.is_finite() {
                    return Err(SnapshotError::NonFiniteKey);
                }
                if float == 0.0 {
                    *number = serde_json::Number::from(0);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Exclusive request-scoped lock. Keep it alive through cache lookup, staging and publication.
pub struct SnapshotRequestLock(File);

pub struct SnapshotStoreLock {
    _file: File,
}
impl SnapshotStoreLock {
    pub fn acquire(data_dir: &Path) -> Result<Self, SnapshotError> {
        let lock_dir = data_dir.join("snapshots/.locks");
        fs::create_dir_all(&lock_dir)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_dir.join("store.lock"))?;
        file.lock()?;
        recover_snapshot_staging(data_dir)?;
        Ok(Self { _file: file })
    }
}

impl SnapshotRequestLock {
    pub fn acquire(data_dir: &Path, request_hash: &str) -> Result<Self, SnapshotError> {
        if request_hash.len() != 64 || !request_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SnapshotError::Metadata(
                "request hash must be 64 hexadecimal characters".into(),
            ));
        }
        let lock_dir = data_dir.join("snapshots/.locks");
        fs::create_dir_all(&lock_dir)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_dir.join(format!("{request_hash}.lock")))?;
        file.lock()?;
        Ok(Self(file))
    }

    pub fn unlock(self) -> Result<(), SnapshotError> {
        self.0.unlock()?;
        Ok(())
    }
}

/// Find the highest committed, integrity-verified revision for a canonical request.
pub fn find_verified_snapshot(
    data_dir: &Path,
    request_hash: &str,
) -> Result<Option<SnapshotSidecarV1>, SnapshotError> {
    let dir = data_dir.join("snapshots");
    let mut candidates = Vec::new();
    if !dir.exists() {
        return Ok(None);
    }
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".parquet.omo.json"))
        {
            continue;
        }
        let bytes = fs::read(&path)?;
        let Ok(sidecar) = serde_json::from_slice::<SnapshotSidecarV1>(&bytes) else {
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(&format!("snap-{request_hash}-")))
            {
                return Err(SnapshotError::Metadata(format!(
                    "malformed sidecar {}",
                    path.display()
                )));
            }
            continue;
        };
        if sidecar.schema == SNAPSHOT_SIDECAR_SCHEMA
            && sidecar.canonical_request_hash == request_hash
        {
            candidates.push((sidecar.revision, sidecar));
        }
    }
    candidates.sort_by_key(|(revision, _)| *revision);
    for (_, sidecar) in candidates.into_iter().rev() {
        let data_path = dir.join(&sidecar.data.file);
        match hash_file(&data_path) {
            Ok(actual) if actual == sidecar.data.sha256 => return Ok(Some(sidecar)),
            Ok(_) => {
                return Err(SnapshotError::Corrupt {
                    snapshot_id: sidecar.snapshot_id,
                    detail: "Parquet digest mismatch".into(),
                });
            }
            Err(error) if error.io_kind() == Some(io::ErrorKind::NotFound) => {
                return Err(SnapshotError::Corrupt {
                    snapshot_id: sidecar.snapshot_id,
                    detail: "Parquet data file is missing".into(),
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Find the latest committed snapshot ID matching `request_hash` without hashing its Parquet
/// payload. Integrity is verified on actual lookup/materialization.
pub fn find_cache_candidate(
    data_dir: &Path,
    request_hash: &str,
) -> Result<Option<String>, SnapshotError> {
    let dir = data_dir.join("snapshots");
    if !dir.exists() {
        return Ok(None);
    }
    let mut best: Option<(u64, String)> = None;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".parquet.omo.json"))
        {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_slice::<SnapshotSidecarV1>(&bytes) else {
            continue;
        };
        if sidecar.schema == SNAPSHOT_SIDECAR_SCHEMA
            && sidecar.canonical_request_hash == request_hash
            && validate_snapshot_id(&sidecar.snapshot_id).is_ok()
            && sidecar.data.file == format!("{}.parquet", sidecar.snapshot_id)
            && dir.join(&sidecar.data.file).is_file()
        {
            let replace = best
                .as_ref()
                .is_none_or(|(rev, id)| (sidecar.revision, &sidecar.snapshot_id) > (*rev, id));
            if replace {
                best = Some((sidecar.revision, sidecar.snapshot_id));
            }
        }
    }
    Ok(best.map(|(_, id)| id))
}

/// Publish a staged Parquet file as a new immutable revision, preserving earlier revisions.
pub fn publish_snapshot(
    conn: &BootstrappedConn,
    data_dir: &Path,
    key: &CanonicalSnapshotKey,
    sidecar: SnapshotSidecarV1,
    staged_parquet: &Path,
) -> Result<MaterializedSnapshotSummary, SnapshotError> {
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    publish_snapshot_locked(conn, data_dir, key, sidecar, staged_parquet)
}

pub fn publish_snapshot_locked(
    conn: &BootstrappedConn,
    data_dir: &Path,
    key: &CanonicalSnapshotKey,
    sidecar: SnapshotSidecarV1,
    staged_parquet: &Path,
) -> Result<MaterializedSnapshotSummary, SnapshotError> {
    publish_snapshot_locked_with(conn, data_dir, key, sidecar, staged_parquet, |_| Ok(()))
}

#[cfg(feature = "test-fault-injection")]
pub fn publish_snapshot_fault_injected(
    conn: &BootstrappedConn,
    data_dir: &Path,
    key: &CanonicalSnapshotKey,
    sidecar: SnapshotSidecarV1,
    staged_parquet: &Path,
    after_step: impl FnMut(ExportStep) -> io::Result<()>,
) -> Result<MaterializedSnapshotSummary, SnapshotError> {
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    publish_snapshot_locked_with(conn, data_dir, key, sidecar, staged_parquet, after_step)
}

pub(crate) fn publish_snapshot_locked_with(
    conn: &BootstrappedConn,
    data_dir: &Path,
    key: &CanonicalSnapshotKey,
    mut sidecar: SnapshotSidecarV1,
    staged_parquet: &Path,
    after_step: impl FnMut(ExportStep) -> io::Result<()>,
) -> Result<MaterializedSnapshotSummary, SnapshotError> {
    let request_hash = canonical_request_hash(key)?;
    let _lock = SnapshotRequestLock::acquire(data_dir, &request_hash)?;
    for parent in &sidecar.lineage.parent_snapshots {
        let parent_sidecar = inspect_snapshot(data_dir, &parent.snapshot_id)?;
        if parent_sidecar.data.sha256 != parent.parquet_sha256
            || parent_sidecar.canonical_request_hash != parent.canonical_request_hash
            || hash_file(&parquet_path(data_dir, &parent.snapshot_id))? != parent.parquet_sha256
        {
            return Err(SnapshotError::Corrupt {
                snapshot_id: parent.snapshot_id.clone(),
                detail: "parent snapshot digest mismatch before publication".into(),
            });
        }
    }
    fs::create_dir_all(data_dir.join("snapshots"))?;
    let latest = find_verified_snapshot(data_dir, &request_hash)?;
    let revision = latest.as_ref().map_or(Ok(1), |s| {
        s.revision
            .checked_add(1)
            .ok_or_else(|| SnapshotError::Metadata("snapshot revision overflow".into()))
    })?;
    let uuid = conn
        .connection()
        .map_err(|error| SnapshotError::Uuid(error.to_string()))?
        .query_row("SELECT uuid()::VARCHAR", [], |row| row.get::<_, String>(0))
        .map_err(|error| SnapshotError::Uuid(error.to_string()))?;
    let snapshot_id = format!("snap-{request_hash}-{uuid}");
    let file_name = format!("{snapshot_id}.parquet");
    let snapshot_dir = data_dir.join("snapshots");
    let target = snapshot_dir.join(&file_name);
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{file_name}.omo-tmp-"))
        .tempdir_in(&snapshot_dir)?;
    fs::write(staging.path().join(".omo-owner"), STAGING_OWNER_MARKER)?;
    let data_path = staging.path().join("data");
    fs::copy(staged_parquet, &data_path)?;
    File::open(&data_path)?.sync_all()?;
    let bytes = fs::metadata(&data_path)?.len();
    let sha256 = hash_file(&data_path)?;
    sidecar.schema = SNAPSHOT_SIDECAR_SCHEMA.to_owned();
    sidecar.snapshot_id = snapshot_id.clone();
    sidecar.revision = revision;
    sidecar.canonical_request_hash = request_hash.clone();
    sidecar.data.file = file_name;
    sidecar.data.format = "PARQUET".to_owned();
    sidecar.data.sha256 = sha256.clone();
    sidecar.data.bytes = bytes;
    if sidecar.engine.is_none() {
        let report = conn.report();
        let mut engine = serde_json::json!({
            "duckdb_version": report.duckdb_version,
            "duckomo_version": report.duckomo_version,
            "channel": report.channel.as_str(),
            "artifact_sha256": report.artifact_sha256,
        });
        if let (Some(version), Some(map)) = (&report.duckice_version, engine.as_object_mut()) {
            map.insert("duckice_version".to_owned(), serde_json::json!(version));
            if let Some(channel) = report.duckice_channel {
                map.insert(
                    "duckice_channel".to_owned(),
                    serde_json::json!(channel.as_str()),
                );
            }
            if let Some(sha) = &report.duckice_artifact_sha256 {
                map.insert("duckice_artifact_sha256".to_owned(), serde_json::json!(sha));
            }
        }
        sidecar.engine = Some(engine);
    }
    fs::write(
        staging.path().join("sidecar"),
        serde_json::to_vec_pretty(&sidecar)
            .map_err(|error| SnapshotError::Metadata(error.to_string()))?,
    )?;
    File::open(staging.path().join("sidecar"))?.sync_all()?;
    File::open(staging.path())?.sync_all()?;
    let staging_path = staging.keep();
    commit_staged(&target, &staging_path, false, after_step)?;
    File::open(&snapshot_dir)?.sync_all()?;
    Ok(MaterializedSnapshotSummary {
        snapshot_id,
        revision,
        snapshot_kind: sidecar.snapshot_kind,
        canonical_request_hash: request_hash,
        created_at: sidecar.created_at,
        rows: sidecar.data.rows,
        bytes,
        parquet_sha256: sha256,
    })
}

impl SnapshotError {
    fn io_kind(&self) -> Option<io::ErrorKind> {
        match self {
            Self::Io(error) => Some(error.kind()),
            _ => None,
        }
    }
}

pub(crate) fn file_sha256(path: &Path) -> Result<String, SnapshotError> {
    hash_file(path)
}

fn hash_file(path: &Path) -> Result<String, SnapshotError> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub fn parquet_path(data_dir: &Path, snapshot_id: &str) -> PathBuf {
    data_dir
        .join("snapshots")
        .join(format!("{snapshot_id}.parquet"))
}

pub fn snapshot_sidecar_path(data_dir: &Path, snapshot_id: &str) -> PathBuf {
    sidecar_path(&parquet_path(data_dir, snapshot_id))
}

fn validate_snapshot_id(snapshot_id: &str) -> Result<(), SnapshotError> {
    if snapshot_id.is_empty()
        || !snapshot_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(SnapshotError::Metadata("invalid snapshot ID".into()));
    }
    Ok(())
}

pub fn inspect_snapshot(
    data_dir: &Path,
    snapshot_id: &str,
) -> Result<SnapshotSidecarV1, SnapshotError> {
    validate_snapshot_id(snapshot_id)?;
    let path = snapshot_sidecar_path(data_dir, snapshot_id);
    let bytes = fs::read(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            SnapshotError::NotFound(snapshot_id.to_owned())
        } else {
            SnapshotError::Io(error)
        }
    })?;
    let sidecar: SnapshotSidecarV1 = serde_json::from_slice(&bytes)
        .map_err(|error| SnapshotError::Metadata(format!("malformed sidecar: {error}")))?;
    if sidecar.schema != SNAPSHOT_SIDECAR_SCHEMA
        || sidecar.snapshot_id != snapshot_id
        || sidecar.data.file != format!("{snapshot_id}.parquet")
    {
        return Err(SnapshotError::Corrupt {
            snapshot_id: snapshot_id.to_owned(),
            detail: "sidecar schema or ID mismatch".into(),
        });
    }
    Ok(sidecar)
}

pub fn list_snapshots(data_dir: &Path) -> Result<Vec<MaterializedSnapshotSummary>, SnapshotError> {
    let dir = data_dir.join("snapshots");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut summaries: Vec<MaterializedSnapshotSummary> = Vec::new();
    for item in fs::read_dir(&dir)? {
        let path = item?.path();
        if !path
            .file_name()
            .and_then(|v| v.to_str())
            .is_some_and(|v| v.ends_with(".parquet.omo.json"))
        {
            continue;
        }
        let bytes = fs::read(&path)?;
        let Ok(sidecar) = serde_json::from_slice::<SnapshotSidecarV1>(&bytes) else {
            continue;
        };
        if sidecar.schema != SNAPSHOT_SIDECAR_SCHEMA
            || validate_snapshot_id(&sidecar.snapshot_id).is_err()
            || sidecar.data.file != format!("{}.parquet", sidecar.snapshot_id)
            || !dir.join(&sidecar.data.file).is_file()
        {
            continue;
        }
        summaries.push(sidecar.into());
    }
    summaries.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
    });
    Ok(summaries)
}

pub fn verify_snapshots(
    data_dir: &Path,
    snapshot_id: Option<&str>,
) -> Result<Vec<SnapshotVerifyEntry>, SnapshotError> {
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    let ids = if let Some(id) = snapshot_id {
        vec![id.to_owned()]
    } else {
        list_snapshots(data_dir)?
            .into_iter()
            .map(|s| s.snapshot_id)
            .collect()
    };
    let mut results = Vec::with_capacity(ids.len());
    for id in ids {
        let result = (|| {
            let sidecar = inspect_snapshot(data_dir, &id)?;
            let actual = hash_file(&parquet_path(data_dir, &id))?;
            if actual != sidecar.data.sha256 {
                return Err(SnapshotError::Corrupt {
                    snapshot_id: id.clone(),
                    detail: "Parquet digest mismatch".into(),
                });
            }
            for parent in &sidecar.lineage.parent_snapshots {
                let parent_sidecar = inspect_snapshot(data_dir, &parent.snapshot_id)?;
                let parent_actual = hash_file(&parquet_path(data_dir, &parent.snapshot_id))?;
                if parent_sidecar.data.sha256 != parent.parquet_sha256
                    || parent_actual != parent.parquet_sha256
                    || parent_sidecar.canonical_request_hash != parent.canonical_request_hash
                {
                    return Err(SnapshotError::Corrupt {
                        snapshot_id: id.clone(),
                        detail: format!("parent {} digest or key mismatch", parent.snapshot_id),
                    });
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => results.push(SnapshotVerifyEntry {
                snapshot_id: id,
                status: "ok".into(),
                detail: None,
            }),
            Err(error) => results.push(SnapshotVerifyEntry {
                snapshot_id: id,
                status: if matches!(error, SnapshotError::NotFound(_)) {
                    "missing_parent"
                } else {
                    "corrupt"
                }
                .into(),
                detail: Some(error.to_string()),
            }),
        }
    }
    Ok(results)
}

pub fn export_snapshot(
    data_dir: &Path,
    snapshot_id: &str,
    target: &Path,
    overwrite_confirmed: bool,
) -> Result<(), SnapshotError> {
    validate_snapshot_id(snapshot_id)?;
    if !target.is_absolute() {
        return Err(SnapshotError::Metadata(
            "export target must be absolute".into(),
        ));
    }
    let initial = inspect_snapshot(data_dir, snapshot_id)?;
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    let _request_lock = SnapshotRequestLock::acquire(data_dir, &initial.canonical_request_hash)?;
    let sidecar = inspect_snapshot(data_dir, snapshot_id)?;
    let source = parquet_path(data_dir, snapshot_id);
    if hash_file(&source)? != sidecar.data.sha256 {
        return Err(SnapshotError::Corrupt {
            snapshot_id: snapshot_id.to_owned(),
            detail: "Parquet digest mismatch".into(),
        });
    }
    let parent = target
        .parent()
        .ok_or_else(|| SnapshotError::Metadata("target has no parent directory".into()))?;
    fs::create_dir_all(parent)?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SnapshotError::Metadata("target filename is invalid".into()))?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{name}.omo-tmp-"))
        .tempdir_in(parent)?;
    fs::write(staging.path().join(".omo-owner"), STAGING_OWNER_MARKER)?;
    fs::copy(&source, staging.path().join("data"))?;
    let mut exported = sidecar;
    exported.data.file = name.to_owned();
    fs::write(
        staging.path().join("sidecar"),
        serde_json::to_vec_pretty(&exported).map_err(|e| SnapshotError::Metadata(e.to_string()))?,
    )?;
    File::open(staging.path().join("data"))?.sync_all()?;
    File::open(staging.path().join("sidecar"))?.sync_all()?;
    File::open(staging.path())?.sync_all()?;
    let staging = staging.keep();
    commit_staged(target, &staging, overwrite_confirmed, |_| Ok(()))?;
    Ok(())
}

pub fn recover_snapshot_staging(
    data_dir: &Path,
) -> Result<Vec<omo_protocol::export::recovery::ExportRecovery>, SnapshotError> {
    let dir = data_dir.join("snapshots");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut hashes = std::collections::BTreeSet::new();
    for item in fs::read_dir(&dir)? {
        let path = item?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(target) = name
            .strip_prefix('.')
            .and_then(|name| name.split_once(".omo-tmp-").map(|(target, _)| target))
        else {
            continue;
        };
        if target.ends_with(".parquet")
            && fs::read(path.join(".omo-owner")).is_ok_and(|marker| marker == STAGING_OWNER_MARKER)
        {
            if let Some(id) = target.strip_suffix(".parquet") {
                if let Some(hash) = id
                    .strip_prefix("snap-")
                    .and_then(|tail| tail.split_once('-').map(|(hash, _)| hash))
                {
                    if hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        hashes.insert(hash.to_owned());
                    }
                }
            }
        }
    }
    // Existing writers hold these locks through commit; recovery waits before classifying their stages.
    let mut _locks = Vec::with_capacity(hashes.len());
    for hash in hashes {
        _locks.push(SnapshotRequestLock::acquire(data_dir, &hash)?);
    }
    Ok(omo_protocol::export::recovery::scan_export_dir(&dir)?)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotGcReport {
    pub removed_snapshots: Vec<String>,
    pub removed_incomplete: Vec<String>,
    pub reclaimed_bytes: u64,
}

pub fn gc_snapshots(
    data_dir: &Path,
    request: &SnapshotGcRequest,
) -> Result<SnapshotGcReport, SnapshotError> {
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    let all = list_snapshots(data_dir)?;
    let dir = data_dir.join("snapshots");
    let mut stages = Vec::new();
    if request.remove_incomplete && dir.exists() {
        for item in fs::read_dir(&dir)? {
            let path = item?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(target) = name
                .strip_prefix('.')
                .and_then(|n| n.split_once(".omo-tmp-").map(|(t, _)| t))
            else {
                continue;
            };
            let Some(id) = target.strip_suffix(".parquet") else {
                continue;
            };
            if !fs::read(path.join(".omo-owner")).is_ok_and(|marker| marker == STAGING_OWNER_MARKER)
            {
                continue;
            }
            validate_snapshot_id(id)?;
            stages.push((id.to_owned(), path));
        }
    }
    let mut requested: std::collections::BTreeSet<String> = match &request.snapshot_ids {
        Some(ids) => ids.iter().cloned().collect(),
        None => all.iter().map(|s| s.snapshot_id.clone()).collect(),
    };
    if request.remove_incomplete && request.snapshot_ids.is_none() {
        requested.extend(stages.iter().map(|(id, _)| id.clone()));
    }
    let mut hashes: std::collections::BTreeSet<String> = all
        .iter()
        .map(|s| s.canonical_request_hash.clone())
        .collect();
    hashes.extend(
        stages
            .iter()
            .filter(|(id, _)| requested.contains(id))
            .filter_map(|(id, _)| {
                id.strip_prefix("snap-")
                    .and_then(|tail| tail.split_once('-').map(|(h, _)| h.to_owned()))
            }),
    );
    let mut _request_locks = Vec::with_capacity(hashes.len());
    for hash in hashes {
        _request_locks.push(SnapshotRequestLock::acquire(data_dir, &hash)?);
    }

    let retained: std::collections::BTreeSet<_> = all
        .iter()
        .filter(|s| !requested.contains(&s.snapshot_id))
        .map(|s| s.snapshot_id.clone())
        .collect();
    let mut protected = std::collections::BTreeSet::new();
    for id in &retained {
        if let Ok(sidecar) = inspect_snapshot(data_dir, id) {
            for parent in sidecar.lineage.parent_snapshots {
                protected.insert(parent.snapshot_id);
            }
        }
    }
    let mut report = SnapshotGcReport::default();
    for id in requested.iter() {
        validate_snapshot_id(id)?;
        if protected.contains(id) {
            continue;
        }
        let sidecar_path = snapshot_sidecar_path(data_dir, id);
        let data_path = parquet_path(data_dir, id);
        let parsed = inspect_snapshot(data_dir, id).ok();
        if parsed.is_some() {
            let n = fs::metadata(&data_path).map(|m| m.len()).unwrap_or(0);
            if !request.dry_run {
                if sidecar_path.exists() {
                    fs::remove_file(&sidecar_path)?;
                }
                if data_path.exists() {
                    fs::remove_file(&data_path)?;
                }
            }
            report.removed_snapshots.push(id.clone());
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(n);
        }
    }
    if request.remove_incomplete {
        for (id, path) in stages {
            if !requested.contains(&id) || protected.contains(&id) {
                continue;
            }
            report.removed_incomplete.push(id);
            if !request.dry_run && path.exists() {
                if !fs::read(path.join(".omo-owner"))
                    .is_ok_and(|marker| marker == STAGING_OWNER_MARKER)
                {
                    continue;
                }
                fs::remove_dir_all(path)?;
            }
        }
    }
    if !request.dry_run
        && (!report.removed_snapshots.is_empty() || !report.removed_incomplete.is_empty())
    {
        File::open(&dir)?.sync_all()?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::canonical_request_hash;
    use omo_protocol::snapshot::{CanonicalSnapshotKey, SnapshotKind};
    use std::collections::BTreeMap;

    fn key(value: serde_json::Value) -> CanonicalSnapshotKey {
        CanonicalSnapshotKey {
            key_version: 1,
            kind: SnapshotKind::ArchiveGridHourly,
            values: BTreeMap::from([("coordinate".to_owned(), value)]),
        }
    }

    #[test]
    fn canonical_hash_normalizes_negative_zero() {
        assert_eq!(
            canonical_request_hash(&key(serde_json::json!(-0.0))).unwrap(),
            canonical_request_hash(&key(serde_json::json!(0.0))).unwrap(),
        );
    }

    #[test]
    fn canonical_hash_changes_when_semantic_key_changes() {
        assert_ne!(
            canonical_request_hash(&key(serde_json::json!(1.0))).unwrap(),
            canonical_request_hash(&key(serde_json::json!(2.0))).unwrap(),
        );
    }
}
