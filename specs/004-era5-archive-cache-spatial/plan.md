# Implementation Plan: Open-Meteo S3 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation

**Branch**: `004-era5-archive-cache-spatial` (spec directory only; no git branch created) | **Date**: 2026-12-06 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/004-era5-archive-cache-spatial/spec.md`

## Summary

Feature `004` equips OmO's UI-free analytical core with three foundational capabilities needed for multi-decade historical climate & energy research Notebooks (`005`–`007`), without modifying `duckomo` or reimplementing an OM storage engine (Constitution Principles III & VII):

1. **Thin Open-Meteo S3 ERA5 Archive Adapter over pinned `duckomo v0.4.0`**: Extends `catalog/products.json` (`omo-catalog/1`, backward-compatible) with `layout.kind = "archive_om"` entries for `copernicus_era5` (11 full-history atmospheric variables + `sea_surface_temperature` with its verified `chunk_962` floor), `copernicus_era5_land`, and `copernicus_era5_ocean`. Isolates all archive SQL routing inside one internal module (`omo_engine::archive::adapter`) that partitions windows strictly around each entry's `cutover_utc`, eliminates 2021/2022 overlap duplicates, performs per-object DuckDB temporal rollups (`hourly`/`daily`/`monthly`/`seasonal` + paired `u/v` wind magnitude) with seam merging from counts, sums and extrema, and compensates cleanly for our Phase 0 finding that `duckomo v0.4.0`'s `read_om_series` zero-pads `chunk_{:04}.om` (404 on S3's unpadded `chunk_904..999.om`, delegating to `read_om_series` for 4-digit chunks `>= 1000` or padded fixtures and `read_om`/`read_om_regions` for `year_YYYY.om` and unpadded `< 1000` chunks).
2. **Read budgets and immutable Parquet snapshots**. Plan locally, reject excessive object or output counts, and account for observed file-interface bytes after each serial scan. Use deadline cancellation and discard staged results on failure. Each refresh commits a new snapshot ID via sidecar rename.
3. **DuckDB `spatial` Grid-to-Polygon Aggregation & Multi-Event Sign-Consistency Statistics**: Stages local GeoJSON/GeoParquet polygons and CSV/Parquet auxiliary event tables into `<data_dir>/inputs/` with SHA-256 provenance (compatible with locked `allowed_directories`), executes 100% local `cos(lat)` area-weighted polygon aggregation (with `nearest_centroid` / `strict_empty` small-polygon policies) and `fixed_period` / `centered_rolling_window` multi-event anomaly & sign-consistency (`k/N`, `consistent` / `leaning` / `inconsistent`) operators, and persists derived results as lineage-linked snapshots (`SC-005`, `SC-006`).

All operations are exposed via additive `omo-protocol` v1 worker messages in `omo-worker` and a UI-free headless CLI binary `omo-archive` supervising `omo-worker` over framed stdio IPC—adding **zero** new workspace crates, **zero** new Cargo dependencies, and no UI changes.

## Technical Context

**Language/Version**: Rust `1.100.0` (`rust-toolchain.toml`), workspace MSRV `1.97`. Python 3 (`numpy` / `shapely` for independent geometric/statistical verification oracles, fault-injection runners, and CI smoke tests).

**Primary Dependencies**:
- **Zero new Cargo dependencies** (`Cargo.lock` unchanged!):
  - Locked engine: `DuckDB v2.0.0` (`duckdb =1.20000.1`, `omo-engine`/`omo-worker` only) + locked `duckomo v0.4.0` (`artifacts/duckomo.lock.json`, `community-signed` preferred, `github-release-unsigned` explicit) + DuckDB `spatial` extension provisioned via verified R4 `install_spatial_before_lock` + post-lock `ensure_spatial()`.
  - Existing UI-free workspace crates: `arrow`, `arrow-ipc`, `clap`, `hex`, `serde`, `serde_json`, `sha2`, `tempfile`, `thiserror`, plus Rust `1.100.0` stdlib `std::fs::File::lock()`.
  - Shell pin (untouched by `004`): `nsh-* =0.7.2` (`default-features = false`, pure Rust, zero QuickJS, per Constitution `1.4.0`).

**Storage**:
- Catalog: `catalog/products.json` (`omo-catalog/1` with additive `archive_om` layout and `RegularGridParams`);
- Materialized Snapshot Store: `<data_dir>/snapshots/<snapshot_id>.parquet` + atomic `<snapshot_id>.parquet.omo.json` (`omo-snapshot-sidecar/1`) + `.locks/<canonical_request_hash>.lock` (isolated from ephemeral `<data_dir>/results/g<gen>/`);
- Staged content-addressed user inputs: `<data_dir>/inputs/boundaries/<sha256>.<ext>` and `<data_dir>/inputs/tables/<sha256>.<ext>` (inside locked `allowed_directories`).

**Testing**:
- `cargo +1.100.0 test --workspace --locked`: unit & integration tests covering `omo-catalog/1` `archive_om` parsing & backward compatibility, cutover/leap-year/antimeridian planner arithmetic, `CoverageUnavailable` (`SC-002`), pre-flight & runtime `BudgetExceeded` (`SC-003`), snapshot store atomic commit/cache-hit/corrupt/concurrent/GC/offline flows (`SC-004`), DuckDB `spatial` polygon ingestion & aggregation (`SC-005`), multi-event anomaly & consistency math (`SC-006`), worker protocol dispatch, and `omo-archive` CLI end-to-end;
- Live-network seam parity tests (`--ignored`, plus `scripts/ci-verify-era5.py`) verifying 2021/2022 `528`-hour continuity and bit-exact parity (`SC-001`, `SC-009`). Exercise the year/chunk and chunk/chunk transitions separately;
- Independent Python/NumPy/Shapely oracle cross-check (`scripts/verify-004-oracles.py`) verifying `SC-005` & `SC-006`;
- Fault-injection suite (`scripts/fault-inject-004.py`, ≥ 10 trials each of budget abort, cancel, `kill -9`, offline remote, and commit-kill at `step1..3`, `SC-007`) and local latency benchmark (`scripts/perf-004.py`, `SC-004`).

**Target Platform**:
- Reference host: `lizhan-spark` (`aarch64-unknown-linux-gnu`);
- GitHub Actions CI & release (Constitution 1.4.0): `linux_amd64`, `linux_arm64`, `osx_arm64` (full headless + live ERA5 smoke via `scripts/ci-verify-era5.py`), plus build-only `macos-15-intel`.

**Project Type**: Headless analytical engine, protocol, worker, and CLI layer inside the existing 5-crate native desktop workbench workspace (`omo-engine`, `omo-protocol`, `omo-worker`, `omo-project`, `omo-app`).

**Performance Goals**:
- Dry-run archive planning (`archive_plan`): **< 500 ms** locally (steady-state planner timing) with **0 OM payload bytes read** (`SC-003`);
- Local materialized snapshot query (`snapshot_query` on regional seasonal Parquet): **< 200 ms** p95 on Spark with **0 remote network requests** (`SC-004`).

**Constraints**:
- Zero UI crates (`nsh-*`, `gpui*`, `tauri*`) in core crates; zero `duckdb`, QuickJS, or HTTP client crates in `omo-app`; zero `zstd-sys`, `tokio`, `reqwest` in `omo-engine` (`scripts/check-boundaries.sh`, `SC-008`);
- Zero modifications to `~/repo/github/duckomo` or `~/repo/github/duckling` (Constitution Principle VII);
- Per-connection verified `open_bootstrapped` + locked `allowed_directories` + R4 `ensure_spatial` (Constitution Principle III);
- Single active request per supervised `omo-worker`, stdout carries framed protocol messages only, logs go to stderr, 3-level cancellation, single-commit-point sidecar rename (`EXDEV` is an error) (Constitution Principle IV).

**Scale/Scope**:
- Up to 80+ years of hourly ERA5 (`1940–2026+`, `0.25°` `1440×721` global grid, `0.1°` ERA5-Land, `0.5°` ERA5-Ocean), regional bboxes up to continental scale (e.g. China `145×249 = 36,105` cells × 70 seasonal years = `2.53M` rows), station tables up to `1,000+` stations, polygon boundary sets (provinces/watersheds) with tens to hundreds of features, and multi-decade event catalogs (e.g. 15–30 El Niño/La Niña seasons).

## Constitution Check

*GATE: Evaluated before Phase 0 research and re-verified after Phase 1 design against Constitution `v1.4.0`.*

| Principle | Pre-Research | Post-Design | Evidence / Compliance Notes |
|---|---|---|---|
| **I. UI-Free Core Crates** | **PASS** | **PASS** | Place shared filesystem recovery in `omo-protocol`. The app uses this through its existing host facade. Engine publication stays in `omo-engine`. |
| **II. One Native Shell: NSH Pure Rust, Exactly Pinned** | **PASS** | **PASS** | `nsh-* =0.7.2` (`default-features = false`, zero QuickJS) remains untouched and enforced by `scripts/check-boundaries.sh`. |
| **III. Pinned Engine, Per-Connection Verified Bootstrap** | **PASS** | **PASS** | `DuckDB v2.0.0` (`=1.20000.1`) and `duckomo v0.4.0` stay locked. All OM queries accept only `&BootstrappedConn` / `&mut BootstrappedConn`, `spatial` loads strictly through R4 `ensure_spatial()`, user inputs stage into `data_dir/inputs/` to preserve locked `allowed_directories`, and offline mode rejects uncached remote reads with `FailKind::Capability`. |
| **IV. Supervised Engine Process & Explicit State Boundaries** | **PASS** | **PASS** | `omo-archive` supervises `omo-worker` over framed IPC. Use generation-aware cancellation and stage immutable revisions under `snapshots/`. A sidecar rename publishes the result. Output and runtime budgets are enforced as described in R-03. |
| **V. Staged, Gated Dynamic Reports** | **PASS** | **PASS** | L0 boundary preserved: no TSX, no QuickJS, no dynamic report execution. Materialized Parquet snapshots + lineage DAG establish the exact frozen-data contract required for `005`'s isolated Report Worker. |
| **VI. Evidence Before Claims** | **PASS** | **PASS** | This verdict covers the design. R-01 documents the observed padding and dimension behavior. The quickstart defines acceptance scenarios to run during implementation. |
| **VII. Hands Off Neighbouring Repositories** | **PASS** | **PASS** | Zero writes/commits/PRs to `duckomo` or `Duckling`. Thin `duckomo v0.4.0` SQL routing is isolated in one module (`omo_engine::archive::adapter`) so future upstream `duckomo` hybrid/unpadded `read_om_series` support (`OQ-3`) is a single-module swap. |

## Project Structure

### Documentation (this feature)

```text
specs/004-era5-archive-cache-spatial/
├── spec.md                         # Feature specification
├── plan.md                         # This implementation plan
├── research.md                     # Phase 0 empirical research & decisions (R-01..R-06)
├── data-model.md                   # Phase 1 entities, schemas, lineage DAG & state machine
├── quickstart.md                   # Phase 1 end-to-end validation guide (V1–V8)
├── contracts/
│   ├── catalog-archive.md          # omo-catalog/1 archive_om extension contract
│   ├── snapshot-store.md           # Materialized Snapshot Store & omo-snapshot-sidecar/1
│   ├── spatial-and-composite.md    # DuckDB spatial aggregation & multi-event statistics
│   └── worker-protocol-004.md      # Worker protocol v1 extensions & omo-archive CLI
└── tasks.md                        # Phase 2 output (/speckit.tasks - NOT created here)
```

### Source Code (repository root)

```text
catalog/products.json                             # EXTEND: add copernicus_era5 (12 vars),
                                                  #         copernicus_era5_land, copernicus_era5_ocean
crates/
├── omo-protocol/src/
│   ├── lib.rs                                    # EXTEND: export archive, snapshot, spatial modules
│   ├── series.rs                                 # EXTEND: ArchiveLayout, RegularGridParams on CatalogEntry
│   ├── export.rs                                 # EXTEND: snapshot sidecar schema and shared recovery
│   ├── state.rs                                  # EXTEND: CoverageUnavailable, BudgetExceeded,
│   │                                             #         InvalidGeometry, SnapshotNotFound, SnapshotCorrupt
│   ├── archive.rs                                # NEW: ArchiveVariableSpec, ArchiveSpatialScope, TemporalRollup,
│   │                                             #      ReadBudget, ArchiveWindowPlan, PlannedObjectSegment, IPC bodies
│   ├── snapshot.rs                               # NEW: SnapshotSidecarV1, MaterializedSnapshotSummary,
│   │                                             #      CanonicalSnapshotKey, SnapshotLineage, store IPC bodies
│   └── spatial.rs                                # NEW: PolygonBoundarySpec, SmallPolygonPolicy, AuxiliaryTableRef,
│                                                 #      EventCompositeSpec, BaselineMode, ConsistencyThresholds
├── omo-engine/src/
│   ├── lib.rs                                    # EXTEND: export archive, snapshot, spatial modules
│   ├── export.rs                                 # REUSE: commit_staged for snapshot publication
│   │                                             #         for both exports and snapshot store
│   ├── archive/
│   │   ├── mod.rs                                # NEW: orchestrator, budget watchdog, scan metrics accumulator,
│   │   │                                         #      per-object rollup & exact partial-aggregate seam merge
│   │   ├── adapter.rs                            # NEW (FR-024): isolated DuckomoV04Adapter trait/module
│   │   │                                         #      (read_om_series for 4-digit/padded; read_om/read_om_regions
│   │   │                                         #      for year_YYYY.om & unpadded <1000 chunks; static/meta.json)
│   │   └── planner.rs                            # NEW: cutover partitioning, leap-year slots, antimeridian split,
│   │                                             #      coverage checks, pre-flight ReadBudget validation
│   ├── snapshot/
│   │   ├── mod.rs                                # NEW: MaterializedSnapshotStore (canonical hash, OS lock,
│   │   │                                         #      atomic commit_staged, cache hit verify, list/inspect/verify/
│   │   │                                         #      export/gc/query, offline guards, fault_inject_commit_step)
│   │   └── inputs.rs                             # NEW: content-addressed staging into <data_dir>/inputs/{boundaries,tables}
│   └── spatial/
│       ├── mod.rs                                # NEW: R4 ensure_spatial gate & boundary ingestion/CRS/validity checks
│       ├── aggregate.rs                          # NEW: ST_Covers + cos(lat) area-weighted grid-to-polygon aggregation
│       │                                         #      + nearest_centroid / strict_empty small-polygon handling
│       └── composite.rs                          # NEW: fixed_period & centered_rolling_window anomaly, z-score,
│                                                 #      guarded rel_pct, and sign-consistency (k/N) operator
├── omo-worker/
│   ├── Cargo.toml                                # EXTEND: add [[bin]] name = "omo-archive"
│   └── src/
│       ├── server.rs                             # EXTEND: dispatch 004 request kinds + typed FailKind mapping +
│       │                                         #         progress detail payload support
│       ├── main.rs                               # EXTEND: EngineBackend handlers for archive/snapshot/spatial/stats
│       └── bin/
│           └── omo-archive.rs                    # NEW: headless CLI supervising omo-worker over framed stdio IPC
└── omo-app/src/host/
    └── export_scan.rs                            # Re-export shared omo-protocol recovery

fixtures/
├── era5/                                         # NEW: small deterministic local fixtures (padded/unpadded OM or
│                                                 #      synthetic seasonal gridded Parquet, GeoJSON/GeoParquet
│                                                 #      synthetic provinces/basins incl. small/invalid polygons,
│                                                 #      synthetic Niño 3.4 event CSV)
└── PROVENANCE.md                                 # EXTEND: document synthetic 004 test fixtures
scripts/
├── verify-004-oracles.py                         # NEW: independent Python/NumPy/Shapely oracle for SC-005 & SC-006
├── fault-inject-004.py                           # NEW: 10-trial budget/cancel/kill9/offline/commit-kill runner (SC-007)
├── perf-004.py                                   # NEW: SC-003 dry-run (<500ms) & SC-004 local query (<200ms p95) bench
└── ci-verify-era5.py                             # NEW: cross-platform CI live ERA5 + spatial smoke (SC-009)
.github/workflows/ci.yml                          # EXTEND: wire scripts/ci-verify-era5.py on linux_amd64/arm64 & osx_arm64
docs/004/
├── acceptance.md                                 # Acceptance matrix (filled during implementation)
└── evidence/                                     # Recorded measurements for V1–V8 & CI runs
```

**Structure Decision**: Keep the exact 5-crate workspace mandated by Constitution Principle I with zero new crates and zero new Cargo dependencies. All archive planning, `duckomo v0.4.0` SQL adaptation, snapshot storage, DuckDB `spatial` aggregation, and composite statistics live in UI-free `omo-engine`, typed schemas in `omo-protocol`, and worker IPC + `omo-archive` CLI in `omo-worker`. Share export recovery from `omo-protocol`, which already owns sidecar and staging marker conventions.

## Phasing for `/speckit.tasks` (Guidance)

1. **Phase 1 — Protocol Types, Catalog `archive_om` & Shared Recovery**:
   - Extend `omo-protocol` (`series.rs` `ArchiveLayout`/`RegularGridParams`, `export.rs` `SNAPSHOT_SIDECAR_SCHEMA`, `state.rs` new `FailKind`s, new `archive.rs`, `snapshot.rs`, `spatial.rs`);
   - Populate `catalog/products.json` with the 14 initial `archive_om` entries (`FR-001`, `FR-002`) and verify full M1/M2 backward compatibility;
   - Extract `omo_protocol::export::recovery` and wire `omo-app::host::export_scan` to it.
2. **Phase 2 — Archive Planner & Thin `duckomo v0.4.0` Adapter (`US1`, `US4`)**:
   - Implement `omo_engine::archive::planner` (cutover split, leap-year slots, antimeridian wrap, coverage bounds `SC-002`, pre-flight `ReadBudget` `SC-003`);
   - Implement isolated `omo_engine::archive::adapter::DuckomoV04Adapter` (`FR-024`) with unit + live 2021/2022 seam parity tests (`SC-001`);
   - Implement `omo_engine::archive` execution loop with per-object DuckDB rollup + exact partial-aggregate seam merge, paired `u/v` vector magnitude, `duckomo_last_scan_metrics()` tracking, deadline watchdog, and `SeriesCancel`.
3. **Phase 3 — Materialized Snapshot Store & Offline Guarantees (`US2`)**:
   - Implement `omo_engine::snapshot` (`CanonicalSnapshotKey`, OS advisory lock, `commit_staged` atomic commit, SHA-256 cache-hit verification, `list`/`inspect`/`verify`/`export`/`gc`/`query`, offline capability guards, `fault_inject_commit_step`) and `omo_engine::snapshot::inputs` content-addressed staging;
   - Verify `SC-004` (`< 200 ms` local query, `0` network requests under `bwrap --unshare-net`).
4. **Phase 4 — DuckDB `spatial` Polygon Aggregation & Multi-Event Statistics (`US3`)**:
   - Implement `omo_engine::spatial` (R4 `ensure_spatial`, GeoJSON/GeoParquet CRS & validity checks, `ST_Covers` + `cos(lat)` weighted aggregation + `nearest_centroid`/`strict_empty` small-polygon handling);
   - Implement `omo_engine::spatial::composite` (`FixedPeriod` & `CenteredRollingWindow`, `min_baseline_abs`-guarded `rel_pct_change`, sign-consistency `k/N` & tiers, lineage-linked snapshot persistence);
   - Build synthetic fixtures + `scripts/verify-004-oracles.py` verifying `SC-005` & `SC-006`.
5. **Phase 5 — Worker IPC, Headless `omo-archive` CLI, Fault Injection & CI (`US4`, `SC-007`–`SC-009`)**:
   - Wire all 11 request kinds into `omo-worker::server`, `EngineBackend` and the headless supervisor;
   - Build `crates/omo-worker/src/bin/omo-archive.rs` supervising `omo-worker` over framed stdio IPC;
   - Run `scripts/perf-004.py`, `scripts/fault-inject-004.py` (≥ 10 trials each), `scripts/check-boundaries.sh --self-test`, and wire `scripts/ci-verify-era5.py` into `.github/workflows/ci.yml`; record `docs/004/acceptance.md` and `docs/004/evidence/`.

## Requirement Coverage

| Functional requirements | Phase 1 contract | Acceptance scenarios |
|---|---|---|
| FR-001–FR-006, FR-024 | [Archive catalog and adapter](contracts/catalog-archive.md), [archive entities](data-model.md#2-archive-query-request-plan--budget-omo-protocolarchive) | V1–V3, V8 |
| FR-007–FR-010 | [Worker protocol and CLI](contracts/worker-protocol-004.md), [budget decisions](research.md) | V3, V7 |
| FR-011–FR-015 | [Snapshot store](contracts/snapshot-store.md) | V4, V7 |
| FR-016–FR-020 | [Polygon aggregation and event composites](contracts/spatial-and-composite.md) | V5, V6 |
| FR-021–FR-023 | [Worker protocol and CLI](contracts/worker-protocol-004.md), [constitution check](#constitution-check) | V4, V7, V8 |

## Complexity Tracking

No constitution violations. Design nuances and empirical trade-offs documented for review transparency:

| Design Choice | Why Needed | Simpler Alternative Rejected Because |
|---|---|---|
| Per-object `read_om` routing for unpadded `chunk_904..999.om` inside isolated `DuckomoV04Adapter` (while still delegating `>= 1000` / padded chunks to `read_om_series`) | Empirical Spark probe (2026-12-06) proved `duckomo v0.4.0`'s `read_om_series` hardcodes `chunk_{:04}.om` (`chunk_0904.om`), causing HTTP 404 against Open-Meteo S3's unpadded `chunk_904.om..chunk_999.om` | Unconditional `read_om_series` fails with 404 or returns 0 rows; patching `duckomo` violates Constitution Principle VII. Isolating in one module (`FR-024`) makes future upstream adoption trivial. |
| Per-object DuckDB partial-aggregate rollup + local seam merge | Keeps peak RAM small on multi-decade regional extracts while enabling exact per-object `duckomo_last_scan_metrics()` budget checks, progress events, and exact cross-year DJF/monthly aggregation | Single 80-file `UNION ALL` hides per-object scan budgets and risks DuckDB binder/RAM limits; hourly pull into Rust OOMs on continental 70-year scans. |
| Content-addressed staging of local polygon/event files into `<data_dir>/inputs/` | `open_bootstrapped` locks `SET allowed_directories` to `data_dir` before tasks run; staging also guarantees immutable SHA-256 lineage provenance for downstream `005` Notebooks | Relaxing `allowed_directories` to `/` weakens DuckDB's filesystem sandbox (Constitution Principle III). |
