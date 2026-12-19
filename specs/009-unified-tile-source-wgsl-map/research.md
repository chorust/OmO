# Research: Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport

**Date**: 2026-12-16 | **Feature**: `009-unified-tile-source-wgsl-map` | **Spec**: [spec.md](spec.md)

Governing foundations:
- omobench Constitution `v2.0.0` ([constitution.md](../../.specify/memory/constitution.md)), ratified 2026-12-16 ([amendment](../../docs/decisions/constitution-2.0.0-amendment.md));
- omobench Roadmap `v1.2.0` ([roadmap.md](../../.specify/memory/roadmap.md));
- M2 primary-source NSH & geospatial audit ([research-nsh-geospatial.md](../../docs/m2/research-nsh-geospatial.md), [003 research.md](../003-m2-regional-tile-map/research.md));
- External reference architectures audited on 2026-12-16: `open-meteo/weather-map-layer` (`om://` + `SharedArrayBuffer` scalar sharing) and `carbonplan/zarr-layer` (MapLibre/Mapbox `CustomLayerInterface`, `decoded-chunk-cache`, `mesh-reprojector`, shader uniform `clim`/`colormap`/`opacity`).

---

## R-01 Single-File `BlockArena` (`mmap`) Replacing M2 `tile_*.rgba` Files (Phase 1, `FR-005`, `SC-001`)

- **Decision**: Replace per-tile `write_atomic` `.rgba` files (`crates/omo-worker/src/main.rs:1035-1128`) with a single generation-scoped append/ring arena file `results/g{gen}/blocks.arena` written by `omo-engine::block_arena` and mapped read-only via `memmap2::Mmap` in `omo-app::host`.
  - Each block is 64-byte aligned (SIMD / GPU upload friendly) and preceded by a compact binary header (`magic`, `version`, `block_id_hash`, `byte_len`, `crc32` or `sha256` verified against `NumericBlockRef.content_sha256`).
  - Write order inside `omo-worker`: append payload bytes at current tail offset → flush/sync region → emit `NumericBlockRef` (`BlockTransport::ArenaSlice { arena_path, offset, byte_len }`) over framed stdio JSON. Readers only touch `[offset .. offset + byte_len)` after receiving the frame, so no concurrent partial-write visibility occurs.
  - When the arena approaches its configured cap (default `256 MiB`), `omo-worker` rotates to a new generation-local segment or resets once unreferenced; `omo-app::host::supervisor` extends its cleanup allowlist with `.arena` and continues recursive `results/g{old_gen}/` reaping on worker crash, restart, or app exit (`SC-006`).
- **Rationale**:
  - Reuses `memmap2 =0.9.9` already in workspace `Cargo.toml` and `omo-app/Cargo.toml` (`IpcPageReader` pattern in `crates/omo-app/src/host/ipc_pages.rs`), adding **zero** new dependencies for Phase 1.
  - Eliminates dozens of `256 KiB` create/write/rename/read/unlink syscalls per pan/zoom/recolor while keeping stdio frames well below `MAX_FRAME_LEN = 16 MiB` (`crates/omo-protocol/src/frame.rs:5`).
- **Alternatives considered**:
  - POSIX `shm_open` / `memfd_create`: diverges between Linux and macOS (`shm_open` name-length limits on macOS, manual unlink on `SIGKILL`); a generation-scoped file under `results/g{gen}/` is OS-portable and automatically covered by existing `supervisor.rs` crash reaping.
  - Inline base64/LZ4 payloads in stdio JSON frames: violates Constitution Principle IV (large results travel by reference, not through the stdio pipe) and collides with `frame.rs` UTF-8 validation.

---

## R-02 App-Side Scalar Recoloring & Zero-Round-Trip Palette/Range Edits (Phase 1, `FR-006`, `SC-002`)

- **Decision**: For forecast fields (`GridValues::O1280Dense` / `GridValues::Regular` in `crates/omo-engine/src/map/field.rs`), `omo-worker` publishes the raw `f32` scalar payload (plus `GridGeometry` and `FieldStats`) into `BlockArena` once per `(entry_id, run, valid_time, extent)`. `omo-app::host` maps the scalar slice and runs the pure-Rust `TrapezoidBilinear` / regular-grid sampler + `4096 × [u8; 4]` LUT colorizer locally into in-memory `ImageSrc::rgba` buffers (Phase 1 NSH path) before Phase 3 hands the same `f32` buffer directly to WebGPU.
  - Extract the pure-math grid sampler (`O1280` coordinate lookup, `TrapezoidBilinear`, regular bilinear, LUT evaluation) from `omo-engine::map::raster` into a UI-free, DuckDB-free shared module (in `omo-protocol` or a small pure-math module) so `omo-app::host` and `omo-engine` (PNG export) share bit-identical sampling without linking `duckdb` into `omo-app`.
- **Rationale**:
  - Changing palette (`turbo` → `coolwarm`) or locked `[min, max]` bounds triggers `0` worker requests and `0` disk writes (`SC-002`).
  - Keeps `omo-app` strictly DuckDB-free (Constitution Principle I) and avoids duplicating O1280 math across crates.
- **Alternatives considered**:
  - Keeping colorization in `omo-worker` and only packing `.rgba` tiles into `BlockArena`: eliminates loose files, but still forces a worker round-trip on every colormap/range tweak and does not prepare the `f32` scalar contract needed by Phase 3 WGSL.

---

## R-03 Crate Boundary Placement for `TileProxy`, SQLite WAL Cache & Loopback HTTP (Phase 2–3, `FR-007`, `FR-010`, Constitution I)

- **Decision**: Keep `omo-engine` strictly free of `tokio`, `reqwest`, and `zstd-sys` (`scripts/check-boundaries.sh` `ENGINE_FORBIDDEN_RE` stays **unchanged**). Place network I/O and local HTTP serving exclusively in `omo-worker`:
  - **Phase 2 (`TileProxy` + `tile_cache.sqlite`)**: `omo-worker` hosts `proxy::TileProxy` (outbound HTTP fetching for user-configured `WebTile` sources, `auth_profile` header injection from local config, bounded concurrency, exponential backoff on `429`/`5xx`, and single-file SQLite WAL cache at `<data_dir>/cache/tile_cache.sqlite`).
  - **SQLite engine choice**: Use `rusqlite` (`bundled`, pure C SQLite compiled once in `omo-worker`, or reuse DuckDB? **Reject DuckDB for tile cache**: DuckDB is analytical/append-heavy and single-writer-locked per DB file, whereas SQLite WAL provides fast point lookups `(source_hash, z, x, y)`, atomic LRU `last_used_at` updates, and crash-safe `PRAGMA integrity_check` under `kill -9`). *Dependency note*: adding `rusqlite` (bundled) + an HTTP client (`reqwest` with `rustls-tls` or `ureq`) + `tokio` (already in workspace `Cargo.toml` `=1.48.0`) strictly to `omo-worker` preserves `omo-engine`'s `ENGINE_FORBIDDEN_RE` and `omo-app`'s `APP_DIRECT_FORBIDDEN_RE` with zero boundary relaxation.
  - **Phase 3 (`LocalHttp` server)**: `omo-worker` binds a loopback-only `TcpListener` on `127.0.0.1:0` (ephemeral port), generates a 256-bit random per-session token (`session_token`), and serves `GET /v1/blocks/{block_id}?token=...` and `GET /v1/tiles/{source_id}/{z}/{x}/{y}?token=...` with `Access-Control-Allow-Origin: *`, `Cache-Control`, and `ETag` directly from `BlockArena` / `tile_cache.sqlite`.
- **Rationale**:
  - Satisfies Constitution Principle I (`omo-app` has zero direct HTTP clients; `omo-engine` remains synchronous/runtime-free; all external traffic originates solely from `omo-worker`).
  - Eliminates browser CORS texture tainting when WebGPU reads external tile pixels.
- **Alternatives considered**:
  - Putting `TileProxy` inside `omo-engine`: violates `ENGINE_FORBIDDEN_RE` (`tokio`, `reqwest`) in `scripts/check-boundaries.sh`.
  - Letting the CEF map viewport fetch external XYZ tiles directly: breaks offline proxy caching, leaks API keys into browser JS, fails on non-CORS tile servers, and prevents DuckDB/inference from reusing cached tiles.

---

## R-04 CPU ↔ WGSL Value Decoding & `PaletteLut` Anti-Pollution Contract (Phase 2–3, `FR-002`, `FR-003`, `FR-008`, `SC-003`, `SC-004`)

- **Decision**: Define `ValueDecoderSpec` as a canonical, versioned data structure in `omo-protocol::data_source` that compiles to **both** `omo-engine::source::decoder::CpuValueDecoder` and the Phase 3 WGSL shader module:
  1. **`IdentityFloat { dtype, scale, offset, no_data }`**: Reads `f32` (or IEEE-754 `f16` converted to `f32`), maps `no_data` and non-finite inputs to `NaN`, applies `v * scale + offset`.
  2. **`LinearRgb { weights: [f32; 3], offset: f32, no_data_rgb: Option<[u8; 3]> }`**: Exact integer-channel formula `offset + f32(r)*w[0] + f32(g)*w[1] + f32(b)*w[2]` (e.g., Mapbox Terrain-RGB `weights = [6553.6, 25.6, 0.1]`, `offset = -10000.0`; AWS Terrarium `weights = [256.0, 1.0, 1.0/256.0]`, `offset = -32768.0`). Transparent pixels (`alpha == 0`) or `no_data_rgb` map to `NaN`.
  3. **`PaletteLut { stops, metric, max_dist, reject_isolated_px }`**:
     - **Nearest-before-decode invariant**: RGB textures MUST be sampled with `Nearest` (never hardware `Linear`). Each pixel's `[r, g, b]` is matched against the piecewise-linear segments between adjacent `stops` under `ColorMetric` (`RgbEuclidean` or `CieLab`).
     - Pixels whose minimum distance to the palette polyline exceeds `max_dist` (anti-aliased borders, JPEG compression artifacts, overlaid text labels, coastlines) are set to `NaN`.
     - When `reject_isolated_px == true`, a 3×3 neighborhood pass masks any valid pixel with `< 2` valid 8-neighbors to `NaN`.
     - Only **after** per-pixel decoding to `f32`/`NaN` may optional scalar bilinear interpolation run, skipping `NaN` weights (`SC-004`).
  4. **`DisplayOnly`**: Never decoded to scalars; rejected with `FailKind::InvalidArgument` by `source_export_arrow` and by `ComputeGraph` numeric nodes (`FR-009`, `SC-005`).
- **Rationale**:
  - Guarantees bit-exact parity for `IdentityFloat` (`max |Δ| == 0.0`), `≤ 1e-4` parity for `LinearRgb`, and identical `NaN` masks for `PaletteLut` between DuckDB/inference analysis and GPU rendering (`SC-003`).
- **Alternatives considered**:
  - Pre-quantized 3D RGB lookup texture (`32³` LUT): introduces quantization error on sharp boundaries and still fails to distinguish off-palette text/anti-aliasing without distance-to-curve thresholding.

---

## R-05 Phase 3 CEF + MapLibre WebGPU Pre-Spike Gate (`FR-012`, `SC-007`, Constitution II & VI)

- **Decision**: Gate Phase 3 default-build integration behind a dedicated **Phase 3 Pre-Spike (`S0-CEF-WEBGPU`)** recorded under `docs/009/evidence/` before modifying default `omo-app` features or CI release packaging. The pre-spike MUST verify:
  1. **Pinned CEF binary distribution & Rust binding (`[UNVERIFIED]`)**: Select and SHA-256-lock a single CEF release supporting `linux_arm64`, `linux_amd64`, and `osx_arm64` (e.g., `cef-rs` / official Spotify CEF CDN builds) and verify offline/airgapped build reproducibility.
  2. **Vulkan / WebGPU adapter availability on `lizhan-spark` (`[UNVERIFIED]`)**: Confirm `navigator.gpu.requestAdapter()` succeeds inside CEF on `lizhan-spark` (`linux_arm64` + NVIDIA GPU, X11/Wayland) with `R32Float` storage buffers/textures and WGSL compute shaders enabled, achieving `≥ 60 fps` (`≤ 16.7 ms`) on a `1024×1024` multi-layer `ComputeGraph` (`SC-002`, `SC-007`).
  3. **Window hosting inside NSH `0.7.2` (`[UNVERIFIED]`)**: Evaluate native child-window embedding (X11/Wayland subsurface or macOS `NSView`) vs. CEF off-screen rendering (OSR) with shared GPU/BGRA surface, measuring input/focus/IME non-regression on the surrounding NSH workbench panels.
  4. **Network isolation enforcement (`[UNVERIFIED]`)**: Verify CEF `CefRequestHandler::OnBeforeResourceLoad` + strict CSP blocks `100%` of non-loopback (`!= 127.0.0.1:<port>`) and non-bundled resource requests (`SC-005`).
  5. **Fallback seam**: Because `omo-app::host` and `omo-worker` communicate strictly via `NumericBlockRef` and `ComputeGraph`, if CEF packaging or GTK4 child-window embedding hits a platform blocker on `lizhan-spark`, the same `BlockArena` + WGSL shaders can pivot to a pure-Rust `wgpu` surface without reworking Phases 1–2.
- **Rationale**: Complies with Constitution Principle VI (no unverified claims; unknowns become explicit pre-spike gates) and Constitution Principle II (`v2.0.0` constraint #4).

---

## R-06 Backward Compatibility with Frozen `001`–`003`, `004` ERA5 & Downstream `006`/`008`

- **Decision**:
  - Keep `PROTOCOL_VERSION = 1` (`crates/omo-protocol/src/messages.rs:6`). Add `source_register`, `block_acquire`, `source_export_arrow`, and `compute_validate` as additive request kinds in `omo-worker::server` and `omo-app::host::supervisor`.
  - Keep M2's `map_load_field` / `map_inspect` / `map_layer_probe` functional during Phase 1 migration, then retire `tile_*.rgba` emission from `map_render_tiles` once `block_acquire` + `BlockArena` passes `SC-001` and `SC-002` parity.
  - `004` materialized ERA5 Parquet snapshots register directly as `DataSourceSpec::OmField` / `SnapshotGrid` (`ValueProvenance::NativeNumeric`), requiring zero changes to `specs/004-era5-archive-cache-spatial/`.
  - Export sidecars extend `omo-export-sidecar/3` additively (or bump to `omo-export-sidecar/4` with `is_supported_sidecar_schema` accepting `/1`..`/4`) to record `sources[]`, `decoder_specs[]`, `compute_graph`, and propagated `provenance` while preserving top-level `/schema` and `/data/sha256` for `export_scan.rs` (`FR-014`).
- **Rationale**: Zero regressions in verified M0–M2 tests and CI smokes (`ci-verify-duckomo.py`, `ci-verify-series.py`, `ci-verify-map.py`).
