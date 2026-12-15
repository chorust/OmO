# Feature 004 locked workspace and boundary evidence

Run date: 2026-12-11 UTC  
Workspace: `lizhan-spark`, Linux arm64 (`aarch64`), Rust `1.100.0`  
Artifact lock: `artifacts/duckomo.lock.json` (worktree diff empty)

## Commands and results

- `cargo +1.100.0 test --workspace --locked` — passed. The existing live network tests remained ignored by their checked-in guards. Feature 004 tests in this default invocation include catalog, archive planning, snapshot store, protocol schemas, and worker envelope request-ID propagation.
- `cargo +1.100.0 check --workspace --all-targets --locked` — passed.
- `cargo +1.100.0 check -p omo-worker --features test-fault-injection --locked` — passed.
- `scripts/check-boundaries.sh` — passed: dependency boundaries are valid.
- `scripts/check-boundaries.sh --self-test` — passed: all 21 forbidden boundary injections were detected.
- `cargo +1.100.0 tree -p omo-app --locked -e normal` — contains neither DuckDB nor QuickJS; `cargo +1.100.0 build -p omo-app --release --locked` — passed.
- `cargo +1.100.0 tree -p omo-engine --locked -e normal -i duckdb` — resolves DuckDB `1.20000.1` through `omo-engine`.
- DuckDB remains pinned to `=1.20000.1` in `Cargo.toml` and `Cargo.lock`. The shared worktree also contains separate NSH `0.5.1`→`0.7.2` manifest/lock changes; those unrelated edits are excluded from the Feature 004 candidate commit.
- `artifacts/duckomo.lock.json` remains unmodified; its entries remain pinned to Duckomo `v0.4.0`.
- Python syntax compilation passed for `scripts/perf-004.py`, `scripts/verify-004-oracles.py`, `scripts/fault-inject-004.py`, and `scripts/omo_worker_client.py`.
- `cargo +1.100.0 test -p omo-worker --bin omo-worker --locked` and the same command with `--features test-fault-injection` — passed; the production build rejects injected commit faults and the gated test build accepts the known step.

## Additional verification — 2026-12-11

- Re-ran `cargo +1.100.0 test --workspace --locked` after the GeoParquet and recovery changes — passed.
- Re-ran `cargo +1.100.0 check --workspace --all-targets --locked`, `cargo +1.100.0 check -p omo-worker --features test-fault-injection --locked`, and `cargo +1.100.0 build -p omo-app --release --locked` — passed.
- `python3 scripts/ci-verify-map.py` — passed on Linux arm64 (`valid_count=33431`, 4 tiles filled).
- `python3 scripts/ci-verify-era5.py --worker target/debug/omo-worker --timeout 900` — passed on Linux arm64 using the workflow's debug worker path. The latest candidate seam run reported 9,567 ms for 58,514 file-interface bytes; offline reuse read zero remote bytes.
- Release-mode spatial and composite integration tests, independent polygon/composite NumPy/Shapely oracles, and all V7 fault profiles passed; details are in `spatial-oracles.md`, `budget-and-recovery.md` and `fault-inject-004.json`.

## Feature-only candidate validation — 2026-12-12

An isolated Feature 004 candidate tree based on workspace revision `2fdacaeb5473fcfdfd76b1de92dbaf6bc2cf9e77` contains the feature changes without the separate NSH/UI/Specify edits or their lockfile updates. Under the original locked dependency set, it passed `cargo +1.100.0 test --workspace --locked`, `cargo +1.100.0 build --workspace --locked`, `cargo +1.100.0 check --workspace --all-targets --locked`, the worker fault-injection check, release worker/app builds, both dependency-boundary checks and Python syntax compilation. The isolated candidate's V8 debug-worker smoke also passed, including live seam parity, offline reuse, spatial aggregation and composite lineage.

## Hosted CI matrix — 2026-12-13

[GitHub Actions run 49078724404](https://github.com/chorust/OmO/actions/runs/49078724404) passed on candidate revision `c3fbdf311041bc74aa58e5ec34965dbdd6589785`. Linux x86_64, Linux arm64 and macOS arm64 completed the locked workspace build and tests, dependency boundary checks, Duckomo bootstrap, M1/M2 smoke and Feature 004 V8 smoke. Intel Mac completed the locked workspace build and tests; Duckomo smoke remained build-only as configured. Job durations were 14m02s, 27m53s, 20m47s and 22m56s respectively. The V8 reports and platform seam metrics are recorded in [CI smoke evidence](ci-era5-smoke.md).
