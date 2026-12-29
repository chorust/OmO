//! Private, bounded cache for verified compressed Zarr blocks and shard locator indexes.
//!
//! Persistent mode stores only principal hashes, content-addressed keys, verified compressed
//! payloads, and shard locator indexes in `<data_dir>/cache/zarr.sqlite` — never credentials.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Hard maximum for memory-only (in-RAM) caches.
pub const MAX_CAPACITY_BYTES: usize = 128 * 1024 * 1024;
/// Upper sanity bound for user-configured persistent disk cache quotas (64 GiB).
pub const MAX_PERSISTENT_CAPACITY_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_CAPACITY_BYTES: usize = MAX_CAPACITY_BYTES;

/// Stable identity of a cached inner block. `principal_hash` is a non-secret stable
/// subject digest, not an access token.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct BlockKey {
    pub principal_hash: String,
    pub bucket: String,
    pub object_key: String,
    pub generation: String,
    pub metadata_digest: [u8; 32],
    pub inner_indices: Vec<u64>,
}

impl BlockKey {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(136 + self.inner_indices.len() * 8);
        out.extend_from_slice(b"block\0");
        for value in [
            &self.principal_hash,
            &self.bucket,
            &self.object_key,
            &self.generation,
        ] {
            out.extend_from_slice(&(value.len() as u64).to_be_bytes());
            out.extend_from_slice(value.as_bytes());
        }
        out.extend_from_slice(&self.metadata_digest);
        out.extend_from_slice(&(self.inner_indices.len() as u64).to_be_bytes());
        for index in &self.inner_indices {
            out.extend_from_slice(&index.to_be_bytes());
        }
        Sha256::digest(out).to_vec()
    }

    fn accounted_len(&self) -> usize {
        [
            &self.principal_hash,
            &self.bucket,
            &self.object_key,
            &self.generation,
        ]
        .into_iter()
        .fold(
            32usize + 8 + self.inner_indices.len().saturating_mul(8),
            |n, value| n.saturating_add(8).saturating_add(value.len()),
        )
    }
}

/// Stable identity of a verified Zarr shard locator index tail range.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct IndexKey {
    pub principal_hash: String,
    pub bucket: String,
    pub object_key: String,
    pub generation: String,
    pub metadata_digest: [u8; 32],
    pub range_start: u64,
    pub range_end: u64,
}

impl IndexKey {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(144);
        out.extend_from_slice(b"index\0");
        for value in [
            &self.principal_hash,
            &self.bucket,
            &self.object_key,
            &self.generation,
        ] {
            out.extend_from_slice(&(value.len() as u64).to_be_bytes());
            out.extend_from_slice(value.as_bytes());
        }
        out.extend_from_slice(&self.metadata_digest);
        out.extend_from_slice(&self.range_start.to_be_bytes());
        out.extend_from_slice(&self.range_end.to_be_bytes());
        Sha256::digest(out).to_vec()
    }

    fn accounted_len(&self) -> usize {
        [
            &self.principal_hash,
            &self.bucket,
            &self.object_key,
            &self.generation,
        ]
        .into_iter()
        .fold(32usize + 16, |n, value| {
            n.saturating_add(8).saturating_add(value.len())
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum EntryKind {
    Block,
    Index,
}

impl EntryKind {
    fn table(self) -> &'static str {
        match self {
            Self::Block => "blocks",
            Self::Index => "shard_indexes",
        }
    }
}

#[derive(Debug)]
struct Entry {
    principal_hash: String,
    value: Vec<u8>,
    digest: [u8; 32],
    cost: usize,
    used: u64,
}

enum Backend {
    Memory(HashMap<(EntryKind, Vec<u8>), Entry>),
    Disk(Connection),
}

struct State {
    backend: Backend,
    scope_principal: Option<String>,
    capacity: usize,
    used: usize,
    epoch: u64,
    clock: u64,
    pending_used: HashMap<(EntryKind, Vec<u8>), u64>,
}

/// Optional persistent cache for verified compressed Zarr blocks and shard locator indexes.
/// Persistent storage is opt-in and always lives at `<data_dir>/cache/zarr.sqlite`;
/// `memory_only` never touches disk. Operations are serialized so clear and writes have a
/// single ordering.
pub struct BlockCache {
    state: Mutex<State>,
    path: Option<PathBuf>,
}

impl BlockCache {
    /// Returns the canonical persistent database path `<data_dir>/cache/zarr.sqlite`.
    pub fn db_path(data_dir: impl AsRef<Path>) -> PathBuf {
        data_dir.as_ref().join("cache").join("zarr.sqlite")
    }

    /// Opens the private WAL database when persistence is enabled, otherwise creates a
    /// memory-only cache.
    pub fn open(data_dir: impl AsRef<Path>, persistence_enabled: bool) -> rusqlite::Result<Self> {
        Self::open_with_capacity(data_dir, persistence_enabled, DEFAULT_CAPACITY_BYTES)
    }

    /// Opens a persistent or memory-only cache with a logical capacity quota.
    /// Memory-only caches are capped at `MAX_CAPACITY_BYTES`; persistent caches honor
    /// user-configured quotas up to `MAX_PERSISTENT_CAPACITY_BYTES`.
    pub fn open_with_capacity(
        data_dir: impl AsRef<Path>,
        persistence_enabled: bool,
        capacity_bytes: usize,
    ) -> rusqlite::Result<Self> {
        Self::open_internal(data_dir.as_ref(), None, persistence_enabled, capacity_bytes as u64, None)
    }

    /// Restores the persisted cache policy (`enabled`, `capacity_bytes`, `epoch`) for one
    /// verified principal from `<data_dir>/cache/zarr.sqlite`. Never creates the database on
    /// disk if persistence has never been enabled.
    pub fn open_for_principal(
        data_dir: impl AsRef<Path>,
        principal_hash: &str,
    ) -> rusqlite::Result<(Self, bool, u64)> {
        let path = Self::db_path(data_dir.as_ref());
        if !path.is_file() {
            let default_cap = DEFAULT_CAPACITY_BYTES as u64;
            return Ok((
                Self::memory_scoped(Some(principal_hash.to_owned()), DEFAULT_CAPACITY_BYTES, 0),
                false,
                default_cap,
            ));
        }
        let conn = open_and_init_db(&path)?;
        let row: Option<(i64, i64, i64)> = conn
            .query_row(
                "SELECT enabled, capacity_bytes, epoch FROM principal_policy WHERE principal_hash = ?1",
                [principal_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        drop(conn);
        let Some((enabled, capacity_bytes, epoch)) = row else {
            let default_cap = DEFAULT_CAPACITY_BYTES as u64;
            return Ok((
                Self::memory_scoped(Some(principal_hash.to_owned()), DEFAULT_CAPACITY_BYTES, 0),
                false,
                default_cap,
            ));
        };
        let enabled = enabled != 0;
        let capacity_u64 = u64::try_from(capacity_bytes)
            .unwrap_or(DEFAULT_CAPACITY_BYTES as u64)
            .min(MAX_PERSISTENT_CAPACITY_BYTES);
        let epoch_u64 = u64::try_from(epoch).unwrap_or(0);
        if !enabled {
            let mem_cap = usize::try_from(capacity_u64)
                .unwrap_or(MAX_CAPACITY_BYTES)
                .min(MAX_CAPACITY_BYTES);
            return Ok((
                Self::memory_scoped(Some(principal_hash.to_owned()), mem_cap, epoch_u64),
                false,
                capacity_u64,
            ));
        }
        let cache = Self::open_internal(
            data_dir.as_ref(),
            Some(principal_hash.to_owned()),
            true,
            capacity_u64,
            Some(epoch_u64),
        )?;
        Ok((cache, true, capacity_u64))
    }

    /// Updates and persists one principal's cache policy inside `<data_dir>/cache/zarr.sqlite`.
    /// Disabling persistence clears only that principal's stored blocks and shard indexes.
    pub fn configure_for_principal(
        data_dir: impl AsRef<Path>,
        principal_hash: &str,
        enabled: bool,
        capacity_bytes: u64,
    ) -> rusqlite::Result<Self> {
        let clamped_persistent = capacity_bytes.min(MAX_PERSISTENT_CAPACITY_BYTES);
        let path = Self::db_path(data_dir.as_ref());
        if !enabled {
            let mut next_epoch = 1u64;
            if path.is_file() {
                let conn = open_and_init_db(&path)?;
                let tx = conn.unchecked_transaction()?;
                let prev_epoch: Option<i64> = tx
                    .query_row(
                        "SELECT epoch FROM principal_policy WHERE principal_hash = ?1",
                        [principal_hash],
                        |r| r.get(0),
                    )
                    .optional()?;
                next_epoch = prev_epoch
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0)
                    .wrapping_add(1);
                tx.execute(
                    "DELETE FROM blocks WHERE principal_hash = ?1",
                    [principal_hash],
                )?;
                tx.execute(
                    "DELETE FROM shard_indexes WHERE principal_hash = ?1",
                    [principal_hash],
                )?;
                tx.execute(
                    "INSERT INTO principal_policy(principal_hash, enabled, capacity_bytes, epoch)
                     VALUES(?1, 0, ?2, ?3)
                     ON CONFLICT(principal_hash) DO UPDATE SET
                        enabled = 0,
                        capacity_bytes = excluded.capacity_bytes,
                        epoch = excluded.epoch",
                    params![principal_hash, clamped_persistent as i64, next_epoch as i64],
                )?;
                tx.commit()?;
            }
            let mem_cap = usize::try_from(clamped_persistent)
                .unwrap_or(MAX_CAPACITY_BYTES)
                .min(MAX_CAPACITY_BYTES);
            return Ok(Self::memory_scoped(
                Some(principal_hash.to_owned()),
                mem_cap,
                next_epoch,
            ));
        }
        let dir = data_dir.as_ref().join("cache");
        fs::create_dir_all(&dir).map_err(io_error)?;
        set_private_dir(&dir).map_err(io_error)?;
        let conn = open_and_init_db(&path)?;
        let epoch = {
            let tx = conn.unchecked_transaction()?;
            let prev_epoch: Option<i64> = tx
                .query_row(
                    "SELECT epoch FROM principal_policy WHERE principal_hash = ?1",
                    [principal_hash],
                    |r| r.get(0),
                )
                .optional()?;
            let epoch = prev_epoch.and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
            tx.execute(
                "INSERT INTO principal_policy(principal_hash, enabled, capacity_bytes, epoch)
                 VALUES(?1, 1, ?2, ?3)
                 ON CONFLICT(principal_hash) DO UPDATE SET
                    enabled = 1,
                    capacity_bytes = excluded.capacity_bytes,
                    epoch = excluded.epoch",
                params![principal_hash, clamped_persistent as i64, epoch as i64],
            )?;
            let target = usize::try_from(clamped_persistent).unwrap_or(usize::MAX);
            evict_to(&tx, Some(principal_hash), target)?;
            tx.commit()?;
            epoch
        };
        drop(conn);
        Self::open_internal(
            data_dir.as_ref(),
            Some(principal_hash.to_owned()),
            true,
            clamped_persistent,
            Some(epoch),
        )
    }

    fn open_internal(
        data_dir: &Path,
        scope_principal: Option<String>,
        persistence_enabled: bool,
        capacity_bytes: u64,
        override_epoch: Option<u64>,
    ) -> rusqlite::Result<Self> {
        if !persistence_enabled {
            let capacity = usize::try_from(capacity_bytes)
                .unwrap_or(MAX_CAPACITY_BYTES)
                .min(MAX_CAPACITY_BYTES);
            return Ok(Self::memory_scoped(
                scope_principal,
                capacity,
                override_epoch.unwrap_or(0),
            ));
        }
        let capacity = usize::try_from(capacity_bytes.min(MAX_PERSISTENT_CAPACITY_BYTES))
            .unwrap_or(usize::MAX);
        let dir = data_dir.join("cache");
        fs::create_dir_all(&dir).map_err(io_error)?;
        set_private_dir(&dir).map_err(io_error)?;
        let path = dir.join("zarr.sqlite");
        let conn = open_and_init_db(&path)?;
        {
            let tx = conn.unchecked_transaction()?;
            evict_to(&tx, scope_principal.as_deref(), capacity)?;
            tx.commit()?;
        }
        let used = query_used_bytes(&conn, scope_principal.as_deref())?;
        let clock = query_max_clock(&conn, scope_principal.as_deref())?;
        let epoch = match (override_epoch, scope_principal.as_deref()) {
            (Some(epoch), _) => epoch,
            (None, Some(principal)) => conn
                .query_row(
                    "SELECT epoch FROM principal_policy WHERE principal_hash = ?1",
                    [principal],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
            (None, None) => {
                let value: i64 = conn.query_row(
                    "SELECT epoch FROM cache_state WHERE singleton = 1",
                    [],
                    |r| r.get(0),
                )?;
                u64::try_from(value).unwrap_or(0)
            }
        };
        Ok(Self {
            state: Mutex::new(State {
                backend: Backend::Disk(conn),
                scope_principal,
                capacity,
                used,
                epoch,
                clock,
                pending_used: HashMap::new(),
            }),
            path: Some(path),
        })
    }

    /// Creates a process-local cache with no filesystem access.
    pub fn memory_only() -> Self {
        Self::memory_scoped(None, DEFAULT_CAPACITY_BYTES, 0)
    }

    fn memory_scoped(scope_principal: Option<String>, capacity: usize, epoch: u64) -> Self {
        Self {
            state: Mutex::new(State {
                backend: Backend::Memory(HashMap::new()),
                scope_principal,
                capacity,
                used: 0,
                epoch,
                clock: 0,
                pending_used: HashMap::new(),
            }),
            path: None,
        }
    }

    /// Gets a cached inner block only if its stored content digest still matches.
    pub fn get(&self, key: &BlockKey) -> rusqlite::Result<Option<Vec<u8>>> {
        self.get_entry(EntryKind::Block, key.encode(), &key.principal_hash)
    }

    /// Gets a cached shard locator index only if its stored content digest still matches.
    pub fn get_index(&self, key: &IndexKey) -> rusqlite::Result<Option<Vec<u8>>> {
        self.get_entry(EntryKind::Index, key.encode(), &key.principal_hash)
    }

    fn get_entry(
        &self,
        kind: EntryKind,
        id: Vec<u8>,
        principal_hash: &str,
    ) -> rusqlite::Result<Option<Vec<u8>>> {
        // Read the row under the cache lock, then hash outside it so concurrent readers
        // do not serialize on SHA-256. Re-check `epoch` after relocking so a concurrent
        // `clear` cannot be linearized after a pre-clear hit.
        let (payload, digest, cost, used, epoch) = {
            let mut state = self.state.lock().expect("cache mutex poisoned");
            if state
                .scope_principal
                .as_deref()
                .is_some_and(|scope| scope != principal_hash)
            {
                return Ok(None);
            }
            state.clock = state.clock.wrapping_add(1);
            let used = state.clock;
            let epoch = state.epoch;
            match &mut state.backend {
                Backend::Memory(entries) => {
                    let map_key = (kind, id.clone());
                    let Some(entry) = entries.get_mut(&map_key) else {
                        return Ok(None);
                    };
                    if entry.principal_hash != principal_hash {
                        return Ok(None);
                    }
                    if Sha256::digest(&entry.value).as_slice() != entry.digest {
                        let entry = entries.remove(&map_key).expect("entry exists");
                        state.used = state.used.saturating_sub(entry.cost);
                        return Ok(None);
                    }
                    entry.used = used;
                    return Ok(Some(entry.value.clone()));
                }
                Backend::Disk(conn) => {
                    let sql = format!(
                        "SELECT payload, digest, cost FROM {} WHERE key = ?1 AND principal_hash = ?2",
                        kind.table()
                    );
                    let row: Option<(Vec<u8>, Vec<u8>, i64)> = conn
                        .query_row(&sql, params![&id, principal_hash], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        })
                        .optional()?;
                    let Some((payload, digest, cost)) = row else {
                        return Ok(None);
                    };
                    (payload, digest, cost, used, epoch)
                }
            }
        };
        let actual = Sha256::digest(&payload);
        let mut state = self.state.lock().expect("cache mutex poisoned");
        if state.epoch != epoch {
            return Ok(None);
        }
        if digest.as_slice() != actual.as_slice() {
            if let Backend::Disk(conn) = &state.backend {
                let sql = format!("DELETE FROM {} WHERE key = ?1", kind.table());
                conn.execute(&sql, [&id])?;
            }
            state.used = state
                .used
                .saturating_sub(usize::try_from(cost).unwrap_or(usize::MAX));
            return Ok(None);
        }
        state.pending_used.insert((kind, id), used);
        Ok(Some(payload))
    }

    /// Inserts a block, replacing the same identity. Entries larger than the current
    /// capacity (including key/index accounting) are skipped without error.
    pub fn put(&self, key: &BlockKey, value: &[u8]) -> rusqlite::Result<bool> {
        self.put_at_epoch(key, value, self.epoch())
    }

    /// Inserts a block only if the caller's captured generation is still current.
    pub fn put_at_epoch(
        &self,
        key: &BlockKey,
        value: &[u8],
        expected_epoch: u64,
    ) -> rusqlite::Result<bool> {
        self.put_entry_at_epoch(
            EntryKind::Block,
            key.encode(),
            &key.principal_hash,
            key.accounted_len().saturating_add(value.len()),
            value,
            expected_epoch,
        )
    }

    /// Inserts a verified shard locator index only if the captured generation is still current.
    pub fn put_index_at_epoch(
        &self,
        key: &IndexKey,
        value: &[u8],
        expected_epoch: u64,
    ) -> rusqlite::Result<bool> {
        self.put_entry_at_epoch(
            EntryKind::Index,
            key.encode(),
            &key.principal_hash,
            key.accounted_len().saturating_add(value.len()),
            value,
            expected_epoch,
        )
    }

    fn put_entry_at_epoch(
        &self,
        kind: EntryKind,
        id: Vec<u8>,
        principal_hash: &str,
        cost: usize,
        value: &[u8],
        expected_epoch: u64,
    ) -> rusqlite::Result<bool> {
        let mut state = self.state.lock().expect("cache mutex poisoned");
        if state
            .scope_principal
            .as_deref()
            .is_some_and(|scope| scope != principal_hash)
        {
            return Ok(false);
        }
        if expected_epoch != state.epoch || cost > state.capacity {
            return Ok(false);
        }
        state.clock = state.clock.wrapping_add(1);
        let used = state.clock;
        let digest: [u8; 32] = Sha256::digest(value).into();
        let capacity = state.capacity;
        let previous_used = state.used;
        let scope_principal = state.scope_principal.clone();
        let State {
            backend,
            pending_used,
            ..
        } = &mut *state;
        let new_used = match backend {
            Backend::Memory(entries) => {
                let map_key = (kind, id);
                let mut logical_used = previous_used;
                if let Some(old) = entries.remove(&map_key) {
                    logical_used = logical_used.saturating_sub(old.cost);
                }
                evict_memory(entries, &mut logical_used, capacity.saturating_sub(cost));
                entries.insert(
                    map_key,
                    Entry {
                        principal_hash: principal_hash.to_owned(),
                        value: value.to_vec(),
                        digest,
                        cost,
                        used,
                    },
                );
                logical_used.saturating_add(cost)
            }
            Backend::Disk(conn) => {
                let tx = conn.transaction()?;
                let persisted_epoch = read_persisted_epoch(&tx, scope_principal.as_deref())?;
                if persisted_epoch != expected_epoch {
                    return Ok(false);
                }
                flush_pending_used(&tx, pending_used)?;
                let delete_sql = format!("DELETE FROM {} WHERE key = ?1", kind.table());
                tx.execute(&delete_sql, [&id])?;
                evict_to(&tx, scope_principal.as_deref(), capacity.saturating_sub(cost))?;
                let insert_sql = format!(
                    "INSERT INTO {}(key,principal_hash,payload,digest,cost,used) VALUES(?1,?2,?3,?4,?5,?6)",
                    kind.table()
                );
                tx.execute(
                    &insert_sql,
                    params![
                        id,
                        principal_hash,
                        value,
                        digest.as_slice(),
                        cost as i64,
                        used as i64
                    ],
                )?;
                let total = query_used_bytes(&tx, scope_principal.as_deref())?;
                tx.commit()?;
                total
            }
        };
        state.used = new_used;
        Ok(true)
    }

    /// Invalidates all entries (for the bound principal when scoped, or all entries otherwise)
    /// atomically and advances the cache generation.
    pub fn clear(&self) -> rusqlite::Result<u64> {
        let mut state = self.state.lock().expect("cache mutex poisoned");
        state.epoch = state.epoch.wrapping_add(1);
        state.used = 0;
        state.pending_used.clear();
        let epoch = state.epoch;
        let scope_principal = state.scope_principal.clone();
        match &mut state.backend {
            Backend::Memory(entries) => entries.clear(),
            Backend::Disk(conn) => {
                let tx = conn.transaction()?;
                if let Some(principal) = scope_principal.as_deref() {
                    tx.execute("DELETE FROM blocks WHERE principal_hash = ?1", [principal])?;
                    tx.execute(
                        "DELETE FROM shard_indexes WHERE principal_hash = ?1",
                        [principal],
                    )?;
                    tx.execute(
                        "UPDATE principal_policy SET epoch = ?1 WHERE principal_hash = ?2",
                        params![epoch as i64, principal],
                    )?;
                } else {
                    tx.execute("DELETE FROM blocks", [])?;
                    tx.execute("DELETE FROM shard_indexes", [])?;
                    tx.execute(
                        "UPDATE cache_state SET epoch = ?1 WHERE singleton = 1",
                        [epoch as i64],
                    )?;
                }
                tx.commit()?;
            }
        }
        Ok(state.epoch)
    }

    pub fn epoch(&self) -> u64 {
        self.state.lock().expect("cache mutex poisoned").epoch
    }

    #[cfg(test)]
    pub(crate) fn disk_full_for_test(data_dir: &Path) -> rusqlite::Result<Self> {
        let cache = Self::open_with_capacity(data_dir, true, DEFAULT_CAPACITY_BYTES)?;
        {
            let state = cache.state.lock().expect("cache mutex poisoned");
            if let Backend::Disk(conn) = &state.backend {
                // Fail every block/index INSERT deterministically regardless of payload size or
                // free pages inside already-allocated SQLite pages.
                conn.execute_batch(
                    "CREATE TRIGGER omo_test_disk_full BEFORE INSERT ON blocks \
                     BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END; \
                     CREATE TRIGGER omo_test_index_disk_full BEFORE INSERT ON shard_indexes \
                     BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END;",
                )?;
            }
        }
        Ok(cache)
    }

    /// Logical key plus payload and shard-index bytes currently charged against quota.
    pub fn used_bytes(&self) -> usize {
        self.state.lock().expect("cache mutex poisoned").used
    }

    pub fn capacity_bytes(&self) -> usize {
        self.state.lock().expect("cache mutex poisoned").capacity
    }

    /// Main SQLite database and WAL file size, when persistence is enabled.
    pub fn disk_bytes(&self) -> u64 {
        self.path.as_ref().map_or(0, |path| {
            let main = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let wal = PathBuf::from(format!("{}-wal", path.display()));
            main.saturating_add(fs::metadata(wal).map(|m| m.len()).unwrap_or(0))
        })
    }
}

fn open_and_init_db(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    set_private_file(path).map_err(io_error)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS blocks (
            key BLOB PRIMARY KEY NOT NULL,
            principal_hash TEXT NOT NULL DEFAULT '',
            payload BLOB NOT NULL,
            digest BLOB NOT NULL,
            cost INTEGER NOT NULL,
            used INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS shard_indexes (
            key BLOB PRIMARY KEY NOT NULL,
            principal_hash TEXT NOT NULL DEFAULT '',
            payload BLOB NOT NULL,
            digest BLOB NOT NULL,
            cost INTEGER NOT NULL,
            used INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS cache_state (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            epoch INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO cache_state(singleton, epoch) VALUES(1, 0);
         CREATE TABLE IF NOT EXISTS principal_policy (
            principal_hash TEXT PRIMARY KEY NOT NULL,
            enabled INTEGER NOT NULL,
            capacity_bytes INTEGER NOT NULL,
            epoch INTEGER NOT NULL
         );",
    )?;
    // Migrate pre-010-review tables that lacked `principal_hash`.
    let has_principal: bool = conn
        .prepare("PRAGMA table_info(blocks)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|column| column == "principal_hash");
    if !has_principal {
        conn.execute(
            "ALTER TABLE blocks ADD COLUMN principal_hash TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(conn)
}

fn read_persisted_epoch(conn: &Connection, scope_principal: Option<&str>) -> rusqlite::Result<u64> {
    if let Some(principal) = scope_principal {
        let value: Option<i64> = conn
            .query_row(
                "SELECT epoch FROM principal_policy WHERE principal_hash = ?1",
                [principal],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(u64::MAX))
    } else {
        let value: i64 = conn.query_row(
            "SELECT epoch FROM cache_state WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(value).unwrap_or(u64::MAX))
    }
}

fn query_used_bytes(conn: &Connection, scope_principal: Option<&str>) -> rusqlite::Result<usize> {
    let (blocks, indexes): (i64, i64) = if let Some(principal) = scope_principal {
        (
            conn.query_row(
                "SELECT COALESCE(SUM(cost), 0) FROM blocks WHERE principal_hash = ?1",
                [principal],
                |r| r.get(0),
            )?,
            conn.query_row(
                "SELECT COALESCE(SUM(cost), 0) FROM shard_indexes WHERE principal_hash = ?1",
                [principal],
                |r| r.get(0),
            )?,
        )
    } else {
        (
            conn.query_row("SELECT COALESCE(SUM(cost), 0) FROM blocks", [], |r| {
                r.get(0)
            })?,
            conn.query_row(
                "SELECT COALESCE(SUM(cost), 0) FROM shard_indexes",
                [],
                |r| r.get(0),
            )?,
        )
    };
    let blocks = usize::try_from(blocks).unwrap_or(usize::MAX);
    let indexes = usize::try_from(indexes).unwrap_or(usize::MAX);
    Ok(blocks.saturating_add(indexes))
}

fn query_max_clock(conn: &Connection, scope_principal: Option<&str>) -> rusqlite::Result<u64> {
    let (blocks, indexes): (i64, i64) = if let Some(principal) = scope_principal {
        (
            conn.query_row(
                "SELECT COALESCE(MAX(used), 0) FROM blocks WHERE principal_hash = ?1",
                [principal],
                |r| r.get(0),
            )?,
            conn.query_row(
                "SELECT COALESCE(MAX(used), 0) FROM shard_indexes WHERE principal_hash = ?1",
                [principal],
                |r| r.get(0),
            )?,
        )
    } else {
        (
            conn.query_row("SELECT COALESCE(MAX(used), 0) FROM blocks", [], |r| {
                r.get(0)
            })?,
            conn.query_row(
                "SELECT COALESCE(MAX(used), 0) FROM shard_indexes",
                [],
                |r| r.get(0),
            )?,
        )
    };
    Ok(u64::try_from(blocks.max(indexes)).unwrap_or(0))
}

fn evict_memory(entries: &mut HashMap<(EntryKind, Vec<u8>), Entry>, used: &mut usize, target: usize) {
    while *used > target {
        let Some(key) = entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(entry) = entries.remove(&key) {
            *used = used.saturating_sub(entry.cost);
        }
    }
}

fn flush_pending_used(
    conn: &Connection,
    pending: &mut HashMap<(EntryKind, Vec<u8>), u64>,
) -> rusqlite::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    for ((kind, key), used) in pending.drain() {
        let sql = format!("UPDATE {} SET used = ?2 WHERE key = ?1", kind.table());
        conn.execute(&sql, params![key, used as i64])?;
    }
    Ok(())
}

impl Drop for BlockCache {
    fn drop(&mut self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let State {
            backend,
            pending_used,
            ..
        } = &mut *state;
        if let Backend::Disk(conn) = backend {
            if pending_used.is_empty() {
                return;
            }
            if let Ok(tx) = conn.unchecked_transaction() {
                if flush_pending_used(&tx, pending_used).is_ok() {
                    let _ = tx.commit();
                }
            }
        }
    }
}

fn oldest_entry(
    tx: &Transaction<'_>,
    kind: EntryKind,
    scope_principal: Option<&str>,
) -> rusqlite::Result<Option<(Vec<u8>, i64, i64)>> {
    if let Some(principal) = scope_principal {
        let sql = format!(
            "SELECT key, cost, used FROM {} WHERE principal_hash = ?1 ORDER BY used ASC, key ASC LIMIT 1",
            kind.table()
        );
        tx.query_row(&sql, [principal], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
    } else {
        let sql = format!(
            "SELECT key, cost, used FROM {} ORDER BY used ASC, key ASC LIMIT 1",
            kind.table()
        );
        tx.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
    }
}

fn evict_to(
    tx: &Transaction<'_>,
    scope_principal: Option<&str>,
    target: usize,
) -> rusqlite::Result<()> {
    let mut used = query_used_bytes(tx, scope_principal)?;
    while used > target {
        let oldest_block = oldest_entry(tx, EntryKind::Block, scope_principal)?;
        let oldest_index = oldest_entry(tx, EntryKind::Index, scope_principal)?;
        let victim = match (oldest_block, oldest_index) {
            (Some(b), Some(i)) => {
                if b.2 <= i.2 {
                    Some((EntryKind::Block, b.0, b.1))
                } else {
                    Some((EntryKind::Index, i.0, i.1))
                }
            }
            (Some(b), None) => Some((EntryKind::Block, b.0, b.1)),
            (None, Some(i)) => Some((EntryKind::Index, i.0, i.1)),
            (None, None) => None,
        };
        let Some((kind, key, cost)) = victim else {
            break;
        };
        let sql = format!("DELETE FROM {} WHERE key = ?1", kind.table());
        tx.execute(&sql, [&key])?;
        used = used.saturating_sub(usize::try_from(cost).unwrap_or(usize::MAX));
    }
    Ok(())
}

fn io_error(error: std::io::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}
#[cfg(not(unix))]
fn set_private_dir(_: &Path) -> std::io::Result<()> {
    Ok(())
}
#[cfg(unix)]
fn set_private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}
#[cfg(not(unix))]
fn set_private_file(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn key(principal: &str, generation: &str, index: u64) -> BlockKey {
        BlockKey {
            principal_hash: principal.into(),
            bucket: "bucket".into(),
            object_key: "array/0".into(),
            generation: generation.into(),
            metadata_digest: [7; 32],
            inner_indices: vec![index],
        }
    }

    fn idx_key(principal: &str, generation: &str, start: u64, end: u64) -> IndexKey {
        IndexKey {
            principal_hash: principal.into(),
            bucket: "bucket".into(),
            object_key: "array/0".into(),
            generation: generation.into(),
            metadata_digest: [7; 32],
            range_start: start,
            range_end: end,
        }
    }

    #[test]
    fn zarr_cache_persists_verified_blocks_and_isolates_principals_and_versions() {
        let dir = tempdir().unwrap();
        let cache = BlockCache::open(dir.path(), true).unwrap();
        let a = key("principal-a-hash", "10", 2);
        assert!(cache.put(&a, b"compressed block").unwrap());
        assert_eq!(
            cache.get(&a).unwrap().as_deref(),
            Some(&b"compressed block"[..])
        );
        assert!(
            cache
                .get(&key("principal-b-hash", "10", 2))
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .get(&key("principal-a-hash", "11", 2))
                .unwrap()
                .is_none()
        );
        drop(cache);
        let reopened = BlockCache::open(dir.path(), true).unwrap();
        assert_eq!(
            reopened.get(&a).unwrap().as_deref(),
            Some(&b"compressed block"[..])
        );
        assert!(reopened.disk_bytes() > 0);
    }

    #[test]
    fn zarr_cache_persists_quota_above_128mib_and_shard_indexes_at_canonical_path() {
        let dir = tempdir().unwrap();
        let quota_512m: u64 = 512 * 1024 * 1024;
        let db = BlockCache::db_path(dir.path());
        assert_eq!(db, dir.path().join("cache").join("zarr.sqlite"));
        assert!(!db.exists());

        // Opening for a principal before persistence is enabled creates no SQLite file.
        let (mem, enabled, _) = BlockCache::open_for_principal(dir.path(), "principal-a").unwrap();
        assert!(!enabled);
        assert!(!db.exists());
        drop(mem);

        let cache_a =
            BlockCache::configure_for_principal(dir.path(), "principal-a", true, quota_512m)
                .unwrap();
        assert!(db.is_file());
        assert_eq!(cache_a.capacity_bytes(), quota_512m as usize);
        let ik = idx_key("principal-a", "10", 900, 1024);
        assert!(cache_a.put_index_at_epoch(&ik, b"shard-index-bytes", cache_a.epoch()).unwrap());
        assert!(cache_a.used_bytes() > b"shard-index-bytes".len());

        // Principal B shares the same canonical file without seeing or disturbing A's policy/data.
        let cache_b =
            BlockCache::configure_for_principal(dir.path(), "principal-b", true, 256 * 1024 * 1024)
                .unwrap();
        assert_eq!(cache_b.used_bytes(), 0);
        assert!(cache_b.get_index(&ik).unwrap().is_none());
        let bk_b = key("principal-b", "10", 0);
        assert!(cache_b.put(&bk_b, b"b-compressed").unwrap());

        // Disabling B clears B's disk entries while leaving A's policy & index intact.
        drop(cache_b);
        let _ = BlockCache::configure_for_principal(dir.path(), "principal-b", false, 0).unwrap();
        drop(cache_a);

        // Restarting restores A's >128 MiB quota, enabled flag, and verified shard index.
        let (reopened_a, enabled_a, cap_a) =
            BlockCache::open_for_principal(dir.path(), "principal-a").unwrap();
        assert!(enabled_a);
        assert_eq!(cap_a, quota_512m);
        assert_eq!(reopened_a.capacity_bytes(), quota_512m as usize);
        assert_eq!(
            reopened_a.get_index(&ik).unwrap().as_deref(),
            Some(&b"shard-index-bytes"[..])
        );

        let (reopened_b, enabled_b, _) =
            BlockCache::open_for_principal(dir.path(), "principal-b").unwrap();
        assert!(!enabled_b);
        assert!(reopened_b.get(&bk_b).unwrap().is_none());
    }

    #[test]
    fn zarr_cache_evicts_lru_and_skips_oversized_blocks() {
        let dir = tempdir().unwrap();
        let sample = key("p", "1", 0);
        let cost = sample.accounted_len() + 8;
        let cache = BlockCache::open_with_capacity(dir.path(), true, cost * 2).unwrap();
        assert!(cache.put(&sample, b"12345678").unwrap());
        let second = key("p", "1", 1);
        assert!(cache.put(&second, b"abcdefgh").unwrap());
        assert!(cache.get(&sample).unwrap().is_some());
        assert!(cache.put(&key("p", "1", 2), b"ijklmnop").unwrap());
        assert!(cache.get(&second).unwrap().is_none());
        assert!(cache.get(&key("p", "1", 2)).unwrap().is_some());
        assert!(!cache.put(&key("p", "1", 4), &[0; 1024]).unwrap());
        assert!(cache.used_bytes() <= cache.capacity_bytes());
    }

    #[test]
    fn zarr_cache_deferred_recency_survives_drop_and_orders_next_eviction() {
        let dir = tempdir().unwrap();
        let first = key("p", "1", 0);
        let second = key("p", "1", 1);
        let third = key("p", "1", 2);
        let cost = first.accounted_len() + 8;
        {
            let cache = BlockCache::open_with_capacity(dir.path(), true, cost * 2).unwrap();
            assert!(cache.put(&first, b"12345678").unwrap());
            assert!(cache.put(&second, b"abcdefgh").unwrap());
            assert!(cache.get(&first).unwrap().is_some());
        }
        let reopened = BlockCache::open_with_capacity(dir.path(), true, cost * 2).unwrap();
        assert!(reopened.put(&third, b"ijklmnop").unwrap());
        assert!(reopened.get(&first).unwrap().is_some());
        assert!(reopened.get(&second).unwrap().is_none());
        assert!(reopened.get(&third).unwrap().is_some());
    }

    #[test]
    fn zarr_cache_clear_generation_survives_reopen() {
        let dir = tempdir().unwrap();
        let cache = BlockCache::open(dir.path(), true).unwrap();
        let prior = cache.epoch();
        assert_eq!(cache.clear().unwrap(), prior + 1);
        drop(cache);
        let reopened = BlockCache::open(dir.path(), true).unwrap();
        assert_eq!(reopened.epoch(), prior + 1);
        assert!(
            !reopened
                .put_at_epoch(&key("p", "1", 0), b"stale", prior)
                .unwrap()
        );
    }

    #[test]
    fn zarr_cache_rejects_corrupt_persistent_payload() {
        let dir = tempdir().unwrap();
        let cache = BlockCache::open(dir.path(), true).unwrap();
        let k = key("p", "1", 0);
        assert!(cache.put(&k, b"trusted").unwrap());
        let db = Connection::open(cache.path.as_ref().unwrap()).unwrap();
        db.execute(
            "UPDATE blocks SET payload = ?2 WHERE key = ?1",
            params![k.encode(), b"corrupt"],
        )
        .unwrap();
        assert!(cache.get(&k).unwrap().is_none());
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn zarr_fault_disk_full_rejects_new_block_without_partial_state() {
        let dir = tempdir().unwrap();
        let cache = BlockCache::open_with_capacity(dir.path(), true, 64 * 1024 * 1024).unwrap();
        let existing = key("p", "1", 0);
        assert!(cache.put(&existing, b"existing-verified-block").unwrap());
        let used_before = cache.used_bytes();

        // Cap the SQLite page count at the current size to simulate a full filesystem.
        {
            let state = cache.state.lock().unwrap();
            let Backend::Disk(conn) = &state.backend else {
                panic!("persistent cache must use disk backend");
            };
            let page_count: i64 = conn
                .pragma_query_value(None, "page_count", |row| row.get(0))
                .unwrap();
            conn.pragma_update(None, "max_page_count", page_count)
                .unwrap();
        }

        let new_key = key("p", "1", 1);
        let large = vec![0x5au8; 2 * 1024 * 1024];
        let error = cache.put(&new_key, &large).unwrap_err();
        assert!(matches!(error, rusqlite::Error::SqliteFailure(..)));
        assert_eq!(
            cache.get(&existing).unwrap().as_deref(),
            Some(&b"existing-verified-block"[..])
        );
        assert_eq!(cache.get(&new_key).unwrap(), None);
        assert_eq!(cache.used_bytes(), used_before);
    }

    #[test]
    fn zarr_cache_memory_mode_clear_releases_entries_and_advances_epoch() {
        let cache = BlockCache::memory_only();
        let k = key("p", "1", 0);
        cache.put(&k, b"memory only").unwrap();
        assert_eq!(cache.get(&k).unwrap().as_deref(), Some(&b"memory only"[..]));
        let old = cache.epoch();
        assert_eq!(cache.clear().unwrap(), old + 1);
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.get(&k).unwrap().is_none());
        assert!(!cache.put_at_epoch(&k, b"stale", old).unwrap());
        assert!(cache.put_at_epoch(&k, b"fresh", old + 1).unwrap());
    }
}
