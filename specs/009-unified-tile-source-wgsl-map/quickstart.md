# Quickstart & Validation Guide: Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport (009)

**Feature**: `009-unified-tile-source-wgsl-map` | **Date**: 2026-12-16 | **Spec**: [spec.md](spec.md)

This guide defines the concrete verification scenarios (`V1`–`V8`) that gate completion of Phases 1–3 and map 1-to-1 to `SC-001`–`SC-007`. Evidence for each scenario is recorded under `docs/009/evidence/` per Constitution Principle VI.

---

## Prerequisites

- Toolchain: Rust `1.100.0` (`rust-toolchain.toml`), `--locked` builds.
- Reference host: `lizhan-spark` (`aarch64-unknown-linux-gnu`, NVIDIA GPU with Vulkan for Phase 3).
- Locked Duckomo extension (`artifacts/duckomo.lock.json`, `v0.4.0` on DuckDB `v2.0.0`).
- Python 3 with `numpy` and `Pillow` (for deterministic synthetic tile fixtures and independent verification oracles).

---

## V1 — Phase 1: Zero-Fragmentation `BlockArena` & Instant Recoloring (`SC-001`, `SC-002`)

**Goal**: Prove `tile_*.rgba` loose files are eliminated and palette/range edits issue `0` worker round-trips.

```bash
cargo +1.100.0 test --workspace --locked block_arena
cargo +1.100.0 test -p omo-app --locked map_recolor_zero_ipc
```

**Pass criteria**:
1. Loading a pinned O1280 and regular-grid forecast fixture via `block_acquire` writes `0` `tile_*.rgba` files under `<session_tmp>/results/g{gen}/` and at most `1` active `blocks.arena` file.
2. Every `NumericBlockRef` (`ArenaSlice`) payload starts on a 64-byte boundary with valid `"OMBA"` header and matching `content_sha256`.
3. Switching palette (`turbo` → `coolwarm`) and locked `[min, max]` bounds across 20 interactions triggers `0` worker requests and matches M2 LUT output (`max |ΔRGBA| == 0`).

---

## V2 — Phase 2: Single-File `TileProxy` SQLite WAL Cache & Offline Reuse (`FR-007`, `SC-006`)

**Goal**: Prove external `WebTile` fetches originate exclusively from `omo-worker`, cache in `tile_cache.sqlite` with zero loose tile files, inject `auth_profile` without leaking secrets, and serve offline hits.

```bash
cargo +1.100.0 test -p omo-worker --locked tile_proxy
```

**Pass criteria**:
1. Against a local mock HTTP XYZ server, first `block_acquire` populates `<data_dir>/cache/tile_cache.sqlite` (`PRAGMA journal_mode` == `wal`, `0` loose tile files); second identical request hits cache (`cache_misses == 0`, `0` upstream HTTP requests).
2. `auth_profile` header is sent to the mock upstream, while `.omoproj`, protocol logs, and `source_hash` contain `0` secret bytes.
3. Exceeding `max_cache_bytes` triggers single-transaction LRU eviction down to `<= 85%` capacity.
4. With network disabled, cached tiles succeed (`0` network calls), while uncached tiles fail with `FailKind::Capability` (`"remote data unavailable"`) without corrupting `tile_cache.sqlite`.

---

## V3 — Phase 2: `CpuValueDecoder` & `source_export_arrow` Bridge (`FR-008`, `SC-003`, `SC-004`)

**Goal**: Prove exact CPU numeric decoding across all decoder specs and seamless DuckDB SQL consumption via `ResultRef`.

```bash
cargo +1.100.0 test -p omo-engine --locked value_decoder
cargo +1.100.0 test -p omo-worker --locked source_export_arrow
python3 scripts/verify-009-decoders.py
```

**Pass criteria**:
1. `IdentityFloat`: `max |Δ| == 0.0` vs fixture ground truth; `no_data` and non-finite inputs become `NULL` in Arrow.
2. `LinearRgb` (synthetic Mapbox Terrain-RGB & Terrarium PNGs): `max |Δ| <= 1e-4`; `alpha == 0` and `no_data_rgb` become `NULL`.
3. `PaletteLut`: synthetic sharp two-color boundary + anti-aliased border + overlaid text label produces `0` false mid-scale values (`SC-004`), masks off-palette pixels via `max_dist` and `reject_isolated_px`, and reports exact `DecodeStats`.
4. Exported Arrow IPC `ResultRef` (`lon`, `lat`, `value`, `provenance`) loads cleanly into DuckDB SQL and `IpcPageReader`.

---

## V4 — Phase 2: `DisplayOnly` Guard & `ComputeGraph` Static Validation (`FR-009`, `FR-011`, `SC-005`)

**Goal**: Prove `DisplayOnly` sources are unconditionally rejected from numeric computation/export and multi-source provenance propagates worst-case trust.

```bash
cargo +1.100.0 test -p omo-protocol --locked compute_graph
cargo +1.100.0 test -p omo-worker --locked display_only_guard
```

**Pass criteria**:
1. `source_export_arrow` on a `DisplayOnly` source returns `FailKind::InvalidArgument`.
2. `compute_validate` rejects any `ComputeGraph` where `DisplayOnly` feeds `Binary` or `Mask`, rejects cycles, and rejects `Colorize` fed into numeric ops.
3. `compute_validate` on `Binary(NativeNumeric, PaletteDecoded)` returns `output_provenance == "palette_decoded"`.

---

## V5 — Phase 1–2: Fault Injection, Crash Recovery & Boundary Checks (`SC-005`, `SC-006`)

**Goal**: Prove zero `blocks.arena` leaks, intact SQLite WAL cache under `kill -9`, and strict crate dependency boundaries.

```bash
./scripts/check-boundaries.sh --self-test
./scripts/check-boundaries.sh
python3 scripts/fault-inject-009.py --trials 30
```

**Pass criteria**:
1. `scripts/check-boundaries.sh` passes with `0` UI/DuckDB/HTTP-client violations (`omo-engine` remains free of `tokio`/`reqwest`/`zstd-sys`; `omo-app` remains free of `duckdb` and direct HTTP clients; core crates remain free of `nsh-*`/`gpui*`/`tauri*`/`cef*`).
2. Across `>= 30` worker `SIGKILL` / restart trials during active `block_acquire` and `TileProxy` writes, `0` stale `blocks.arena` files remain under `results/g{old_gen}/` and `PRAGMA integrity_check` on `tile_cache.sqlite` returns `ok`.

---

## V6 — Phase 3 Pre-Spike Gate (`S0-CEF-WEBGPU`, `SC-007`)

**Mandatory Gate**: Must pass and be recorded in `docs/009/evidence/S0-CEF-WEBGPU-*.md` before enabling CEF in default `omo-app` builds.

**Verification steps on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan) & CI (`linux_amd64`, `osx_arm64`)**:
1. Verify pinned CEF archive SHA-256 lock (`artifacts/cef.lock.json`) and `--locked` build with feature `--features map-cef`.
2. Verify `navigator.gpu.requestAdapter()` succeeds with `R32Float` storage/texture + WGSL compute shaders.
3. Measure `1024×1024` two-layer `ComputeGraph` frame time during continuous pan/zoom and palette updates: target `>= 60 fps` (`<= 16.7 ms` p95, `SC-002`).
4. Verify NSH `=0.7.2` sibling panel focus, Chinese IME input, and drag/wheel routing do not regress.
5. Run negative isolation test attempting direct `fetch("https://example.com")`, `<img src="https://example.com/a.png">`, and external `WebSocket` inside CEF: `100%` blocked by `CefRequestHandler` + CSP (`SC-005`).

---

## V7 — Phase 3: Loopback Binary HTTP & WGSL ↔ CPU Parity (`FR-010`, `FR-011`, `SC-003`, `SC-004`)

**Goal**: Prove `BlockTransport::LocalHttp` security and bit/tolerance parity between WGSL and `CpuValueDecoder`.

```bash
cargo +1.100.0 test -p omo-worker --locked local_http_transport
python3 scripts/verify-009-wgsl-parity.py
```

**Pass criteria**:
1. Loopback server binds strictly to `127.0.0.1:0`; missing/invalid session token returns `401 Unauthorized`; valid token returns `200 OK` with `Access-Control-Allow-Origin: *` and matching `ETag`.
2. WGSL compute output matches `CpuValueDecoder` on identical fixtures: `max |Δ| == 0.0` (`IdentityFloat`), `max |Δ| <= 1e-4` (`LinearRgb`), `100%` identical `NaN` mask (`PaletteLut`), and `0` false mid-scale values across sharp two-color seams (`SC-004`).

---

## V8 — Phase 3: `InferenceTensor` Streaming & Atomic `omo-export-sidecar/4` (`FR-013`, `FR-014`)

**Goal**: Prove local model inference grids stream without loose files and composite PNG export preserves atomic sidecar-rename provenance.

```bash
cargo +1.100.0 test --workspace --locked inference_tensor_stream
cargo +1.100.0 test --workspace --locked export_sidecar_v4
```

**Pass criteria**:
1. Streaming 10 synthetic `InferenceTensor` frames publishes `NativeNumeric` `NumericBlockRef`s with `0` `.rgba` files created.
2. Composite PNG export commits atomically via sidecar rename (`EXDEV` fails explicitly), writes `omo-export-sidecar/4` containing `sources[]`, `compute_graph`, and `propagated_provenance`, passes `export_scan::is_saved`, and leaks `0` secrets.
