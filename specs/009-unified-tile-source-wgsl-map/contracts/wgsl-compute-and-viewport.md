# Contract: WGSL ComputeGraph, Decoder Parity, CEF WebGPU Viewport & Export Sidecar v4 (009)

**Feature**: `009-unified-tile-source-wgsl-map` | **Date**: 2026-12-16 | **Phase**: 2 (CPU decoder) & 3 (WGSL + CEF viewport, gated on `S0-CEF-WEBGPU`)

This contract defines the GPU-side decoding/compute invariants, the CEF + MapLibre WebGPU viewport isolation boundary (Constitution `v2.0.0` Principle II & V), local inference tensor ingestion, and `omo-export-sidecar/4`.

---

## 1. WGSL Decoder Parity Contract (`ValueDecoderSpec`)

Every `ValueDecoderSpec` variant compiles to an identical mathematical function in `omo-engine::source::decoder::CpuValueDecoder` (Rust) and the Phase 3 WGSL shader library (`web/omo-map-web/src/wgsl/decoders.wgsl`).

### 1.1 `IdentityFloat { dtype, scale, offset, no_data }`
- Reads `R32Float` (or `R16Float` unpacked to `f32`) from storage buffer or `texture_2d<f32>`.
- If `!isFinite(raw)` or `(has_no_data && raw == no_data)`, emits `NaN` (IEEE-754 quiet NaN).
- Otherwise emits `raw * scale + offset`.
- **Parity target (`SC-003`)**: `max |Δ| == 0.0` against `CpuValueDecoder`.

### 1.2 `LinearRgb { weights: [f32; 3], offset: f32, no_data_rgb }`
- Reads unnormalized integer channels `(r, g, b, a)` from `Rgba8Unorm` via `textureLoad` / `Nearest` (`round(c * 255.0)`).
- If `a == 0` or `(has_no_data_rgb && rgb == no_data_rgb)`, emits `NaN`.
- Otherwise emits `offset + f32(r) * w.x + f32(g) * w.y + f32(b) * w.z`.
- **Parity target (`SC-003`)**: `max |Δ| <= 1e-4` against `CpuValueDecoder`.

### 1.3 `PaletteLut { stops, metric, max_dist, reject_isolated_px }`
- **Hard Invariant (`SC-004`)**: Source RGB textures MUST be bound with `Nearest` sampling (or `textureLoad` on texel coordinates). Hardware linear filtering of RGB prior to LUT inversion is **forbidden**.
- For each texel `(u, v)`:
  1. If `a == 0`, emit `NaN`.
  2. Compute minimum distance `d_min` from pixel RGB to piecewise-linear segments `[stops[i].rgb, stops[i+1].rgb]` in `RgbEuclidean` (`[0..255]` space) or `CieLab` (`D65`).
  3. If `d_min > max_dist`, emit `NaN` (masks anti-aliased edges, JPEG artifacts, and overlaid map labels).
  4. Otherwise linearly interpolate `stops[i].value .. stops[i+1].value` by the segment projection parameter `t in [0, 1]`.
- When `reject_isolated_px == true`, a 3×3 neighborhood pass masks any valid texel with `< 2` valid 8-neighbors to `NaN`.
- **Post-Decode Scalar Interpolation**: If `Sample.interp == Bilinear`, bilinear blending runs **only after** the 4 surrounding texels have been decoded to `f32`/`NaN`, renormalizing weights over finite neighbors only (emitting `NaN` if all 4 are `NaN`).
- **Parity target (`SC-003`)**: `100%` identical `NaN` mask placement on synthetic edge/label fixtures.

---

## 2. `ComputeGraph` WGSL Execution & Provenance Rules

### 2.1 Target-Grid Multi-CRS Alignment
- Compute passes dispatch one thread per pixel `(gx, gy)` of the active viewport or export ROI grid.
- Each thread converts `(gx, gy)` to WGS 84 `(lon, lat)` (wrapping longitude deterministically across `±180°`).
- Each `Sample` node maps `(lon, lat)` to its own source geometry without pre-reprojecting on disk:
  - `O1280Band`: Gaussian latitude row lookup + scanline-separable `TrapezoidBilinear`.
  - `RegularLonLat`: affine `(lon, lat) -> (u, v)` with antimeridian wrap.
  - `WebMercatorTile`: `EPSG:3857` tile index `(z, x, y)` + local tile texel `(tu, tv)`.

### 2.2 Static Validation & Provenance Propagation
- Validated by `omo-worker` (`compute_validate`) before dispatch to the GPU:
  - Any `DisplayOnly` source referenced by `Binary` or `Mask` fails with `FailKind::InvalidArgument` (`SC-005`).
  - `Binary` output provenance is `max(lhs.provenance, rhs.provenance)` under `NativeNumeric < EncodedNumeric < PaletteDecoded < DisplayOnly`.
  - `Colorize` maps scalar `f32` via a 4096-entry LUT texture (`NaN -> [0, 0, 0, 0]`) and carries the upstream scalar provenance into HUD and export metadata.

---

## 3. Governed Chromium/CEF + MapLibre WebGPU Viewport (Phase 3)

### 3.1 Architectural Isolation (Constitution `v2.0.0` Principles I, II, V)
- **Placement**: All CEF host code lives strictly under `crates/omo-app/src/ui/map_cef/` behind a gated Cargo feature until `S0-CEF-WEBGPU` passes; `omo-app::host` and all four core crates (`omo-engine`, `omo-protocol`, `omo-worker`, `omo-project`) MUST have zero `cef*` imports or dependencies (`scripts/check-boundaries.sh`).
- **Pinned Distribution**: CEF release version and per-platform archive SHA-256 locks (`linux_arm64`, `linux_amd64`, `osx_arm64`) are recorded in `artifacts/cef.lock.json` (parallel to `artifacts/duckomo.lock.json`). WebKitGTK/`wry` is explicitly disallowed for Linux WebGPU.
- **First-Party Code Only**: The viewport loads only the bundled `omo-map-web` static asset bundle (`MapLibre GL JS` + first-party WGSL `CustomLayerInterface` + `zarr-layer`/`weather-map-layer` adapters). No arbitrary user or agent JavaScript executes inside CEF.

### 3.2 Proxy-Only Network Policy (`SC-005`)
- **CSP**: `default-src 'self'; connect-src http://127.0.0.1:<port>; img-src 'self' blob: data: http://127.0.0.1:<port>; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self' blob:;`.
- **Native Request Interception**: `CefRequestHandler::OnBeforeResourceLoad` allows only bundled `omo-app://` / local asset scheme and `http://127.0.0.1:<port>/v1/*` with the active session token; **100%** of other URLs are cancelled and logged as boundary violations.

### 3.3 Mandatory Pre-Spike Gate (`S0-CEF-WEBGPU`, `SC-007`)
Before enabling CEF in default `omo-app` builds, recorded evidence under `docs/009/evidence/S0-CEF-WEBGPU-*.md` MUST confirm:
1. Pinned CEF builds cleanly and passes `scripts/check-boundaries.sh` on `lizhan-spark` (`linux_arm64`) and CI (`linux_amd64`, `osx_arm64`).
2. `navigator.gpu.requestAdapter()` succeeds with `R32Float` storage/texture + WGSL compute on `lizhan-spark` (`linux_arm64` + NVIDIA Vulkan), sustaining `>= 60 fps` (`<= 16.7 ms`) on a `1024×1024` two-layer `ComputeGraph` (`SC-002`).
3. Child-surface hosting inside NSH `=0.7.2` does not regress NSH keyboard focus, Chinese IME, or drag/wheel input on adjacent panels.
4. Automated negative test confirms `100%` blocking of non-loopback `fetch()` / `<img>` / WebSocket attempts.

---

## 4. Local Inference Tensor Ingestion & `omo-export-sidecar/4`

### 4.1 `InferenceTensor` Streaming (`FR-013`)
- Local inference runners (ONNX Runtime / Burn / PyTorch) remain outside CEF and publish output `f32`/`f16` grids to `omo-worker` via `BlockArena` / `source_register(DataSourceSpec::InferenceTensor)` with `ValueProvenance::NativeNumeric`.
- Frame updates increment a revision counter and emit a new `NumericBlockRef` (`ArenaSlice` or `LocalHttp`) without creating per-tile `.rgba` files.

### 4.2 Atomic Export Sidecar (`omo-export-sidecar/4`, `FR-014`)
- Preserves Constitution Principle IV's single-commit-point sidecar rename (`EXDEV` is an error) and top-level `/schema` + `/data/sha256` layout for `omo-protocol::export::recovery`.
- `is_supported_sidecar_schema` accepts `omo-export-sidecar/1`..`/4`.
- Required fields beyond v3:
  - `sources`: ordered array of `{ source_id, source_hash, kind, provenance, decoder, content_sha256s, decode_stats }` (never includes `auth_profile` secrets).
  - `compute_graph`: full serialized `ComputeGraph` (if active).
  - `propagated_provenance`: worst-case `ValueProvenance` across all numeric inputs.
