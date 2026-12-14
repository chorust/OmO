use omo_engine::{
    snapshot::{
        canonical_request_hash, find_verified_snapshot, publish_snapshot,
        publish_snapshot_fault_injected,
    },
    test_support::{connection, new_unbootstrapped_conn},
};
use omo_protocol::{
    export::SNAPSHOT_SIDECAR_SCHEMA,
    snapshot::{
        CanonicalSnapshotKey, SnapshotColumn, SnapshotData, SnapshotKind, SnapshotLineage,
        SnapshotSidecarV1,
    },
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs};
use tempfile::tempdir;

fn key() -> CanonicalSnapshotKey {
    CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::ArchiveGridRollup,
        values: BTreeMap::from([
            ("threshold".into(), json!(-0.0)),
            ("request".into(), json!("immutable")),
        ]),
    }
}
fn sidecar() -> SnapshotSidecarV1 {
    SnapshotSidecarV1 {
        schema: SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::ArchiveGridRollup,
        canonical_request_hash: String::new(),
        created_at: "2026-01-01T00:00:00Z".into(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes: 0,
            rows: 1,
            columns: vec![SnapshotColumn {
                name: "value".into(),
                data_type: "INTEGER".into(),
            }],
        },
        time_coverage: None,
        catalog: None,
        spatial_scope: None,
        sources: None,
        scan_metrics: None,
        lineage: SnapshotLineage::default(),
        parameters: BTreeMap::new(),
        diagnostics: vec![],
        engine: None,
        attribution: vec!["test".into()],
    }
}
fn parquet(
    conn: &omo_engine::conn::BootstrappedConn,
    dir: &std::path::Path,
    n: i32,
) -> std::path::PathBuf {
    let path = dir.join(format!("{n}.parquet"));
    connection(conn)
        .unwrap()
        .execute_batch(&format!(
            "COPY (SELECT {n}::INTEGER value) TO '{}' (FORMAT PARQUET)",
            path.display()
        ))
        .unwrap();
    path
}

#[test]
fn publication_refresh_keeps_earlier_revision_after_interrupted_commit_steps() {
    let dir = tempdir().unwrap();
    let conn = new_unbootstrapped_conn().unwrap();
    let request = key();
    let hash = canonical_request_hash(&request).unwrap();
    let first_data = parquet(&conn, dir.path(), 1);
    let first = publish_snapshot(&conn, dir.path(), &request, sidecar(), &first_data).unwrap();
    assert_eq!(first.revision, 1);
    let inspected_first =
        omo_engine::snapshot::inspect_snapshot(dir.path(), &first.snapshot_id).unwrap();
    let engine_meta = inspected_first
        .engine
        .as_ref()
        .expect("published sidecar must populate engine metadata");
    assert!(
        engine_meta
            .get("duckdb_version")
            .and_then(|v| v.as_str())
            .is_some()
    );
    assert!(
        engine_meta
            .get("duckomo_version")
            .and_then(|v| v.as_str())
            .is_some()
    );
    assert!(
        engine_meta
            .get("channel")
            .and_then(|v| v.as_str())
            .is_some()
    );
    assert!(
        engine_meta
            .get("artifact_sha256")
            .and_then(|v| v.as_str())
            .is_some()
    );
    assert_eq!(
        omo_engine::snapshot::find_cache_candidate(dir.path(), &hash).unwrap(),
        Some(first.snapshot_id.clone())
    );
    for step in [
        omo_engine::export::ExportStep::OldSidecarMoved,
        omo_engine::export::ExportStep::DataMoved,
        omo_engine::export::ExportStep::SidecarMoved,
    ] {
        let next_data = parquet(&conn, dir.path(), 2);
        let result = publish_snapshot_fault_injected(
            &conn,
            dir.path(),
            &request,
            sidecar(),
            &next_data,
            |current| {
                if current == step {
                    Err(std::io::Error::other("simulated interruption"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_err());
        let previous =
            omo_engine::snapshot::inspect_snapshot(dir.path(), &first.snapshot_id).unwrap();
        assert_eq!(previous.revision, 1);
        let bytes = fs::read(omo_engine::snapshot::parquet_path(
            dir.path(),
            &first.snapshot_id,
        ))
        .unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), previous.data.sha256);
        let _ = fs::remove_file(next_data);
    }
    let second_data = parquet(&conn, dir.path(), 3);
    let second = publish_snapshot(&conn, dir.path(), &request, sidecar(), &second_data).unwrap();
    assert!(second.revision > 1);
    assert_ne!(first.snapshot_id, second.snapshot_id);
    assert_eq!(
        find_verified_snapshot(dir.path(), &hash)
            .unwrap()
            .unwrap()
            .snapshot_id,
        second.snapshot_id
    );
    assert_eq!(
        omo_engine::snapshot::find_cache_candidate(dir.path(), &hash).unwrap(),
        Some(second.snapshot_id.clone())
    );
    assert_eq!(
        omo_engine::snapshot::inspect_snapshot(dir.path(), &first.snapshot_id)
            .unwrap()
            .revision,
        1
    );
}
