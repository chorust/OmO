# Feature Specification: Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport (009 统一数值瓦片/块数据源、本地瓦片代理与 WGSL 动态地图视口)

**Feature Branch**: `009-unified-tile-source-wgsl-map` (spec directory only; no git branch was created)

**Created**: 2026-12-16

**Status**: Draft

**Input**: User architectural decisions (2026-12-16): eliminate per-tile `.rgba` file fragmentation from M2, treat map tiles themselves as multi-scale numeric data sources (`NativeNumeric` / `EncodedNumeric` / `PaletteDecoded` / `DisplayOnly`), unify Open-Meteo OM (`duckomo`), Zarr/Icechunk, local model inference tensors, and mainstream Web map layers (XYZ/WMTS/MVT/PMTiles) behind a single data-plane contract, and enable real-time WGSL compute/rendering (derived variables, dynamic colormaps, continuous zoom, globe/3D terrain) via a governed Chromium/CEF + MapLibre WebGPU viewport (paired with Constitution `2.0.0` amendment proposal).

Sources of truth:
- Proposed Constitution `2.0.0` amendment ([constitution-2.0.0-amendment.md](../../docs/decisions/constitution-2.0.0-amendment.md)) — required before Phase 3 implementation;
- Active omobench constitution `v1.4.0` ([constitution.md](../../.specify/memory/constitution.md)) — governs Phases 1–2 immediately;
- omobench roadmap `v1.2.0` ([roadmap.md](../../.specify/memory/roadmap.md));
- Supersedes M2 per-tile `RenderedTile.rgba_path` transport (`specs/003-m2-regional-tile-map/`) without modifying frozen `001`–`003` specs or orthogonal `004` (`specs/004-era5-archive-cache-spatial/`).

---

## Context & Phased Architecture

In M2 (`v0.1.0-m2`), `omo-worker` rasterizes `256×256` tiles on CPU and writes one `tile_{rev}_{layer}_{z}_{x}_{y}.rgba` file per non-empty tile via `write_atomic` (`crates/omo-worker/src/main.rs:1035-1128`), while `omo-app` reads those files back into NSH `ImageSrc::rgba` elements. That design cannot scale to:
1. **Zero-fragmentation interactive rendering**: pan/zoom misses and palette/range changes currently trigger worker re-rasterization and dozens of small-file writes/reads.
2. **Tiles as numeric data sources**: external Web map tiles (e.g., Terrain-RGB elevation tiles, radar/satellite XYZ tiles) must be decoded into `f32` grids for both GPU live math and DuckDB SQL / model inference analysis using the exact same decoder specification.
3. **Dynamic WGSL computation & mainstream Web GIS**: continuous zoom, globe/custom projections, 3D terrain, MVT basemaps, real-time cross-layer derived formulas, and local AI model inference streaming.

This specification defines a **three-phase** evolution under additive `PROTOCOL_VERSION = 1` control-plane messages:
- **Phase 1 (Constitution `1.4.0` compatible)**: Replace `tile_*.rgba` with `NumericBlockRef` + single-file generation-scoped `BlockArena` (`results/g{gen}/blocks.arena`, `mmap`), moving forecast colormap/range rendering to the app side.
- **Phase 2 (Constitution `1.4.0` compatible)**: Introduce `DataSourceSpec`, `ValueDecoderSpec` (`IdentityFloat`, `LinearRgb`, `PaletteLut`, `DisplayOnly`), single-file SQLite WAL `TileProxy` (`tile_cache.sqlite`) confined to `omo-worker`, and `CpuValueDecoder` → Arrow IPC `ResultRef` bridge for DuckDB SQL and local inference.
- **Phase 3 (Gated on Constitution `2.0.0` ratification + Phase 3 pre-spike)**: Introduce `BlockTransport::LocalHttp` (`127.0.0.1` ephemeral port + per-session token + CORS), WGSL `ComputeGraph` DAG execution, `InferenceTensor` streaming, and a pinned Chromium/CEF + MapLibre GL JS WebGPU viewport inside `omo-app::ui`.

---

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Zero-Fragmentation Scalar Block Transfer & Instant Recoloring (Phase 1, Priority: P1)

An analyst opens a regional forecast map (`ecmwf_ifs` O1280 or regular grid) and pans, zooms, switches color palettes, or adjusts locked color bounds. Instead of `omo-worker` writing dozens of `tile_*.rgba` files per interaction, the worker writes raw `f32` scalar blocks into a single generation-scoped `BlockArena` (`mmap`) and returns `NumericBlockRef` descriptors. The app maps the arena once and recolors/re-ranges locally with zero worker round-trips and zero per-tile files on disk.

**Why this priority**: Eliminates the immediate small-file I/O bottleneck and decouples numeric data from visual styling, establishing the core data-plane contract for all subsequent phases.

**Independent Test**: Load a pinned O1280 and regular-grid fixture in `omo-worker`, perform 20 pan/zoom and palette/range changes, and verify `0` `tile_*.rgba` files exist under `results/g{gen}/`, at most `1` active `blocks.arena` file exists per generation, palette/range switches issue `0` worker requests, and killing the worker reaps `results/g{old_gen}/blocks.arena` cleanly.

**Acceptance Scenarios**:

1. **Given** a loaded forecast field in `omo-worker`, **When** `block_acquire` returns `NumericBlockRef` entries using `BlockTransport::ArenaSlice`, **Then** all block bytes reside in `results/g{gen}/blocks.arena` and `0` `.rgba` tile files are created.
2. **Given** scalar blocks already mapped in `omo-app`, **When** the user changes palette (`turbo` → `coolwarm`) or locked `[min, max]` bounds, **Then** the map updates locally without issuing a worker request and produces pixel output matching the M2 LUT reference.
3. **Given** a worker crash, generation turnover, or app shutdown, **When** `supervisor` runs generation cleanup, **Then** stale `blocks.arena` files from superseded generations are deleted with zero leaks.

---

### User Story 2 - Web Map Tiles as Proxied, Cached Numeric Data Sources (Phase 2, Priority: P1)

An analyst registers an external Web tile layer—either a formula-encoded numeric layer (e.g., Terrain-RGB / Terrarium elevation) or a color-mapped scientific layer (e.g., radar reflectivity XYZ tiles)—alongside a display-only basemap. All external HTTP requests are executed solely by `omo-worker`'s `TileProxy` and cached in a single SQLite WAL file (`tile_cache.sqlite`). The analyst inspects exact/decoded numeric values at cursor coordinates and exports any ROI of those tiles as an Arrow IPC `ResultRef` table directly into DuckDB SQL or a local inference pipeline using the same `ValueDecoderSpec`.

**Why this priority**: Realizes the "tiles are a data source" invariant before touching the UI shell, enabling CORS-free caching, provenance-tracked numeric decoding, and DuckDB/AI reuse.

**Independent Test**: Register a mock local HTTP XYZ server serving deterministic Terrain-RGB PNGs, synthetic radar `PaletteLut` PNGs (with anti-aliased edges and text labels), and a `DisplayOnly` basemap. Verify `omo-worker` caches all tiles in `tile_cache.sqlite` (zero loose tile files), `source_export_arrow` decodes Terrain-RGB with `0.0` formula error and flags anti-aliased/text pixels in `PaletteLut` as `NaN` via `max_dist`, and `source_export_arrow` rejects the `DisplayOnly` layer with `FailKind::InvalidArgument`.

**Acceptance Scenarios**:

1. **Given** a registered `WebTile` source with `ValueDecoderSpec::LinearRgb`, **When** `block_acquire` and `source_export_arrow` run on a bbox and zoom level, **Then** tiles are fetched once into `tile_cache.sqlite`, repeated requests hit cache (`0` upstream HTTP calls), and decoded `f32` values match `offset + r*w[0] + g*w[1] + b*w[2]` with provenance `encoded_numeric`.
2. **Given** a registered `WebTile` source with `ValueDecoderSpec::PaletteLut` (`max_dist`, `reject_isolated_px`), **When** decoding tiles containing color-ramp values plus overlaid labels/anti-aliased borders, **Then** valid ramp pixels decode to `f32` with provenance `palette_decoded`, out-of-threshold pixels decode to `NaN`, and `DecodeStats` reports valid/rejected pixel ratios.
3. **Given** a `DisplayOnly` source, **When** a caller requests `source_export_arrow`, **Then** the worker rejects the request with `FailKind::InvalidArgument`.
4. **Given** offline mode (`httpfs`/network unavailable), **When** requesting tiles already stored in `tile_cache.sqlite`, **Then** cached reads succeed with `0` network calls, while uncached tile requests return a structured unavailable error without corrupting the cache.

---

### User Story 3 - Real-Time WGSL Cross-Layer Computation & Mainstream Web Map Viewport (Phase 3, Priority: P2)

An analyst opens the upgraded Map viewport (pinned Chromium/CEF + MapLibre GL JS WebGPU inside `omo-app::ui`, gated on Constitution `2.0.0`). They pan and zoom smoothly across mainstream Web basemaps (MVT/XYZ/PMTiles, globe/custom projections, 3D terrain) while running a live WGSL `ComputeGraph` that combines a `NativeNumeric` forecast field (`ecmwf_ifs` / ERA5) with an `EncodedNumeric` Terrain-RGB tile layer (e.g., lapse-rate elevation correction) or a `PaletteDecoded` radar layer (e.g., forecast-minus-radar difference). Color ramps, thresholds, and derived parameters update at interactive frame rates.

**Why this priority**: Delivers the full modern GIS + real-time GPU computation experience while preserving strict proxy-only network isolation and provenance integrity.

**Independent Test**: Run the Phase 3 pre-spike and integration harness on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan/WebGPU): mount a `NativeNumeric` OM field and an `EncodedNumeric` + `PaletteDecoded` tile layer via `BlockTransport::LocalHttp`, execute a `ComputeGraph` (`Sample` → `Binary(sub)` → `Mask` → `Colorize`), verify WGSL decoded/computed values match `CpuValueDecoder` reference within tolerance, verify `PaletteDecoded` uses `Nearest` RGB sampling prior to LUT inversion, and verify the browser viewport blocks all non-loopback network requests.

**Acceptance Scenarios**:

1. **Given** a `ComputeGraph` combining `NativeNumeric` and `PaletteDecoded` sources, **When** compiled and executed in WGSL, **Then** `PaletteDecoded` textures are sampled with `Nearest` before LUT inversion (skipping `NaN` in subsequent scalar interpolation), and output provenance propagates to `palette_decoded` in the HUD.
2. **Given** a `ComputeGraph` referencing a `DisplayOnly` layer inside `Binary` or `Mask`, **When** validated, **Then** compilation fails immediately with `FailKind::InvalidArgument`.
3. **Given** the CEF map viewport is active, **When** a layer or style attempts to contact any non-`127.0.0.1` URL directly, **Then** viewport request interception / CSP blocks the request and logs a boundary violation; all external tiles flow exclusively through `omo-worker`'s loopback proxy.

---

### User Story 4 - Local Model Inference Streaming & Provenance-Backed Export (Phase 3, Priority: P3)

A local inference worker (e.g., ONNX Runtime / Burn / PyTorch) writes model output grids as `InferenceTensor` blocks into `BlockArena` / `LocalHttp` with `ValueProvenance::NativeNumeric`. The map viewport renders and animates inference outputs alongside OM/ERA5 baselines in real time, and exporting the current view produces an atomic composite PNG + provenance sidecar recording all contributing `DataSourceSpec`s, `ComputeGraph`, and propagated `ValueProvenance`.

**Why this priority**: Completes the end-to-end loop for dynamic AI meteorological/energy modeling without forcing heavy inference into browser WebGPU.

**Independent Test**: Stream a multi-step synthetic `InferenceTensor` sequence from a test producer into `BlockArena`, verify live frame updates in the viewport without fragmenting disk files, and export a composite PNG verifying atomic sidecar commit (`omo-export-sidecar/4` or backward-compatible extension) with complete source hashes and propagated provenance.

**Acceptance Scenarios**:

1. **Given** a local inference producer publishing `InferenceTensor` blocks, **When** frames advance on the timeline, **Then** the viewport updates via `NumericBlockRef` without writing per-tile `.rgba` files.
2. **Given** an active multi-layer `ComputeGraph` view, **When** the user exports PNG, **Then** the export commits atomically via sidecar rename and records every source's `content_sha256`, decoder spec, compute graph, and worst-case `ValueProvenance`.

---

### Edge Cases

- **Color-ramp interpolation trap (`PaletteDecoded`)**: Hardware linear filtering on an RGB color-mapped tile before LUT inversion produces false intermediate values at steep gradients (e.g., red-to-blue edge decoding to a mid-scale purple value). Both WGSL and CPU paths MUST sample RGB with `Nearest`, decode to `f32`/`NaN`, and only then interpolate valid `f32` neighbors.
- **Lossy JPEG / overlaid labels on Web tiles**: Anti-aliased edges and baked-in map labels produce RGB values off the palette curve. `PaletteLut.max_dist` and `reject_isolated_px` MUST mask them to `NaN` and record rejection rates in `DecodeStats`.
- **Antimeridian & mixed-CRS alignment**: Combining `O1280` reduced Gaussian, `EPSG:4326` regular grids, and `EPSG:3857` Web Mercator tiles across `±180°` MUST evaluate target-grid `(lon, lat)` in the compute pass and wrap longitude deterministically per source geometry.
- **Auth secrets & `.omoproj` persistence**: Web tile API keys/tokens MUST be referenced by `auth_profile` name only and resolved from local user config in `omo-worker`; plaintext secrets MUST NEVER be serialized into `.omoproj`, protocol logs, or export sidecars.
- **Loopback HTTP security**: The Phase 3 worker loopback endpoint (`127.0.0.1:<ephemeral_port>`) MUST require a per-session random bearer/path token and bind strictly to `127.0.0.1` (never `0.0.0.0`).
- **Cache eviction & SQLite contention**: `tile_cache.sqlite` MUST use WAL mode with bounded size (`max_cache_bytes`) and LRU eviction by `last_used_at` so long sessions cannot exhaust disk space.

---

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001 (Additive Protocol Compatibility)**: All new control-plane requests (`source_register`, `block_acquire`, `source_export_arrow`) MUST use existing `PROTOCOL_VERSION = 1` `Envelope` framing (`crates/omo-protocol/src/frame.rs`) and generation/cancellation semantics without shipping raw raster/tensor payloads inside JSON frames.
- **FR-002 (Unified Provenance Taxonomy)**: `omo-protocol` MUST define `ValueProvenance` with total trust ordering `NativeNumeric < EncodedNumeric < PaletteDecoded < DisplayOnly`.
- **FR-003 (Shared Decoder Contract)**: `omo-protocol` MUST define `ValueDecoderSpec` (`IdentityFloat`, `LinearRgb`, `PaletteLut { stops, metric, max_dist, reject_isolated_px }`, `DisplayOnly`) shared identically by Rust CPU decoders and WGSL shader compilers.
- **FR-004 (Unified Data Source Spec)**: `omo-protocol` MUST define `DataSourceSpec` covering `OmField`, `ZarrChunk`, `InferenceTensor`, `WebTile { url_template, scheme, auth_profile, min_zoom, max_zoom, decoder }`, and `LocalPmtiles { path, decoder }`.
- **FR-005 (Zero-Fragmentation Block Arena — Phase 1)**: `omo-engine` / `omo-worker` MUST replace per-tile `tile_*.rgba` file output with a single generation-scoped `mmap` arena (`results/g{gen}/blocks.arena`) referenced by `NumericBlockRef` (`BlockTransport::ArenaSlice`), with `supervisor.rs` reaping stale `.arena` files on worker restart/crash/exit.
- **FR-006 (App-Side Scalar Recoloring — Phase 1)**: `omo-app` MUST render `NumericBlockRef` scalar blocks locally using palette LUTs and locked `[min, max]` bounds so palette and range edits trigger `0` worker round-trips.
- **FR-007 (Single-File Local Tile Proxy — Phase 2)**: `omo-worker` (or a worker-only helper crate, keeping `omo-engine` free of `tokio`/`reqwest` and `omo-app` free of HTTP clients) MUST proxy all external `WebTile` requests, inject `auth_profile` headers, apply retry/backoff and rate limits, and cache raw compressed tile bytes in a single SQLite WAL file (`tile_cache.sqlite`) keyed by `(source_hash, z, x, y)` with `etag`, `expires_at`, `last_used_at`, and bounded LRU eviction.
- **FR-008 (CPU Numeric Tile Decoding & DuckDB/Inference Bridge — Phase 2)**: `omo-engine` MUST implement `CpuValueDecoder` supporting `IdentityFloat`, `LinearRgb`, and `PaletteLut` (enforcing `Nearest` RGB lookup, `max_dist` masking to `NaN`, and optional 3×3 isolated-pixel rejection) and expose `source_export_arrow` to materialize any non-`DisplayOnly` source ROI into a generation-scoped Arrow IPC `ResultRef` for DuckDB SQL and local inference.
- **FR-009 (DisplayOnly Guard)**: `DisplayOnly` sources MUST be rejected with `FailKind::InvalidArgument` by `source_export_arrow` and by any `ComputeGraph` numeric operator (`Binary`, `Mask`).
- **FR-010 (Loopback Binary HTTP Transport — Phase 3)**: `omo-worker` MUST expose a loopback-only (`127.0.0.1`) ephemeral-port HTTP server with per-session random token authentication and `Access-Control-Allow-Origin` headers serving `BlockTransport::LocalHttp` binary streams directly from `BlockArena` and `tile_cache.sqlite`.
- **FR-011 (WGSL ComputeGraph DAG — Phase 3)**: `omo-protocol` MUST define `ComputeGraph` (`Sample`, `Binary`, `Mask`, `Colorize`) with static provenance validation and worst-case propagation (`max(lhs.provenance, rhs.provenance)`). The WGSL runtime MUST align multi-CRS inputs on the target viewport/ROI grid and enforce `Nearest`-before-LUT-before-interpolation for `PaletteDecoded` sources.
- **FR-012 (Governed CEF/MapLibre WebGPU Viewport — Phase 3)**: Subject to Constitution `2.0.0` ratification and Phase 3 pre-spike pass, `omo-app::ui` MUST host a pinned Chromium/CEF + MapLibre GL JS WebGPU viewport isolated behind `omo-app::ui` (zero CEF/UI leakage into `omo-app::host` or core crates), enforcing strict CSP/request interception blocking all direct non-loopback network requests.
- **FR-013 (Local Inference Tensor Ingestion — Phase 3)**: `omo-worker` MUST accept `InferenceTensor` registrations/updates from local inference runners and publish them as `NativeNumeric` `NumericBlockRef` blocks without duplicating data onto loose files.
- **FR-014 (Atomic Provenance Export)**: Composite PNG exports MUST preserve atomic sidecar-rename commit semantics (`Constitution IV`) and record every participating `DataSourceSpec`, `content_sha256`, `ValueDecoderSpec`, `ComputeGraph`, and propagated `ValueProvenance`.

### Key Entities

- **`ValueProvenance`**: Ordered trust enum (`NativeNumeric`, `EncodedNumeric`, `PaletteDecoded`, `DisplayOnly`).
- **`ValueDecoderSpec`**: Canonical decoding rules (`IdentityFloat`, `LinearRgb`, `PaletteLut`, `DisplayOnly`) shared between CPU and WGSL.
- **`DataSourceSpec`**: Declarative source descriptor (`OmField`, `ZarrChunk`, `InferenceTensor`, `WebTile`, `LocalPmtiles`).
- **`NumericBlockRef`**: Metadata pointer to a raw scalar or tile payload (`block_id`, `source_id`, `generation`, `provenance`, `geometry`, `pixel_format`, `decoder`, `transport`, `content_sha256`).
- **`GridGeometry`**: Spatial mapping (`O1280Band`, `RegularLonLat`, `WebMercatorTile`).
- **`BlockTransport`**: `ArenaSlice { arena_path, offset, byte_len }` or `LocalHttp { path, byte_len }`.
- **`BlockArena`**: Single generation-scoped `mmap` file holding active blocks under `results/g{gen}/blocks.arena`.
- **`TileCacheEntry`**: Row in single-file `tile_cache.sqlite` (`source_hash`, `z`, `x`, `y`, `bytes`, `etag`, `expires_at`, `last_used_at`).
- **`ComputeGraph` / `ComputeNode`**: Declarative DAG (`Sample`, `Binary`, `Mask`, `Colorize`) compiled to WGSL.

---

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001 (Zero Tile File Fragmentation — Phase 1)**: Interactive pan, zoom, and recolor sessions produce `0` `tile_*.rgba` files under `results/g{gen}/` and at most `1` active `blocks.arena` file per generation.
- **SC-002 (Instant Recoloring — Phase 1/3)**: Changing palette or locked `[min, max]` range triggers `0` worker requests; Phase 3 WGSL viewport achieves `≥ 60 fps` (`≤ 16.7 ms` frame time) during continuous pan/zoom and colormap updates on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan).
- **SC-003 (CPU ↔ WGSL Decoder Parity — Phase 2/3)**: Decoded `f32` grids from `CpuValueDecoder` and WGSL shaders agree with `max |Δ| == 0.0` for `IdentityFloat`, `max |Δ| ≤ 1e-4` for `LinearRgb` (Terrain-RGB), and `100%` identical `NaN` mask placement on `PaletteLut` synthetic edge/label fixtures.
- **SC-004 (Palette Interpolation Guard — Phase 2/3)**: Automated test with a sharp two-color `PaletteLut` boundary confirms `0` false mid-scale values are generated across the seam.
- **SC-005 (Provenance & Boundary Enforcement — Phase 2/3)**: `100%` of `DisplayOnly` compute/export attempts fail with `FailKind::InvalidArgument`; `scripts/check-boundaries.sh` passes with zero UI/DuckDB/HTTP-client boundary violations across all crates; CEF viewport blocks `100%` of attempted non-loopback external requests.
- **SC-006 (Crash & Cache Hygiene — Phase 1/2)**: Across `≥ 30` worker-kill / restart fault-injection trials, `0` stale `blocks.arena` files leak and `tile_cache.sqlite` passes `PRAGMA integrity_check` with `0` errors.
- **SC-007 (Phase 3 Pre-Spike Gate)**: Recorded evidence on `lizhan-spark` (`linux_arm64`) plus GitHub CI (`linux_amd64`, `osx_arm64`) verifying pinned CEF/WebGPU initialization, loopback binary transfer, and WGSL compute shader execution before enabling CEF in default builds.

---

## Assumptions & Governance Gates

- **Phased Governance**: Phases 1 and 2 operate strictly within Constitution `v1.4.0` and may begin planning/implementation immediately. Phase 3 is gated on user ratification of [Constitution 2.0.0 Amendment](../../docs/decisions/constitution-2.0.0-amendment.md) and a passing Phase 3 pre-spike.
- **Crate Dependency Placement**: `omo-engine` stays free of `tokio`/`reqwest` (`scripts/check-boundaries.sh` `ENGINE_FORBIDDEN_RE`). Outbound HTTP tile fetching and the loopback binary HTTP server live in `omo-worker` (or a dedicated worker-only crate).
- **Model Inference Placement**: Heavy AI model inference executes locally in native runtimes (ONNX Runtime / Burn / PyTorch) outside the browser process and streams outputs as `InferenceTensor` `NumericBlockRef`s; browser WebGPU is reserved for rendering and lightweight real-time WGSL transforms.
- **Downstream Roadmap Convergence**: `006` (L1 `GeoMap` interactive science views) and `008` (M3 Dynamical Icechunk) will consume `DataSourceSpec` / `BlockSource` rather than defining parallel source or tile-file abstractions.
