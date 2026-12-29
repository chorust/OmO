use omo_worker::zarr::cache::{BlockCache, BlockKey, MAX_CAPACITY_BYTES};
use sha2::Digest;
use tempfile::tempdir;

#[test]
fn zarr_fault_persistent_cache_and_version_manifest_contain_no_credentials() {
    const TOKEN_MARKER: &str = "ya29.fixture-secret-token-never-persist";
    const RAW_SUBJECT: &str = "sensitive-google-subject-1092837465";
    let principal_digest = format!("{:x}", sha2::Sha256::digest(RAW_SUBJECT.as_bytes()));
    let dir = tempdir().unwrap();
    let block_key = key(&principal_digest, "gen-42", 9, 1);
    {
        let cache = BlockCache::open_with_capacity(dir.path(), true, 8 * 1024 * 1024).unwrap();
        assert!(cache.put(&block_key, b"decoded values").unwrap());
    }
    let db_path = dir.path().join("cache").join("zarr.sqlite");
    let raw_db = std::fs::read(&db_path).unwrap();
    assert!(!contains_subslice(&raw_db, TOKEN_MARKER.as_bytes()));
    assert!(!contains_subslice(&raw_db, RAW_SUBJECT.as_bytes()));

    let manifest = omo_protocol::zarr::VersionManifest {
        manifest_id: "m".repeat(64),
        group: omo_protocol::zarr::ZarrGroup::Res0p1,
        reference_time_utc: "2026-12-22T00:00:00Z".into(),
        metrics: Vec::new(),
        objects: Vec::new(),
        checked_at_utc: "2026-12-22T00:05:00Z".into(),
    };
    let json = serde_json::to_string(&manifest).unwrap();
    assert!(!json.contains(TOKEN_MARKER));
    assert!(!json.contains(RAW_SUBJECT));
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}


fn key(principal: &str, generation: &str, metadata: u8, index: u64) -> BlockKey {
    BlockKey {
        principal_hash: principal.into(),
        bucket: "bucket".into(),
        object_key: "arrays/data.zarr/shard".into(),
        generation: generation.into(),
        metadata_digest: [metadata; 32],
        inner_indices: vec![index],
    }
}

#[test]
fn zarr_fault_reuses_identical_blocks_and_isolates_identity_dimensions() {
    let cache = BlockCache::memory_only();
    let original = key("principal-a", "generation-1", 7, 3);
    assert!(cache.put(&original, b"decoded block").unwrap());

    // A manifest can change without changing this block's stable identity.
    assert_eq!(
        cache.get(&original).unwrap().as_deref(),
        Some(&b"decoded block"[..])
    );
    assert_eq!(
        cache
            .get(&key("principal-a", "generation-2", 7, 3))
            .unwrap(),
        None
    );
    assert_eq!(
        cache
            .get(&key("principal-a", "generation-1", 8, 3))
            .unwrap(),
        None
    );
    assert_eq!(
        cache
            .get(&key("principal-b", "generation-1", 7, 3))
            .unwrap(),
        None
    );
}

#[test]
fn zarr_fault_overlapping_inner_blocks_reuse_bidirectionally_across_manifests() {
    let cache = BlockCache::memory_only();
    // Distinct manifest selections can resolve to the same physical inner-block identity.
    let from_manifest_a = key("principal", "generation", 7, 2);
    let from_manifest_b = key("principal", "generation", 7, 2);
    let block = b"decoded shared inner block";

    assert!(cache.put(&from_manifest_a, block).unwrap());
    let logical_usage = cache.used_bytes();
    assert_eq!(
        cache.get(&from_manifest_b).unwrap().as_deref(),
        Some(&block[..])
    );
    assert!(cache.put(&from_manifest_b, block).unwrap());
    assert_eq!(cache.used_bytes(), logical_usage);

    cache.clear().unwrap();
    assert!(cache.put(&from_manifest_b, block).unwrap());
    assert_eq!(
        cache.get(&from_manifest_a).unwrap().as_deref(),
        Some(&block[..])
    );
}

#[test]
fn zarr_fault_persistent_cache_survives_restart_and_evicts_corrupt_payloads() {
    let dir = tempdir().unwrap();
    let block = key("principal", "generation", 9, 0);
    {
        let cache = BlockCache::open(dir.path(), true).unwrap();
        assert!(cache.put(&block, b"persisted decoded bytes").unwrap());
        assert!(cache.disk_bytes() > 0);
    }
    {
        let cache = BlockCache::open(dir.path(), true).unwrap();
        assert_eq!(
            cache.get(&block).unwrap().as_deref(),
            Some(&b"persisted decoded bytes"[..])
        );
        let path = dir.path().join("cache/zarr.sqlite");
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute("UPDATE blocks SET payload = ?1", [b"corrupted".as_slice()])
            .unwrap();
        drop(connection);
        assert_eq!(cache.get(&block).unwrap(), None);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.get(&block).unwrap(), None);
    }
}

#[test]
fn zarr_fault_quotas_skip_oversized_entries_and_evict_to_capacity() {
    let dir = tempdir().unwrap();
    let cache = BlockCache::open_with_capacity(dir.path(), false, 180).unwrap();
    assert_eq!(cache.capacity_bytes(), 180);
    let first = key("p", "g", 1, 1);
    let second = key("p", "g", 1, 2);
    assert!(cache.put(&first, b"first payload").unwrap());
    let first_cost = cache.used_bytes();
    assert!(cache.put(&second, b"second payload").unwrap());
    assert!(cache.used_bytes() <= cache.capacity_bytes());
    assert_eq!(cache.get(&first).unwrap(), None);
    assert_eq!(
        cache.get(&second).unwrap().as_deref(),
        Some(&b"second payload"[..])
    );
    assert!(first_cost > 0);

    let too_small = BlockCache::open_with_capacity(dir.path(), false, 1).unwrap();
    assert!(!too_small.put(&first, b"x").unwrap());
    assert_eq!(too_small.used_bytes(), 0);
    assert!(MAX_CAPACITY_BYTES >= cache.capacity_bytes());
}

#[test]
fn zarr_fault_clear_invalidates_stale_epoch_writes_and_accounting_tracks_entries() {
    let cache = BlockCache::memory_only();
    let block = key("p", "g", 2, 4);
    let stale_epoch = cache.epoch();
    assert!(cache.put(&block, b"payload").unwrap());
    let logical = cache.used_bytes();
    assert!(logical > b"payload".len());
    assert_eq!(cache.disk_bytes(), 0);

    let current_epoch = cache.clear().unwrap();
    assert!(current_epoch > stale_epoch);
    assert_eq!(cache.used_bytes(), 0);
    assert!(
        !cache
            .put_at_epoch(&block, b"late result", stale_epoch)
            .unwrap()
    );
    assert_eq!(cache.get(&block).unwrap(), None);
    assert!(
        cache
            .put_at_epoch(&block, b"new result", current_epoch)
            .unwrap()
    );
    assert_eq!(
        cache.get(&block).unwrap().as_deref(),
        Some(&b"new result"[..])
    );
}
