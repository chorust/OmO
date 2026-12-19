# Constitution Amendment Proposal: v1.4.0 → v2.0.0 (MAJOR)

- **Status**: Ratified (2026-12-16, applied to `.specify/memory/constitution.md` v2.0.0)
- **Date**: 2026-12-16
- **Target Document**: `.specify/memory/constitution.md` (`1.4.0` → `2.0.0`)
- **Bump Rationale**: **MAJOR** — amends locked shell/embedding boundaries in Principle II and extends data-plane transport & network-proxy boundaries in Principles I, IV, and V to support unified numeric tile/chunk data sources, real-time WGSL compute/rendering, mainstream Web map layers, and local model inference visualization.
- **Paired Spec**: `specs/009-unified-tile-source-wgsl-map/spec.md`

---

## 1. Reason & Empirical Evidence

Through M2 (`v0.1.0-m2`, `specs/003-m2-regional-tile-map`), omobench renders interactive maps by rasterizing `256×256` forecast and `.pmtiles` tiles on CPU in `omo-worker`, writing individual `tile_{rev}_{layer}_{z}_{x}_{y}.rgba` files via `write_atomic` (`crates/omo-worker/src/main.rs:1035-1128`), and mounting them as NSH `ImageSrc::rgba` elements (`crates/omo-app/src/ui/map_view/panel.rs`).

Primary-source audit (`docs/m2/research-nsh-geospatial.md` §2.2, `specs/003-m2-regional-tile-map/research.md` R-02) and current product requirements establish four structural limits that cannot be solved within Constitution `1.4.0`:

1. **No custom GPU texture/shader surface in NSH**: `CanvasView` lacks raw pixel upload (`putImageData`) and `ShaderView` rejects custom `@binding` textures. Real-time WGSL compute/fragment pipelines (derived variables, dynamic colormaps, continuous zoom, model inference streaming) cannot run natively inside NSH.
2. **Per-tile `.rgba` file fragmentation & recolor round-trips**: Every pan/zoom miss or palette/range change re-renders in the single-slot worker and writes/reads dozens of `256 KiB` `.rgba` files.
3. **Mainstream Web map layers & tiles as numeric data sources**: Supporting XYZ/WMTS/MVT/Style JSON, globe/custom projections, 3D terrain, and real-time GPU pixel-to-value decoding (`Terrain-RGB`, `PaletteDecoded` radar/satellite tiles) requires either a full-featured WebGPU/MapLibre viewport or rebuilding a modern GIS renderer from scratch.
4. **Linux WebGPU platform reality**: Lightweight WebViews (`wry` / WebKitGTK) do not provide reliable WebGPU on Linux (`linux_arm64` / `linux_amd64`). Reliable cross-platform WebGPU + MapLibre requires a pinned Chromium/CEF runtime (not WebKitGTK).

---

## 2. Affected Principles & Proposed Changes

### Principle I. UI-Free Core Crates (Clarification — Minor)
- **Unchanged**: `omo-engine`, `omo-protocol`, `omo-worker`, `omo-project` MUST NOT depend on any UI framework (`nsh-*`, `gpui*`, `tauri*`, `cef*`). Release `omo-app` MUST NOT link DuckDB (`duckdb`, `libduckdb-sys`) and MUST NOT add direct HTTP client crates (`reqwest`, `ureq`, `hyper`, `isahc`).
- **Added**:
  - All external network I/O (Open-Meteo S3, user-configured Web tile sources XYZ/WMTS, STAC/Icechunk) MUST originate exclusively from `omo-worker` (or a supervised acquisition/proxy worker), never directly from `omo-app` or the map viewport.
  - `omo-worker` MAY expose a **loopback-only (`127.0.0.1`) ephemeral-port HTTP binary endpoint** with per-session bearer/path token and CORS headers (`Access-Control-Allow-Origin`) strictly to serve cached tile bytes and `NumericBlockRef` buffers to the local map viewport.

### Principle II. Hybrid Native Shell + Governed WebGPU Map Viewport (**MAJOR**)
- **Replaces** the strict single-runtime / zero-WebView rule in `1.4.0` with a bounded dual-surface rule:
  - **Main Workbench Shell**: Remains pure-Rust NSH, exactly pinned (`=0.7.2`, `default-features = false`, `--locked`). No GPUI, no Tauri, no `nsh-platform-gpui`.
  - **Governed WebGPU Map Viewport (Phase 3+)**: `omo-app::ui` MAY host an isolated, pinned **Chromium/CEF** map viewport surface (or, if NSH adds native GPU surface mounting, a pure-Rust `wgpu` surface) dedicated strictly to MapLibre GL JS + WGSL compute/render layers (`zarr-layer` / `weather-map-layer` / first-party `omo-map-web` bundle).
  - **Hard Constraints on the Map Viewport**:
    1. **No WebKitGTK / `wry` for WebGPU** on Linux; Chromium/CEF version MUST be explicitly pinned with SHA-256 verification and documented in CI/release.
    2. **Offline & Proxy-Only Network Policy**: The map viewport MUST load only bundled first-party frontend assets and loopback `127.0.0.1` `omo-worker` URLs; direct outbound internet access from the browser process MUST be blocked by request interception / CSP.
    3. **Isolation**: All CEF/WebGPU integration MUST remain confined behind `omo-app::ui` (and a dedicated frontend bundle directory), preserving `omo-app::host` as UI-free Rust.
    4. **Pre-Gate Evidence (Principle VI)**: Enabling CEF/WebGPU in default builds MUST wait for a passing Phase 3 pre-spike on the reference host (`lizhan-spark`, `linux_arm64` + NVIDIA Vulkan/WebGPU) and CI (`linux_amd64`, `osx_arm64`).

### Principle IV. Supervised Engine Process and Explicit State Boundaries (Extension — Minor)
- **Extended data-plane transports** (superseding M2's per-tile `tile_*.rgba` files):
  - Large tabular results continue to travel as generation-scoped Arrow IPC `ResultRef` files.
  - Gridded scalar fields, model inference tensors, and tile payloads travel as **`NumericBlockRef`** referencing either:
    1. a single generation-scoped `mmap` arena file (`results/g{gen}/blocks.arena`, `BlockTransport::ArenaSlice`), reaped atomically on generation turnover/crash/exit; or
    2. the worker's loopback binary HTTP endpoint (`BlockTransport::LocalHttp`), backed by the same in-memory/arena/SQLite store.
  - External Web tile caching MUST use a single-file **SQLite WAL** database (`tile_cache.sqlite`) with bounded LRU eviction and ETag/TTL metadata, eliminating per-tile filesystem fragmentation.
- **Provenance & Computation Integrity**:
  - Every `NumericBlockRef` carries a `ValueProvenance` (`native_numeric` | `encoded_numeric` | `palette_decoded` | `display_only`) and a `ValueDecoderSpec` shared identically between CPU decoders (DuckDB/inference) and WGSL shaders.
  - `display_only` layers MUST be rejected by numeric compute graphs and analytical exports. Multi-layer operations propagate the lowest-trust provenance (`max` in enum order) into HUD readouts and export sidecars.

### Principle V. Staged, Gated Dynamic Reports (Clarification — Patch)
- Clarifies that the CEF Map Viewport executes **only first-party bundled map/WGSL code** and declarative `ComputeGraph` specs. It does **not** execute arbitrary user- or agent-authored JavaScript and does **not** weaken L1 (`ReportSpec`) or L2 (signed `.nshpkg` `AppView`) trust boundaries.

### Technology & Platform Constraints + CI Gate (`scripts/check-boundaries.sh`)
- **Boundary script migration (applied only when each phase lands)**:
  - **Phase 1**: Extend `supervisor.rs` cleanup allowlist with `.arena`; no `check-boundaries.sh` relaxation required.
  - **Phase 2**: Keep `omo-engine` free of `tokio`/`reqwest` (`ENGINE_FORBIDDEN_RE` unchanged); place the outbound HTTP tile proxy client and loopback HTTP server in `omo-worker` (or a dedicated `omo-tile-proxy` crate depended on only by `omo-worker`), keeping `omo-app` strictly free of HTTP client crates.
  - **Phase 3**: Update `scripts/check-boundaries.sh` to enforce: (a) `CORE` crates still have zero `nsh-*`, `gpui*`, `tauri*`, `cef*`; (b) `omo-app::host` still has zero UI/CEF imports; (c) CEF runtime pin matches the lock manifest; (d) `omo-app` release still has zero `duckdb`/`libduckdb-sys` and zero direct HTTP clients.

---

## 3. Phased Rollout & Backward Compatibility

| Phase | Scope | Requires `2.0.0` Ratification? | Backward Compatibility |
| :--- | :--- | :--- | :--- |
| **Phase 1** | `NumericBlockRef` + single-file `BlockArena` (`mmap`) + App-side scalar recoloring | No (compatible with `1.4.0`) | Supersedes `RenderedTile.rgba_path`; verified `001`–`003` docs remain frozen historical baselines |
| **Phase 2** | `TileProxy` (SQLite WAL) + `ValueDecoderSpec` (`LinearRgb`, `PaletteLut`) + `CpuValueDecoder` → DuckDB/Inference Arrow bridge | No (proxy confined to `omo-worker`) | Additive worker requests under `PROTOCOL_VERSION = 1` |
| **Phase 3** | WGSL `ComputeGraph` + CEF/MapLibre WebGPU viewport (`BlockTransport::LocalHttp`) + `InferenceTensor` streaming | **Yes (Constitution `2.0.0` + Phase 3 pre-spike)** | Keeps NSH workbench shell; replaces only map viewport inside `omo-app::ui` |

---

## 4. Ready-to-Apply Sync Impact Report (for `.specify/memory/constitution.md` upon Approval)

```text
Version change: 1.4.0 → 2.0.0
Bump rationale: MAJOR — amends Principle II to authorize a pinned, proxy-isolated Chromium/CEF
WebGPU Map Viewport inside `omo-app::ui` alongside the pure-Rust NSH `=0.7.2` workbench shell
(gated on Phase 3 pre-spike evidence), and extends Principles I, IV, and V for `NumericBlockRef`
(`BlockArena` single-file mmap + worker loopback binary HTTP), single-file SQLite WAL `TileProxy`,
and provenance-preserving WGSL/CPU numeric tile decoding (`specs/009-unified-tile-source-wgsl-map/`).
```
