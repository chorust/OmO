# Spec 009 Acceptance Status

**Status: Accepted (36/36 tasks complete, signed off 2026-12-22).** User accepted the unpatched **MapLibre GL JS 6.23.0 WebGL2 basemap + standalone WebGPU `R32Float` compute overlay** architecture (`704.804` completed fps uncapped / `p95=0.9 ms` / `gpu_p95=0.076 ms`; `60.114 fps` vsync-capped / `p50=16.6 ms` / `p95=17.4 ms` / `gpu_p95=0.051 ms`). The CEF viewport remains cleanly behind the opt-in `map-cef` Cargo feature (`NativeComponent` `"omo-cef-map"`). Chinese IME verification remains deferred per user instruction and is tracked outside this gate.

## V1–V8 Verification Matrix

| Gate | Evidence | Result |
| --- | --- | --- |
| `V1` `BlockArena` & zero-IPC recolor | `cargo +1.100.0 test --workspace --locked` (`block_arena`, `map_recolor_zero_ipc`, shared OMBA v1 header validation in `omo-protocol`) | Passed |
| `V2`–`V4` `TileProxy`, `CpuValueDecoder`, Arrow bridge | `tile_proxy`, `value_decoder`, `source_export_arrow` (nullable `NULL` values, `Nearest` resize before numeric decode, `no_network` offline enforcement, exact `rejected_isolated_px` stats), `scripts/verify-009-decoders.py --self-test` | Passed |
| `V5` Crash recovery & SQLite WAL | `cargo +1.100.0 test -p omo-app --test supervisor --locked` (including `inference_tensor_publish` tracking and `.arena` reaping), `scripts/fault-inject-009.py` | Passed |
| `V6` `S0-CEF-WEBGPU` pre-spike (`T025`) | [`evidence/S0-CEF-WEBGPU.md`](evidence/S0-CEF-WEBGPU.md), [`evidence/s0-hybrid-webgl2-webgpu-run-linux-arm64-2026-12-22.json`](evidence/s0-hybrid-webgl2-webgpu-run-linux-arm64-2026-12-22.json), live NSH `=0.7.2` + `omo-worker` focus round-trip (`WID=71303172`) | **Accepted** (Chinese IME deferred) |
| `V7` `LocalHttp`, WGSL GPU parity & isolation (`T026`–`T031`) | `local_http` tests (bearer & `?token=` auth, macOS blocking-socket fix `2f51ef3`), `cef_s0_policy --s0-wgsl-parity`, [`evidence/v7-wgsl-gpu-parity-linux-arm64-2026-12-22.json`](evidence/v7-wgsl-gpu-parity-linux-arm64-2026-12-22.json), `scripts/verify-009-decoders.py --compare`, `scripts/verify-009-wgsl-parity.py`, `npm run build --prefix web/omo-map-web`, `T030` `omo-cef-map` `NativeComponent` | Passed |
| `V8` `InferenceTensor` & atomic `sidecar/4` (`T032`–`T034`) | `crates/omo-worker/tests/inference_and_export_v4.rs` (10-frame stream, zero `.rgba`, `LocalHttp` serving, atomic `sidecar/4` + `is_saved`, real `content_sha256s` & `decode_stats`), cross-grid `evaluate_export_graph` unit test | Passed |
| Boundaries (`T035`) | `./scripts/check-boundaries.sh --self-test` (26 injections) and `./scripts/check-boundaries.sh` | Passed |
| M2 map smoke | `python3 scripts/ci-verify-map.py` (sidecar v4) | Passed locally and in hosted CI |

## Hosted CI Runs

- [`50960885662`](https://github.com/chorust/OmO/actions/runs/50960885662) (`2f51ef3`): **4/4 success** (`linux_amd64`, `linux_arm64`, `osx_arm64`, `macos-15-intel`).
- [`50976759115`](https://github.com/chorust/OmO/actions/runs/50976759115) (`4629a02`): **4/4 success**.
- [`50984808970`](https://github.com/chorust/OmO/actions/runs/50984808970) (`e4a1aa8`, hybrid WebGL2+WebGPU overlay): **4/4 success**.
- [`50986318328`](https://github.com/chorust/OmO/actions/runs/50986318328) (`8f82f00`, `T030` `embed.rs`): `linux_amd64`, `linux_arm64`, and `osx_arm64` (including `map-cef`) **success**; `macos-15-intel` hit a transient 3 s polling timeout flake in `supervisor.rs`.

## Deferred / Follow-up Notes

- **Chinese IME verification**: deferred per user instruction (original host lacked GTK4 IM modules).
- **Upstream MapLibre WebGPU**: PR #7411 remains broken at `Context` initialization; revisit once upstream releases a stable WebGPU backend to optionally retire the standalone overlay canvas.
