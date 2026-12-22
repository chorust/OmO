---
description: "Task list for Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport (009)"
---

# Tasks: Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport (009)

**Input**: Design documents from `specs/009-unified-tile-source-wgsl-map/`

**Prerequisites**: `plan.md`, `spec.md`, `research.md`, `data-model.md`, `contracts/worker-protocol-009.md`, `contracts/wgsl-compute-and-viewport.md`, `quickstart.md`

**Tests**: Included as mandatory verification tasks per Constitution `v2.0.0` Principle VI (`V1`–`V8`, `SC-001`–`SC-007`).

**Organization**: Grouped into Shared Protocol Setup, User Stories (`US1`–`US4`) aligned with Phases 1–3 of `plan.md`, the mandatory `S0-CEF-WEBGPU` pre-spike gate, and final boundary/acceptance verification.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Can run in parallel (different files, no dependencies)
- **[Story]**: Which user story this task belongs to (`US1`, `US2`, `US3`, `US4`)
- Exact repository file paths are included in every task

---

## Phase 1: Setup & Shared Protocol Foundations

**Purpose**: Establish additive `PROTOCOL_VERSION = 1` wire types, provenance ordering, decoder specs, static `ComputeGraph` validation, sidecar v4 schema, and worker/supervisor request routing.

**⚠️ CRITICAL**: Must complete before User Story implementation begins.

- [X] T001 Align `ValueProvenance` with the 4-level total trust order (`NativeNumeric < EncodedNumeric < PaletteDecoded < DisplayOnly`) in `crates/omo-protocol/src/map.rs` and update existing M2 callers
- [X] T002 [P] Create `crates/omo-protocol/src/data_source.rs` with `ScalarDtype`, `ColorMetric`, `PaletteStop`, `ValueDecoderSpec`, `DecodeStats`, `TileScheme`, `DataSourceSpec`, `SourceDescriptor`, `GridGeometry`, `BlockPixelFormat`, `BlockTransport`, `NumericBlockRef`, canonical hashing (`-0.0` normalization), and IPC request/response bodies (`source_register`, `block_acquire`, `source_export_arrow`) (`FR-001`–`FR-004`)
- [X] T003 [P] Create `crates/omo-protocol/src/compute.rs` with `InterpMode`, `BinaryOp`, `CompareOp`, `ComputeGraph`, `ComputeNode` (`Sample`, `Binary`, `Mask`, `Colorize`), and static validator enforcing acyclicity, unique IDs, `DisplayOnly` rejection, `Colorize` sink rules, and worst-case `ValueProvenance` propagation (`FR-009`, `FR-011`)
- [X] T004 [P] Extend `crates/omo-protocol/src/export.rs` to add `SIDECAR_SCHEMA_V4 = "omo-export-sidecar/4"`, accept `/1`..`/4` in `is_supported_sidecar_schema`, and define v4 provenance fields (`sources`, `compute_graph`, `propagated_provenance`) (`FR-014`)
- [X] T005 Export `data_source`, `compute`, and `grid_math` in `crates/omo-protocol/src/lib.rs`, and wire `source_register`, `block_acquire`, `source_export_arrow`, and `compute_validate` into `crates/omo-worker/src/server.rs` (`is_plain_result_request`) and `crates/omo-app/src/host/supervisor.rs` (`is_tracked_request`)
- [X] T006 [P] Add unit tests for `ValueProvenance` ordering, `ValueDecoderSpec` invariants, and `ComputeGraph` cycle/`DisplayOnly`/provenance validation in `crates/omo-protocol/src/data_source.rs` and `crates/omo-protocol/src/compute.rs` (`V4`)

**Checkpoint**: Shared `omo-protocol` v1 contracts compile and pass unit tests; `US1` and `US2` can proceed.

---

## Phase 2: User Story 1 — Zero-Fragmentation `BlockArena` & Instant App-Side Recoloring (Priority: P1) 🎯 MVP

**Goal**: Eliminate per-tile `tile_*.rgba` loose files via a single generation-scoped `mmap` arena (`results/g{gen}/blocks.arena`) and move forecast palette/range recoloring to `omo-app::host` with `0` worker round-trips (Constitution `1.4.0`/`2.0.0` compatible).

**Independent Test (`V1`)**: Load pinned O1280 and regular-grid fixtures, run 20 pan/zoom/recolor interactions, verify `0` `tile_*.rgba` files and `<= 1` active `blocks.arena` per generation, `0` worker requests on palette/range edits, `max |ΔRGBA| == 0` vs M2 LUT reference, and clean `.arena` reaping on worker crash (`SC-001`, `SC-002`, `SC-006`).

- [X] T007 [P] [US1] Extract DuckDB-free pure-math grid sampling (`O1280` `TrapezoidBilinear`, regular lon/lat bilinear, `4096 × [u8; 4]` LUT colorizer) into `crates/omo-protocol/src/grid_math.rs` and refactor `crates/omo-engine/src/map/raster.rs` to delegate to it (`R-02`)
- [X] T008 [P] [US1] Implement `crates/omo-engine/src/block_arena.rs` (`OMBA` 64-byte aligned binary record writer/reader, `256 MiB` soft-cap rotation to `blocks_{seq}.arena`, SHA-256 digest) and export `block_arena` in `crates/omo-engine/src/lib.rs` (`FR-005`)
- [X] T009 [P] [US1] Implement `crates/omo-app/src/host/block_reader.rs` (`memmap2::Mmap` read-only arena reader validating `OMBA` magic, slice bounds, and `content_sha256`)
- [X] T010 [US1] Extend `crates/omo-app/src/host/supervisor.rs` (`remove_result_if_owned` and generation cleanup) to allow and recursively reap `.arena` files on worker crash, generation turnover, and app exit (`FR-005`, `SC-006`)
- [X] T011 [US1] Wire `BlockArena` and `block_acquire` (`BlockTransport::ArenaSlice`) for `OmField` (`O1280Dense` / `Regular`) in `crates/omo-worker/src/main.rs` (`EngineBackend`), retiring `tile_*.rgba` file output (`FR-005`, `SC-001`)
- [X] T012 [US1] Update `crates/omo-app/src/host/map_host.rs` and `crates/omo-app/src/ui/map_view/mod.rs` to consume `NumericBlockRef` via `block_reader` and recolor locally via `omo_protocol::grid_math` with `0` worker round-trips (`FR-006`, `SC-002`)
- [X] T013 [US1] Add `block_arena` and `map_recolor_zero_ipc` integration tests in `crates/omo-engine/tests/block_arena.rs` and `crates/omo-app/src/ui/map_view/mod.rs`, then run `V1` and `./scripts/check-boundaries.sh` (`SC-001`, `SC-002`)

**Checkpoint**: `US1` MVP complete — `0` `.rgba` loose files and zero-IPC palette/range edits verified with zero new Cargo dependencies.

---

## Phase 3: User Story 2 — Web Map Tiles as Proxied, Cached Numeric Data Sources & DuckDB/Inference Bridge (Priority: P1)

**Goal**: Proxy all external `WebTile` requests strictly inside `omo-worker` with single-file SQLite WAL caching, implement `CpuValueDecoder` with `Nearest`-before-LUT anti-pollution guards, and export any non-`DisplayOnly` source ROI to Arrow IPC `ResultRef` for DuckDB SQL and local inference (Constitution `1.4.0`/`2.0.0` compatible).

**Independent Test (`V2`–`V5`)**: Against a local mock HTTP XYZ server, verify single-file `tile_cache.sqlite` WAL caching, `auth_profile` header injection with zero secret leakage, offline cache hits + `FailKind::Capability` on uncached miss, `CpuValueDecoder` parity (`IdentityFloat`, `LinearRgb`, `PaletteLut` with `0` false mid-scale values), `DisplayOnly` rejection, and `>= 30` worker `SIGKILL` trials with intact SQLite WAL (`SC-003`–`SC-006`).

- [X] T014 [US2] Add `rusqlite` (bundled), `tokio` (workspace), and pinned HTTP client (`reqwest` with `rustls-tls` or `ureq`) strictly to `crates/omo-worker/Cargo.toml` (keeping `omo-engine` free of `tokio`/`reqwest`/`zstd-sys` and `omo-app` free of HTTP clients) and verify `./scripts/check-boundaries.sh` (`R-03`)
- [X] T015 [P] [US2] Implement single-file SQLite WAL tile cache in `crates/omo-worker/src/proxy/cache.rs` (`<data_dir>/cache/tile_cache.sqlite`, `tiles` `WITHOUT ROWID`, `idx_tiles_lru`, `ETag`/`expires_at`, single-transaction LRU eviction to `<= 85%` of `max_cache_bytes`) (`FR-007`)
- [X] T016 [US2] Implement `crates/omo-worker/src/proxy/mod.rs` (`TileProxy` bounded concurrency, exponential backoff on `429`/`5xx`, `If-None-Match` `304` revalidation, `auth_profile` resolution from local config with zero secret leakage, offline cache-hit serving + `FailKind::Capability` on uncached miss) (`FR-007`)
- [X] T017 [P] [US2] Implement `crates/omo-engine/src/source/mod.rs` (`BlockSource` trait, `SourceRegistry` supporting `OmField`, `SnapshotGrid`, `LocalPmtiles`, and worker-supplied `WebTile` payloads) and export `source` in `crates/omo-engine/src/lib.rs` (`FR-004`)
- [X] T018 [P] [US2] Implement `crates/omo-engine/src/source/decoder.rs` (`CpuValueDecoder` for `IdentityFloat`, `LinearRgb`, and `PaletteLut` enforcing `Nearest` RGB lookup, `RgbEuclidean`/`CieLab` segment distance `max_dist` masking to `NaN`, optional 3×3 `reject_isolated_px`, and `DecodeStats`) (`FR-008`, `SC-003`, `SC-004`)
- [X] T019 [US2] Implement `crates/omo-engine/src/source/arrow_export.rs` (`source_export_arrow` writing `(lon: Float64, lat: Float64, value: Float32, provenance: Utf8)` to a generation-scoped Arrow IPC `ResultRef`, rejecting `DisplayOnly` with `FailKind::InvalidArgument`) (`FR-008`, `FR-009`)
- [X] T020 [US2] Wire `source_register`, `block_acquire` (for `WebTile`/`SnapshotGrid`/`LocalPmtiles`), `source_export_arrow`, and `compute_validate` handlers in `crates/omo-worker/src/main.rs` (`EngineBackend`) (`FR-001`, `FR-007`–`FR-009`)
- [X] T021 [P] [US2] Add integration tests for `tile_proxy` (`crates/omo-worker/tests/tile_proxy.rs`), `value_decoder` (`crates/omo-engine/tests/value_decoder.rs`), and `source_export_arrow` + `display_only_guard` (`crates/omo-worker/tests/source_export_arrow.rs`) (`V2`, `V3`, `V4`)
- [X] T022 [P] [US2] Create independent Python decoder oracle `scripts/verify-009-decoders.py` (`SC-003`, `SC-004`) and fault-injection runner `scripts/fault-inject-009.py` (`>= 30` worker `SIGKILL`/restart trials verifying `0` leaked `.arena` files and `PRAGMA integrity_check == ok`, `SC-006`) and run `V2`–`V5`

**Checkpoint**: `US1` and `US2` complete and verified under Constitution `v2.0.0` with zero UI shell changes.

---

## Phase 4: Mandatory Phase 3A Pre-Spike Gate (`S0-CEF-WEBGPU`, Constitution II & VI)

**Purpose**: Prove pinned Chromium/CEF + MapLibre WebGPU `R32Float` compute (`>= 60 fps`), NSH `=0.7.2` focus/IME non-regression, and `100%` non-loopback network blocking on `lizhan-spark` and CI before enabling CEF in default builds.

**⚠️ GATE**: Phase 5 default-build integration MUST NOT proceed until `T025` passes and evidence is recorded.

- [X] T023 [US3] Create `artifacts/cef.lock.json` pinning official CEF release archives with SHA-256 checksums for `linux_arm64`, `linux_amd64`, and `osx_arm64` (zero WebKitGTK/`wry` on Linux) (`FR-012`, `R-05`)
- [X] T024 [US3] Add gated Cargo feature `map-cef` (off by default) in `crates/omo-app/Cargo.toml` and scaffold isolated CEF host + `CefRequestHandler::OnBeforeResourceLoad` + strict CSP interceptor under `crates/omo-app/src/ui/map_cef/` with zero imports in `omo-app::host` or core crates (`FR-012`, `SC-005`)
- [ ] T025 [US3] Execute `S0-CEF-WEBGPU` pre-spike on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan) and CI (`linux_amd64`, `osx_arm64`), verifying WebGPU `R32Float` compute (`>= 60 fps` / `<= 16.7 ms` p95 on `1024×1024` two-layer test), NSH `=0.7.2` sibling focus/IME non-regression, and `100%` blocking of non-loopback requests; record evidence in `docs/009/evidence/S0-CEF-WEBGPU.md` (`V6`, `SC-007`)

**Checkpoint**: `S0-CEF-WEBGPU` gate passed and recorded.

---

## Phase 5: User Story 3 — Loopback Binary HTTP, WGSL `ComputeGraph` & Governed WebGPU Viewport (Priority: P2)

**Goal**: Stream blocks and cached tiles over `127.0.0.1:0` loopback binary HTTP and execute real-time multi-CRS WGSL `ComputeGraph` layers inside the governed CEF + MapLibre WebGPU viewport.

**Independent Test (`V7`)**: Verify loopback endpoint auth (`401` on bad token, `200` + CORS + `ETag` on valid token), CPU ↔ WGSL parity (`max |Δ| == 0.0` `IdentityFloat`, `<= 1e-4` `LinearRgb`, `100%` identical `NaN` mask and `0` false seam values for `PaletteLut`), and `100%` non-loopback request blocking (`SC-002`–`SC-005`).

- [X] T026 [US3] Implement `crates/omo-worker/src/local_http.rs` binding strictly to `127.0.0.1:0` with a 256-bit per-session random token, serving `GET /v1/blocks/{block_id}`, `GET /v1/tiles/{source_id}/{z}/{x}/{y}`, and `OPTIONS` preflight with `Access-Control-Allow-Origin: *` and `ETag`, and advertise `local_http` in worker `ready` event (`FR-010`)
- [X] T027 [P] [US3] Initialize first-party bundled frontend `web/omo-map-web/package.json` (pinned MapLibre GL JS + offline static bundle build) and controlled host ↔ viewport message bridge in `web/omo-map-web/src/index.ts` (`FR-012`)
- [X] T028 [P] [US3] Implement `web/omo-map-web/src/wgsl/decoders.wgsl` (`IdentityFloat`, `LinearRgb`, and `PaletteLut` with `Nearest`/`textureLoad`, `RgbEuclidean`/`CieLab`, `max_dist`, 3×3 `reject_isolated_px`, and post-decode `NaN`-skipping scalar bilinear interpolation) (`FR-003`, `SC-003`, `SC-004`)
- [X] T029 [US3] Implement `web/omo-map-web/src/wgsl/compute_graph.wgsl` and `web/omo-map-web/src/layers/` (`CustomLayerInterface` consuming `BlockTransport::LocalHttp`, target-grid multi-CRS `Sample` for `O1280Band`/`RegularLonLat`/`WebMercatorTile`, `Binary`, `Mask`, `Colorize`, and HUD provenance display) (`FR-011`)
- [ ] T030 [US3] Wire `crates/omo-app/src/ui/map_cef/` to mount the bundled `web/omo-map-web/` viewport in the Map panel and forward `ComputeGraph` and `LocalHttp` session credentials from `omo-app::host::map_host` (`FR-011`, `FR-012`)
- [X] T031 [P] [US3] Add `local_http_transport` tests in `crates/omo-worker/tests/local_http.rs` and CPU ↔ WGSL parity + network-isolation verifier in `scripts/verify-009-wgsl-parity.py`, then run `V7` (`SC-003`–`SC-005`)

**Checkpoint**: `US3` complete — real-time WGSL cross-layer computation and proxy-isolated MapLibre WebGPU viewport verified.

---

## Phase 6: User Story 4 — Local `InferenceTensor` Streaming & Atomic `omo-export-sidecar/4` Export (Priority: P3)

**Goal**: Stream local AI model inference grids (`NativeNumeric`) into the viewport without loose files and commit composite PNG + `omo-export-sidecar/4` atomically with full source, compute-graph, and provenance metadata.

**Independent Test (`V8`)**: Stream 10 synthetic `InferenceTensor` frames verifying `0` `.rgba` files, and export a composite PNG verifying atomic sidecar rename (`EXDEV` error preserved), `omo-export-sidecar/4` fields, `export_scan::is_saved` compatibility, and `0` leaked secrets (`FR-013`, `FR-014`).

- [X] T032 [US4] Implement `DataSourceSpec::InferenceTensor` registration and revision-bumped frame publishing into `BlockArena` / `LocalHttp` in `crates/omo-engine/src/source/mod.rs` and `crates/omo-worker/src/main.rs` (`FR-013`)
- [X] T033 [US4] Extend `crates/omo-engine/src/map/compose_export.rs` and `crates/omo-worker/src/main.rs` (`export_map_png`) to evaluate multi-source `ComputeGraph` exports and commit atomic `omo-export-sidecar/4` recording `sources[]`, `content_sha256s`, `decoder`, `decode_stats`, `compute_graph`, and `propagated_provenance` (`FR-014`)
- [X] T034 [P] [US4] Add `inference_tensor_stream` and `export_sidecar_v4` integration tests in `crates/omo-worker/tests/inference_and_export_v4.rs` and run `V8` (`FR-013`, `FR-014`)

**Checkpoint**: All four user stories (`US1`–`US4`) independently functional and verified.

---

## Phase 7: Polish, Boundary Hardening & Acceptance Evidence

**Purpose**: Lock CI boundary enforcement for CEF and record full `V1`–`V8` milestone evidence.

- [X] T035 [P] Extend `scripts/check-boundaries.sh` (and `--self-test`) to ban `cef*` in `CORE` crates and `omo-app::host` and verify `artifacts/cef.lock.json` pin integrity (`SC-005`)
- [ ] T036 Run full validation matrix (`V1`–`V8`), `./scripts/check-boundaries.sh --self-test && ./scripts/check-boundaries.sh`, and `cargo +1.100.0 test --workspace --locked`, recording results and CI runs in `docs/009/acceptance.md` and `docs/009/evidence/` (`Constitution VI`)

---

## Dependencies & Execution Order

### Phase Dependencies

- **Phase 1 (Setup & Protocol Foundations)**: No dependencies — starts immediately.
- **Phase 2 (`US1` — `BlockArena` & Zero-IPC Recoloring)**: Depends on Phase 1. Delivers the standalone MVP.
- **Phase 3 (`US2` — `TileProxy`, `CpuValueDecoder` & Arrow Bridge)**: Depends on Phase 1 (can run in parallel with Phase 2 once `T005` lands; integrates cleanly with `BlockArena`).
- **Phase 4 (`S0-CEF-WEBGPU` Pre-Spike Gate)**: Depends on Constitution `v2.0.0` (ratified 2026-12-16); can run in parallel with Phases 2–3.
- **Phase 5 (`US3` — `LocalHttp` & WGSL `ComputeGraph` Viewport)**: Depends on Phase 2, Phase 3, and a **PASS** on Phase 4 (`T025`).
- **Phase 6 (`US4` — `InferenceTensor` & `omo-export-sidecar/4`)**: Depends on Phase 2 and Phase 5 (`T026`, `T029`).
- **Phase 7 (Polish & Acceptance)**: Depends on all desired phases completing.

### Parallel Opportunities

- **Phase 1**: `T002`, `T003`, `T004` run in parallel; `T006` follows.
- **Phase 2 (`US1`)**: `T007`, `T008`, `T009` touch disjoint crates/files and run in parallel before `T011`/`T012`.
- **Phase 3 (`US2`)**: `T015`, `T017`, `T018` run in parallel after `T014`; `T021` and `T022` run in parallel after `T020`.
- **Phase 5 (`US3`)**: `T026`, `T027`, `T028` run in parallel before `T029`/`T030`.

---

## Implementation Strategy

1. **MVP First (`Phase 1 + Phase 2 / US1`)**: Land `BlockArena` + `omo-protocol::grid_math` + app-side recoloring with zero new Cargo dependencies, eliminating `tile_*.rgba` loose files immediately (`V1`).
2. **Tiles as Data Sources (`Phase 3 / US2`)**: Land `omo-worker::proxy` (`tile_cache.sqlite` WAL) + `CpuValueDecoder` + `source_export_arrow` so external Web tiles immediately feed DuckDB SQL and local inference (`V2`–`V5`).
3. **Gated GPU Viewport (`Phase 4 → Phase 5 → Phase 6`)**: Pass `S0-CEF-WEBGPU` (`V6`) first, then land `LocalHttp` + WGSL `ComputeGraph` + `InferenceTensor` + `omo-export-sidecar/4` (`V7`–`V8`), finishing with boundary checks and acceptance evidence (`Phase 7`).
