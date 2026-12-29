//! Version-pinned partial Zarr reads with bounded decode working memory.
use super::{
    auth::AccessContext,
    cache::{BlockCache, BlockKey, IndexKey},
    store::{ByteRange, ObjectMetadata, RangeStore, StoreError},
};
use omo_protocol::zarr::ObjectVersion;
use sha2::{Digest, Sha256};
use std::{
    any::TypeId,
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};
use zarrs::array::{
    Array, ArrayMetadata, ArrayShardedExt, ArraySubset, BytesRepresentation,
    BytesToBytesCodecTraits, CodecOptions, codec::ZstdCodec,
};
use zarrs::storage::{Bytes, StorageError, StoreKey, WritableStorageTraits, store::MemoryStore};

pub const MAX_WORKING_SET_BYTES: usize = 256 * 1024 * 1024;
const MAX_RANGE_BYTES: u64 = 4 * 1024 * 1024;
const ROOT_PREFIX: &str = "zarr/predictions.zarr/";
const BUCKET: &str = "weathernext_3_0_0_statistics";

fn merge_ranges_enabled() -> bool {
    !matches!(std::env::var("OMOBENCH_ZARR_MERGE_RANGES").as_deref(), Ok("0"))
}

fn merged_ranges(requested: &[ByteRange], coalesce: bool) -> Vec<(ByteRange, Vec<usize>)> {
    let mut order = (0..requested.len()).collect::<Vec<_>>();
    order.sort_unstable_by_key(|&index| (requested[index].start, requested[index].end_exclusive));
    let mut merged = Vec::<(ByteRange, Vec<usize>)>::new();
    for index in order {
        let range = requested[index];
        if coalesce {
            if let Some((previous, members)) = merged.last_mut() {
                let end = previous.end_exclusive.max(range.end_exclusive);
                if range.start <= previous.end_exclusive && end - previous.start <= MAX_RANGE_BYTES {
                    previous.end_exclusive = end;
                    members.push(index);
                    continue;
                }
            }
        }
        merged.push((range, vec![index]));
    }
    merged
}

#[derive(Clone, Debug, PartialEq)]
pub enum Sample {
    Value(f64),
    Missing,
    InvalidNaN,
    InvalidInfinity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadStats {
    pub object_version: ObjectVersion,
    pub index_bytes: u64,
    pub payload_bytes: u64,
    /// Bytes fetched only because adjacent requested ranges were coalesced.
    pub extra_bytes: u64,
    /// Bytes received before an HTTP range transfer or response validation failed.
    pub failed_bytes: u64,
    pub range_requests: u64,
    /// 1 when this inner block was served from cache without a range fetch, else 0.
    pub reused_blocks: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    #[error("invalid array metadata or selection")]
    InvalidMetadata,
    #[error("requested decode exceeds the 256 MiB working-set limit")]
    BudgetExceeded,
    #[error("object version changed")]
    SourceChanged,
    #[error("corrupt range or encoded data")]
    CorruptRange,
    #[error("array decode failed")]
    Decode,
    #[error("storage error")]
    Store(#[from] StoreError),
}

#[derive(Clone, Debug)]
pub struct Selection {
    /// Ordered dimension names from the array metadata.
    pub dimensions: Vec<String>,
    /// Full declared array shape.
    pub shape: Vec<u64>,
    /// One selected coordinate index for every named dimension.
    pub indices: Vec<(String, u64)>,
    /// Actual sharding subchunk shape, not the full shard shape.
    pub inner_shape: Vec<u64>,
}

#[derive(Default)]
struct Counters {
    index: AtomicU64,
    payload: AtomicU64,
    extra: AtomicU64,
    failed: AtomicU64,
    requests: AtomicU64,
}

/// A single Zarr storage key is bound to exactly one immutable GCS object version.
/// Bounded, generation-pinned cache of Zarr shard-index tail ranges.
///
/// Spec SC-003 forbids re-downloading already-held locator indexes. Each entry is keyed by
/// object generation, key and exact byte range, verified on fetch before insertion, and
/// deduplicated per key with a per-key lock so concurrent inner-chunk reads of the same
/// shard fetch its index at most once.
pub struct ShardIndexCache {
    budget_bytes: usize,
    hits: AtomicU64,
    inner: Mutex<ShardIndexInner>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

#[derive(Default)]
struct ShardIndexInner {
    entries: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl Default for ShardIndexCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardIndexCache {
    pub const MAX_BYTES: usize = 64 * 1024 * 1024;

    pub fn new() -> Self {
        Self {
            budget_bytes: Self::MAX_BYTES,
            hits: AtomicU64::new(0),
            inner: Mutex::new(ShardIndexInner::default()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.entries.clear();
        inner.order.clear();
        inner.bytes = 0;
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn get_or_fetch(
        &self,
        key: &str,
        fetch: impl FnOnce() -> Result<Vec<u8>, StoreError>,
    ) -> Result<(Arc<Vec<u8>>, bool), StoreError> {
        if let Some(hit) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .cloned()
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok((hit, true));
        }
        let key_lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = key_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .cloned()
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok((hit, true));
        }
        let value = Arc::new(fetch()?);
        let len = value.len();
        if len <= self.budget_bytes {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inner.entries.contains_key(key) {
                inner.entries.insert(key.to_owned(), Arc::clone(&value));
                inner.order.push_back(key.to_owned());
                inner.bytes = inner.bytes.saturating_add(len);
                while inner.bytes > self.budget_bytes {
                    let Some(oldest) = inner.order.pop_front() else {
                        break;
                    };
                    if let Some(removed) = inner.entries.remove(&oldest) {
                        inner.bytes = inner.bytes.saturating_sub(removed.len());
                    }
                }
            }
        }
        Ok((value, false))
    }
}

struct PersistentIndexBackend {
    cache: Arc<BlockCache>,
    access: AccessContext,
    principal_hash: String,
    metadata_digest: [u8; 32],
    offline_fallback: bool,
}

struct PinnedStorage<S> {
    store: Arc<S>,
    object: ObjectMetadata,
    expected: ObjectVersion,
    expected_store_key: String,
    counters: Arc<Counters>,
    failure: Arc<Mutex<Option<StoreError>>>,
    index_cache: Option<Arc<ShardIndexCache>>,
    persistent_index: Option<PersistentIndexBackend>,
    fetched_indexes: Arc<Mutex<Vec<(ByteRange, Vec<u8>)>>>,
    fetched_payloads: Arc<Mutex<Vec<(ByteRange, Vec<u8>)>>>,
}

impl<S: RangeStore> PinnedStorage<S> {
    fn fetch_checked_range(
        &self,
        range: ByteRange,
    ) -> Result<super::store::RangeResponse, StoreError> {
        if self
            .persistent_index
            .as_ref()
            .is_some_and(|backend| backend.offline_fallback)
        {
            return Err(StoreError::OfflineUnavailable);
        }
        let response = self.store.read_range(&self.object, range)?;
        if self.object.version != self.expected {
            return Err(StoreError::PreconditionFailed);
        }
        if response.range != range
            || response.bytes.len() as u64 != range.end_exclusive - range.start
            || response.crc32c != self.object.crc32c
        {
            return Err(StoreError::InvalidResponse);
        }
        Ok(response)
    }

    fn load_persistent_index(&self, range: ByteRange) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(backend) = &self.persistent_index else {
            return Ok(None);
        };
        if !backend.access.permits_data_access() || backend.access.is_expired(SystemTime::now()) {
            return Err(StoreError::UnverifiedIdentity);
        }
        let key = IndexKey {
            principal_hash: backend.principal_hash.clone(),
            bucket: self.expected.bucket.clone(),
            object_key: self.expected.key.clone(),
            generation: self.expected.generation.clone(),
            metadata_digest: backend.metadata_digest,
            range_start: range.start,
            range_end: range.end_exclusive,
        };
        let hit = backend.cache.get_index(&key).ok().flatten();
        if !backend.access.permits_data_access() || backend.access.is_expired(SystemTime::now()) {
            return Err(StoreError::UnverifiedIdentity);
        }
        Ok(hit)
    }
}

impl<S> PinnedStorage<S> {
    fn remember_failure(&self, error: StoreError) {
        let mut failure = self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if failure.is_none() {
            *failure = Some(error);
        }
    }
}

impl<S: RangeStore> zarrs::storage::ReadableStorageTraits for PinnedStorage<S> {
    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        ranges: zarrs::storage::byte_range::ByteRangeIterator<'a>,
    ) -> Result<zarrs::storage::MaybeBytesIterator<'a>, StorageError> {
        if key.as_str() != self.expected_store_key {
            self.remember_failure(StoreError::InvalidVersion);
            return Err(StorageError::from(
                "array chunk key did not match pinned object",
            ));
        }

        let requested = ranges
            .map(|range| ByteRange {
                start: range.start(self.expected.size),
                end_exclusive: range.end(self.expected.size),
            })
            .collect::<Vec<_>>();
        if requested.iter().any(|range| {
            range.start >= range.end_exclusive
                || range.end_exclusive > self.expected.size
                || range.end_exclusive - range.start > MAX_RANGE_BYTES
        }) {
            self.remember_failure(StoreError::InvalidRange);
            return Err(StorageError::from("invalid bounded Zarr range"));
        }
        let merged = merged_ranges(&requested, merge_ranges_enabled());
        let requested_bytes = merged.iter().try_fold(0u64, |total, (range, _)| {
            total.checked_add(range.end_exclusive - range.start)
        });
        if requested_bytes.is_none_or(|total| total > MAX_WORKING_SET_BYTES as u64) {
            self.remember_failure(StoreError::InvalidRange);
            return Err(StorageError::from("Zarr range working set exceeded"));
        }

        let mut output = (0..requested.len()).map(|_| None).collect::<Vec<_>>();
        let mut bytes_held = 0u64;
        for (range, members) in merged {
            bytes_held = match bytes_held.checked_add(range.end_exclusive - range.start) {
                Some(total) if total <= MAX_WORKING_SET_BYTES as u64 => total,
                _ => {
                    self.remember_failure(StoreError::InvalidRange);
                    return Err(StorageError::from("Zarr range working set exceeded"));
                }
            };
            // Shard indexes live at the tail of the shard object (`end == size`). Check L1
            // memory cache, then L2 persistent SQLite index cache, before hitting remote storage.
            // Persistent insertion happens only after `zarrs` validates and decodes the chunk.
            let is_index_tail = range.end_exclusive == self.expected.size;
            let mut cache_hit = false;
            let segment_bytes = if is_index_tail {
                let principal_scope = self
                    .persistent_index
                    .as_ref()
                    .map(|backend| backend.principal_hash.as_str())
                    .unwrap_or("");
                let cache_key = format!(
                    "{principal_scope}\n{}\n{}\n{}-{}",
                    self.expected.generation, self.expected.key, range.start, range.end_exclusive
                );
                let fetch_index = || -> Result<(Vec<u8>, bool), StoreError> {
                    if let Some(persisted) = self.load_persistent_index(range)? {
                        return Ok((persisted, true));
                    }
                    let response = self.fetch_checked_range(range)?;
                    self.fetched_indexes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((range, response.bytes.clone()));
                    Ok((response.bytes, false))
                };
                if let Some(cache) = self.index_cache.as_ref() {
                    let persisted_hit = std::cell::Cell::new(false);
                    match cache.get_or_fetch(&cache_key, || {
                        let (bytes, from_disk) = fetch_index()?;
                        persisted_hit.set(from_disk);
                        Ok(bytes)
                    }) {
                        Ok((bytes, l1_hit)) => {
                            cache_hit = l1_hit || persisted_hit.get();
                            bytes
                        }
                        Err(error) => {
                            self.counters
                                .failed
                                .fetch_add(error.failed_transfer_bytes(), Ordering::Relaxed);
                            self.remember_failure(error);
                            return Err(StorageError::from("version-pinned range failed"));
                        }
                    }
                } else {
                    match fetch_index() {
                        Ok((bytes, from_disk)) => {
                            cache_hit = from_disk;
                            Arc::new(bytes)
                        }
                        Err(error) => {
                            self.counters
                                .failed
                                .fetch_add(error.failed_transfer_bytes(), Ordering::Relaxed);
                            self.remember_failure(error);
                            return Err(StorageError::from("version-pinned range failed"));
                        }
                    }
                }
            } else {
                match self.fetch_checked_range(range) {
                    Ok(response) => Arc::new(response.bytes),
                    Err(error) => {
                        self.counters
                            .failed
                            .fetch_add(error.failed_transfer_bytes(), Ordering::Relaxed);
                        self.remember_failure(error);
                        return Err(StorageError::from("version-pinned range failed"));
                    }
                }
            };

            let byte_count = segment_bytes.len() as u64;
            let response_bytes = Bytes::from(segment_bytes.as_ref().clone());
            let mut covered = Vec::with_capacity(members.len());
            for index in members {
                let member = requested[index];
                let start = (member.start - range.start) as usize;
                let end = (member.end_exclusive - range.start) as usize;
                covered.push((
                    member.start,
                    member.end_exclusive,
                    member.end_exclusive == self.expected.size,
                ));
                let slice = response_bytes.slice(start..end);
                if member.end_exclusive < self.expected.size {
                    self.fetched_payloads
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((member, slice.to_vec()));
                }
                output[index] = Some(Ok(slice));
            }
            if !cache_hit {
                covered.sort_unstable_by_key(|&(start, end, _)| (start, end));
                let mut unique_end = range.start;
                let mut useful = 0u64;
                let mut index_bytes = 0u64;
                let mut payload_bytes = 0u64;
                for (start, end, index_range) in covered {
                    let start = start.max(unique_end);
                    if start < end {
                        let bytes = end - start;
                        useful += bytes;
                        if index_range {
                            index_bytes += bytes;
                        } else {
                            payload_bytes += bytes;
                        }
                        unique_end = end;
                    }
                }
                let extra = byte_count.saturating_sub(useful);
                self.counters
                    .index
                    .fetch_add(index_bytes, Ordering::Relaxed);
                self.counters
                    .payload
                    .fetch_add(payload_bytes.saturating_add(extra), Ordering::Relaxed);
                self.counters.extra.fetch_add(extra, Ordering::Relaxed);
                self.counters.requests.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(Some(Box::new(output.into_iter().map(|item| {
            item.unwrap_or_else(|| Err(StorageError::from("missing merged range result")))
        }))))
    }

    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        if key.as_str() != self.expected_store_key {
            self.remember_failure(StoreError::InvalidVersion);
            return Err(StorageError::from(
                "array chunk key did not match pinned object",
            ));
        }
        Ok(Some(self.expected.size))
    }

    fn supports_get_partial(&self) -> bool {
        true
    }
}

struct ReaderCache {
    cache: Arc<BlockCache>,
    access: AccessContext,
}

pub struct Reader<S> {
    store: Arc<S>,
    cache: Option<ReaderCache>,
    offline_fallback: std::sync::atomic::AtomicBool,
    verified_objects: std::sync::Mutex<std::collections::BTreeMap<String, omo_protocol::zarr::ObjectVersion>>,
    shard_index_cache: Option<Arc<ShardIndexCache>>,
}

/// Runs `f(index)` for `0..len` with at most `workers` scoped threads. Results are placed
/// in input-index order (`None` for slots not started after an error or external stop).
/// Any `Err` result sets `stop` so workers do not pull further work items.
pub fn run_parallel_bounded<R, E, F>(
    len: usize,
    workers: usize,
    stop: &std::sync::atomic::AtomicBool,
    f: F,
) -> Vec<Option<Result<R, E>>>
where
    R: Send,
    E: Send,
    F: Fn(usize) -> Result<R, E> + Sync,
{
    let slots: Vec<Mutex<Option<Result<R, E>>>> =
        (0..len).map(|_| Mutex::new(None)).collect();
    if len == 0 {
        return Vec::new();
    }
    if workers <= 1 || len == 1 {
        let mut out = Vec::with_capacity(len);
        for index in 0..len {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                out.push(None);
                continue;
            }
            let result = f(index);
            if result.is_err() {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            out.push(Some(result));
        }
        return out;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(len) {
            let slots = &slots;
            let next = &next;
            let f = &f;
            scope.spawn(move || loop {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if index >= len || stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let result = f(index);
                if result.is_err() {
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                *slots[index]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .collect()
}

impl<S: RangeStore + 'static> Reader<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            cache: None,
            offline_fallback: std::sync::atomic::AtomicBool::new(false),
            verified_objects: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            shard_index_cache: None,
        }
    }

    /// Enables the decoded-block cache for this request. The supplied access context must
    /// have been established by `auth::authenticate`; it is shared with revocation checks.
    pub fn with_cache(store: Arc<S>, cache: Arc<BlockCache>, access: &AccessContext) -> Self {
        access.bind_cache(&cache);
        Self {
            store,
            cache: Some(ReaderCache {
                cache,
                access: access.clone(),
            }),
            offline_fallback: std::sync::atomic::AtomicBool::new(false),
            verified_objects: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            shard_index_cache: None,
        }
    }

    /// Records object versions already verified online during this query (for example by
    /// the run evidence step) so block-cache hits do not re-fetch identical object metadata.
    /// GCS generations are immutable; range reads remain pinned with `ifGenerationMatch`.
    pub fn record_verified_objects(
        &self,
        versions: impl IntoIterator<Item = omo_protocol::zarr::ObjectVersion>,
    ) {
        let mut verified = self
            .verified_objects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for version in versions {
            verified.insert(version.key.clone(), version);
        }
    }

    /// Enables bounded shard-index reuse for this reader (shared across the session).
    pub fn with_shard_index_cache(mut self, cache: Arc<ShardIndexCache>) -> Self {
        self.shard_index_cache = Some(cache);
        self
    }

    fn cache_object(
        &self,
        object: &ObjectMetadata,
        expected: &ObjectVersion,
    ) -> Result<ObjectMetadata, ReaderError> {
        let Some(cache) = &self.cache else {
            return Ok(object.clone());
        };
        let now = SystemTime::now();
        if !cache.access.permits_data_access()
            || cache.access.is_expired(now)
            || cache.access.principal_hash.is_none()
        {
            return Err(ReaderError::Store(StoreError::UnverifiedIdentity));
        }
        if &object.version != expected {
            return Err(ReaderError::SourceChanged);
        }
        let relative_key = expected
            .key
            .strip_prefix(ROOT_PREFIX)
            .filter(|key| !key.is_empty())
            .ok_or(ReaderError::InvalidMetadata)?;
        if self
            .offline_fallback
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return if cache.access.permits_offline_cache(now) {
                Ok(object.clone())
            } else {
                Err(ReaderError::Store(StoreError::OfflineUnavailable))
            };
        }
        if self
            .verified_objects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&expected.key)
            == Some(expected)
        {
            return Ok(object.clone());
        }
        match self.store.object_metadata(relative_key) {
            Ok(verified) => {
                if &verified.version != expected {
                    return Err(ReaderError::SourceChanged);
                }
                if verified.crc32c != object.crc32c {
                    return Err(ReaderError::CorruptRange);
                }
                self.verified_objects
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(verified.version.key.clone(), verified.version.clone());
                Ok(verified)
            }
            Err(StoreError::NetworkUnreachable | StoreError::RequestFailed) => {
                if cache.access.permits_offline_cache(now) {
                    self.offline_fallback
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    Ok(object.clone())
                } else {
                    Err(ReaderError::Store(StoreError::OfflineUnavailable))
                }
            }
            Err(error) => Err(ReaderError::Store(error)),
        }
    }

    fn metadata_digest(
        &self,
        metadata: &ArrayMetadata,
        path: &str,
    ) -> Result<Option<[u8; 32]>, ReaderError> {
        if self.cache.is_none() {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(metadata).map_err(|_| ReaderError::InvalidMetadata)?;
        let mut digest = Sha256::new();
        digest.update(b"omo-zarr-compressed-block-v2\0");
        digest.update(path.as_bytes());
        digest.update([0]);
        digest.update(bytes);
        Ok(Some(digest.finalize().into()))
    }

    fn cache_key(
        &self,
        metadata_digest: Option<[u8; 32]>,
        object: &ObjectVersion,
        inner_indices: Vec<u64>,
    ) -> Result<Option<BlockKey>, ReaderError> {
        let Some(metadata_digest) = metadata_digest else {
            return Ok(None);
        };
        let Some(cache) = &self.cache else {
            return Ok(None);
        };
        let principal_hash = cache
            .access
            .principal_hash
            .as_ref()
            .filter(|_| cache.access.permits_data_access())
            .ok_or(ReaderError::Store(StoreError::UnverifiedIdentity))?;
        Ok(Some(BlockKey {
            principal_hash: principal_hash.clone(),
            bucket: object.bucket.clone(),
            object_key: object.key.clone(),
            generation: object.generation.clone(),
            metadata_digest,
            inner_indices,
        }))
    }

    fn get_cached_block(
        &self,
        key: &BlockKey,
        metadata: &ArrayMetadata,
        inner_shape: &[u64],
        extent: &[u64],
        expected_len: usize,
    ) -> Result<Option<Vec<Sample>>, ReaderError> {
        let Some(cache) = &self.cache else {
            return Ok(None);
        };
        if !cache.access.permits_data_access() || cache.access.is_expired(SystemTime::now()) {
            return Err(ReaderError::Store(StoreError::UnverifiedIdentity));
        }
        let Ok(Some(bytes)) = cache.cache.get(key) else {
            return Ok(None);
        };
        if !cache.access.permits_data_access() || cache.access.is_expired(SystemTime::now()) {
            return Err(ReaderError::Store(StoreError::UnverifiedIdentity));
        }
        Ok(decode_cached_inner_block(&bytes, metadata, inner_shape, extent, expected_len))
    }

    fn put_cached_block(&self, key: &BlockKey, payload: &[u8], epoch: u64) -> bool {
        if let Some(cache) = &self.cache
            && cache.access.permits_data_access()
            && !cache.access.is_expired(SystemTime::now())
        {
            return cache.cache.put_at_epoch(key, payload, epoch).unwrap_or(false);
        }
        false
    }

    fn put_cached_indexes(
        &self,
        metadata_digest: Option<[u8; 32]>,
        object: &ObjectVersion,
        indexes: &[(ByteRange, Vec<u8>)],
        epoch: u64,
    ) {
        let (Some(cache), Some(metadata_digest)) = (&self.cache, metadata_digest) else {
            return;
        };
        if !cache.access.permits_data_access() || cache.access.is_expired(SystemTime::now()) {
            return;
        }
        let Some(principal_hash) = cache.access.principal_hash.as_ref() else {
            return;
        };
        for (range, bytes) in indexes {
            let key = IndexKey {
                principal_hash: principal_hash.clone(),
                bucket: object.bucket.clone(),
                object_key: object.key.clone(),
                generation: object.generation.clone(),
                metadata_digest,
                range_start: range.start,
                range_end: range.end_exclusive,
            };
            let _ = cache.cache.put_index_at_epoch(&key, bytes, epoch);
        }
    }

    fn cached_epoch(&self) -> Option<u64> {
        self.cache.as_ref().map(|cache| cache.cache.epoch())
    }

    pub fn validate(selection: &Selection) -> Result<(), ReaderError> {
        let dimensions = selection.shape.len();
        if dimensions == 0
            || dimensions != selection.dimensions.len()
            || dimensions != selection.indices.len()
            || dimensions != selection.inner_shape.len()
            || selection.dimensions.iter().collect::<HashSet<_>>().len() != dimensions
            || selection.shape.contains(&0)
            || selection.inner_shape.contains(&0)
        {
            return Err(ReaderError::InvalidMetadata);
        }

        let mut seen = HashSet::with_capacity(dimensions);
        for (name, index) in &selection.indices {
            if !seen.insert(name) {
                return Err(ReaderError::InvalidMetadata);
            }
            let axis = selection
                .dimensions
                .iter()
                .position(|dimension| dimension == name)
                .ok_or(ReaderError::InvalidMetadata)?;
            if *index >= selection.shape[axis] {
                return Err(ReaderError::InvalidMetadata);
            }
        }

        let bytes = selection
            .inner_shape
            .iter()
            .try_fold(std::mem::size_of::<f64>(), |bytes, &extent| {
                bytes.checked_mul(usize::try_from(extent).ok()?)
            })
            .ok_or(ReaderError::BudgetExceeded)?;
        if bytes > MAX_WORKING_SET_BYTES {
            return Err(ReaderError::BudgetExceeded);
        }
        Ok(())
    }

    fn prepare_sharded_array(
        &self,
        metadata: &ArrayMetadata,
        selection: &Selection,
        path: &str,
        object: &ObjectMetadata,
        expected: &ObjectVersion,
        shard_indices: &[u64],
    ) -> Result<PreparedShardedArray<S>, ReaderError> {
        Self::validate(selection)?;
        if &object.version != expected || expected.size == 0 || expected.bucket != BUCKET {
            return Err(ReaderError::SourceChanged);
        }
        expected
            .validate()
            .map_err(|_| ReaderError::InvalidMetadata)?;
        let object = self.cache_object(object, expected)?;
        let metadata_digest = self.metadata_digest(metadata, path)?;
        let expected_store_key = expected
            .key
            .strip_prefix(ROOT_PREFIX)
            .filter(|key| !key.is_empty())
            .ok_or(ReaderError::InvalidMetadata)?
            .to_owned();
        let counters = Arc::new(Counters::default());
        let failure = Arc::new(Mutex::new(None));
        let fetched_indexes = Arc::new(Mutex::new(Vec::new()));
        let fetched_payloads = Arc::new(Mutex::new(Vec::new()));
        let persistent_index = match (&self.cache, metadata_digest) {
            (Some(cache), Some(digest)) => {
                let principal_hash = cache
                    .access
                    .principal_hash
                    .clone()
                    .filter(|_| cache.access.permits_data_access())
                    .ok_or(ReaderError::Store(StoreError::UnverifiedIdentity))?;
                Some(PersistentIndexBackend {
                    cache: Arc::clone(&cache.cache),
                    access: cache.access.clone(),
                    principal_hash,
                    metadata_digest: digest,
                    offline_fallback: self.offline_fallback.load(Ordering::Relaxed),
                })
            }
            _ => None,
        };
        let storage = Arc::new(PinnedStorage {
            store: self.store.clone(),
            object: object.clone(),
            expected: expected.clone(),
            expected_store_key,
            counters: counters.clone(),
            failure: failure.clone(),
            index_cache: self.shard_index_cache.clone(),
            persistent_index,
            fetched_indexes: fetched_indexes.clone(),
            fetched_payloads: fetched_payloads.clone(),
        });
        let array = Array::new_with_metadata(storage, path, metadata.clone())
            .map_err(|_| ReaderError::InvalidMetadata)?;
        let rank = array.dimensionality();
        if array.shape() != selection.shape.as_slice()
            || shard_indices.len() != rank
            || !array.is_sharded()
        {
            return Err(ReaderError::InvalidMetadata);
        }
        let Some(dimension_names) = array.dimension_names().as_ref() else {
            return Err(ReaderError::InvalidMetadata);
        };
        if dimension_names.len() != selection.dimensions.len()
            || dimension_names
                .iter()
                .zip(&selection.dimensions)
                .any(|(actual, requested)| actual.as_deref() != Some(requested.as_str()))
        {
            return Err(ReaderError::InvalidMetadata);
        }
        if array.chunk_key(shard_indices).as_str()
            != expected
                .key
                .strip_prefix(ROOT_PREFIX)
                .ok_or(ReaderError::InvalidMetadata)?
        {
            return Err(ReaderError::SourceChanged);
        }
        let Some(inner_shape) = array.effective_subchunk_shape() else {
            return Err(ReaderError::InvalidMetadata);
        };
        let inner_shape: Vec<u64> = inner_shape.iter().map(|extent| extent.get()).collect();
        if inner_shape != selection.inner_shape {
            return Err(ReaderError::InvalidMetadata);
        }
        validate_codec_chain(&array)?;
        let zero_shard = vec![0; rank];
        let declared_shard = array
            .chunk_shape(&zero_shard)
            .map_err(|_| ReaderError::InvalidMetadata)?
            .iter()
            .map(|extent| extent.get())
            .collect::<Vec<_>>();
        let actual_shard = array
            .chunk_shape(shard_indices)
            .map_err(|_| ReaderError::InvalidMetadata)?
            .iter()
            .map(|extent| extent.get())
            .collect::<Vec<_>>();
        Ok(PreparedShardedArray {
            array,
            object,
            metadata_digest,
            inner_shape,
            declared_shard,
            actual_shard,
            counters,
            failure,
            fetched_indexes,
            fetched_payloads,
        })
    }

    pub fn read_scalar(
        &self,
        metadata: ArrayMetadata,
        selection: &Selection,
        path: &str,
        object: ObjectMetadata,
        expected: &ObjectVersion,
        chunk_indices: &[u64],
    ) -> Result<(Sample, ReadStats), ReaderError> {
        let prepared = self.prepare_sharded_array(
            &metadata,
            selection,
            path,
            &object,
            expected,
            chunk_indices,
        )?;
        let rank = prepared.array.dimensionality();
        let mut inner_indices = vec![0u64; rank];
        let mut inner_local = vec![0u64; rank];
        let mut clipped_extent = vec![0u64; rank];
        for (dimension, coordinate) in &selection.indices {
            let axis = selection
                .dimensions
                .iter()
                .position(|name| name == dimension)
                .ok_or(ReaderError::InvalidMetadata)?;
            let shard_origin = chunk_indices[axis]
                .checked_mul(prepared.declared_shard[axis])
                .ok_or(ReaderError::InvalidMetadata)?;
            if shard_origin >= selection.shape[axis] {
                return Err(ReaderError::InvalidMetadata);
            }
            let bounded = prepared.actual_shard[axis].min(selection.shape[axis] - shard_origin);
            if *coordinate < shard_origin || *coordinate >= shard_origin + bounded {
                return Err(ReaderError::InvalidMetadata);
            }
            let local = coordinate - shard_origin;
            inner_indices[axis] = local / prepared.inner_shape[axis];
            inner_local[axis] = local % prepared.inner_shape[axis];
            let inner_origin = inner_indices[axis]
                .checked_mul(prepared.inner_shape[axis])
                .ok_or(ReaderError::InvalidMetadata)?;
            let end = inner_origin
                .checked_add(prepared.inner_shape[axis])
                .ok_or(ReaderError::InvalidMetadata)?
                .min(bounded);
            clipped_extent[axis] = end - inner_origin;
        }
        let mut flat = 0usize;
        for axis in 0..rank {
            let extent = usize::try_from(clipped_extent[axis]).map_err(|_| ReaderError::BudgetExceeded)?;
            let pos = usize::try_from(inner_local[axis]).map_err(|_| ReaderError::BudgetExceeded)?;
            flat = flat
                .checked_mul(extent)
                .and_then(|v| v.checked_add(pos))
                .ok_or(ReaderError::BudgetExceeded)?;
        }
        let (samples, stats) = self.read_inner_chunk_prepared(
            prepared,
            &metadata,
            selection,
            chunk_indices,
            &inner_indices,
        )?;
        let sample = samples.into_iter().nth(flat).ok_or(ReaderError::Decode)?;
        Ok((sample, stats))
    }

    /// Decode one complete sharded inner chunk. `inner_indices` are coordinates inside
    /// the outer shard; returned samples are row-major over the clipped edge extent.
    pub fn read_inner_chunk(
        &self,
        metadata: ArrayMetadata,
        selection: &Selection,
        path: &str,
        object: ObjectMetadata,
        expected: &ObjectVersion,
        shard_indices: &[u64],
        inner_indices: &[u64],
    ) -> Result<(Vec<Sample>, ReadStats), ReaderError> {
        let prepared = self.prepare_sharded_array(
            &metadata,
            selection,
            path,
            &object,
            expected,
            shard_indices,
        )?;
        self.read_inner_chunk_prepared(prepared, &metadata, selection, shard_indices, inner_indices)
    }

    fn read_inner_chunk_prepared(
        &self,
        prepared: PreparedShardedArray<S>,
        metadata: &ArrayMetadata,
        selection: &Selection,
        shard_indices: &[u64],
        inner_indices: &[u64],
    ) -> Result<(Vec<Sample>, ReadStats), ReaderError> {
        let rank = prepared.array.dimensionality();
        if inner_indices.len() != rank {
            return Err(ReaderError::InvalidMetadata);
        }
        let mut ranges = Vec::with_capacity(rank);
        let mut extent = Vec::with_capacity(rank);
        for axis in 0..rank {
            let shard_origin = shard_indices[axis]
                .checked_mul(prepared.declared_shard[axis])
                .ok_or(ReaderError::InvalidMetadata)?;
            let inner_origin = inner_indices[axis]
                .checked_mul(prepared.inner_shape[axis])
                .ok_or(ReaderError::InvalidMetadata)?;
            if shard_origin >= selection.shape[axis] || inner_origin >= prepared.actual_shard[axis] {
                return Err(ReaderError::InvalidMetadata);
            }
            let clipped_shard_extent =
                prepared.actual_shard[axis].min(selection.shape[axis] - shard_origin);
            let end = inner_origin
                .checked_add(prepared.inner_shape[axis])
                .ok_or(ReaderError::InvalidMetadata)?
                .min(clipped_shard_extent);
            if inner_origin >= end {
                return Err(ReaderError::InvalidMetadata);
            }
            extent.push(end - inner_origin);
            ranges.push(inner_origin..end);
        }
        let subset = ArraySubset::new_with_ranges(&ranges);
        let expected_values = extent
            .iter()
            .try_fold(1_usize, |count, &length| {
                count.checked_mul(usize::try_from(length).ok()?)
            })
            .ok_or(ReaderError::BudgetExceeded)?;
        let key = self.cache_key(
            prepared.metadata_digest,
            &prepared.object.version,
            inner_indices.to_vec(),
        )?;
        let cache_epoch = self.cached_epoch();
        if let Some(key) = &key
            && let Some(samples) = self.get_cached_block(
                key,
                metadata,
                &prepared.inner_shape,
                &extent,
                expected_values,
            )?
        {
            return Ok((
                samples,
                ReadStats {
                    object_version: prepared.object.version,
                    index_bytes: 0,
                    payload_bytes: 0,
                    extra_bytes: 0,
                    failed_bytes: 0,
                    range_requests: 0,
                    reused_blocks: 1,
                },
            ));
        }
        if self
            .offline_fallback
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(ReaderError::Store(StoreError::OfflineUnavailable));
        }
        let samples = decode_typed_samples(
            &prepared.array,
            shard_indices,
            &subset,
            expected_values,
            &prepared.failure,
        )?;
        if let (Some(key), Some(epoch)) = (&key, cache_epoch) {
            let fetched_payloads = prepared
                .fetched_payloads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let fetched_indexes = prepared
                .fetched_indexes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(encoded_block) = encode_cached_inner_block(metadata, &fetched_payloads) {
                let stored = self.put_cached_block(key, &encoded_block, epoch);
                if stored && !fetched_indexes.is_empty() {
                    self.put_cached_indexes(
                        prepared.metadata_digest,
                        &prepared.object.version,
                        &fetched_indexes,
                        epoch,
                    );
                }
            }
        }
        Ok((
            samples,
            ReadStats {
                object_version: prepared.object.version,
                index_bytes: prepared.counters.index.load(Ordering::Relaxed),
                payload_bytes: prepared.counters.payload.load(Ordering::Relaxed),
                extra_bytes: prepared.counters.extra.load(Ordering::Relaxed),
                failed_bytes: prepared.counters.failed.load(Ordering::Relaxed),
                range_requests: prepared.counters.requests.load(Ordering::Relaxed),
                reused_blocks: 0,
            },
        ))
    }
}

struct PreparedShardedArray<S> {
    array: Array<PinnedStorage<S>>,
    object: ObjectMetadata,
    metadata_digest: Option<[u8; 32]>,
    inner_shape: Vec<u64>,
    declared_shard: Vec<u64>,
    actual_shard: Vec<u64>,
    counters: Arc<Counters>,
    failure: Arc<Mutex<Option<StoreError>>>,
    fetched_indexes: Arc<Mutex<Vec<(ByteRange, Vec<u8>)>>>,
    fetched_payloads: Arc<Mutex<Vec<(ByteRange, Vec<u8>)>>>,
}

fn decode_typed_samples<S: zarrs::storage::ReadableStorageTraits + 'static>(
    array: &Array<S>,
    chunk_indices: &[u64],
    subset: &ArraySubset,
    expected_values: usize,
    failure: &Mutex<Option<StoreError>>,
) -> Result<Vec<Sample>, ReaderError> {
    let fill_value = fill_value_as_f64(array)?;
    let values = if array
        .data_type()
        .compatible_element_types()
        .contains(&TypeId::of::<f32>())
    {
        array
            .retrieve_chunk_subset::<Vec<f32>>(chunk_indices, subset)
            .map_err(|_| decode_error(failure))?
            .into_iter()
            .map(f64::from)
            .collect::<Vec<_>>()
    } else if array
        .data_type()
        .compatible_element_types()
        .contains(&TypeId::of::<f64>())
    {
        array
            .retrieve_chunk_subset::<Vec<f64>>(chunk_indices, subset)
            .map_err(|_| decode_error(failure))?
    } else {
        return Err(ReaderError::InvalidMetadata);
    };
    if values.len() != expected_values {
        return Err(ReaderError::CorruptRange);
    }
    Ok(values
        .into_iter()
        .map(|value| {
            if value == fill_value || (value.is_nan() && fill_value.is_nan()) {
                Sample::Missing
            } else if value.is_nan() {
                Sample::InvalidNaN
            } else if value.is_infinite() {
                Sample::InvalidInfinity
            } else {
                Sample::Value(value)
            }
        })
        .collect())
}

const CACHED_BLOCK_MAGIC: &[u8; 4] = b"OMZB";
const CACHED_BLOCK_VERSION: u8 = 1;
const CACHED_BLOCK_TAG_FILL_VALUE: u8 = 0;
const CACHED_BLOCK_TAG_RAW_COMPRESSED: u8 = 1;
const CACHED_BLOCK_TAG_ZSTD_WRAPPED: u8 = 2;

fn sharding_inner_codecs_value(metadata: &ArrayMetadata) -> Option<serde_json::Value> {
    let value = serde_json::to_value(metadata).ok()?;
    let codecs = value.get("codecs")?.as_array()?;
    let sharding = codecs
        .iter()
        .find(|codec| codec.get("name").and_then(serde_json::Value::as_str) == Some("sharding_indexed"))?;
    sharding.pointer("/configuration/codecs").cloned()
}

fn inner_codecs_have_compression(inner_codecs: &serde_json::Value) -> bool {
    inner_codecs
        .as_array()
        .is_some_and(|list| {
            list.iter().any(|codec| {
                matches!(
                    codec.get("name").and_then(serde_json::Value::as_str),
                    Some("zstd" | "blosc" | "gzip")
                )
            })
        })
}

fn encode_cached_inner_block(
    metadata: &ArrayMetadata,
    fetched_payloads: &[(ByteRange, Vec<u8>)],
) -> Option<Vec<u8>> {
    let inner_codecs = sharding_inner_codecs_value(metadata)?;
    let mut out = Vec::new();
    out.extend_from_slice(CACHED_BLOCK_MAGIC);
    out.push(CACHED_BLOCK_VERSION);
    if fetched_payloads.is_empty() {
        out.push(CACHED_BLOCK_TAG_FILL_VALUE);
        return Some(out);
    }
    if fetched_payloads.len() != 1 {
        return None;
    }
    let (range, raw_bytes) = &fetched_payloads[0];
    let length = range.end_exclusive.checked_sub(range.start)?;
    if inner_codecs_have_compression(&inner_codecs) {
        out.push(CACHED_BLOCK_TAG_RAW_COMPRESSED);
        out.extend_from_slice(&range.start.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(raw_bytes);
    } else {
        let compressed = ZstdCodec::new(3, true)
            .encode(Cow::Borrowed(raw_bytes.as_slice()), &CodecOptions::default())
            .ok()?;
        out.push(CACHED_BLOCK_TAG_ZSTD_WRAPPED);
        out.extend_from_slice(&range.start.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&compressed);
    }
    Some(out)
}

fn decode_cached_inner_block(
    bytes: &[u8],
    metadata: &ArrayMetadata,
    inner_shape: &[u64],
    extent: &[u64],
    expected_len: usize,
) -> Option<Vec<Sample>> {
    if bytes.len() < 6 || &bytes[0..4] != CACHED_BLOCK_MAGIC || bytes[4] != CACHED_BLOCK_VERSION {
        return None;
    }
    let tag = bytes[5];
    if tag == CACHED_BLOCK_TAG_FILL_VALUE {
        return (bytes.len() == 6).then(|| vec![Sample::Missing; expected_len]);
    }
    if bytes.len() < 6 + 16 {
        return None;
    }
    let _offset = u64::from_le_bytes(bytes[6..14].try_into().ok()?);
    let _length = u64::from_le_bytes(bytes[14..22].try_into().ok()?);
    let payload = &bytes[22..];
    let raw_subchunk: Vec<u8> = match tag {
        CACHED_BLOCK_TAG_RAW_COMPRESSED => payload.to_vec(),
        CACHED_BLOCK_TAG_ZSTD_WRAPPED => ZstdCodec::new(3, true)
            .decode(
                Cow::Borrowed(payload),
                &BytesRepresentation::UnboundedSize,
                &CodecOptions::default(),
            )
            .ok()?
            .into_owned(),
        _ => return None,
    };
    let inner_codecs = sharding_inner_codecs_value(metadata)?;
    let mut sub_meta_val = serde_json::to_value(metadata).ok()?;
    let obj = sub_meta_val.as_object_mut()?;
    obj.insert("shape".to_owned(), serde_json::json!(inner_shape));
    obj.insert(
        "chunk_grid".to_owned(),
        serde_json::json!({
            "name": "regular",
            "configuration": { "chunk_shape": inner_shape }
        }),
    );
    obj.insert("codecs".to_owned(), inner_codecs);
    let sub_meta: ArrayMetadata = serde_json::from_value(sub_meta_val).ok()?;
    let mem = Arc::new(MemoryStore::new());
    let sub_array = Array::new_with_metadata(Arc::clone(&mem), "/sub", sub_meta).ok()?;
    let zeros = vec![0u64; inner_shape.len()];
    let chunk_key = sub_array.chunk_key(&zeros);
    mem.set(&chunk_key, Bytes::from(raw_subchunk)).ok()?;
    let subset = ArraySubset::new_with_shape(extent.to_vec());
    let failure = Mutex::new(None);
    decode_typed_samples(&sub_array, &zeros, &subset, expected_len, &failure).ok()
}
fn validate_codec_chain<S>(array: &Array<S>) -> Result<(), ReaderError> {
    const SUPPORTED: &[&str] = &["bytes", "sharding_indexed", "crc32c", "blosc", "zstd"];
    let codecs = array.codecs().create_metadatas(&Default::default());
    for codec in codecs {
        if !SUPPORTED.contains(&codec.name()) {
            return Err(ReaderError::InvalidMetadata);
        }
        if let Some(configuration) = codec.configuration() {
            let value =
                serde_json::to_value(configuration).map_err(|_| ReaderError::InvalidMetadata)?;
            if !nested_codec_names_supported(&value, SUPPORTED) {
                return Err(ReaderError::InvalidMetadata);
            }
        }
    }
    Ok(())
}

fn nested_codec_names_supported(value: &serde_json::Value, supported: &[&str]) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            if let Some(name) = object.get("name") {
                if !name.as_str().is_some_and(|name| supported.contains(&name)) {
                    return false;
                }
            }
            object
                .values()
                .all(|value| nested_codec_names_supported(value, supported))
        }
        serde_json::Value::Array(values) => values
            .iter()
            .all(|value| nested_codec_names_supported(value, supported)),
        _ => true,
    }
}

fn fill_value_as_f64<S>(array: &Array<S>) -> Result<f64, ReaderError> {
    let bytes = array.fill_value().as_ne_bytes();
    let compatible = array.data_type().compatible_element_types();
    if compatible.contains(&TypeId::of::<f32>()) {
        let bytes: [u8; 4] = bytes.try_into().map_err(|_| ReaderError::InvalidMetadata)?;
        Ok(f32::from_ne_bytes(bytes) as f64)
    } else if compatible.contains(&TypeId::of::<f64>()) {
        let bytes: [u8; 8] = bytes.try_into().map_err(|_| ReaderError::InvalidMetadata)?;
        Ok(f64::from_ne_bytes(bytes))
    } else {
        Err(ReaderError::InvalidMetadata)
    }
}

fn decode_error(failure: &Mutex<Option<StoreError>>) -> ReaderError {
    let error = failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match error {
        Some(StoreError::PreconditionFailed) => ReaderError::SourceChanged,
        Some(StoreError::RangeTransferFailed { source, .. })
            if matches!(source.as_ref(), StoreError::PreconditionFailed) =>
        {
            ReaderError::SourceChanged
        }
        Some(StoreError::RangeTransferFailed { source, .. })
            if matches!(
                source.as_ref(),
                StoreError::InvalidRange
                    | StoreError::InvalidResponse
                    | StoreError::ChecksumMismatch
                    | StoreError::InvalidVersion
            ) =>
        {
            ReaderError::CorruptRange
        }
        Some(
            StoreError::InvalidRange
            | StoreError::InvalidResponse
            | StoreError::ChecksumMismatch
            | StoreError::InvalidVersion,
        ) => ReaderError::CorruptRange,
        Some(error) => ReaderError::Store(error),
        None => ReaderError::Decode,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            auth::{self, AccessContext},
            cache::BlockCache,
            store::RangeResponse,
        },
        *,
    };
    use std::{sync::atomic::AtomicBool, time::Duration};
    use tempfile::tempdir;
    use zarrs::{
        array::{ArrayBuilder, data_type},
        storage::{ReadableStorageTraits, store::MemoryStore},
    };

    #[derive(Clone)]
    struct FixtureStore {
        object: ObjectMetadata,
        bytes: Vec<u8>,
    }

    impl RangeStore for FixtureStore {
        fn object_metadata(&self, _: &str) -> Result<ObjectMetadata, StoreError> {
            Ok(self.object.clone())
        }

        fn read_range(
            &self,
            object: &ObjectMetadata,
            range: ByteRange,
        ) -> Result<RangeResponse, StoreError> {
            if object.version != self.object.version {
                return Err(StoreError::PreconditionFailed);
            }
            let start = usize::try_from(range.start).map_err(|_| StoreError::InvalidRange)?;
            let end = usize::try_from(range.end_exclusive).map_err(|_| StoreError::InvalidRange)?;
            let bytes = self.bytes.get(start..end).ok_or(StoreError::InvalidRange)?;
            Ok(RangeResponse {
                range,
                bytes: bytes.to_vec(),
                crc32c: self.object.crc32c.clone(),
            })
        }
    }

    struct ToggleStore {
        fixture: FixtureStore,
        online: AtomicBool,
    }

    impl ToggleStore {
        fn new(fixture: FixtureStore) -> Self {
            Self {
                fixture,
                online: AtomicBool::new(true),
            }
        }

        fn set_online(&self, online: bool) {
            self.online.store(online, Ordering::Release);
        }
    }

    impl RangeStore for ToggleStore {
        fn object_metadata(&self, key: &str) -> Result<ObjectMetadata, StoreError> {
            if !self.online.load(Ordering::Acquire) {
                return Err(StoreError::NetworkUnreachable);
            }
            self.fixture.object_metadata(key)
        }

        fn read_range(
            &self,
            object: &ObjectMetadata,
            range: ByteRange,
        ) -> Result<RangeResponse, StoreError> {
            if !self.online.load(Ordering::Acquire) {
                return Err(StoreError::NetworkUnreachable);
            }
            self.fixture.read_range(object, range)
        }
    }

    #[derive(Clone)]
    struct CountingStore {
        fixture: FixtureStore,
        metadata_reads: Arc<AtomicU64>,
        range_reads: Arc<AtomicU64>,
    }

    impl RangeStore for CountingStore {
        fn object_metadata(&self, key: &str) -> Result<ObjectMetadata, StoreError> {
            self.metadata_reads.fetch_add(1, Ordering::Relaxed);
            self.fixture.object_metadata(key)
        }

        fn read_range(&self, object: &ObjectMetadata, range: ByteRange) -> Result<RangeResponse, StoreError> {
            self.range_reads.fetch_add(1, Ordering::Relaxed);
            self.fixture.read_range(object, range)
        }
    }

    struct CorruptRangeStore(FixtureStore);

    impl RangeStore for CorruptRangeStore {
        fn object_metadata(&self, key: &str) -> Result<ObjectMetadata, StoreError> {
            self.0.object_metadata(key)
        }

        fn read_range(
            &self,
            object: &ObjectMetadata,
            range: ByteRange,
        ) -> Result<RangeResponse, StoreError> {
            let mut response = self.0.read_range(object, range)?;
            response.range.start += 1;
            Ok(response)
        }
    }

    fn fixture_array() -> (ArrayMetadata, ObjectMetadata, FixtureStore) {
        let memory = Arc::new(MemoryStore::new());
        let mut builder =
            ArrayBuilder::new(vec![1, 5], vec![1, 8], data_type::float32(), -999.0f32);
        builder
            .subchunk_shape(vec![1, 4])
            .dimension_names(["init", "lead"].into());
        let array = builder
            .build(memory.clone(), "/res_0p1/temperature_2m_mean")
            .unwrap();
        let values = [
            f32::NAN,
            f32::INFINITY,
            3.0,
            -999.0,
            5.0,
            -999.0,
            -999.0,
            -999.0,
        ];
        array.store_chunk(&[0, 0], values.as_slice()).unwrap();
        let key = array.chunk_key(&[0, 0]);
        let bytes = memory.get(&key).unwrap().unwrap().to_vec();
        let object = ObjectMetadata {
            version: ObjectVersion {
                bucket: BUCKET.into(),
                key: format!("{ROOT_PREFIX}{}", key.as_str()),
                generation: "7".into(),
                size: bytes.len() as u64,
            },
            crc32c: "AAAAAA==".into(),
        };
        let fixture = FixtureStore {
            object: object.clone(),
            bytes,
        };
        (array.metadata().clone(), object, fixture)
    }

    fn selection(lead: u64) -> Selection {
        Selection {
            dimensions: vec!["init".into(), "lead".into()],
            shape: vec![1, 5],
            indices: vec![("init".into(), 0), ("lead".into(), lead)],
            inner_shape: vec![1, 4],
        }
    }

    #[test]
    fn zarr_selection_checks_named_axes_shape_and_working_set() {
        assert!(Reader::<FixtureStore>::validate(&selection(4)).is_ok());
        let mut invalid = selection(5);
        assert!(matches!(
            Reader::<FixtureStore>::validate(&invalid),
            Err(ReaderError::InvalidMetadata)
        ));
        invalid = selection(0);
        invalid.indices[0].0 = "unknown".into();
        assert!(matches!(
            Reader::<FixtureStore>::validate(&invalid),
            Err(ReaderError::InvalidMetadata)
        ));
        invalid = selection(0);
        invalid.inner_shape = vec![u64::MAX, 2];
        assert!(matches!(
            Reader::<FixtureStore>::validate(&invalid),
            Err(ReaderError::BudgetExceeded)
        ));
    }

    #[test]
    fn zarr_reader_does_not_bridge_sparse_ranges() {
        let (_, object, fixture) = fixture_array();
        let store = Arc::new(fixture);
        let counters = Arc::new(Counters::default());
        let storage = PinnedStorage {
            store,
            object: object.clone(),
            expected: object.version.clone(),
            expected_store_key: object.version.key[ROOT_PREFIX.len()..].to_owned(),
            counters: counters.clone(),
            failure: Arc::new(Mutex::new(None)),
            index_cache: None,
            persistent_index: None,
            fetched_indexes: Arc::new(Mutex::new(Vec::new())),
            fetched_payloads: Arc::new(Mutex::new(Vec::new())),
        };
        let ranges = vec![
            zarrs::storage::byte_range::ByteRange::new(0..1),
            zarrs::storage::byte_range::ByteRange::new(
                object.version.size - 1..object.version.size,
            ),
        ];
        let mut responses = storage
            .get_partial_many(
                &StoreKey::new(&storage.expected_store_key).unwrap(),
                Box::new(ranges.into_iter()),
            )
            .unwrap()
            .unwrap();
        assert_eq!(responses.next().unwrap().unwrap().len(), 1);
        assert_eq!(responses.next().unwrap().unwrap().len(), 1);
        assert_eq!(counters.requests.load(Ordering::Relaxed), 2);
        assert_eq!(counters.extra.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn zarr_range_merge_toggle_changes_request_groups_without_changing_members() {
        let ranges = [
            ByteRange { start: 2, end_exclusive: 4 },
            ByteRange { start: 0, end_exclusive: 2 },
            ByteRange { start: 8, end_exclusive: 9 },
        ];
        let on = merged_ranges(&ranges, true);
        let off = merged_ranges(&ranges, false);
        assert_eq!(on.len(), 2);
        assert_eq!(on[0].0, ByteRange { start: 0, end_exclusive: 4 });
        assert_eq!(on[0].1.len(), 2);
        assert_eq!(off.len(), 3);
        assert_eq!(off.iter().map(|(_, members)| members.len()).sum::<usize>(), ranges.len());
        for groups in [&on, &off] {
            let mut members = groups
                .iter()
                .flat_map(|(_, members)| members.iter().copied())
                .collect::<Vec<_>>();
            members.sort_unstable();
            assert_eq!(members, vec![0, 1, 2]);
        }
    }

    #[test]
    fn zarr_shard_index_cache_dedups_fetches_and_resets_on_clear() {
        let cache = ShardIndexCache::new();
        let fetches = AtomicU64::new(0);
        let (first, hit1) = cache
            .get_or_fetch("g1|shard-a|0-10", || {
                fetches.fetch_add(1, Ordering::Relaxed);
                Ok(b"0123456789".to_vec())
            })
            .unwrap();
        assert!(!hit1);
        let (second, hit2) = cache
            .get_or_fetch("g1|shard-a|0-10", || {
                fetches.fetch_add(1, Ordering::Relaxed);
                Ok(vec![0u8; 10])
            })
            .unwrap();
        assert!(hit2);
        assert_eq!(first, second);
        assert_eq!(fetches.load(Ordering::Relaxed), 1);
        assert_eq!(cache.hits(), 1);

        // A different generation never hits the previous generation's index.
        cache
            .get_or_fetch("g2|shard-a|0-10", || {
                fetches.fetch_add(1, Ordering::Relaxed);
                Ok(vec![7u8; 10])
            })
            .unwrap();
        assert_eq!(fetches.load(Ordering::Relaxed), 2);

        cache.clear();
        let (_, hit3) = cache
            .get_or_fetch("g1|shard-a|0-10", || {
                fetches.fetch_add(1, Ordering::Relaxed);
                Ok(vec![9u8; 10])
            })
            .unwrap();
        assert!(!hit3);
        assert_eq!(fetches.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn zarr_reader_verified_objects_dedup_metadata_checks_without_bypassing_expiry() {
        let (metadata, object, fixture) = fixture_array();
        let store = Arc::new(CountingStore {
            fixture,
            metadata_reads: Arc::new(AtomicU64::new(0)),
            range_reads: Arc::new(AtomicU64::new(0)),
        });
        let dir = tempdir().unwrap();
        let cache = Arc::new(BlockCache::open(dir.path(), true).unwrap());
        let now = SystemTime::now();
        let access = AccessContext::verified_for_test(
            "verified-principal".into(),
            now + Duration::from_secs(600),
            now,
        );
        let path = "/res_0p1/temperature_2m_mean";

        let reader = Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
        let (first, _) = reader
            .read_inner_chunk(
                metadata.clone(),
                &selection(0),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 0],
            )
            .unwrap();
        assert_eq!(store.metadata_reads.load(Ordering::Relaxed), 1);
        reader.record_verified_objects([object.version.clone()]);
        let (second, _) = reader
            .read_inner_chunk(
                metadata.clone(),
                &selection(0),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(store.metadata_reads.load(Ordering::Relaxed), 1);

        // Revoking access still rejects a memo-verified object.
        let mut expired_access = access.clone();
        let past = SystemTime::now() - Duration::from_secs(1);
        expired_access.expires_at = Some(past);
        let expired_reader =
            Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &expired_access);
        expired_reader.record_verified_objects([object.version.clone()]);
        assert!(expired_reader
            .read_inner_chunk(
                metadata,
                &selection(0),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 0],
            )
            .is_err());
    }

    #[test]
    fn zarr_persistent_cache_reopen_verifies_versions_and_limits_offline_reuse() {
        let (metadata, object, fixture) = fixture_array();
        let store = Arc::new(ToggleStore::new(fixture));
        let dir = tempdir().unwrap();
        let cache = Arc::new(BlockCache::open(dir.path(), true).unwrap());
        let now = SystemTime::now();
        let mut access = AccessContext::verified_for_test(
            "verified-principal".into(),
            now + Duration::from_secs(600),
            now,
        );
        let path = "/res_0p1/temperature_2m_mean";
        {
            let reader = Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
            let (samples, stats) = reader
                .read_inner_chunk(
                    metadata.clone(),
                    &selection(0),
                    path,
                    object.clone(),
                    &object.version,
                    &[0, 0],
                    &[0, 1],
                )
                .unwrap();
            assert_eq!(samples, vec![Sample::Value(5.0)]);
            assert!(stats.range_requests > 0);
        }
        drop(cache);

        let cache = Arc::new(BlockCache::open(dir.path(), true).unwrap());
        store.set_online(false);
        // A new request in the same verified session may read cached versions within
        // the offline retention window without re-probing object metadata online.
        {
            let reader =
                Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
            let (samples, stats) = reader
                .read_inner_chunk(
                    metadata.clone(),
                    &selection(0),
                    path,
                    object.clone(),
                    &object.version,
                    &[0, 0],
                    &[0, 1],
                )
                .unwrap();
            assert_eq!(samples, vec![Sample::Value(5.0)]);
            assert_eq!(stats.range_requests, 0);
            assert_eq!(stats.reused_blocks, 1);
        }

        store.set_online(true);
        {
            let reader =
                Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
            let (samples, stats) = reader
                .read_inner_chunk(
                    metadata.clone(),
                    &selection(0),
                    path,
                    object.clone(),
                    &object.version,
                    &[0, 0],
                    &[0, 1],
                )
                .unwrap();
            assert_eq!(samples, vec![Sample::Value(5.0)]);
            assert_eq!(stats.range_requests, 0);
        }

        store.set_online(false);
        let reader = Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
        let (_, stats) = reader
            .read_inner_chunk(
                metadata.clone(),
                &selection(0),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .unwrap();
        assert_eq!(stats.range_requests, 0);

        let mut changed = object.clone();
        changed.version.generation = "8".into();
        assert!(matches!(
            reader.read_inner_chunk(
                metadata.clone(),
                &selection(0),
                path,
                changed.clone(),
                &changed.version,
                &[0, 0],
                &[0, 1],
            ),
            Err(ReaderError::Store(StoreError::OfflineUnavailable))
        ));

        // Once the 5-minute verification window lapses, cached data is refused offline
        // even while the OAuth token itself has not yet expired.
        {
            let expired_verification = AccessContext::verified_for_test(
                "verified-principal".into(),
                now + Duration::from_secs(3600),
                now - Duration::from_secs(6 * 60),
            );
            let expired_reader = Reader::with_cache(
                Arc::clone(&store),
                Arc::clone(&cache),
                &expired_verification,
            );
            assert!(matches!(
                expired_reader.read_inner_chunk(
                    metadata.clone(),
                    &selection(0),
                    path,
                    object.clone(),
                    &object.version,
                    &[0, 0],
                    &[0, 1],
                ),
                Err(ReaderError::Store(StoreError::OfflineUnavailable))
            ));
        }

        auth::refresh_after_status(&mut access, 403).unwrap_err();
        assert_eq!(cache.used_bytes(), 0);
        assert!(matches!(
            reader.read_inner_chunk(
                metadata,
                &selection(0),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            ),
            Err(ReaderError::Store(StoreError::UnverifiedIdentity))
        ));
    }

    #[test]
    fn zarr_revoked_access_blocks_store_and_cached_block_reads() {
        let (metadata, object, fixture) = fixture_array();
        let store = Arc::new(CountingStore {
            fixture,
            metadata_reads: Arc::new(AtomicU64::new(0)),
            range_reads: Arc::new(AtomicU64::new(0)),
        });
        let dir = tempdir().unwrap();
        let cache = Arc::new(BlockCache::open(dir.path(), true).unwrap());
        let mut access = AccessContext::verified_for_test(
            "verified-principal".into(),
            SystemTime::now() + Duration::from_secs(600),
            SystemTime::now(),
        );
        let reader = Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
        let args = (metadata, selection(0), "/res_0p1/temperature_2m_mean", object.clone(), object.version.clone());
        assert!(reader.read_inner_chunk(args.0.clone(), &args.1, args.2, args.3.clone(), &args.4, &[0, 0], &[0, 1]).is_ok());
        let metadata_before_revoke = store.metadata_reads.load(Ordering::Relaxed);
        let ranges_before_revoke = store.range_reads.load(Ordering::Relaxed);
        auth::refresh_after_status(&mut access, 403).unwrap_err();
        assert!(matches!(reader.read_inner_chunk(args.0, &args.1, args.2, args.3, &args.4, &[0, 0], &[0, 1]), Err(ReaderError::Store(StoreError::UnverifiedIdentity))));
        assert_eq!(store.metadata_reads.load(Ordering::Relaxed), metadata_before_revoke);
        assert_eq!(store.range_reads.load(Ordering::Relaxed), ranges_before_revoke);
    }

    #[test]
    fn zarr_unverified_access_never_requests_or_delivers_cached_data() {
        let (metadata, object, fixture) = fixture_array();
        let store = Arc::new(CountingStore {
            fixture,
            metadata_reads: Arc::new(AtomicU64::new(0)),
            range_reads: Arc::new(AtomicU64::new(0)),
        });
        let dir = tempdir().unwrap();
        let cache = Arc::new(BlockCache::open(dir.path(), true).unwrap());
        let access = AccessContext::unverified_for_test();
        let reader = Reader::with_cache(store.clone(), cache.clone(), &access);
        let result = reader.read_inner_chunk(metadata, &selection(0), "/res_0p1/temperature_2m_mean", object.clone(), &object.version, &[0, 0], &[0, 1]);
        assert!(matches!(result, Err(ReaderError::Store(StoreError::UnverifiedIdentity))));
        assert_eq!(store.metadata_reads.load(Ordering::Relaxed), 0);
        assert_eq!(store.range_reads.load(Ordering::Relaxed), 0);
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn zarr_reader_decodes_a_clipped_inner_chunk_once() {
        let (metadata, object, store) = fixture_array();
        let reader = Reader::new(Arc::new(store));
        let (samples, stats) = reader
            .read_inner_chunk(
                metadata,
                &selection(0),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .unwrap();

        assert_eq!(samples.len(), 1);
        assert_eq!(samples, vec![Sample::Value(5.0)]);
        assert_eq!(stats.object_version, object.version);
    }

    #[test]
    fn zarr_reader_decodes_tail_subchunk_and_distinguishes_fill_and_invalid_values() {
        let (metadata, object, store) = fixture_array();
        let reader = Reader::new(Arc::new(store));
        let read = |lead| {
            reader.read_scalar(
                metadata.clone(),
                &selection(lead),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
            )
        };

        let (tail, stats) = read(4).unwrap();
        assert_eq!(tail, Sample::Value(5.0));
        assert!(stats.index_bytes > 0);
        assert!(stats.payload_bytes > 0);
        assert_eq!(read(3).unwrap().0, Sample::Missing);
        assert_eq!(read(0).unwrap().0, Sample::InvalidNaN);
        assert_eq!(read(1).unwrap().0, Sample::InvalidInfinity);
    }

    #[test]
    fn zarr_fault_disk_full_cache_write_failure_still_delivers_memory_query() {
        let (metadata, object, fixture) = fixture_array();
        let dir = tempdir().unwrap();
        let cache = Arc::new(BlockCache::disk_full_for_test(dir.path()).unwrap());
        let now = SystemTime::now();
        let access = AccessContext::verified_for_test(
            "verified-principal".into(),
            now + Duration::from_secs(600),
            now,
        );
        let reader = Reader::with_cache(Arc::new(fixture), Arc::clone(&cache), &access);
        let (samples, stats) = reader
            .read_inner_chunk(
                metadata,
                &selection(4),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .unwrap();
        assert_eq!(samples, vec![Sample::Value(5.0)]);
        assert_eq!(stats.reused_blocks, 0);
        assert!(stats.range_requests > 0);
        // Disk retention failed, so nothing was committed to the full cache.
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn zarr_fault_offline_uncovered_block_is_refused_without_splicing() {
        let (metadata, object, fixture) = fixture_array();
        let store = Arc::new(ToggleStore::new(fixture));
        let cache = Arc::new(BlockCache::memory_only());
        let now = SystemTime::now();
        let access = AccessContext::verified_for_test(
            "verified-principal".into(),
            now + Duration::from_secs(600),
            now,
        );
        // Populate only inner block [0, 1] while online.
        {
            let reader =
                Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access);
            reader
                .read_inner_chunk(
                    metadata.clone(),
                    &selection(4),
                    "/res_0p1/temperature_2m_mean",
                    object.clone(),
                    &object.version,
                    &[0, 0],
                    &[0, 1],
                )
                .unwrap();
        }
        store.set_online(false);
        let reader = Reader::with_cache(store, cache, &access);
        // Cached block [0, 1] is served offline...
        assert!(reader
            .read_inner_chunk(
                metadata.clone(),
                &selection(4),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .is_ok());
        // ...but an uncovered inner block [0, 0] is refused instead of partial splicing.
        assert!(matches!(
            reader.read_inner_chunk(
                metadata,
                &selection(0),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 0],
            ),
            Err(ReaderError::Store(StoreError::OfflineUnavailable))
        ));
    }

    #[test]
    fn zarr_parallel_bounded_respects_worker_cap_and_preserves_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let results = run_parallel_bounded(32, 4, &stop, |index| {
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(current, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(2));
            active.fetch_sub(1, Ordering::SeqCst);
            Ok::<usize, &'static str>(index * 2)
        });
        assert!(peak.load(Ordering::SeqCst) <= 4);
        assert!(peak.load(Ordering::SeqCst) >= 2);
        let values: Vec<usize> = results
            .into_iter()
            .map(|slot| slot.unwrap().unwrap())
            .collect();
        assert_eq!(values, (0..32).map(|i| i * 2).collect::<Vec<_>>());
        assert!(!stop.load(Ordering::SeqCst));
    }

    #[test]
    fn zarr_parallel_bounded_stops_new_work_after_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let started = AtomicUsize::new(0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let results = run_parallel_bounded(64, 1, &stop, |index| {
            started.fetch_add(1, Ordering::SeqCst);
            if index == 3 {
                Err("corrupt_range")
            } else {
                Ok(index)
            }
        });
        assert_eq!(started.load(Ordering::SeqCst), 4);
        assert!(stop.load(Ordering::SeqCst));
        assert_eq!(results.len(), 64);
        assert!(results[3].as_ref().unwrap().is_err());
        assert!(results[4..].iter().all(|slot| slot.is_none()));
    }

    #[test]
    fn zarr_reader_reports_corrupt_ranges_separately() {
        let (metadata, object, fixture) = fixture_array();
        let reader = Reader::new(Arc::new(CorruptRangeStore(fixture)));
        assert!(matches!(
            reader.read_scalar(
                metadata,
                &selection(4),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
            ),
            Err(ReaderError::CorruptRange)
        ));
    }

    #[test]
    fn zarr_reader_rejects_corrupt_shard_index_without_caching_payload() {
        let (metadata, mut object, mut fixture) = fixture_array();
        let index_start = fixture.bytes.len().saturating_sub(32);
        fixture.bytes[index_start..].fill(0xff);
        object.version.size = fixture.bytes.len() as u64;
        let cache = Arc::new(BlockCache::memory_only());
        let now = SystemTime::now();
        let access = AccessContext::verified_for_test(
            "verified-principal".into(),
            now + Duration::from_secs(600),
            now,
        );
        let reader = Reader::with_cache(Arc::new(fixture), cache.clone(), &access);

        assert!(reader
            .read_inner_chunk(
                metadata,
                &selection(4),
                "/res_0p1/temperature_2m_mean",
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .is_err());
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn zarr_persistent_cache_stores_compressed_blocks_and_reuses_persisted_shard_index_after_reopen()
    {
        let (metadata, object, fixture) = fixture_array();
        let store = Arc::new(CountingStore {
            fixture,
            metadata_reads: Arc::new(AtomicU64::new(0)),
            range_reads: Arc::new(AtomicU64::new(0)),
        });
        let dir = tempdir().unwrap();
        let now = SystemTime::now();
        let access = AccessContext::verified_for_test(
            "verified-principal".into(),
            now + Duration::from_secs(600),
            now,
        );
        let path = "/res_0p1/temperature_2m_mean";
        {
            let cache = Arc::new(BlockCache::open(dir.path(), true).unwrap());
            let index_cache = Arc::new(ShardIndexCache::new());
            let reader = Reader::with_cache(Arc::clone(&store), Arc::clone(&cache), &access)
                .with_shard_index_cache(index_cache);
            let (samples, stats) = reader
                .read_inner_chunk(
                    metadata.clone(),
                    &selection(0),
                    path,
                    object.clone(),
                    &object.version,
                    &[0, 0],
                    &[0, 0],
                )
                .unwrap();
            assert_eq!(samples[2], Sample::Value(3.0));
            assert!(stats.index_bytes > 0);
            assert!(stats.payload_bytes > 0);
        }

        // Verify persisted block uses the compressed OMZB format and shard_indexes is populated.
        let conn = rusqlite::Connection::open(BlockCache::db_path(dir.path())).unwrap();
        let stored_payload: Vec<u8> = conn
            .query_row("SELECT payload FROM blocks LIMIT 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(&stored_payload[..4], CACHED_BLOCK_MAGIC);
        assert!(matches!(
            stored_payload[5],
            CACHED_BLOCK_TAG_RAW_COMPRESSED | CACHED_BLOCK_TAG_ZSTD_WRAPPED
        ));
        let index_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM shard_indexes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(index_count, 1);
        drop(conn);

        // Simulate worker restart: reopen SQLite with a brand-new empty in-memory ShardIndexCache.
        let reopened = Arc::new(BlockCache::open(dir.path(), true).unwrap());
        let fresh_index_cache = Arc::new(ShardIndexCache::new());
        let reader = Reader::with_cache(Arc::clone(&store), reopened, &access)
            .with_shard_index_cache(fresh_index_cache);

        // Reading an already-cached inner chunk downloads 0 bytes and shares cache with read_scalar.
        let (scalar, scalar_stats) = reader
            .read_scalar(
                metadata.clone(),
                &selection(2),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
            )
            .unwrap();
        assert_eq!(scalar, Sample::Value(3.0));
        assert_eq!(scalar_stats.index_bytes, 0);
        assert_eq!(scalar_stats.payload_bytes, 0);
        assert_eq!(scalar_stats.range_requests, 0);
        assert_eq!(scalar_stats.reused_blocks, 1);

        // Reading a NEW inner chunk `[0, 1]` of the same shard reuses the persisted shard index
        // from SQLite with ZERO index download (`index_bytes == 0`), downloading only the new payload!
        let (tail_samples, tail_stats) = reader
            .read_inner_chunk(
                metadata,
                &selection(4),
                path,
                object.clone(),
                &object.version,
                &[0, 0],
                &[0, 1],
            )
            .unwrap();
        assert_eq!(tail_samples, vec![Sample::Value(5.0)]);
        assert_eq!(tail_stats.index_bytes, 0);
        assert!(tail_stats.payload_bytes > 0);
        assert_eq!(tail_stats.range_requests, 1);
    }

}
