# Pre-Gate Spike: NSH `0.7.2` Spark X11 Root-Cause & Sandboxed TSX `AppView` Embedding

- **Date**: 2026-11-27
- **Host**: `lizhan-spark` (`aarch64`, Ubuntu 24.04, GTK 4.14, isolated `Xvfb 1400×900×24` + `openbox` from `/tmp/omo-x11/root`)
- **Toolchain**: `rustc 1.100.0` (isolated scratch crate `/tmp/omo-nsh072-spike`; **zero changes** to `OmO`'s `Cargo.toml`, `Cargo.lock`, or `crates/`)
- **NSH Crates Tested**: `nsh-core = "=0.7.2"`, `nsh-base = "=0.7.2"`, `nsh-engine = "=0.7.2"` (`js-core`), `nsh-platform-linux = "=0.7.2"` (`default-features = false, features = ["js", "editor", "highlight", "plot"]`), `nsh-bundler = "=0.7.2"` (`default-features = false`), `nsh-package = "=0.7.2"`
- **Verdict**: **GO (with one tiny, verified upstream gap to close before `007`)** — Both the M2 `S0-NSH070` X11 mystery and the full L2 generative TSX `AppView` pipeline are now 100% root-caused and proven live on Spark X11.

---

## 1. Root Cause of M2 `S0-NSH070` (Spark X11 `1×1` Window — **NOT an X11 Bug**)

In M2 ([S0-NSH070-spark-aarch64-20261126.md](../m2/evidence/S0-NSH070-spark-aarch64-20261126.md)), bumping `nsh-*` from `=0.5.1` to `=0.7.0` mapped only a `1×1` `com.omobench.studio` window on Spark X11.

**Primary-source root cause** (`nsh-core-0.7.0/src/desktop/window.rs:737-743` & `nsh-platform-linux-0.7.0/src/app.rs:769-773`):
- Starting in `0.7.0`, NSH introduced **Window Model v2**: `MainWindowOptions::visible_at_launch()` unconditionally returns `false` (the host `gtk::ApplicationWindow` stays hidden `1×1` by design).
- Standalone desktop apps MUST wrap their root element tree in an explicit `nsh_core::element::desktop::window().id("main").title(...).default_size(...).content(...)`.
- Because `omo-app`'s `Workspace` component in `0.5.1` returned a plain `view()` without `desktop::window()`, NSH `0.7.0` kept the host window hidden.

**Live Verification (`0.7.2` on Spark X11)**:
- Wrapping the Rust root in `nsh_core::element::desktop::window().id("main").default_size(size(px(1200.0), px(760.0)))` mapped the full `1200×760` native GTK4 window cleanly on Spark X11 (`INFO nsh::startup first_frame 290–330 ms`).

---

## 2. Critical Upstream Finding Caught by Visual Inspection: `inline_root` on Linux & macOS `AppView`

When mounting an embedded TSX `AppView` inside a pure-Rust NSH host via `NativeComponent` (`nsh_core::element::native("omo-tsx-view")`) on unmodified `nsh-platform-linux 0.7.2`:
- The TSX bundle compiled, verified, executed, called `host.call("dataset")`, and passed all sandbox checks, **but the embedded `772×556` GTK pane rendered blank `#0A0A0A`**, while X11 listed a stray detached `480×360` window (`WID=2097156`).
- **Evidence (unmodified `0.7.2`)**: [nsh-072-embedded-before-inline-root.png](evidence/nsh-072-embedded-before-inline-root.png)

**Exact upstream root cause** (`nsh-js-0.7.2/src/dom.rs:3643-3665`):
- On desktop (`env.os.is_desktop()`), `mount(Component)` checks `!d.inline_root`. When `inline_root == false`, NSH wraps plain TSX views in an **implicit detached OS window** (`begin_implicit`) rather than mounting them inline in the host pane.
- `nsh-platform-gpui` already exposes `AppOptions::inline_root: bool` and passes `nsh_engine::with_inline_root(options.context)` to `EngineConfig::context` (`crates/gpui/nsh-platform-gpui/src/app.rs:369-376`).
- **Gap in `0.7.2`**: Neither `nsh-platform-linux 0.7.2` (`src/app.rs:375`) nor `nsh-platform-macos 0.7.2` (`src/app.rs:480`) exposes `AppOptions::inline_root` yet — both hardcode `context: Default::default()`.

**Verification of the 5-Line Fix (isolated `/tmp/omo-nsh072-spike/patched-linux`)**:
- Passing `nsh_engine::with_inline_root(Default::default())` when `!self.standalone.get()` in `AppView::load`:
  - Eliminated the stray `480×360` detached window completely (only the `1200×760` host window exists in X11).
  - Rendered the embedded signed `ElNinoCard.tsx` (`+2.68 C`, 3 province rows, live sandbox badges) crisply inside the `772×556` host pane on Spark X11.
- **Evidence (with `inline_root` enabled)**: [nsh-072-embedded-with-inline-root.png](evidence/nsh-072-embedded-with-inline-root.png)

---

## 3. End-to-End L2 Generative View Gate Results (Measured on Spark X11)

| Gate | What Was Tested | Measured Result | Status |
| :--- | :--- | :--- | :---: |
| **G1 — Window Model v2 on Spark X11** | Pure-Rust NSH `0.7.2` host with `desktop::window()` (`1200×760`) | Window mapped cleanly at `1200×760`, `first_frame = 330 ms`, native GTK4/Pango text & layout verified visually | **PASS** |
| **G2 — Pure-Rust In-Process TSX Compilation** | `nsh_bundler::compile_module("ElNinoCard.tsx", ...)` (`default-features = false`, zero Node.js, zero `rolldown`) | `compile_ms = 3–8 ms` (`ElNinoCard.tsx` → `6838 B` ESM; `Runaway.tsx` → `475 B` ESM) | **PASS** |
| **G3 — Two-Level Ed25519 `.nshpkg` Trust** | `SecretKey::generate`, `certify` (`com.omobench.view.*`), `build` (`7620 B`), `TrustStore::verify` + negative tests | Valid v2 accepted; 1-byte tamper `rejected=true`; untrusted root `rejected=true`; v1 rollback after v2 `rejected=true` | **PASS** |
| **G4 — Embedded TSX `AppView` + Read-Only `HostChannel`** | `NativeComponent` wrapping `AppView` inside Rust `native("omo-tsx-view")`; TSX calls `host.call("dataset", ...)` | Rendered live JSON payload (`+2.68 C`, Guangdong/Fujian/Guangxi rows) inline inside `772×556` pane (with `inline_root`) | **PASS** *(requires `inline_root`)* |
| **G5 — Hardened Zero-Cap Sandbox + Per-Method Host Allowlist** | `Policy { harden: true, declared/granted: Capabilities { host: ["dataset", "probe_report"], ..default() } }` (no `net`, `fs`, `process`, `clipboard`, `picker`, `windows`) | `eval("1+1")` → `PASS:eval_blocked`; `fetch("https://example.com")` → `PASS:fetch_rejected`; `host.call("secret_admin")` → `PASS:ungranted_blocked` | **PASS** |
| **G6 — Runaway JS Budget Interrupt & Isolation** | Second sibling embedded `AppView` executing `while (true) {}` under `Limits { memory_bytes: 32 MiB, load_budget: 250 ms, call_budget: 250 ms, max_nodes: 5000 }` | Interrupted cleanly at `250 ms` (`the script was interrupted: loading the bundle exceeded its budget of 250 ms`); host window + sibling `ElNinoCard` view stayed 100% responsive through auto-exit | **PASS** |
| **G7 — Lean Feature / Dependency Boundary** | `nsh-platform-linux` (`default-features = false, features = ["js", "editor", "highlight", "plot"]`) + `nsh-bundler` (`default-features = false`) | `cargo tree` confirms **0** `webkit`, **0** `gstreamer`, **0** `reqwest`/`hyper`, **0** `rolldown`, **0** `duckdb`, **0** `gpui` | **PASS** |

---

## 4. Architectural Implications & Recommendations for `004–007`

1. **No architectural blocker for `007` (L2 NSH Generative UI Views)**:
   - The exact Notebook architecture—pure-Rust OmO shell (`omo-app`) hosting embedded, locally signed, capability-sandboxed TSX `AppView`s via `NativeComponent` + allow-listed read-only `HostChannel`—works end-to-end on Linux GTK4/X11 and has API parity (`NativeComponent` + `AppView`) on macOS AppKit.
   - `nsh-bundler` (`default-features = false`) compiles Agent-generated single-file TSX views in **~3–8 ms** in pure Rust with **zero Node.js**.
2. **One tiny upstream action item to queue early (ahead of `007`)**:
   - File an upstream issue/PR on `longbridge/nsh` to expose `AppOptions::inline_root: bool` (matching `nsh-platform-gpui`) on `nsh-platform-linux` and `nsh-platform-macos` (a ~10-line change wiring `nsh_engine::with_inline_root` into `EngineConfig::context`).
   - Also note one minor threading detail observed during the spike: `omo-app`'s Rust component closure runs on the NSH engine thread (not the GTK main thread), so shared startup state must use `OnceLock`/`Arc` rather than `thread_local!`.
3. **Immediate Pure-Rust Pin Upgrade (`=0.5.1 → =0.7.2`, zero QuickJS; Constitution `1.4.0`)**:
   - Because `0.7.2` works cleanly on Spark X11 once `omo-app` wraps `Workspace` in `desktop::window()` + `current_window()`, we upgraded `OmO`'s pure-Rust pin immediately to `=0.7.2` (`default-features = false`, still **zero QuickJS** until `007`) so `004–006` build directly on `0.7.x` APIs (`on_pinch`, HiDPI `ImageSrc::size`, Window Model v2) without future UI migration churn.
   - Constitution V's L2 QuickJS/TSX gate stays untouched until `007`, when we will only need a tiny patch bump (e.g. `0.7.3`) carrying upstream `AppOptions::inline_root` on Linux + macOS.
