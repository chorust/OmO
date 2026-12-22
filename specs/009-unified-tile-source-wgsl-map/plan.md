# Implementation Plan: Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport

**Branch**: `009-unified-tile-source-wgsl-map` (spec directory only; no git branch created) | **Date**: 2026-12-16 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/009-unified-tile-source-wgsl-map/spec.md`

## Summary

Feature `009` upgrades OmO's gridded and map data plane across three independently verifiable phases, superseding M2's per-tile `tile_*.rgba` transport (`specs/003-m2-regional-tile-map/`) while keeping frozen `001`–`003` specs untouched, `004` ERA5 snapshots orthogonal, and core crates UI-free (Constitution `v2.0.0`, ratified 2026-12-16):

1. **Phase 1 — Zero-Fragmentation `BlockArena` & App-Side Scalar Recoloring (`US1`, Constitution `1.4.0`/`2.0.0` compatible)**:
   - Introduces `NumericBlockRef`, `GridGeometry`, `BlockPixelFormat`, and `BlockTransport::ArenaSlice` in `omo-protocol` under additive `PROTOCOL_VERSION = 1`.
   - Replaces per-tile `write_atomic` `.rgba` files in `omo-worker` with a single 64-byte-aligned generation-scoped `mmap` arena (`results/g{gen}/blocks.arena`, `omo-engine::block_arena`), reaped atomically by `omo-app::host::supervisor` on worker crash, restart, or exit (`SC-001`, `SC-006`).
   - Extracts pure-math grid sampling (`O1280` `TrapezoidBilinear`, regular bilinear, `4096 × [u8; 4]` LUT evaluation) into a DuckDB-free shared module so `omo-app::host` recolors mapped scalar slices locally with `0` worker round-trips (`SC-002`).
2. **Phase 2 — Tiles as Proxied Numeric Data Sources & DuckDB/Inference Bridge (`US2`, Constitution `1.4.0`/`2.0.0` compatible)**:
   - Defines `DataSourceSpec`, `ValueProvenance` (`NativeNumeric < EncodedNumeric < PaletteDecoded < DisplayOnly`), `ValueDecoderSpec` (`IdentityFloat`, `LinearRgb`, `PaletteLut`, `DisplayOnly`), and `ComputeGraph` static validation (`compute_validate`) in `omo-protocol`.
   - Adds a worker-confined `TileProxy` in `omo-worker` (keeping `omo-engine` free of `tokio`/`reqwest` and `omo-app` free of HTTP clients) backed by a single-file SQLite WAL cache (`<data_dir>/cache/tile_cache.sqlite`) with bounded LRU eviction, ETag revalidation, and `auth_profile` header injection.
   - Implements `omo-engine::source::decoder::CpuValueDecoder` (enforcing `Nearest` RGB sampling before `PaletteLut` inversion, `max_dist` masking to `NaN`, and optional 3×3 isolated-pixel rejection) and `source_export_arrow` to materialize any non-`DisplayOnly` source ROI into an Arrow IPC `ResultRef` for DuckDB SQL and local inference (`SC-003`–`SC-005`).
3. **Phase 3 — Loopback Binary HTTP, WGSL `ComputeGraph`, `InferenceTensor` & Governed CEF WebGPU Viewport (`US3`, `US4`, gated on `S0-CEF-WEBGPU` pre-spike)**:
   - Adds a loopback-only (`127.0.0.1:0`) ephemeral-port binary HTTP server in `omo-worker` with 256-bit per-session random token and CORS headers serving `BlockTransport::LocalHttp` streams from `BlockArena` and `tile_cache.sqlite`.
   - Implements WGSL `ComputeGraph` (`Sample`, `Binary`, `Mask`, `Colorize`) with multi-CRS target-grid alignment, `PaletteDecoded` `Nearest`-before-LUT-before-interpolation parity, worst-case provenance propagation, and `InferenceTensor` frame streaming.
   - Hosts a pinned, proxy-isolated Chromium/CEF + MapLibre GL JS WebGPU viewport strictly inside `omo-app::ui::map_cef` behind a gated Cargo feature until `S0-CEF-WEBGPU` passes on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan) and CI (`linux_amd64`, `osx_arm64`), plus atomic `omo-export-sidecar/4` provenance export (`SC-002`, `SC-005`, `SC-007`).

## Technical Context

**Language/Version**: Rust `1.100.0` (`rust-toolchain.toml`, edition `2024`, workspace MSRV `1.97`). TypeScript + WGSL for Phase 3 first-party bundled `web/omo-map-web/` assets. Python 3 (`numpy`, `Pillow`) for synthetic tile fixtures, independent decoder oracles, and fault-injection harnesses.

**Primary Dependencies**:
- **Phase 1 (Zero new Cargo dependencies)**: Reuses existing `memmap2 =0.9.9`, `arrow =60.0.0`, `arrow-ipc =60.0.0`, `colorgrad =0.9.0`, `sha2 =0.10.9`, `serde =1.0.228`, `serde_json =1.0.145`, `tempfile =3.23.0`, `thiserror =2.0.17`, and pinned `nsh-* =0.7.2` (`default-features = false`).
- **Phase 2 (Confined to `omo-worker` only; `omo-engine` and `omo-app` unchanged)**: `rusqlite` (bundled SQLite WAL for `tile_cache.sqlite`), `tokio =1.48.0` (already in workspace `Cargo.toml`), and a pinned HTTP client (`reqwest` with `rustls-tls` or `ureq`) strictly in `omo-worker`.
- **Phase 3 (Gated behind `map-cef` feature until `S0-CEF-WEBGPU` passes)**: Loopback HTTP server (`hyper` / `tiny_http` / `axum` in `omo-worker`), pinned Chromium/CEF release locked in `artifacts/cef.lock.json` (`linux_arm64`, `linux_amd64`, `osx_arm64`) confined to `omo-app::ui::map_cef`, and first-party bundled `MapLibre GL JS` + WGSL shaders in `web/omo-map-web/`.
- **Locked Engine (untouched)**: DuckDB `v2.0.0` (`duckdb =1.20000.1`) + locked `duckomo v0.4.0` (`artifacts/duckomo.lock.json`).

**Storage**:
- Generation-scoped scalar/block arena: `<session_tmp>/results/g{gen}/blocks.arena` (64-byte aligned binary records with `"OMBA"` header, soft cap `256 MiB`, reaped by `supervisor.rs`);
- Single-file external tile cache: `<data_dir>/cache/tile_cache.sqlite` (SQLite WAL, `PRIMARY KEY (source_hash, z, x, y) WITHOUT ROWID`, LRU index on `last_used_at`, default `512 MiB` cap evicting to `85%`);
- Arrow IPC analytical bridge: `<session_tmp>/results/g{gen}/<result_id>.arrow` via existing `write_arrow_batches`;
- Atomic PNG export + sidecar: `<target>.png` + `<target>.png.omo.json` (`omo-export-sidecar/4`).

**Testing**:
- `cargo +1.100.0 test --workspace --locked`: unit and integration tests for `BlockArena` alignment/rotation/reaping (`V1`), `TileProxy` SQLite WAL caching/auth/LRU/offline (`V2`), `CpuValueDecoder` & `source_export_arrow` (`V3`), `DisplayOnly` guard & `ComputeGraph` static validation (`V4`), `LocalHttp` auth/CORS (`V7`), `InferenceTensor` streaming & `omo-export-sidecar/4` (`V8`);
- Independent Python oracle (`scripts/verify-009-decoders.py`, `scripts/verify-009-wgsl-parity.py`) verifying `SC-003` and `SC-004`;
- Fault-injection runner (`scripts/fault-inject-009.py`, `>= 30` worker `SIGKILL`/restart trials verifying `0` leaked `.arena` files and `PRAGMA integrity_check == ok`, `SC-006`);
- Boundary enforcement (`./scripts/check-boundaries.sh --self-test && ./scripts/check-boundaries.sh`, `SC-005`);
- Phase 3 Pre-Spike (`S0-CEF-WEBGPU`) on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan) and GitHub CI (`linux_amd64`, `osx_arm64`, `SC-007`).

**Target Platform**: Reference host `lizhan-spark` (`aarch64-unknown-linux-gnu` with NVIDIA Vulkan for Phase 3 WebGPU), plus GitHub Actions CI & release on `linux_amd64`, `linux_arm64`, `osx_arm64` (and build-only `macos-15-intel`).

**Project Type**: Multi-crate native desktop workbench (`omo-protocol`, `omo-engine`, `omo-worker`, `omo-project`, `omo-app`) plus Phase 3 first-party static WebGPU map bundle (`web/omo-map-web/`).

**Performance Goals**:
- `0` `tile_*.rgba` files and at most `1` active `blocks.arena` per generation (`SC-001`);
- `0` worker requests on palette/range edits (`SC-002`);
- `>= 60 fps` (`<= 16.7 ms` p95 frame time) on `1024×1024` two-layer WGSL `ComputeGraph` during continuous pan/zoom on `lizhan-spark` (`SC-002`, `SC-007`);
- CPU ↔ WGSL parity: `max |Δ| == 0.0` (`IdentityFloat`), `max |Δ| <= 1e-4` (`LinearRgb`), `100%` identical `NaN` mask (`PaletteLut`) (`SC-003`, `SC-004`).

**Constraints**:
- Core crates (`omo-engine`, `omo-protocol`, `omo-worker`, `omo-project`) have zero `nsh-*`, `gpui*`, `tauri*`, or `cef*` dependencies;
- `omo-engine` remains strictly free of `tokio`, `reqwest`, and `zstd-sys` (`ENGINE_FORBIDDEN_RE` unchanged);
- `omo-app` release has zero `duckdb`/`libduckdb-sys` and zero direct HTTP client crates (`reqwest`, `ureq`, `hyper`, `isahc`); `omo-app::host` has zero NSH or CEF imports;
- Phase 3 CEF viewport blocks `100%` of non-loopback / non-bundled URLs via `CefRequestHandler` + CSP and executes only first-party bundled code;
- `auth_profile` secrets never appear in `.omoproj`, protocol logs, `source_hash`, or export sidecars.

**Scale/Scope**:
- Forecast fields up to global O1280 (`6,599,680` `f32` points ≈ `26.4 MiB`) and regional ERA5/Zarr chunks; `BlockArena` default soft cap `256 MiB`; `tile_cache.sqlite` default cap `512 MiB`; viewport batches up to `96` tiles; multi-layer `ComputeGraph` DAGs combining OM/ERA5, Terrain-RGB, radar `PaletteLut`, and `InferenceTensor` streams.

## Constitution Check

*GATE: Evaluated before Phase 0 research and re-verified after Phase 1 design against ratified Constitution `v2.0.0` (`docs/decisions/constitution-2.0.0-amendment.md`).*

| Principle | Pre-Research | Post-Design | Evidence / Compliance Notes |
|---|---|---|---|
| **I. UI-Free Core Crates** | **PASS** | **PASS** | Core crates carry zero UI/CEF dependencies. All external Web tile HTTP I/O and the Phase 3 loopback (`127.0.0.1:0` + per-session token) HTTP server live strictly in `omo-worker`. `omo-engine` stays free of `tokio`/`reqwest`/`zstd-sys`; `omo-app` stays free of `duckdb` and direct HTTP clients; `omo-app::host` stays free of NSH/CEF imports. |
| **II. Hybrid Native Shell + Governed WebGPU Map Viewport** | **PASS** | **PASS** | Main shell remains pure-Rust NSH `=0.7.2` (`--locked`, `default-features = false`). Phase 3 Chromium/CEF MapLibre WebGPU viewport is confined to `omo-app::ui::map_cef` behind a gated Cargo feature, SHA-256-locked in `artifacts/cef.lock.json`, proxy-only (`CefRequestHandler` + CSP), and explicitly gated on `S0-CEF-WEBGPU` (`V6`) before default enablement. Zero WebKitGTK/`wry` on Linux. |
| **III. Pinned Engine, Per-Connection Verified Bootstrap** | **PASS** | **PASS** | DuckDB `v2.0.0` (`=1.20000.1`) and `duckomo v0.4.0` stay locked and bootstrapped per connection. Offline mode serves cached `tile_cache.sqlite` hits with `0` network calls and rejects uncached remote fetches with `FailKind::Capability`. |
| **IV. Supervised Engine Process & Explicit State Boundaries** | **PASS** | **PASS** | All new requests use framed `Envelope` v1 with `(worker_generation, job_id, request_id)` and 3-level cancellation. Large payloads travel by `NumericBlockRef` (`BlockArena` single-file `mmap` or `LocalHttp`), superseding `tile_*.rgba`. `supervisor.rs` reaps `.arena` per generation; `DisplayOnly` is rejected from compute/export; worst-case `ValueProvenance` propagates; exports commit atomically via `omo-export-sidecar/4` rename (`EXDEV` is an error). |
| **V. Staged, Gated Dynamic Reports** | **PASS** | **PASS** | CEF viewport executes only first-party bundled `web/omo-map-web/` code and declarative `ComputeGraph` specs—never arbitrary user/agent JS—preserving L0/L1/L2 sandbox boundaries. |
| **VI. Evidence Before Claims** | **PASS** | **PASS** | All CEF/Vulkan/WebGPU behaviors on `lizhan-spark` and CI are explicitly marked `[UNVERIFIED]` in `research.md` R-05 and gated behind `S0-CEF-WEBGPU` (`V6`) + recorded evidence under `docs/009/evidence/`. |
| **VII. Hands Off Neighbouring Repositories** | **PASS** | **PASS** | Zero edits/commits/PRs to `duckomo` or `Duckling`. External reference repos (`weather-map-layer`, `zarr-layer`) are used for architecture reference / Phase 3 JS bundling only. |

## Project Structure

### Documentation (this feature)

```text
specs/009-unified-tile-source-wgsl-map/
├── spec.md                                 # Feature specification (FR-001..FR-014, SC-001..SC-007)
├── plan.md                                 # This implementation plan
├── research.md                             # Phase 0 design decisions & Phase 3 pre-spike unknowns (R-01..R-06)
├── data-model.md                           # Phase 1 wire types, BlockArena binary layout, SQLite schema, ComputeGraph
├── quickstart.md                           # Phase 1 validation guide (V1–V8)
├── contracts/
│   ├── worker-protocol-009.md              # Additive protocol v1, BlockArena, TileProxy & LocalHttp contract
│   └── wgsl-compute-and-viewport.md        # CPU↔WGSL decoder parity, ComputeGraph, CEF isolation & sidecar v4
└── tasks.md                                # Phase 2 output (/speckit.tasks - NOT created here)
```

### Source Code (repository root)

```text
artifacts/
└── cef.lock.json                                 # PHASE 3: SHA-256 pinned CEF archives (linux_arm64/amd64, osx_arm64)

crates/
├── omo-protocol/src/
│   ├── lib.rs                                    # EXTEND: export data_source, compute, grid_math modules
│   ├── map.rs                                    # EXTEND: align ValueProvenance with 4-level total order
│   ├── data_source.rs                            # NEW: ValueProvenance, ValueDecoderSpec, DataSourceSpec,
│   │                                             #      SourceDescriptor, GridGeometry, BlockPixelFormat,
│   │                                             #      BlockTransport, NumericBlockRef, DecodeStats, IPC bodies
│   ├── compute.rs                                # NEW: ComputeGraph, ComputeNode, InterpMode, BinaryOp, CompareOp,
│   │                                             #      static acyclicity/DisplayOnly/provenance validator
│   ├── grid_math.rs                              # NEW (Phase 1): DuckDB-free O1280/Regular TrapezoidBilinear &
│   │                                             #      4096-LUT colorizer shared by omo-app::host & omo-engine
│   └── export.rs                                 # EXTEND: SIDECAR_SCHEMA_V4 = "omo-export-sidecar/4" (/1../4)
├── omo-engine/src/
│   ├── lib.rs                                    # EXTEND: export block_arena, source modules
│   ├── block_arena.rs                            # NEW (Phase 1): single-file 64B-aligned OMBA arena writer/reader
│   ├── map/
│   │   ├── raster.rs                             # REFACTOR (Phase 1): delegate shared math to omo_protocol::grid_math
│   │   └── compose_export.rs                     # EXTEND (Phase 3): multi-source ComputeGraph + sidecar v4 export
│   └── source/
│       ├── mod.rs                                # NEW (Phase 2): BlockSource trait, SourceRegistry, OmField/Snapshot/Pmtiles
│       ├── decoder.rs                            # NEW (Phase 2): CpuValueDecoder (IdentityFloat, LinearRgb, PaletteLut
│       │                                         #      with Nearest + max_dist + reject_isolated_px + DecodeStats)
│       └── arrow_export.rs                       # NEW (Phase 2): materialize decoded ROI -> Arrow IPC ResultRef
├── omo-worker/
│   ├── Cargo.toml                                # EXTEND (Phase 2/3): rusqlite (bundled), tokio, HTTP client & local HTTP
│   └── src/
│       ├── server.rs                             # EXTEND: dispatch source_register, block_acquire,
│       │                                         #         source_export_arrow, compute_validate
│       ├── main.rs                               # EXTEND: EngineBackend BlockArena, SourceRegistry, InferenceTensor
│       ├── proxy/
│       │   ├── mod.rs                            # NEW (Phase 2): TileProxy outbound HTTP + auth_profile + retry/backoff
│       │   └── cache.rs                          # NEW (Phase 2): single-file SQLite WAL tile_cache.sqlite + LRU eviction
│       └── local_http.rs                         # NEW (Phase 3): 127.0.0.1:0 ephemeral binary HTTP + session token + CORS
└── omo-app/
    ├── Cargo.toml                                # EXTEND (Phase 3): gated `map-cef` feature (off by default until V6)
    └── src/
        ├── host/
        │   ├── supervisor.rs                     # EXTEND (Phase 1): track 009 requests + allow `.arena` in reaping
        │   ├── block_reader.rs                   # NEW (Phase 1): mmap BlockArena reader + OMBA header/SHA-256 check
        │   └── map_host.rs                       # EXTEND (Phase 1): app-side scalar recoloring via grid_math
        └── ui/
            ├── map_view/                         # EXTEND (Phase 1): zero-IPC palette/range updates from BlockReader
            └── map_cef/                          # NEW (Phase 3, #[cfg(feature = "map-cef")]): pinned CEF host,
                                                  #      CefRequestHandler proxy-only interceptor, CSP, NSH mount

web/omo-map-web/                                  # NEW (Phase 3): first-party bundled MapLibre GL JS + WGSL shaders
├── package.json                                  # Pinned MapLibre + build toolchain (offline bundle output)
└── src/
    ├── wgsl/
    │   ├── decoders.wgsl                         # IdentityFloat, LinearRgb, PaletteLut (Nearest + max_dist + 3x3)
    │   └── compute_graph.wgsl                    # Multi-CRS Sample + Binary + Mask + Colorize pipeline
    ├── layers/                                   # CustomLayerInterface + LocalHttp block/tile loader
    └── index.ts                                  # Controlled host <-> viewport message bridge

scripts/
├── check-boundaries.sh                           # EXTEND (Phase 3): enforce cef* ban in core/host + cef.lock.json pin
├── verify-009-decoders.py                        # NEW (Phase 2): Python oracle for SC-003 & SC-004
├── fault-inject-009.py                           # NEW (Phase 2): >= 30 worker-kill trials for SC-006
└── verify-009-wgsl-parity.py                     # NEW (Phase 3): CPU vs WGSL parity & isolation verifier

docs/009/
├── acceptance.md                                 # Acceptance matrix (V1–V8, filled during implementation)
└── evidence/                                     # Recorded measurements, S0-CEF-WEBGPU gate & CI logs
```

**Structure Decision**: Preserve the 5-crate workspace mandated by Constitution Principle I with zero new crates. Keep `omo-engine` runtime-free (`tokio`/`reqwest`/`zstd-sys` forbidden) by placing `TileProxy`, SQLite WAL caching, and the Phase 3 loopback HTTP server inside `omo-worker`. Share pure grid sampling math in `omo-protocol::grid_math` so `omo-app::host` can recolor scalar fields locally without linking DuckDB. Confine all Phase 3 CEF/WebGPU integration to `omo-app::ui::map_cef` + `web/omo-map-web/` behind the `map-cef` feature gate until `S0-CEF-WEBGPU` passes.

## Phasing for `/speckit.tasks` (Guidance)

1. **Phase 1 — Protocol Core, `BlockArena` & Zero-IPC Recoloring (`US1`, `V1`, `V5` partial)**:
   - Add `omo-protocol::data_source`, `omo-protocol::compute`, and `omo-protocol::grid_math`; align `ValueProvenance` ordering.
   - Implement `omo-engine::block_arena` (`OMBA` 64-byte aligned writer/reader + rotation) and `omo-app::host::block_reader` (`mmap`).
   - Extend `omo-app::host::supervisor` to track `source_register`/`block_acquire`/`source_export_arrow`/`compute_validate` and reap `.arena` files on generation turnover/crash/exit.
   - Migrate `omo-worker` forecast tile path and `omo-app::ui::map_view` to consume `NumericBlockRef` (`ArenaSlice`) and perform local palette/range recoloring; verify `V1` (`0` `.rgba` files, `0` worker requests on palette change) and `./scripts/check-boundaries.sh`.
2. **Phase 2 — `TileProxy` (SQLite WAL), `CpuValueDecoder` & DuckDB/Inference Arrow Bridge (`US2`, `V2`–`V5`)**:
   - Implement `omo-worker::proxy` (`TileProxy` + `tile_cache.sqlite` WAL + LRU eviction + `auth_profile` resolution + offline `FailKind::Capability` guard).
   - Implement `omo-engine::source` (`BlockSource`, `SourceRegistry`, `CpuValueDecoder` with `IdentityFloat`, `LinearRgb`, `PaletteLut` `Nearest`-before-LUT + `max_dist` + `reject_isolated_px`, and `source_export_arrow` → `ResultRef`).
   - Enforce `DisplayOnly` rejection in `source_export_arrow` and `compute_validate`; run `V2`, `V3`, `V4`, `scripts/verify-009-decoders.py`, `scripts/fault-inject-009.py --trials 30`, and `./scripts/check-boundaries.sh --self-test`.
3. **Phase 3A — Mandatory Pre-Spike Gate (`S0-CEF-WEBGPU`, `V6`)**:
   - Lock CEF binary archives in `artifacts/cef.lock.json` (`linux_arm64`, `linux_amd64`, `osx_arm64`), build gated `--features map-cef` prototype in `omo-app::ui::map_cef`, and record `docs/009/evidence/S0-CEF-WEBGPU-*.md` proving Vulkan/WebGPU `R32Float` compute (`>= 60 fps` on `lizhan-spark`), NSH focus/IME non-regression, and `100%` non-loopback network blocking.
4. **Phase 3B — Loopback Binary HTTP, WGSL `ComputeGraph`, `InferenceTensor` & Sidecar v4 (`US3`, `US4`, `V7`, `V8`)**:
   - Implement `omo-worker::local_http` (`127.0.0.1:0` + 256-bit session token + CORS) serving `BlockTransport::LocalHttp`.
   - Build `web/omo-map-web/` WGSL `decoders.wgsl` + `compute_graph.wgsl` + MapLibre `CustomLayerInterface`; verify `V7` (`scripts/verify-009-wgsl-parity.py`).
   - Wire `DataSourceSpec::InferenceTensor` streaming and `omo-export-sidecar/4` atomic PNG export (`V8`); update `scripts/check-boundaries.sh` for `cef*` and `cef.lock.json` enforcement; record `docs/009/acceptance.md`.

## Requirement Coverage

| Functional requirements | Phase 1 design / contract | Validation scenarios |
|---|---|---|
| FR-001–FR-004 | [Data model](data-model.md#1-value-provenance--decoding-omo-protocoldata_source), [Worker protocol](contracts/worker-protocol-009.md#1-control-plane-request--response-kinds) | V1–V4 |
| FR-005, FR-006 | [BlockArena](data-model.md#31-generation-scoped-blockarena-resultsggenblocksarena), [R-01 & R-02](research.md) | V1, V5 |
| FR-007 | [TileProxy & SQLite WAL](contracts/worker-protocol-009.md#3-single-file-tileproxy-cache-tile_cachesqlite), [R-03](research.md) | V2, V5 |
| FR-008, FR-009 | [Decoder contract](contracts/wgsl-compute-and-viewport.md#1-wgsl-decoder-parity-contract-valuedecoderspec), [source_export_arrow](contracts/worker-protocol-009.md#13-source_export_arrow) | V3, V4 |
| FR-010 | [Loopback HTTP](contracts/worker-protocol-009.md#4-phase-3-loopback-binary-http-endpoint-blocktransportlocalhttp) | V7 |
| FR-011 | [WGSL ComputeGraph](contracts/wgsl-compute-and-viewport.md#2-computegraph-wgsl-execution--provenance-rules) | V4, V7 |
| FR-012 | [CEF WebGPU Viewport & S0 Gate](contracts/wgsl-compute-and-viewport.md#3-governed-chromiumcef--maplibre-webgpu-viewport-phase-3), [R-05](research.md) | V6 |
| FR-013, FR-014 | [InferenceTensor & Sidecar v4](contracts/wgsl-compute-and-viewport.md#4-local-inference-tensor-ingestion--omo-export-sidecar4) | V8 |

## Complexity Tracking

No constitution violations under ratified Constitution `v2.0.0`. Key architectural trade-offs recorded for review transparency:

| Design Choice | Why Needed | Simpler Alternative Rejected Because |
|---|---|---|
| Separate `TileProxy` + SQLite WAL + `LocalHttp` in `omo-worker` rather than `omo-engine` | Preserves `scripts/check-boundaries.sh` `ENGINE_FORBIDDEN_RE` (`omo-engine` stays free of `tokio`/`reqwest`/`zstd-sys`) and `omo-app` HTTP-client ban while eliminating browser CORS tainting and loose tile files | Direct browser fetches break offline caching, leak API keys, fail on non-CORS servers, and cannot be reused by DuckDB/inference; adding `tokio`/`reqwest` to `omo-engine` weakens core crate minimalism. |
| Shared `omo-protocol::grid_math` module for Phase 1 app-side recoloring | Allows `omo-app::host` to recolor mapped `f32` scalar blocks locally (`0` worker round-trips) without linking `duckdb` into `omo-app` | Keeping colorization in `omo-worker` still forces worker round-trips on palette/range edits; linking `omo-engine` into `omo-app` violates Constitution Principle I. |
| Pinned Chromium/CEF behind `map-cef` + `S0-CEF-WEBGPU` pre-spike instead of `wry`/WebKitGTK | Linux WebKitGTK lacks reliable WebGPU support on `linux_arm64`/`linux_amd64`; gating CEF behind `S0-CEF-WEBGPU` prevents unverified packaging or NSH focus/IME regressions from landing in default builds | `wry`/WebKitGTK cannot reliably run WGSL compute shaders on Linux; un-gated CEF risks breaking CI and X11/Wayland IME before evidence exists. |
