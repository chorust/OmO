use omo_engine::snapshot::{
    SnapshotStoreLock, canonical_request_hash, find_verified_snapshot, gc_snapshots,
    inspect_snapshot, list_snapshots, verify_snapshots,
};
use omo_protocol::{
    export::SNAPSHOT_SIDECAR_SCHEMA,
    snapshot::{
        CanonicalSnapshotKey, SnapshotColumn, SnapshotData, SnapshotGcRequest, SnapshotKind,
        SnapshotLineage, SnapshotParent, SnapshotSidecarV1,
    },
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};
use tempfile::tempdir;

fn key(name: &str) -> CanonicalSnapshotKey {
    CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::ArchiveGridRollup,
        values: BTreeMap::from([("name".into(), serde_json::json!(name))]),
    }
}
fn sidecar(
    id: &str,
    hash: &str,
    revision: u64,
    bytes: &[u8],
    parents: Vec<SnapshotParent>,
) -> SnapshotSidecarV1 {
    SnapshotSidecarV1 {
        schema: SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: id.into(),
        revision,
        snapshot_kind: SnapshotKind::ArchiveGridRollup,
        canonical_request_hash: hash.into(),
        created_at: "2026-12-11T00:00:00Z".into(),
        data: SnapshotData {
            file: format!("{id}.parquet"),
            format: "PARQUET".into(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            bytes: bytes.len() as u64,
            rows: 1,
            columns: vec![SnapshotColumn {
                name: "value".into(),
                data_type: "DOUBLE".into(),
            }],
        },
        time_coverage: None,
        catalog: None,
        spatial_scope: None,
        sources: None,
        scan_metrics: None,
        lineage: SnapshotLineage {
            parent_snapshots: parents,
            ..Default::default()
        },
        parameters: BTreeMap::new(),
        diagnostics: vec![],
        engine: None,
        attribution: vec!["test".into()],
    }
}
fn seed(
    root: &Path,
    id: &str,
    hash: &str,
    revision: u64,
    bytes: &[u8],
    parents: Vec<SnapshotParent>,
) {
    let dir = root.join("snapshots");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{id}.parquet")), bytes).unwrap();
    fs::write(
        dir.join(format!("{id}.parquet.omo.json")),
        serde_json::to_vec(&sidecar(id, hash, revision, bytes, parents)).unwrap(),
    )
    .unwrap();
}
#[test]
fn canonical_key_hash_normalizes_zero_and_ignores_operational_controls() {
    let mut a = key("canonical");
    a.values.insert("ratio".into(), serde_json::json!(-0.0));
    a.values
        .insert("budget".into(), serde_json::json!({"max_objects":1}));
    a.values
        .insert("force_refresh".into(), serde_json::json!(true));
    let mut b = key("canonical");
    b.values.insert("ratio".into(), serde_json::json!(0.0));
    b.values
        .insert("read_budget".into(), serde_json::json!({"max_objects":99}));
    b.values.insert("refresh".into(), serde_json::json!(false));
    assert_eq!(
        canonical_request_hash(&a).unwrap(),
        canonical_request_hash(&b).unwrap()
    );
}

#[test]
fn verified_revision_selection_uses_highest_revision_and_checks_digest() {
    let root = tempdir().unwrap();
    let hash = canonical_request_hash(&key("same")).unwrap();
    seed(root.path(), "snap-a", &hash, 1, b"one", vec![]);
    seed(root.path(), "snap-b", &hash, 2, b"two", vec![]);
    assert_eq!(
        find_verified_snapshot(root.path(), &hash)
            .unwrap()
            .unwrap()
            .snapshot_id,
        "snap-b"
    );
    fs::write(root.path().join("snapshots/snap-b.parquet"), b"tampered").unwrap();
    assert!(find_verified_snapshot(root.path(), &hash).is_err());
}
#[test]
fn request_lock_serializes_identical_snapshot_work() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempdir().unwrap();
    let hash = canonical_request_hash(&key("lock")).unwrap();
    let lock = omo_engine::snapshot::SnapshotRequestLock::acquire(root.path(), &hash).unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (acquired_tx, acquired_rx) = mpsc::channel();
    let path = root.path().to_path_buf();
    let thread_hash = hash.clone();
    let join = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let _guard =
            omo_engine::snapshot::SnapshotRequestLock::acquire(&path, &thread_hash).unwrap();
        acquired_tx.send(()).unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(acquired_rx.recv_timeout(Duration::from_millis(25)).is_err());
    drop(lock);
    acquired_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    join.join().unwrap();
}

#[test]
fn malformed_sidecar_is_rejected_by_inspection() {
    let root = tempdir().unwrap();
    let dir = root.path().join("snapshots");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("snap-bad.parquet.omo.json"), b"not-json").unwrap();
    assert!(inspect_snapshot(root.path(), "snap-bad").is_err());
}

#[test]
fn inspect_verify_and_list_report_committed_local_artifacts() {
    let root = tempdir().unwrap();
    let hash = canonical_request_hash(&key("listed")).unwrap();
    seed(root.path(), "snap-listed", &hash, 1, b"data", vec![]);
    assert_eq!(
        inspect_snapshot(root.path(), "snap-listed")
            .unwrap()
            .revision,
        1
    );
    assert_eq!(list_snapshots(root.path()).unwrap().len(), 1);
    let result = verify_snapshots(root.path(), None).unwrap();
    assert_eq!(result[0].status, "ok");
}
#[test]
fn startup_recovery_and_gc_touch_only_owned_staging_directories() {
    let root = tempdir().unwrap();
    let hash = canonical_request_hash(&key("staged")).unwrap();
    let id = format!("snap-{hash}-testuuid");
    let dir = root.path().join("snapshots");
    fs::create_dir_all(&dir).unwrap();
    let stage = dir.join(format!(".{id}.parquet.omo-tmp-test"));
    fs::create_dir_all(&stage).unwrap();
    fs::write(
        stage.join(".omo-owner"),
        omo_protocol::export::STAGING_OWNER_MARKER,
    )
    .unwrap();
    fs::write(stage.join("not-owned"), b"user data").unwrap();
    let foreign = dir.join(".foreign.parquet.omo-tmp-test");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("not-owned"), b"keep").unwrap();
    let dry = SnapshotGcRequest {
        snapshot_ids: Some(vec![id.clone()]),
        remove_incomplete: true,
        dry_run: true,
    };
    let preview = gc_snapshots(root.path(), &dry).unwrap();
    assert_eq!(preview.removed_incomplete, vec![id.clone()]);
    assert!(stage.exists());
    let remove = SnapshotGcRequest {
        snapshot_ids: Some(vec![id.clone()]),
        remove_incomplete: true,
        dry_run: false,
    };
    let report = gc_snapshots(root.path(), &remove).unwrap();
    assert_eq!(report.removed_incomplete, vec![id.clone()]);
    assert!(!stage.exists());
    assert!(foreign.exists());
    let startup_stage = dir.join(format!(".{id}.parquet.omo-tmp-startup"));
    fs::create_dir_all(&startup_stage).unwrap();
    fs::write(
        startup_stage.join(".omo-owner"),
        omo_protocol::export::STAGING_OWNER_MARKER,
    )
    .unwrap();
    drop(SnapshotStoreLock::acquire(root.path()).unwrap());
    assert!(startup_stage.exists());
    let startup_preview = gc_snapshots(
        root.path(),
        &SnapshotGcRequest {
            snapshot_ids: None,
            remove_incomplete: true,
            dry_run: true,
        },
    )
    .unwrap();
    assert_eq!(startup_preview.removed_incomplete, vec![id.clone()]);
    assert!(startup_stage.exists());
    let startup_cleanup = gc_snapshots(
        root.path(),
        &SnapshotGcRequest {
            snapshot_ids: None,
            remove_incomplete: true,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(startup_cleanup.removed_incomplete, vec![id]);
    assert!(!startup_stage.exists());
    assert!(foreign.exists());
}

#[test]
fn lineage_prevents_parent_gc_and_dry_run_is_read_only() {
    let root = tempdir().unwrap();
    let parent_hash = canonical_request_hash(&key("parent")).unwrap();
    let child_hash = canonical_request_hash(&key("child")).unwrap();
    seed(
        root.path(),
        "snap-parent",
        &parent_hash,
        1,
        b"parent",
        vec![],
    );
    let parent = SnapshotParent {
        snapshot_id: "snap-parent".into(),
        parquet_sha256: format!("{:x}", Sha256::digest(b"parent")),
        canonical_request_hash: parent_hash,
    };
    seed(
        root.path(),
        "snap-child",
        &child_hash,
        1,
        b"child",
        vec![parent],
    );
    let request = SnapshotGcRequest {
        snapshot_ids: Some(vec!["snap-parent".into()]),
        remove_incomplete: false,
        dry_run: false,
    };
    let removed = gc_snapshots(root.path(), &request).unwrap();
    assert!(removed.removed_snapshots.is_empty());
    assert!(root.path().join("snapshots/snap-parent.parquet").exists());
    let dry = SnapshotGcRequest {
        snapshot_ids: Some(vec!["snap-child".into()]),
        remove_incomplete: false,
        dry_run: true,
    };
    let would_remove = gc_snapshots(root.path(), &dry).unwrap();
    assert_eq!(would_remove.removed_snapshots, vec!["snap-child"]);
    assert!(root.path().join("snapshots/snap-child.parquet").exists());
}
