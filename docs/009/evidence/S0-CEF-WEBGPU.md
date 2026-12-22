# S0-CEF-WEBGPU pre-spike evidence

**Status: NOT PASSED — T025 remains open.** CEF 156.0.31 starts on the local NVIDIA Vulkan host, and the synthetic WebGPU workload completes well within the GPU execution budget when frame pacing is disabled. The capped viewport run is borderline at the strict p95 threshold. A live `omo-app://bundle/` run confirms CSP is attached during CEF resource response construction, blocks external image/fetch/WebSocket attempts, and permits the allowlisted loopback block request after a narrowly-scoped CEF loopback-network permission grant. Hosted cross-platform CI passed on all 4 jobs (including `linux_amd64` and `osx_arm64` `map-cef` + `cef_s0_policy`) in run `50960885662`. NSH sibling-surface focus and the upstream MapLibre WebGPU initialization failure remain outstanding. Chinese IME verification is deferred per the user's instruction and is not counted as passed.

## Environment and pins

- Evidence updated: 2026-12-19 UTC (initial host run: 2026-12-18 UTC)
- Host: `lizhan-spark`, Linux `aarch64`
- GPU: NVIDIA GB10; driver 580.173.02
- CEF: 156.0.31 (`chromium-156.0.8078.100`)
- Rust binding: `cef-rs` 156.7.0+156.0.31
- Archive checksums and platform metadata: [`artifacts/cef.lock.json`](../../artifacts/cef.lock.json)
- Constitution 2.0.0 is recorded as ratified in `.specify/memory/constitution.md`.

## WebGPU runs

The repeatable page at [`s0-webgpu-bench.html`](s0-webgpu-bench.html) creates 1024×1024 `r32float` input and storage textures, performs two-layer subtraction, continuously changes pan/zoom transforms and palette, and renders each frame. The CSS viewport was 1024×1024 at device-pixel-ratio 2. This is a synthetic viewport workload; it does not load MapLibre.

With frame pacing disabled and `--enable-features=Vulkan`, the WebGPU adapter reported vendor `nvidia` (adapter architecture, device, and description were empty). A 600-frame run completed all submitted GPU work. GPU timestamps measured p95 0.103168 ms and p99 0.119040 ms. Queue drain was 160.3 ms and total time through queue completion was 387.7 ms (1547.588 completed frames/s). The benchmark requires `timestamp-query` and CEF's `--enable-unsafe-webgpu` flag. The output reports the NVIDIA vendor but does not directly identify Dawn's selected backend. This establishes GPU execution headroom for the synthetic workload, not the compositor's displayed frame cadence.

A separate vsync-capped run with continuous pan/zoom and palette updates recorded 600 frames over 9983 ms (60.002 fps average) with p95 16.8 ms and p99 16.8 ms. Repeated capped runs varied between 16.7 and 16.8 ms p95. After moving benchmark CSS into the CSP-approved bundle and forcing device-pixel-ratio 1, a further 600-frame run measured 60.002 fps average, 60.079 completed fps, and p95/p99 16.8 ms. The machine-readable result is [`s0-webgpu-run-linux-arm64-2026-12-19.json`](s0-webgpu-run-linux-arm64-2026-12-19.json). The strict `<=16.7 ms` threshold remains unmet. A previous 1024×1080 window attempt timed out without metrics after the window manager expanded it to 2048×2160 physical pixels.

The synthetic benchmark above does not load MapLibre. Current [MapLibre GL JS `MapOptions` docs](https://maplibre.org/maplibre-gl-js/docs/API/type-aliases/MapOptions/) still restrict `MapOptions.canvasContextAttributes.contextType` to `webgl2`. The official [graphics modernization tracking issue](https://github.com/maplibre/maplibre-gl-js/issues/7640) has an active Phase 3 WebGPU effort; PRs GM-3.2 through GM-3.7 are merged, but the backend itself is not released. Per the user's direction, I built and tested the upstream [WebGPU PoC PR #7411](https://github.com/maplibre/maplibre-gl-js/pull/7411) at pinned head `9a4a57714b738423304c8a77030facd72ff7bee7`. Its main, shared, and worker bundles loaded from the same `omo-app://bundle/` origin, and CEF found the NVIDIA adapter. MapLibre then failed before its first rendered frame:

```text
TypeError: Cannot read properties of null (reading 'getExtension')
  at new Context (omo-app://bundle/maplibre-gl-dev.mjs:17414:6)
  at new Painter (omo-app://bundle/maplibre-gl-dev.mjs:22659:18)
  at Map._setupWebGPUPainter (omo-app://bundle/maplibre-gl-dev.mjs:30423:18)
```

At that pinned source, `Context` receives a null WebGL context in WebGPU mode but calls the constructor argument `gl.getExtension(...)` unconditionally for `EXT_color_buffer_half_float` and `EXT_color_buffer_float`. I did not patch MapLibre or weaken CSP to get past this. No MapLibre frame-rate result exists. The full result and policy counters are recorded in [`s0-maplibre-webgpu-poc-7411-run-linux-arm64-2026-12-19.json`](s0-maplibre-webgpu-poc-7411-run-linux-arm64-2026-12-19.json); the separate synthetic run is in [`s0-webgpu-run-linux-arm64-2026-12-19.json`](s0-webgpu-run-linux-arm64-2026-12-19.json).

Reproduce the uncapped GPU-throughput run on the same host with:

```sh
CEF_ROOT=$(python3 scripts/prepare-009-cef.py --platform linux_arm64)
CEF_DIR="$CEF_ROOT/156.0.31/cef_linux_aarch64"
DISPLAY=:0 CEF_PATH="$CEF_DIR" LD_LIBRARY_PATH="$CEF_DIR" \
timeout 45s cargo +1.100.0 run -p omo-app --example cef_s0_policy \
  --features map-cef --locked -- \
  --s0-benchmark --enable-unsafe-webgpu --enable-features=Vulkan \
  --ignore-gpu-blocklist --disable-background-timer-throttling \
  --disable-renderer-backgrounding --disable-gpu-vsync \
  --disable-frame-rate-limit \
  --user-data-dir=/tmp/omo-cef-s0-vulkan-timestamp-profile
```

The emitted result includes adapter vendor, texture support, submitted and completed frame rates, request counters, and GPU timestamp percentiles. CEF also logged `inotify_init() failed: EMFILE` in this environment; `/proc` inspection found 116 of the per-user limit of 128 inotify instances already allocated before the final run. This host limit can add noise to CEF startup.

## Live request-policy and CSP runs

The earlier loopback-origin fixture verified that an allowlisted block request received the test Authorization header, while invalid same-origin image and XHR routes were canceled. With the host CSP string attached to that response, the different-port WebSocket trap received zero requests. Without CSP, the trap received one request because CEF's resource-load callback does not receive the WebSocket upgrade.

The response hook was corrected after checking CEF 156's headers: `CefResourceRequestHandler::OnResourceResponse` receives a read-only response and cannot be used to add CSP. `apply_csp_response_header` now applies the interceptor from `ResourceHandler::response_headers`, where CEF permits response mutation. The example registers `omo-app://` with identical `STANDARD | SECURE | FETCH_ENABLED | CORS_ENABLED` flags in the browser and subprocess app, and sets MIME type and charset separately.

The final live bundled-CSP and request-policy check ran from `omo-app://bundle/`. CEF loaded the page and policy script; console violations confirmed response CSP blocked the external image, external fetch, and WebSocket to the trap listener. Two disallowed paths on the allowlisted loopback origin (`/v1/not-allowed/probe` and an invalid tile route) were canceled by `OnBeforeResourceLoad`; the permitted block GET reached the fixture with the test Authorization header; the trap listener received zero requests. The WebSocket was blocked by CSP before CEF's native `websocket_upgrade` denial path; `denied_websockets=0` means that live callback case was not exercised. Unit tests separately assert that `ws://` and `wss://` URLs are canceled by the request policy and classify the `Upgrade: websocket` header case-insensitively:

```text
S0_CONSOLE ... source=omo-app://bundle/index.html ... external image ... violates ... img-src
S0_CONSOLE ... source=omo-app://bundle/s0-policy.js ... external fetch ... violates ... connect-src
S0_CONSOLE ... source=omo-app://bundle/s0-policy.js ... ws://127.0.0.1:<trap-port>/socket ... violates ... connect-src
S0_WEBSOCKET_RESULT state=S0_WS_BLOCKED
S0_POLICY_RESULT mode=policy allowed_authorization_seen=true blocked_listener_hits=0 denied_callbacks=2 denied_xhr=1 denied_images=1 denied_websockets=0
```

CEF netlog identified Chromium Local Network Access as the cause of the first custom-origin loopback failure: it recorded `LOCAL_NETWORK_ACCESS_CHECK result=lna-permission-required`, `LOCAL_NETWORK_ACCESS_PERMISSION_REQUESTED result=denied`, and `net_error=-385` before any TCP connection. The CEF permission handler now accepts only the exact serialized origin `omo-app://bundle/` when the requested bitmask is exactly `LOOPBACK_NETWORK` (`0x08000000`); LAN and all other permission prompts are denied. The final run recorded that permission as granted and then confirmed the loopback listener received the Authorization header.

## Reproduce the pinned MapLibre PoC attempt

In a checkout of MapLibre GL JS at PR #7411 head `9a4a57714b738423304c8a77030facd72ff7bee7`, build its development bundles:

```sh
npm ci --ignore-scripts
npm run codegen
npm run build-dev
npm run build-css
```

Then build the gated CEF example and run its explicit `--s0-maplibre` mode with `OMO_S0_MAPLIBRE_DIST` set to that checkout's `dist/` directory. This example route serves only the fixed development JS/shared/worker/CSS assets from the supplied directory and points MapLibre's worker URL at the same-origin bundle route:

```sh
CEF_PATH=/path/to/verified/cef_linux_aarch64 \
LD_LIBRARY_PATH=/path/to/verified/cef_linux_aarch64 \
OMO_S0_MAPLIBRE_DIST=/path/to/maplibre/dist \
./target/debug/examples/cef_s0_policy --s0-maplibre \
  --force-device-scale-factor=1 --enable-unsafe-webgpu \
  --enable-features=Vulkan --ignore-gpu-blocklist
```

The attempt currently exits with the recorded initialization error; the CEF policy probe still confirms loopback authorization and blocks disallowed paths.

## NSH focus and IME check

The user brought Omobench Studio forward. Orca still reported the app window was unfocused until the user explicitly allowed `--restore-window`; a click then focused the SQL editor, and `Ctrl+Space` plus key events were delivered to the text field. IBus reported the `libpinyin` engine, but the running app process had no `GTK_IM_MODULE` or `XMODIFIERS` variables and the pinyin sequence remained literal ASCII (`nihaonihao`) instead of entering composition. The SQL editor value was restored to `SELECT 1 AS value` after the probe.

The app binary links GTK4. Isolated launches with both `GTK_IM_MODULE=ibus` and `GTK_IM_MODULE=xim` (with `XMODIFIERS=@im=ibus`) logged `Gtk-WARNING: No IM module matching GTK_IM_MODULE=... found`. This environment cannot provide a valid Chinese IME comparison; the first process also lacked both input-method environment variables. Per the user's instruction, Chinese IME verification is deferred and is not counted as passed. The required sibling-surface focus test remains unverified because this app and the CEF policy example run as separate top-level windows, not integrated sibling child surfaces.

## Other checks

- Prepared and checksum-verified the Linux ARM64 CEF archive using the pinned lock entry; the matching cef-rs sample launched locally.
- The CEF 156.0.31 `cef_response.h` and `cef_resource_request_handler.h` confirm that `OnResourceResponse` responses are read-only; `ResourceHandler::response_headers` is the writable injection point.
- `cargo +1.100.0 fmt --all` and `CEF_PATH=... cargo +1.100.0 build -p omo-app --example cef_s0_policy --features map-cef --locked` passed after the response-hook correction and lightweight subprocess scheme registration.
- `cargo +1.100.0 check -p omo-app --locked` passed with default features, leaving `map-cef` opt-in.
- `CEF_PATH=... LD_LIBRARY_PATH=... cargo +1.100.0 test -p omo-app --features map-cef --locked` passed all 83 unit and integration tests, including exact-origin loopback permission grants and WebSocket URL denial classification.
- `CEF_PATH=... LD_LIBRARY_PATH=... timeout 12s target/debug/examples/cef_s0_policy --user-data-dir=/tmp/omo-cef-s0-loopback-final --log-net-log=/tmp/omo-s0-loopback-final.json --net-log-capture-mode=Everything` exited 0. It confirmed the bundle CSP, exact-origin loopback permission, authenticated block GET, cancellation of disallowed loopback paths, and zero trap-listener requests.
- Hosted CI run [`50960885662`](https://github.com/chorust/OmO/actions/runs/50960885662) on commit `2f51ef3` passed all 4 matrix jobs (`ubuntu-24.04` / `linux_amd64`, `ubuntu-24.04-arm` / `linux_arm64`, `macos-15` / `osx_arm64`, and `macos-15-intel`), including gated `map-cef` + `cef_s0_policy` builds/tests on `linux_amd64` and `osx_arm64`, boundary checks, and `ci-verify-map.py` (sidecar v4).

## Hybrid WebGL2 basemap + standalone WebGPU overlay run (2026-12-22)

Because upstream MapLibre WebGPU PR #7411 remains broken at `Context` construction, we also verified an unpatched **MapLibre GL JS 6.23.0 WebGL2 basemap** paired with a camera-synced **standalone WebGPU `R32Float` compute + alpha-blended render overlay** (`web/omo-map-web/src/layers/webgpu-overlay.ts`, served from `omo-app://bundle/` via `cef_s0_policy --s0-hybrid`, with offline worker loading via `maplibregl.setWorkerUrl(...)`). Both runs used `1024×1024` `r32float` input/storage textures, `1024×1024` CSS viewport at DPR 1, 600 frames of continuous pan/zoom/palette updates, and live CSP/request-policy traps. Full machine-readable output: [`s0-hybrid-webgl2-webgpu-run-linux-arm64-2026-12-22.json`](s0-hybrid-webgl2-webgpu-run-linux-arm64-2026-12-22.json).

- **Vsync-capped**: `ok=true`, `maplibre_webgl2_ok=true`, `overlay_sync_ok=true` (`600/600` frames, `max_sync_delta_deg=0`), `compile_errors=[]`, `fps_avg=60.114`, `fps_completed=60.09`, `p50=16.6 ms`, `p95=17.4 ms`, `p99=17.7 ms`, `gpu_p95=0.05136 ms`, `gpu_p99=0.052768 ms`, `queue_drain=4 ms`.
- **Uncapped (`--disable-gpu-vsync --disable-frame-rate-limit`)**: `ok=true`, `maplibre_webgl2_ok=true`, `overlay_sync_ok=true` (`600/600` frames, `max_sync_delta_deg=0`), `compile_errors=[]`, `fps_avg=1882.648`, `fps_completed=704.804`, `p50=0.4 ms`, `p95=0.9 ms`, `p99=1.3 ms`, `gpu_p95=0.076288 ms`, `gpu_p99=0.083456 ms`.
- **Policy checks (both runs)**: `allowed_authorization_seen=true`, `blocked_listener_hits=0`, `denied_callbacks=2`, `denied_xhr=1`, `denied_images=1`, `S0_WS_BLOCKED`, zero MapLibre worker or console errors beyond the intentional CSP block probes.

## NSH sibling child-surface focus round-trip (2026-12-22)

With `T030` mounting `omo-app::ui::map_cef::embed` (`nsh-platform-linux` `NativeComponent` `"omo-cef-map"`, OSR `gtk4::Picture`) behind `--features map-cef`, we launched `target/debug/omo-app` on `DISPLAY=:0` connected to a live `target/debug/omo-worker` (`OMOBENCH_BOOTSTRAP_CONFIG=/tmp/omo-009-fault-bootstrap/bootstrap-config.json`):

- Window created: `WID=71303172` (`2880×1920` physical pixels).
- Clicking into the Map / CEF child surface kept window focus cleanly (`FOCUS_AFTER_MAP=71303172`).
- Clicking back to the SQL editor panel and sending key events (`a b c`) succeeded with zero focus traps (`FOCUS_AFTER_SQL=71303172`, `APP_ALIVE_AFTER_FOCUS_ROUNDTRIP=true`), zero panics, zero missing-component warnings, and clean `SIGTERM` exit.
- Chinese IME verification remains deferred per user instruction and is not counted as passed.

## Open acceptance items

- Upstream MapLibre WebGPU PR #7411 still fails during `Context` construction; the hybrid **WebGL2 basemap + standalone WebGPU overlay** path passes unpatched at `704.804` completed fps uncapped (`p95=0.9 ms`, `gpu_p95=0.076 ms`) and `60.114 fps` vsync-capped (`p50=16.6 ms`, `p95=17.4 ms`, `gpu_p95=0.051 ms`).
- Formal sign-off on `T025`/`T036` requires deciding whether the hybrid WebGL2+WebGPU numbers satisfy the `<= 16.7 ms` gate (uncapped `p95=0.9 ms` / GPU `p95=0.051 ms`, vsync-capped `p95=17.4 ms`) and closing out the deferred Chinese IME item.

Keep T025 unchecked and the gated CEF/WebGPU phases paused until all acceptance items have passing evidence.
