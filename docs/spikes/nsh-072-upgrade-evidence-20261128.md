# NSH `=0.5.1 → =0.7.2` Pure-Rust Upgrade Evidence (Constitution `1.4.0`)

- **Date**: 2026-11-28
- **Host**: `lizhan-spark` (`aarch64-unknown-linux-gnu`, Ubuntu 24.04, GTK 4.14, isolated `Xvfb 1600×1000×24` + `openbox`)
- **Toolchain**: `rustc 1.100.0` (`rust-toolchain.toml`)
- **NSH Pin**: `nsh-core`, `nsh-base`, `nsh-platform-linux`, `nsh-platform-macos` = **`=0.7.2`** (`default-features = false`, `features = ["editor", "highlight", "plot"]`; **zero QuickJS**)
- **Constitution**: Amended to **`1.4.0`** (`.specify/memory/constitution.md`, Principle II)

---

## 1. Code Changes

- [Cargo.toml](../../Cargo.toml) & [crates/omo-app/Cargo.toml](../../crates/omo-app/Cargo.toml): exact `nsh-*` pins bumped from `=0.5.1` to `=0.7.2` (no `js` feature).
- [crates/omo-app/src/ui/workspace.rs](../../crates/omo-app/src/ui/workspace.rs): wrapped `Workspace` content in Window Model v2 `nsh_core::element::desktop::window().id("main").title("Omobench Studio").default_size(size(px(1440.0), px(960.0))).content(workspace_content)`.
- [crates/omo-app/src/ui/project_ctl.rs](../../crates/omo-app/src/ui/project_ctl.rs): migrated `install_window()` from `main_window()` (hidden host in `0.7+`) to `current_window()` for reactive window title updates, `close_on_press: Some(false)`, `on_close_press`, and `window.close()`.
- [scripts/check-boundaries.sh](../../scripts/check-boundaries.sh): updated exact `nsh-*` pin assertion to `=0.7.2`.

---

## 2. Automated Verification Results

| Check | Command | Result |
| :--- | :--- | :---: |
| **Boundary self-test** | `bash scripts/check-boundaries.sh --self-test` | **PASS** (`21 forbidden boundary injections detected`) |
| **Dependency & pin boundaries** | `bash scripts/check-boundaries.sh` | **PASS** (`dependency boundaries are valid` — zero QuickJS, zero DuckDB in `omo-app`, zero UI in core crates, exact `=0.7.2` pins) |
| **Compile check (default & all-features)** | `cargo check --workspace --all-targets --locked` & `cargo check -p omo-app --all-features --all-targets --locked` | **PASS** (0 errors, 0 warnings) |
| **Full workspace test suite** | `cargo test --workspace --locked` | **PASS** (0 failed across all workspace crates; only pre-existing ignored live-network tests skipped) |

---

## 3. Live Spark X11 GUI Acceptance (`omo-app` + `omo-worker`)

Environment: `Xvfb 1600×1000×24` + `openbox`, `OMOBENCH_BOOTSTRAP_CONFIG=/tmp/omo-gui-run/bootstrap.json`, isolated `XDG_DATA_HOME`/`XDG_CONFIG_HOME`, `./target/debug/omo-app` + `./target/debug/omo-worker`.

1. **Window Model v2 Mapping & Reactive Title**:
   - `Omobench Studio` mapped cleanly at `1440×960` within 2 s (`WID=2097156`).
   - Reactive title transitioned live via `current_window().set(...)`:
     `Untitled project ● [edited] — Omobench Studio` → `Untitled project ● [draft staged] — Omobench Studio`.
   - `NSH_FPS=1` logged steady native rendering (`26–42 fps`, `js 0.00 ms`).
2. **Engine Bootstrap & Map Tab Rendering**:
   - Worker bootstrapped `DuckDB v2.0.0` + `Duckomo v0.4.0` (`github-release-unsigned / linux_arm64`) → `ENGINE READY`.
   - Clicking `Map` tab rendered global Natural Earth coastlines, turbo colorbar legend, and map controls cleanly.
   - Screenshot: [omo-app-072-map-tab.png](evidence/omo-app-072-map-tab.png)
3. **Close Guard & Clean Exit**:
   - Pressing `Ctrl+W` triggered `current_window().on_close_press(...)` → displayed centered native modal `Save changes to this project?` (`Save` / `Discard` / `Cancel`).
   - Screenshot: [omo-app-072-close-guard.png](evidence/omo-app-072-close-guard.png)
   - Clicking `Discard` discarded the draft, called `current_window().close()`, and exited the process cleanly (`RC=0`).
