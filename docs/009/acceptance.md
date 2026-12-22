# Spec 009 Acceptance Status

**Status: Incomplete.** T025 `S0-CEF-WEBGPU` remains unchecked, so the governed CEF/WebGPU viewport and full V1–V8 acceptance gate have not passed. Chinese IME verification remains deferred at the user's direction. This file records completed checks without treating partial evidence as acceptance.

## Recorded checks

| Area | Evidence | Result |
| --- | --- | --- |
| T025 pre-spike | [`evidence/S0-CEF-WEBGPU.md`](evidence/S0-CEF-WEBGPU.md) | **Blocked**: the pinned MapLibre WebGPU candidate fails during initialization; the synthetic DPR 1 display cadence did not meet the strict p95 threshold; sibling child-surface focus/IME was not verified. |
| T026 LocalHttp | `cargo +1.100.0 test -p omo-worker --locked` | Passed: worker suite, including loopback binding, bearer and `?token=` authorization, ETag, preflight, registered tile fetch, invalid routes, and ready metadata tests. |
| T027 static frontend | `npm run build --prefix web/omo-map-web` | Passed: TypeScript check, offline Vite production bundle, controlled host bridge, LocalHttp session validation, and custom layer wiring. The output bundle is generated under the ignored `dist/` directory. |
| T028/T029 implementation | `web/omo-map-web/src/wgsl/{decoders,sampling,compute_graph}.wgsl`, `scripts/verify-009-wgsl-parity.py` | Passed: real NVIDIA GB10 Vulkan WebGPU compilation and execution inside CEF 156.0.31 (`--s0-wgsl-parity`, fixing the illegal `const QNAN` expression to runtime `fn qnan()`), sRGB 2.4 gamma, `is_finite_f32`, O1280 reduced Gaussian geometry, `ComputeGraph` `Sub`+`Mask`+`Colorize`, and isolated-pixel rejection. Evidence: [`evidence/v7-wgsl-gpu-parity-linux-arm64-2026-12-22.json`](evidence/v7-wgsl-gpu-parity-linux-arm64-2026-12-22.json). |
| T032/T033/T034 worker/export | `cargo +1.100.0 test --workspace --locked`; `crates/omo-worker/tests/inference_and_export_v4.rs`; worker cross-grid graph tests | Passed: revision-bumped 10-frame `InferenceTensor` streaming with zero `.rgba` files and authenticated `LocalHttp` serving, shared OMBA v1 header validation in `omo-protocol`, cross-grid/inference-tensor resampling in `evaluate_export_graph`, atomic `omo-export-sidecar/4` with `is_saved` verification, real `content_sha256s` and `decode_stats`, and `no_network` offline proxy enforcement. |
| T031 transport/runtime gate | `cargo +1.100.0 test -p omo-worker --test local_http --locked`, `cef_s0_policy --s0-wgsl-parity`, `scripts/verify-009-decoders.py --compare`, `scripts/verify-009-wgsl-parity.py` | Passed: loopback/token/query-token auth, real NVIDIA WebGPU shader compilation and execution matching the independent Python oracle (`IdentityFloat`, `LinearRgb`, `PaletteLut` RgbEuclidean & CieLab D65, NaN masks, isolated pixel mask, `ComputeGraph`), and live CEF CSP/request-policy blocking (`blocked_listener_hits=0`). |
| T035 dependency boundaries | `./scripts/check-boundaries.sh --self-test` and `./scripts/check-boundaries.sh` | Passed: CEF dependency/source boundary injections and lock pin validation, followed by existing dependency-boundary checks. |
| M2 map smoke | `python3 scripts/ci-verify-map.py --timeout 120` | Passed locally on `linux_arm64`: field load, four arena tiles, inspect, and sidecar v4 export. The verifier was updated from the obsolete sidecar v3 expectation. The earlier worker-event timeout did not reproduce; captured stderr showed normal hello/bootstrap. |
| Rust compile and tests | `cargo +1.100.0 check --workspace --locked`, `cargo +1.100.0 check -p omo-app --features map-cef --locked`, `cargo +1.100.0 test --workspace --locked`, `cargo +1.100.0 test -p omo-app --features map-cef --locked` | Passed serially. A parallel run once hit `ETXTBSY (Text file busy)` while compiling a test binary; the serial rerun passed. |

## Acceptance still required

- T025 pre-spike items (upstream MapLibre WebGPU backend, strict `<= 16.7 ms` p95 display cadence, and NSH `=0.7.2` sibling child-surface focus). Hosted CI across all 4 platforms (`linux_amd64`, `linux_arm64`, `osx_arm64`, `x86_64-apple-darwin`) including gated `map-cef` + `cef_s0_policy` passed in run `50960885662`.
- T030 actual CEF child-surface mounting and app-host session/graph forwarding. Keep this behind the existing `map-cef` feature until T025 passes.
- T036 complete V1–V8 matrix and the still-blocked S0 acceptance items.

Hosted CI run [`50960885662`](https://github.com/chorust/OmO/actions/runs/50960885662) (`2f51ef3`) passed all four platform jobs (`linux_amd64`, `linux_arm64`, `osx_arm64`, `macos-15-intel`). This partial record does not satisfy T036.
