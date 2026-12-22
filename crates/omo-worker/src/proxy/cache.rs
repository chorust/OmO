//! SQLite backed storage for raw tile responses.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use super::TileKey;

pub const TILE_CACHE_FILE: &str = "tile_cache.sqlite";
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS tiles (
    source_hash TEXT NOT NULL,
    z INTEGER NOT NULL,
    x INTEGER NOT NULL,
    y INTEGER NOT NULL,
    content_type TEXT NOT NULL,
    bytes BLOB NOT NULL,
    byte_len INTEGER NOT NULL,
    etag TEXT,
    expires_at INTEGER,
    last_used_at INTEGER NOT NULL,
    PRIMARY KEY (source_hash, z, x, y)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_tiles_lru ON tiles (last_used_at ASC);
";

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("tile cache I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("tile cache SQLite operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("tile cache value is outside SQLite's integer range")]
    IntegerRange,
    #[error("tile cache integrity check failed: {0}")]
    Integrity(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedTile {
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub etag: Option<String>,
    pub expires_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub rows: u64,
    pub byte_len_sum: u64,
    pub max_cache_bytes: u64,
}

pub struct TileCache {
    connection: Connection,
    path: PathBuf,
    max_cache_bytes: u64,
}

impl TileCache {
    /// Open `<data_dir>/cache/tile_cache.sqlite`, creating the directory and database as needed.
    pub fn open_with_max_bytes(data_dir: &Path, max_cache_bytes: u64) -> Result<Self, CacheError> {
        let cache_dir = data_dir.join("cache");
        fs::create_dir_all(&cache_dir)?;
        let path = cache_dir.join(TILE_CACHE_FILE);
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;",
        )?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self {
            connection,
            path,
            max_cache_bytes,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read a tile and update its LRU timestamp. Expiration is returned to the caller for revalidation.
    pub fn get(&mut self, key: &TileKey) -> Result<Option<CachedTile>, CacheError> {
        let now = unix_ms()?;
        let cached = self
            .connection
            .query_row(
                "SELECT content_type, bytes, etag, expires_at FROM tiles
             WHERE source_hash = ?1 AND z = ?2 AND x = ?3 AND y = ?4",
                key_params(key),
                |row| {
                    Ok(CachedTile {
                        content_type: row.get(0)?,
                        bytes: row.get(1)?,
                        etag: row.get(2)?,
                        expires_at: row.get(3)?,
                    })
                },
            )
            .optional()?;
        if cached.is_some() {
            self.connection.execute(
                "UPDATE tiles SET last_used_at = ?5
                 WHERE source_hash = ?1 AND z = ?2 AND x = ?3 AND y = ?4",
                params![key.source_hash, key.z, key.x, key.y, now],
            )?;
        }
        Ok(cached)
    }

    /// Insert or replace a tile, then evict oldest rows in the same transaction when over budget.
    pub fn put(
        &mut self,
        key: &TileKey,
        content_type: &str,
        bytes: &[u8],
        etag: Option<&str>,
        expires_at: Option<i64>,
    ) -> Result<(), CacheError> {
        let byte_len = i64::try_from(bytes.len()).map_err(|_| CacheError::IntegerRange)?;
        let now = unix_ms()?;
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO tiles (source_hash, z, x, y, content_type, bytes, byte_len, etag, expires_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (source_hash, z, x, y) DO UPDATE SET
                 content_type = excluded.content_type, bytes = excluded.bytes,
                 byte_len = excluded.byte_len, etag = excluded.etag,
                 expires_at = excluded.expires_at, last_used_at = excluded.last_used_at",
            params![key.source_hash, key.z, key.x, key.y, content_type, bytes, byte_len, etag, expires_at, now],
        )?;

        let total: i64 =
            transaction.query_row("SELECT COALESCE(SUM(byte_len), 0) FROM tiles", [], |row| {
                row.get(0)
            })?;
        if u64::try_from(total).unwrap_or(0) > self.max_cache_bytes {
            let target =
                (self.max_cache_bytes / 100) * 85 + (self.max_cache_bytes % 100) * 85 / 100;
            loop {
                let current_total: i64 = transaction.query_row(
                    "SELECT COALESCE(SUM(byte_len), 0) FROM tiles",
                    [],
                    |row| row.get(0),
                )?;
                if u64::try_from(current_total).unwrap_or(0) <= target {
                    break;
                }
                let oldest: Option<(String, i64, i64, i64)> = transaction.query_row(
                    "SELECT source_hash, z, x, y FROM tiles ORDER BY last_used_at ASC, source_hash, z, x, y LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                ).optional()?;
                let Some((source_hash, z, x, y)) = oldest else {
                    break;
                };
                transaction.execute(
                    "DELETE FROM tiles WHERE source_hash = ?1 AND z = ?2 AND x = ?3 AND y = ?4",
                    params![source_hash, z, x, y],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Update freshness metadata after an upstream 304 response.
    pub fn refresh_not_modified(
        &mut self,
        key: &TileKey,
        expires_at: Option<i64>,
    ) -> Result<(), CacheError> {
        self.connection.execute(
            "UPDATE tiles SET expires_at = ?5, last_used_at = ?6
             WHERE source_hash = ?1 AND z = ?2 AND x = ?3 AND y = ?4",
            params![key.source_hash, key.z, key.x, key.y, expires_at, unix_ms()?],
        )?;
        Ok(())
    }

    pub fn stats(&self) -> Result<CacheStats, CacheError> {
        let (rows, bytes): (i64, i64) = self.connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(byte_len), 0) FROM tiles",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(CacheStats {
            rows: u64::try_from(rows).map_err(|_| CacheError::IntegerRange)?,
            byte_len_sum: u64::try_from(bytes).map_err(|_| CacheError::IntegerRange)?,
            max_cache_bytes: self.max_cache_bytes,
        })
    }

    pub fn integrity_check(&self) -> Result<(), CacheError> {
        let result: String = self
            .connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if result == "ok" {
            Ok(())
        } else {
            Err(CacheError::Integrity(result))
        }
    }
}

fn key_params(key: &TileKey) -> [&dyn rusqlite::ToSql; 4] {
    [&key.source_hash, &key.z, &key.x, &key.y]
}

fn unix_ms() -> Result<i64, CacheError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| CacheError::Io(std::io::Error::other(error)))?
        .as_millis();
    i64::try_from(millis).map_err(|_| CacheError::IntegerRange)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(x: u32) -> TileKey {
        TileKey {
            source_hash: "source".into(),
            z: 1,
            x,
            y: 0,
        }
    }

    #[test]
    fn wal_schema_put_get_and_304_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = TileCache::open_with_max_bytes(dir.path(), 100).unwrap();
        assert_eq!(cache.path().file_name().unwrap(), TILE_CACHE_FILE);
        let journal: String = cache
            .connection
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal.to_lowercase(), "wal");
        let synchronous: i64 = cache
            .connection
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(synchronous, 1);
        let busy_timeout: i64 = cache
            .connection
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);
        let schema: String = cache
            .connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tiles'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(schema.contains("WITHOUT ROWID"));
        let index: String = cache
            .connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_tiles_lru'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(index.contains("last_used_at ASC"));
        let tile = key(2);
        cache
            .put(&tile, "image/png", &[1, 2, 3], Some("tag"), Some(10))
            .unwrap();
        assert_eq!(
            cache.get(&tile).unwrap(),
            Some(CachedTile {
                content_type: "image/png".into(),
                bytes: vec![1, 2, 3],
                etag: Some("tag".into()),
                expires_at: Some(10),
            })
        );
        cache.refresh_not_modified(&tile, Some(20)).unwrap();
        assert_eq!(cache.get(&tile).unwrap().unwrap().expires_at, Some(20));
    }

    #[test]
    fn evicts_only_after_exceeding_max_cache_bytes_down_to_eighty_five_percent() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = TileCache::open_with_max_bytes(dir.path(), 10).unwrap();
        // 9 bytes is above 85% (8 bytes) but within max_cache_bytes (10 bytes): must not evict.
        cache
            .put(&key(1), "x", &[1, 2, 3, 4, 5], None, None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        cache.put(&key(2), "x", &[1, 2, 3, 4], None, None).unwrap();
        assert_eq!(cache.stats().unwrap().byte_len_sum, 9);
        assert!(cache.get(&key(1)).unwrap().is_some());
        assert!(cache.get(&key(2)).unwrap().is_some());

        // Touch key(1) so key(2) becomes oldest, then push total over max_cache_bytes (13 > 10).
        std::thread::sleep(std::time::Duration::from_millis(2));
        cache.get(&key(1)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        cache.put(&key(3), "x", &[1, 2, 3, 4], None, None).unwrap();
        // Evicting key(2) leaves 9 > 8 (85%), so eviction continues until <= 8 bytes.
        assert!(cache.get(&key(2)).unwrap().is_none());
        assert!(cache.stats().unwrap().byte_len_sum <= 8);
    }

    #[test]
    fn evicts_least_recently_used_to_eighty_five_percent_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = TileCache::open_with_max_bytes(dir.path(), 10).unwrap();
        cache.put(&key(1), "x", &[1, 2, 3, 4], None, None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        cache.put(&key(2), "x", &[1, 2, 3, 4], None, None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        cache.get(&key(1)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        cache.put(&key(3), "x", &[1, 2, 3, 4], None, None).unwrap();
        assert!(cache.get(&key(2)).unwrap().is_none());
        assert!(cache.get(&key(1)).unwrap().is_some());
        assert!(cache.get(&key(3)).unwrap().is_some());
        assert_eq!(cache.stats().unwrap().byte_len_sum, 8);
    }

    #[test]
    fn integrity_check_passes() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TileCache::open_with_max_bytes(dir.path(), 100).unwrap();
        cache.integrity_check().unwrap();
    }
}
