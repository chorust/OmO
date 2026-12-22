# Contract: Worker Protocol v1 Extensions, BlockArena & Local Tile Proxy (009)

**Feature**: `009-unified-tile-source-wgsl-map` | **Date**: 2026-12-16 | **Protocol Version**: `1` (additive)

All control-plane messages travel over the existing framed stdio transport (`crates/omo-protocol/src/frame.rs`: 4-byte LE length prefix + UTF-8 JSON `Envelope`, `MAX_FRAME_LEN = 16 MiB`). Raw raster, scalar, and tile payloads **never** travel inside stdio JSON frames.

---

## 1. Control-Plane Request & Response Kinds

All new request kinds are tracked in `omo-worker::server::is_plain_result_request` and `omo-app::host::supervisor::is_tracked_request`, carry `(worker_generation, job_id, request_id)`, and honor existing 3-level cancellation (`interrupt` -> drain -> kill).

### 1.1 `source_register`

Registers or updates a declarative `DataSourceSpec` in `EngineBackend::sources`.

- **Request body**:
  ```json
  {
    "source_id": "era5_t2m_2026",
    "spec": {
      "kind": "web_tile",
      "url_template": "[https://tiles.example.com/terrain/](https://tiles.example.com/terrain/){z}/{x}/{y}.png",
      "scheme": "xyz",
      "auth_profile": "mapbox_default",
      "min_zoom": 0,
      "max_zoom": 14,
      "decoder": {
        "kind": "linear_rgb",
        "weights": [6553.6, 25.6, 0.1],
        "offset": -10000.0,
        "no_data_rgb": null
      }
    }
  }
  ```
- **Validation**:
  - `source_id` matches `[A-Za-z0-9_-]{1,64}`.
  - `WebTile.url_template` uses `http://` or `https://` and contains `{z}`, `{x}`, `{y}` placeholders.
  - `WebTile.auth_profile`, if present, resolves only against local worker auth config; plaintext tokens/keys in `spec` are rejected or stripped before hashing/logging.
  - `ValueDecoderSpec` invariants validated (`PaletteLut.stops.len() >= 2`, strictly increasing values, finite `max_dist > 0.0`).
- **Response (`result` body)**:
  ```json
  {
    "request_id": 42,
    "descriptor": {
      "source_id": "era5_t2m_2026",
      "source_hash": "<64-char sha256>",
      "provenance": "encoded_numeric",
      "decoder": { "kind": "linear_rgb", "weights": [6553.6, 25.6, 0.1], "offset": -10000.0, "no_data_rgb": null },
      "min_zoom": 0,
      "max_zoom": 14,
      "supports_numeric_compute": true
    }
  }
  ```
- **Errors**: `FailKind::InvalidArgument` on malformed `source_id`, URL template, or decoder invariants; `FailKind::NotFound` on missing `auth_profile` or local `.pmtiles` path.

### 1.2 `block_acquire`

Acquires scalar fields or raw tile blocks for a registered source and viewport/ROI, writing payloads into `BlockArena` (Phase 1–2) or serving them over `LocalHttp` (Phase 3).

- **Request body**:
  ```json
  {
    "source_id": "forecast_t2m",
    "transport": "arena_slice",
    "bbox": { "lat_min": 20.0, "lat_max": 45.0, "lon_segments": [[100.0, 130.0]] },
    "zoom": 5,
    "tiles": [{ "z": 5, "x": 25, "y": 12 }]
  }
  ```
- **Response (`result` body)**:
  ```json
  {
    "request_id": 43,
    "blocks": [
      {
        "block_id": "blk_01",
        "source_id": "forecast_t2m",
        "generation": 3,
        "provenance": "native_numeric",
        "geometry": { "kind": "o1280_band", "row_start": 400, "row_end": 820 },
        "pixel_format": "r32_float",
        "decoder": { "kind": "identity_float", "dtype": "f32", "scale": 1.0, "offset": 0.0, "no_data": null },
        "transport": {
          "kind": "arena_slice",
          "arena_path": "<data_dir>/results/g3/blocks.arena",
          "offset": 64,
          "byte_len": 524288
        },
        "content_sha256": "<64-char sha256>"
      }
    ],
    "cache_hits": 1,
    "cache_misses": 0
  }
  ```
- **Offline & Error Behavior**:
  - If a `WebTile` tile is present in `tile_cache.sqlite`, `block_acquire` returns it with `0` network calls even when offline.
  - Uncached remote fetches while offline fail with `FailKind::Capability` (`"remote data unavailable"`) without mutating existing cache entries.

### 1.3 `source_export_arrow`

Decodes a registered non-`DisplayOnly` source over an ROI via `CpuValueDecoder` and materializes a generation-scoped Arrow IPC `ResultRef` for DuckDB SQL or local model inference.

- **Request body**:
  ```json
  {
    "source_id": "terrain_rgb",
    "roi_bbox": { "lat_min": 30.0, "lat_max": 32.0, "lon_segments": [[118.0, 120.0]] },
    "zoom": 8,
    "max_rows": 500000
  }
  ```
- **Response (`result` body)**:
  ```json
  {
    "request_id": 44,
    "result_ref": { "id": "...", "generation": 3, "path": "...", "rows": 65536, "schema_hash": "...", "truncated": false, "limits": { "rows": 500000, "bytes": 67108864 } },
    "provenance": "encoded_numeric",
    "decode_stats": {
      "total_px": 65536,
      "valid_px": 65536,
      "rejected_dist_px": 0,
      "rejected_isolated_px": 0,
      "alpha_zero_px": 0
    }
  }
  ```
- **DisplayOnly Guard**: If the target source has `provenance == ValueProvenance::DisplayOnly`, `omo-worker` MUST fail immediately with `FailKind::InvalidArgument` (`"display_only source cannot be exported as numeric data"`).

### 1.4 `compute_validate`

Validates a `ComputeGraph` against currently registered sources, checks acyclicity and `DisplayOnly` guards, and computes propagated `ValueProvenance`.

- **Request body**: `{ "graph": <ComputeGraph> }`
- **Response (`result` body)**:
  ```json
  {
    "request_id": 45,
    "valid": true,
    "output_provenance": "palette_decoded",
    "topo_order": ["s_om", "s_radar", "diff", "color"]
  }
  ```
- **Errors**: `FailKind::InvalidArgument` on cycle, missing node/source, `Colorize` fed into numeric op, or `DisplayOnly` source referenced by `Binary`/`Mask`.

---

## 2. Generation-Scoped `BlockArena` Lifecycle

- Path: `<session_tmp>/results/g{generation}/blocks.arena` (or `blocks_{seq}.arena` upon soft-cap rotation at default `256 MiB`).
- Alignment: Every block record starts on a 64-byte boundary; payload begins at `record_start + 64`.
- Concurrency: Single writer (`omo-worker`), append-only; `omo-app::host` maps read-only via `memmap2::Mmap` and verifies `offset + byte_len <= map.len()` and header magic `"OMBA"` before reading.
- Cleanup: `omo-app::host::supervisor::remove_result_if_owned` allows `.arena` alongside `.arrow`, `.parquet`, `.png`, `.f32bin`, and recursively removes `results/g{old_gen}/` on worker crash, generation turnover, and app exit.

---

## 3. Single-File `TileProxy` Cache (`tile_cache.sqlite`)

- Path: `<data_dir>/cache/tile_cache.sqlite` (outside ephemeral `results/g{gen}/` so tiles survive worker restarts).
- Mode: SQLite WAL (`PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;`).
- Upstream HTTP policy (confined strictly to `omo-worker`):
  - Bounded concurrent fetches (default `8`), exponential backoff on network timeout / `429` / `5xx` (max 3 retries).
  - Conditional revalidation via `If-None-Match` (`etag`) when `expires_at` has elapsed; `304 Not Modified` refreshes `expires_at` and `last_used_at` without rewriting `bytes`.
  - LRU eviction keeps `SUM(byte_len) <= max_cache_bytes` (default `512 MiB`, evicting down to `85%` in one transaction).

---

## 4. Phase 3 Loopback Binary HTTP Endpoint (`BlockTransport::LocalHttp`)

- Bind address: strictly `127.0.0.1:0` (OS-assigned ephemeral port; binding `0.0.0.0` or non-loopback interfaces is forbidden).
- Session handshake: On worker bootstrap (Phase 3), `ready` event includes `{ "local_http": { "base_url": "http://127.0.0.1:<port>", "token": "<64-hex-char random>" } }`.
- Endpoints:
  - `GET /v1/blocks/{block_id}` (Header `Authorization: Bearer <token>` or query `?token=<token>`): streams raw block bytes with `Content-Type: application/octet-stream`, `ETag: "<content_sha256>"`, `Access-Control-Allow-Origin: *`.
  - `GET /v1/tiles/{source_id}/{z}/{x}/{y}` (same token check): serves raw tile bytes from `tile_cache.sqlite` (fetching via `TileProxy` on miss) with `Access-Control-Allow-Origin: *`, `X-Omo-Provenance: <provenance>`.
  - `OPTIONS` preflight returns `204 No Content` with `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Headers: Authorization`.
- Unauthorized or invalid token requests return `401 Unauthorized`.
