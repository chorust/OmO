# Contract: Materialized Snapshot Store & `omo-snapshot-sidecar/1`

Extends [M0 export protocol](../../001-m0-skeleton-engine/contracts/export-protocol.md) and [M1 `omo-export-sidecar/2`](../../002-m1-station-time-series/contracts/export-sidecar-v2.md) for content-addressed local Parquet materializations (`FR-011`..`FR-015`, `FR-020`, `SC-004`, `SC-007`).

## Store Directory Layout (inside `config.data_dir`)

```text
<data_dir>/
├── snapshots/
│   ├── .locks/
│   │   └── <canonical_request_hash>.lock      # Exclusive OS file lock (std::fs::File::lock)
│   ├── <snapshot_id>.parquet                  # Committed Parquet artifact
│   ├── <snapshot_id>.parquet.omo.json         # Single commit point (omo-snapshot-sidecar/1)
│   └── .<snapshot_id>.parquet.omo-tmp-<id>/   # Transient staging dir (.omo-owner marker)
└── inputs/
    ├── boundaries/<sha256>.<ext>              # Staged local GeoJSON / GeoParquet polygons
    └── tables/<sha256>.<ext>                  # Staged local CSV / Parquet auxiliary tables
```

- **Isolation from ephemeral worker results**: `<data_dir>/snapshots/` is distinct from `<data_dir>/results/g<gen>/`. Stale-generation reaping in `SupervisorCore` MUST NEVER delete files inside `<data_dir>/snapshots/` or `<data_dir>/inputs/`.
- **DuckDB `allowed_directories` compatibility**: Both directories live inside `config.data_dir`, which is already whitelisted before `SET lock_configuration = true;` in `open_bootstrapped`.

## Canonical Request Hashing & `snapshot_id`

1. Every materializable request (`archive_materialize`, `spatial_aggregate`, `event_composite`) converts to a versioned `CanonicalSnapshotKey` JSON object with:
   - explicit `key_version: 1` and `kind`;
   - lexicographically sorted object keys (via `BTreeMap` serialization);
   - floats canonicalized (`-0.0` → `0.0`, finite check);
   - catalog entry ID(s), catalog version, variable(s), rollup mode & `djf_year_convention`, exact UTC `[start, end]`, normalized spatial scope (sorted lon spans or `stations_sha256`), and operator parameters, parent snapshot IDs and digests, and boundary and auxiliary table digests. Exclude budgets and refresh controls.
2. `canonical_request_hash = sha256_hex(canonical_json_bytes)` (64 lowercase hex characters).
3. Assign each publication a distinct `snapshot_id = snap-<request_hash>-<revision_uuid>` using the workspace UUID dependency. The sidecar stores the data SHA-256 independently. An existing ID always resolves to the same bytes and provenance.

## Atomic Commit, Concurrency & Startup Recovery (`FR-012`, `SC-007`)

1. **Per-key serialization**: Acquire exclusive lock on `<data_dir>/snapshots/.locks/<canonical_request_hash>.lock` before cache lookup, staging, and commit.
2. **Cache-hit fast path** (`force_refresh == false`):
   - Enumerate committed sidecars for the full request hash under the request lock. Choose the largest `revision` for that request hash and validate its schema and hash. Allocate `revision` as one plus the highest committed revision under the request lock, with checked arithmetic. A UUID prevents ID reuse after GC.
   - Stream-hash `<snapshot_id>.parquet` and confirm SHA-256 equals `/data/sha256`.
   - If valid → release lock and return immediately with `cache_hit: true` and `0` remote requests.
   - If missing or incomplete → proceed to materialization. If sidecar exists with mismatched Parquet hash and `force_refresh == false` → fail with `FailKind::SnapshotCorrupt` (never silently serve corrupted data).
3. **Atomic commit protocol** (reuses `omo_engine::export::commit_staged` verbatim):
   - Stage Parquet to `.<snapshot_id>.parquet.omo-tmp-<id>/data` with `.omo-owner` (`omo-export-staging/1\n`).
   - Stream-hash staged `data`, build `omo-snapshot-sidecar/1`, write `staging/sidecar`, `fsync` both files and staging dir.
   - Step 1: sync staging and confirm the target ID is unused. Publish with `overwrite_confirmed = false`, including for a refresh.
   - Step 2: `rename(staging/data, <snapshot_id>.parquet)`.
   - Step 3 (single commit point): `rename(staging/sidecar, <snapshot_id>.parquet.omo.json)` + parent directory `fsync`.
   - Clean up staging. Cross-filesystem `EXDEV` fails explicitly. A refresh failure leaves the old revision readable.
4. **Startup recovery scan**:
   - `omo_protocol::export::is_supported_sidecar_schema` accepts `"omo-snapshot-sidecar/1"` alongside `omo-export-sidecar/{1,2,3}`.
   - Reuse the shared classifier in `omo_protocol::export::recovery`. Snapshot recovery collects or removes leftovers under the same request lock as publication and skips active writers.
     - Killed at `step1` or `step2` → `ExportVerdict::Incomplete` (`is_saved == false`), never exposed as a cache hit.
     - Killed after `step3` → `ExportVerdict::Finished` (`is_saved == true`), removes transient leftovers cleanly.

## JSON Schema (`omo-snapshot-sidecar/1`)

```json
{
  "schema": "omo-snapshot-sidecar/1",
  "snapshot_id": "snap-7a91f0c2e41b8d337a91f0c2e41b8d337a91f0c2e41b8d337a91f0c2e41b8d33-018f6e0e-80c2-49e6-aab4-3ac43e174c3d",
  "revision": 1,
  "snapshot_kind": "archive_grid_rollup",
  "canonical_request_hash": "7a91f0c2e41b8d337a91f0c2e41b8d337a91f0c2e41b8d337a91f0c2e41b8d33",
  "created_at": "2026-12-06T08:00:00Z",
  "data": {
    "file": "snap-7a91f0c2e41b8d337a91f0c2e41b8d337a91f0c2e41b8d337a91f0c2e41b8d33-018f6e0e-80c2-49e6-aab4-3ac43e174c3d.parquet",
    "format": "PARQUET",
    "sha256": "e3b0c44298fc1c149afbf4c8996fb924...",
    "bytes": 1843200,
    "rows": 36105,
    "columns": [
      { "name": "variable", "type": "VARCHAR" },
      { "name": "lat", "type": "DOUBLE" },
      { "name": "lon", "type": "DOUBLE" },
      { "name": "time_bucket", "type": "VARCHAR" },
      { "name": "year", "type": "INTEGER" },
      { "name": "season", "type": "VARCHAR" },
      { "name": "value", "type": "DOUBLE" },
      { "name": "sample_count", "type": "BIGINT" },
      { "name": "min_value", "type": "DOUBLE" },
      { "name": "max_value", "type": "DOUBLE" }
    ]
  },
  "time_coverage": {
    "min_time": "2021-12-01T00:00:00Z",
    "max_time": "2022-02-28T23:00:00Z"
  },
  "catalog": {
    "entry_ids": ["copernicus_era5.precipitation"],
    "version": "2026-12-06.1",
    "variables": [{ "name": "precipitation", "unit": "mm" }],
    "rollup": { "kind": "seasonal", "op": "sum", "djf_year_convention": "jan_feb_year" }
  },
  "spatial_scope": {
    "kind": "regional_bbox",
    "lat_min": 18.0,
    "lat_max": 54.0,
    "lon_spans": [[73.0, 135.0]]
  },
  "sources": {
    "objects": [
      {
        "url": "s3://openmeteo/data/copernicus_era5/precipitation/year_2021.om",
        "object_id": "sha256:...",
        "object_version": null,
        "clamped_start_utc": "2021-12-01T00:00:00Z",
        "clamped_end_utc": "2021-12-31T23:00:00Z"
      }
    ],
    "static_meta_data_end_time": "2026-11-30T00:00:00Z"
  },
  "scan_metrics": {
    "objects_completed": 5,
    "file_read_calls": 42,
    "remote_bytes": 4194304,
    "byte_scope": "duckomo_file_interface",
    "transport_bytes": null,
    "elapsed_ms": 6210
  },
  "lineage": {
    "parent_snapshots": [],
    "stations": null,
    "boundary": null,
    "auxiliary_table": null
  },
  "parameters": {},
  "diagnostics": [],
  "engine": {
    "duckdb_version": "v2.0.0",
    "duckomo_version": "v0.4.0",
    "channel": "community-signed",
    "artifact_sha256": "..."
  },
  "attribution": [
    "Weather data by Open-Meteo.com (CC BY 4.0, https://open-meteo.com/en/licence)",
    "Generated using Copernicus Climate Change Service information (ERA5 reanalysis)...",
    "Modified: historical archive extraction, temporal aggregation, and spatial analysis by omobench"
  ]
}
```

- `/data/sha256` matches the exact JSON pointer checked by `omo_protocol::export::recovery::is_saved`.
- For derived snapshots (`polygon_aggregate`, `event_composite`), `sources.objects` is `[]`, `scan_metrics.file_read_calls == 0`, `scan_metrics.remote_bytes == 0`, `lineage.parent_snapshots` records parent `(snapshot_id, parquet_sha256, canonical_request_hash)`, and `attribution` merges parent attributions + omobench modification notice.

## Store Management Operations (`FR-015`, 100% Offline)

- `snapshot_list`: returns committed snapshots sorted by `(created_at, snapshot_id)` descending, with recovery status on request. Page the listing to stay within `MAX_FRAME_LEN`.
- `snapshot_inspect`: returns full parsed sidecar JSON for one `snapshot_id`.
- `snapshot_verify`: re-hashes Parquet file(s) and checks sidecar schema and each parent’s recorded digest; returns per-snapshot `{ snapshot_id, status: "ok" | "corrupt" | "missing_parent", detail? }`.
- `snapshot_export`: copies Parquet + sidecar to an absolute target path using `commit_staged` (requiring `overwrite_confirmed` if target exists; failing on `EXDEV`).
- `snapshot_gc`: previews or deletes explicit IDs and removes the sidecar before Parquet under the request lock. Protect parents referenced by retained derived snapshots and coordinate lineage checks and publication under store-wide exclusion. Pruning incomplete staging requires an owned marker and the relevant request lock. Notebook references outside this store are opaque to 004.
- `snapshot_query`: projects or pages one committed Parquet snapshot by ID and returns a bounded Arrow IPC `ResultRef`. The worker builds the local query from the verified store path and validated column identifiers. It holds the request lock across verification and reading. Use a stable order with each kind’s natural key: `(variable, station_id, valid_time or time_bucket)` for stations, `(variable, lat, lon, valid_time or time_bucket)` for grids, `(variable, feature_id, time_bucket)` for polygons, and the entity and slice keys for composites. The SC-004 latency target applies to the declared benchmark workload.
