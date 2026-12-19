<!--
SYNC IMPACT REPORT (1.2.0, 2026-12-16)
=====================================
Version change: 1.1.0 → 1.2.0
Bump rationale: MINOR — register 009 (Unified Numeric Tile/Chunk Data Sources, Local Tile
Proxy & WGSL Map Viewport) with paired Constitution 2.0.0 amendment proposal, and converge
006 (GeoMap) and 008 (Icechunk Source) onto the unified DataSourceSpec / NumericBlockRef
data plane without modifying frozen 001–003 specs or orthogonal 004.

Changes this revision:
  - Added 009 (`specced`: `specs/009-unified-tile-source-wgsl-map/spec.md`) in three phases:
    Phase 1 (`NumericBlockRef` + single-file `BlockArena` mmap, eliminating M2 `tile_*.rgba`
    fragmentation), Phase 2 (worker-confined SQLite WAL `TileProxy` + `ValueDecoderSpec` /
    `CpuValueDecoder` → Arrow IPC bridge), and Phase 3 (loopback binary HTTP + WGSL
    `ComputeGraph` + `InferenceTensor` + pinned Chromium/CEF MapLibre WebGPU viewport, gated
    on `docs/decisions/constitution-2.0.0-amendment.md` ratification and Phase 3 pre-spike).
  - Aligned 006 (`GeoMap`) and 008 (Dynamical Icechunk `Source`) to consume 009's unified
    `DataSourceSpec` / `BlockSource` contract.
  - Left verified 001–003 specs frozen and 004 unchanged (its materialized Parquet snapshots
    feed 009 as `NativeNumeric` sources).

Specs affected: 006, 008, 009
Open questions added/resolved: none (Constitution 2.0.0 ratification tracked as Phase 3 gate).
-->

<!--
SYNC IMPACT REPORT (1.1.0, 2026-11-27)
=====================================
Version change: 1.0.9 → 1.1.0
Bump rationale: MINOR — expand post-M2 roadmap into the user-approved interactive Data Notebook
track (004–007) backed by Open-Meteo S3 ERA5 (via thin adaptation over pinned `duckomo v0.4.0`),
external Agent CLI/MCP editing & querying, L1 declarative science views, and L2 NSH generative TSX
`AppView` sandboxing, while retaining Dynamical Icechunk as 008; resolve OQ-8a, OQ-8b, and OQ-8c.

Changes this revision:
  - Added 004 (`specced`: `specs/004-era5-archive-cache-spatial/spec.md`): thin Open-Meteo S3
    ERA5 adapter over `duckomo v0.4.0` (`read_om_series` for `chunk_N.om`, thin SQL/URI routing
    for `year_YYYY.om`), budgeted S3 reads, materialized local Parquet cache with provenance,
    and DuckDB `spatial` province/basin aggregation & event-consistency statistics.
  - Restructured dynamic reports into 005 (Notebook Core `.omonb/` + Isolated Report Worker +
    External Agent CLI/MCP), 006 (L1 Declarative Interactive Science Views), and 007 (L2
    Generative NSH TSX `AppView` Sandbox with NSH `0.7.1`/X11 pre-gate spike + end-to-end
    El Niño interactive Notebook acceptance benchmark).
  - Renumbered Dynamical Icechunk Source from 005 → 008 (`needs-info`), preserving OQ-7.
  - Updated OQ-3 with upstream `duckomo` request for `read_om_series` hybrid `year_YYYY.om` +
    `chunk_N.om` routing and `copernicus_era5` default registration.
  - Resolved OQ-8a (Notebook-scoped versioned declarative ViewSpec for L1 + NSH TSX `AppView`
    for L2), OQ-8b (external Agent first via `omo-nb` CLI/MCP), and OQ-8c (two-tier model:
    budgeted S3 materialization into local Parquet snapshots + strict snapshot-only Report Worker
    for view rendering).

Specs affected: 004, 005, 006, 007, 008
Open questions added/resolved: OQ-8a, OQ-8b, OQ-8c resolved; OQ-3 updated; OQ-8d remains open.
-->

<!--
SYNC IMPACT REPORT (1.0.9, 2026-11-27)
=====================================
Version change: 1.0.8 → 1.0.9
Bump rationale: PATCH — close M2 (003) as `verified` on Spark + GitHub CI/release evidence
under Constitution 1.3.0, recording V8/SC-009 pass and preserving accepted scope notes.

Changes this revision:
  - Status: 003 implemented → verified. `v0.1.0-m2` is released (run 45933008722), and
    `ci-verify-map.py` passed live network smoke on linux_amd64, linux_arm64, and osx_arm64 in
    CI runs 45928536196 and 45933007001 (docs/m2/evidence/CI-CROSS-PLATFORM-20261127.md).

Specs affected: 003
Open questions added/resolved: none.
-->

<!--
SYNC IMPACT REPORT (1.0.8, 2026-11-26)
=====================================
Version change: 1.0.7 → 1.0.8
Bump rationale: PATCH — mark 003 (M2 Regional Tile Map & Layer Stack) as `implemented` following
completion of all 52 tasks, test suites, fault-injection trials, headless X11 GUI automation,
latency/parity benchmarks, and acceptance matrix documentation.

Changes this revision:
  - Status: 003 specced → implemented (evidence recorded in `docs/m2/evidence/` and `docs/m2/acceptance.md`).

Specs affected: 003
Open questions added/resolved: none.
-->

<!--
SYNC IMPACT REPORT (1.0.7, 2026-11-25)
=====================================
Version change: 1.0.6 → 1.0.7
Bump rationale: MINOR — expand 003 from a static single-PNG map to an interactive Web Mercator
(`EPSG:3857`) `z/x/y` tile map & multi-layer stack per user decisions, and move 003 from
`planned` to `specced`.

Changes this revision:
  - Status: 003 planned → specced (`specs/003-m2-regional-tile-map/spec.md`).
  - Refined 003 scope per user decisions (2026-11-25): `data_spatial` primary single-timestep
    reads with automatic slow-path fallback + notice to `data_run`; auto-fit station bbox on
    open with free pan/zoom; ordered `LayerStack` with built-in offline Natural Earth
    coastlines/borders + local `.pmtiles` v3 archives (raster & deterministic geometry-only MVT);
    point-inspection value-provenance seam (`native_numeric` / `display_only`, reserving
    `palette_decoded` for post-M2 `radiust`-style color-to-value inversion); M2 planning
    pre-gate (`S0-NSH-070`) to evaluate upgrading `nsh-*` from `=0.5.1` to `=0.7.0` under
    Constitution Principle II.

Specs affected: 003
Open questions added/resolved: none added (interactive overlays inside M2 resolved into 003).
-->

<!--
SYNC IMPACT REPORT (1.0.6, 2026-11-25)
=====================================
Version change: 1.0.5 → 1.0.6
Bump rationale: PATCH — close M1 (002) as `verified` on Spark + GitHub CI/release evidence per
user decision, recording V9/SC-009 pass and accepted non-blocking scope gaps.

Changes this revision:
  - Status: 002 specced → implemented → verified. `v0.1.0-m1` is released (run 45349560323),
    and `ci-verify-series.py` passed live network smoke on linux_amd64, linux_arm64, and
    osx_arm64 in CI run 45348466177 (docs/m1/evidence/CI-CROSS-PLATFORM-20261125.md).
  - Recorded user-accepted M1 scope gaps in docs/m1/acceptance.md (V4 GUI export click-through,
    V7 mid-read network drop, V8 separate interactive X11 IME rerun, plain scrolling station
    checklist).

Specs affected: 002
Open questions added/resolved: none.
-->

<!--
SYNC IMPACT REPORT (1.0.5, 2026-11-23)
=====================================
Version change: 1.0.4 → 1.0.5
Bump rationale: PATCH — record user decisions closing M0 non-reference gates with GitHub CI
evidence, resolving OQ-4 (channel policy) and OQ-6 (M1 default product/variable/window).

Changes this revision:
  - Status: 001 in-progress → verified. Non-reference cells are closed by CI run 45104328529
    and release run 45031395194 (docs/m0/evidence/CI-CROSS-PLATFORM-20261123.md). The user's
    FR-022 call accepts NSH 0.5.1; N6 Wayland IBus candidate display is a non-blocking
    limitation.
  - Status: 002 needs-info → planned (OQ-6 resolved) → specced (draft spec 2026-11-23).
  - C-06 updated with cross-platform CI channel outcomes and the global channel policy.
  - OQ-4 and OQ-6 resolved.

Specs affected: 001, 002
Open questions added/resolved: OQ-4 and OQ-6 resolved; none added.
-->

<!--
SYNC IMPACT REPORT (1.0.4)
==================
Version change: 1.0.3 → 1.0.4
Bump rationale: PATCH — record Constitution 1.3.0 cross-platform GitHub CI/release acceptance
policy (non-reference platforms validated via `ci.yml` + `release.yml`, dedicated hardware
engaged only on CI/release failure).

Previous revisions: 1.0.0 created the roadmap; 1.0.1 moved 001 from planned to specced.

Changes this revision:
  - Status: 001 specced → in-progress; implementation and evidence exist, while acceptance work remains open.
  - C-06 updated with measured Linux arm64 channel outcomes and remaining platform limits.
  - C-09 / OQ-B1 updated to record the approved feature-001 content-addressed snapshot route.
  - OQ-B2 updated with the retained independent station-series oracle.
  - OQ-8e updated with the user's approved FR-022 D8 blocking examples.

Specs affected: 001
Open questions added/resolved: OQ-B1, OQ-B2, and OQ-8e resolved for feature 001; none added.

Notes:
  - Evidence: docs/m0/decisions/engine-source.md, docs/m0/decisions/channel.md,
    docs/m0/evidence/EXIT-1-spark-aarch64-n-a-20261117.md,
    docs/m0/evidence/EXIT-2-spark-aarch64-20261117.md, and docs/m0/acceptance.md.
  - OQ-4 and OQ-B3 remain open. This amendment records the current evidence and does not
    claim the M0 exit criteria are complete.
  - The initial creation and 1.0.1 status-transition history remains noted above in the
    prior revision summary; the original design and historical blocker facts remain below
    with their current resolutions annotated.
-->

# omobench — Spec Roadmap

This is a living, non-binding map of the specs planned for omobench, the NSH × duckomo forecast
workbench in `chorust/OmO`. It is **not a commitment to order or scope**. It records
decisions, outcomes, and constraints from the design and constitution phases so they are not
lost before the spec that needs them is written. Foundations: the project
[constitution](constitution.md) and design v0.2 (2026-11-15, external:
`/home/blizhan/tmp/gpui-duckomo-studio-design/docs/design.md`). No PRD exists.

Status legend (lifecycle): **undecided** · **needs-info** · **planned** ·
**specced** · **in-progress** · **implemented** · **verified** · **deferred** ·
**abandoned**.

---

## Vision & End States

- A native desktop workbench (macOS 14+ arm64, Linux glibc x86_64/aarch64) where a user
  imports a station table and gets nearest-grid forecast time series from Open-Meteo OM data
  via duckomo. The user can browse, query (SQL), chart, and export them with provenance, and
  never mistakes a received result for a saved one.
- An engine (`omo-engine/-protocol/-worker/-project`) that runs headless and does not depend
  on any UI framework. Its DuckDB/duckomo bootstrap is verified per connection and pinned to
  exact versions.
- Later, governed dynamic reports: declarative `ReportSpec` (L1), then signed TSX packages
  (L2), built on frozen read-only snapshots, so AI/Agent-generated report UI can arrive without
  shipping a new app build.
- Later: a static regional map (M2) and Dynamical Icechunk as a second source (M3), both
  producing the same `station_series` schema.

## Constraints & Decisions

- **C-01 — Product identity:** The product is **omobench**, alias `duckomo-workbench`. It is
  not DuckOMO Benchmark and not Tonust. The workspace is `chorust/OmO`; the final repo name
  and org are OQ-1. (Design §2.3)
- **C-02 — Shell:** NSH pure Rust, `nsh-* =0.7.2` (upgraded from `=0.5.1` under Constitution
  1.4.0 on 2026-11-28 after root-causing M2 `S0-NSH070` as Window Model v2; `default-features =
  false`, still zero QuickJS until L2). No NSH↔GPUI embedding and no Tauri. The only fallback
  is a whole-UI-layer GPUI Kit swap after a recorded M0 blocker plus the user's decision.
  (Constitution II; design §5.1, §7.3)
- **C-03 — Core crates are UI-free:** `omo-engine`, `omo-protocol`, `omo-worker`, and
  `omo-project` have no `nsh-*`, `gpui*`, or `tauri*` dependencies, enforced in CI. The
  `omo-app` release build does not link DuckDB. (Constitution I)
- **C-04 — Engine pins:** DuckDB v2.0.0 / duckdb-rs `=1.20000.1`; duckomo v0.4.0 is locked
  by SHA-256 per channel × platform. (Constitution III)
- **C-05 — Per-connection bootstrap:** unsigned/httpfs → duckomo → spatial on demand → lock
  config → probes + golden query. LOAD does not persist across connections. There is no silent
  signed→unsigned fallback. (Design §4.3)
- **C-06 — Two distribution channels, chosen in M0:** `community-signed` (preferred) vs
  `github-release-unsigned`. Facts as of 2026-11-16:
  - The community v2.0.0 artifact returns HEAD 200 on linux_amd64, linux_arm64, and
    osx_arm64, and 404 on osx_amd64.
  - The chorust/duckomo GitHub Release v0.4.0 (published 2026-11-09) has `duckdb-v2.0.0`
    builds for linux_amd64/arm64 and osx_amd64/arm64, plus `SHA256SUMS`.
  - ~~**Neither has been LOAD-tested in this project.** (Design §4.1)~~
  - **M0 evidence (2026-11-17):** On spark, community-signed failed both tested local loading
    routes. GitHub-release-unsigned passed locked bootstrap and the independent golden query
    in 100/100 fresh connections; no unsigned fallback followed the signed failure. Linux
    x86_64/macOS arm64 channel runs and cross-channel equality remain not-run. See
    `docs/m0/decisions/channel.md`; ~~global channel preference remains OQ-4.~~
  - **CI evidence (2026-11-23):** In CI run 45104328529, both channels passed locked SHA-256,
    bootstrap, and golden checks 3/3 on linux_amd64, linux_arm64, and osx_arm64, with identical
    golden hashes. **Policy (OQ-4 resolved):** `community-signed` is preferred;
    `github-release-unsigned` stays allowed by explicit selection; no silent fallback.
- **C-07 — Supervised worker + state boundaries:** child-process engine, generations,
  Arrow IPC `ResultRef`, three-level cancellation, Labelize-style
  `edited`/`draft_staged`/`received`/`saved`, and an export whose single commit point is the
  sidecar rename. (Constitution IV)
- **C-08 — Report staging:** L0 for M0–M1 (no TSX/QuickJS). L1 is a versioned `ReportSpec`
  with preauthorised Rust components on a read-only snapshot, gated by isolation tests. L2 is
  signed `.nshpkg` with explicitly tightened capabilities. (Constitution V)
- **C-09 — Duckling extraction:** one-way, from a committed commit, with
  `vendor-provenance/DUCKLING.md`. Duckling and duckomo are never modified.
  (Constitution VII) ~~Currently blocked; see OQ-B1.~~ The user approved the narrow,
  content-addressed snapshot route for feature 001 on 2026-11-16; see FR-005 and
  `vendor-provenance/DUCKLING.md`.
- **C-10 — Stable output schema:** `station_series(station_id, variable, valid_time, value,
  grid_lat, grid_lon, distance_m, source_object, object_version)` is the only schema UI,
  export, and reports consume.
- **C-11 — Evidence before claims:** no PASS without a recorded measurement.
  (Constitution VI)
- **C-12 — Toolchain:** the pinned crates' MSRV must be met. `nsh-* 0.7.2` declares
  `rust-version 1.97`; `rust-toolchain.toml` is pinned to `1.100.0`.

## Planned Specs

### Foundations

### 001 — M0 Skeleton & Usable Engine  [status: verified]

- **Status note (2026-11-23):** `v0.1.0-m0` is released. Non-reference platforms are closed by
  GitHub CI/release evidence under Constitution 1.3.0 (user decision). The user's FR-022 call
  accepts NSH 0.5.1, with no fallback; SPIKE-1 and EXIT-3 pass, and the N6 Wayland IBus
  candidate popup under nested Weston 13 is recorded as a non-blocking limitation. See
  `docs/m0/acceptance.md` and `docs/m0/evidence/EXIT-3-spark-aarch64-n-a-20261123.md`.
- **Description:** Workspace skeleton with enforced crate boundaries and CI; a verified
  duckomo bootstrap; a supervised worker; NSH minimal-window acceptance N1–N9 on the
  platform matrix (or the documented §7.3 fallback); the nearest-series spike (A vs B);
  the channel decision; atomic export and recovery.
- **Outcome:** Every M0 exit condition in design §7.1 has recorded evidence. The shell decision
  (NSH accepted, or fallback triggered) and the channel decision are recorded.
- **Scope (in):** design §7.1–§7.3: N1–N9, spikes 1–5, and the exit conditions.
- **Scope (out):** M1 product features (station import UX, catalog readiness, full views);
  L1/L2; M2/M3; GPUI Kit implementation, unless the fallback is formally triggered.
- **Depends on:** none (first spec).
- **Governed by:** C-02..C-11.
- **Spec dir:** specs/001-m0-skeleton-engine/
- **Notes:** ~~Engine extraction is blocked by OQ-B1 (spec FR-005). NSH thresholds are OQ-8e
  (spec FR-022).~~ The approved snapshot route and D8 blocking examples are recorded in the
  feature spec and evidence. Full platform/session acceptance and several measurements remain
  open; see `docs/m0/acceptance.md`.

### Product milestones

### 002 — M1 Stations × Forecast Series  [status: verified]

- **Status note (2026-11-25):** `v0.1.0-m1` is released. Plan G (O1280 nearest-point sampling on
  up to 20 reader connections) passed S1, the 57-station SC-003 oracle (max |Δ| 0.0), SC-002
  performance (median 77.99 s headless, 66.13 s GUI), automated X11 GUI verification (V1, V3,
  V5, V6), and cross-platform live series CI smoke (`linux_amd64`, `linux_arm64`, `osx_arm64` in
  CI run `45348466177`). Accepted scope boundaries (V4 GUI dialog click-through, V7 mid-read
  network drop, V8 separate X11 IME rerun, plain 300-row scrolling checklist) are recorded in
  `docs/m1/acceptance.md` and `docs/m1/evidence/CI-CROSS-PLATFORM-20261125.md`.
- **Description:** Station CSV import (snapshot + SHA-256 + mapping confirmation), catalog
  with readiness probes, `station_series` via the M0-chosen plan, table/plot/SQL views, export
  + sidecar, project save/restore, revision-bound previews, task queue. Pure-Rust NSH, no
  TSX.
- **Outcome:** 100 stations × 7 days × 1 variable on Linux (incl. spark) and macOS, with
  cancel, crash, and offline (httpfs degrade) fault injection, and one Chinese IME regression
  pass. (Design §7.4)
- **Scope (in):** design §7.4.
- **Scope (out):** maps, reports, Icechunk.
- **Depends on:** 001.
- **Spec dir:** specs/002-m1-station-time-series/ (draft 2026-11-23)
- **Notes:** ~~needs-info because the default product, variable, and time window are not set
  (OQ-6).~~ OQ-6 resolved 2026-11-23: the default is ECMWF IFS HRES (deterministic),
  2 m air temperature, forecast horizon 0–7 days from the selected run. Refined 2026-11-23
  (user): the product is the 9 km `ecmwf_ifs` (reduced Gaussian O1280), so M1 must add and
  validate an O1280 nearest-point sampling plan (the M0 Plan B covers regular grids only). The
  default run is the latest completely published run of any cycle; 06Z/18Z runs give a
  0–144 h result labelled as truncated.

### 003 — M2 Regional Tile Map & Layer Stack  [status: verified]

- **Status note (2026-11-27):** `v0.1.0-m2` is released (run `45933008722`). Regional O1280 and
  regular lon/lat tile rendering, cached pan/zoom (`SC-002` p95 `42.08 ms`, 0 remote requests),
  57-station/edge-point readout parity (`SC-003` max |Δ| 0.0), offline Natural Earth `OCB1`
  coastlines and `.pmtiles` v3 archives (`SC-005`), 70/70 fault-injection trials (`SC-007`),
  `.omoproj` round-trip durability (`SC-008`), and live cross-platform `ci-verify-map.py` smoke
  (`linux_amd64`, `linux_arm64`, `osx_arm64` in CI runs `45928536196` and `45933007001`,
  producing identical `188232`-byte composite PNGs) all passed. Recorded scope notes (`S0` NSH
  `=0.5.1` retention, `S1`/`SC-001` user-relaxed `< 30 s` median budget, `SC-004` 447-point
  patch + single 404 fallback, and pre-review `V1`–`V6` screenshot capture timing) are preserved
  in `docs/m2/acceptance.md` and `docs/m2/evidence/CI-CROSS-PLATFORM-20261127.md`.
- **Description:** A Web Mercator (`EPSG:3857`) `256×256` `z/x/y` slippy tile map backed by a
  worker-cached single-timestep numeric field (`data_spatial` primary, automatic slow-path
  fallback with notice to `data_run` for runs older than ~7 days), auto-fitting user station
  bounds on open with free pan/zoom, an ordered multi-layer stack (built-in offline Natural
  Earth coastlines/borders + user-mounted local `.pmtiles` v3 raster and geometry-only MVT
  archives + station overlay), cursor numeric value readout with value-provenance classification
  (`native_numeric` / `display_only`, reserving `palette_decoded` for post-M2 `radiust`-style
  color-to-value inversion), and composite PNG + sidecar atomic export.
- **Outcome:** Smooth cached pan/zoom tile navigation, exact numeric point inspection, offline
  basemap + `.pmtiles` layer hosting, revision binding with stale retention on failure, and
  atomic composite PNG + sidecar export. (Refines design §7.5 per 2026-11-25 user decisions;
  see `docs/m2/research-nsh-geospatial.md`.)
- **Scope (in):** design §7.5 expanded to `EPSG:3857` `z/x/y` tile stack, `data_spatial` +
  `data_run` fallback, built-in coastlines, local `.pmtiles`, and composite PNG export;
  includes M2 pre-gate (`S0-NSH-070`) evaluating `nsh-* =0.5.1 → =0.7.0` under Constitution II.
- **Scope (out):** color-to-value inversion (`palette_decoded`, post-M2); online third-party
  XYZ tile servers; MapLibre Style JSON / MVT label collision / sprites; multi-timestep
  animation loops.
- **Depends on:** 002; `ensure_spatial` behaviour from the 001 R4 spike.
- **Spec dir:** specs/003-m2-regional-tile-map/ (draft 2026-11-25)

### 004 — Open-Meteo S3 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation  [status: specced]

- **Description:** Thin Open-Meteo S3 ERA5 (`copernicus_era5`, `copernicus_era5_land`,
  `copernicus_era5_ocean`) catalog & SQL routing over pinned `duckomo v0.4.0` (strict `read_om_series` for compatible grid chunk names, direct `read_om` for annual and
  unpadded grid objects, and `read_om_regions` for nearest-station reads), budgeted
  remote reads with existing 3-level cancellation, a local materialized Parquet cache with
  content hashes and atomic provenance sidecars, and DuckDB `spatial` polygon aggregation
  (provinces / watersheds) plus multi-event anomaly & sign-consistency (`k/N`) statistics.
- **Outcome:** Multi-decade historical ERA5 climate-impact datasets (e.g., 1957–2026 seasonal
  anomalies, province/basin aggregations, and sign-consistency counts paired with external
  climate index tables such as Niño 3.4) can be materialized once under strict read budgets and
  queried locally in milliseconds with full provenance, feeding directly into the Notebook layer.
- **Scope (in):** Open-Meteo S3 ERA5 catalog entries & thin adapter over `duckomo v0.4.0`;
  remote scan byte/request/time budgets; local Parquet materialization & atomic sidecar
  provenance; local vector polygon ingestion (GeoJSON / GeoParquet) & DuckDB `spatial`
  grid-to-polygon aggregation and consistency operators; headless CLI/worker APIs.
- **Scope (out):** Modifying `duckomo` (Principle VII); building a standalone OM format engine
  in OmO; Notebook document/MCP UX (005); L1/L2 report views (006/007); Icechunk (008).
- **Depends on:** 001, 002, 003 (reuses `duckomo v0.4.0`, `ensure_spatial`, worker supervision,
  and atomic export/sidecar contracts).
- **Spec dir:** specs/004-era5-archive-cache-spatial/ (draft 2026-11-27)

### 005 — Interactive Data Notebook Core & External Agent Bridge (CLI / MCP)  [status: planned]

- **Description:** Directory-based versioned Notebook document (`.omonb/` in `omo-project`:
  query cells, frozen Parquet snapshots, interactive params, markdown cells, and unified view
  cells), an isolated read-only **Report Worker** passing all Constitution Principle V
  isolation tests (`enable_external_access = false`, restricted `SELECT`-only SQL, zero
  network/file/extension escapes), an external Agent control surface (`omo-nb` CLI + MCP Server
  for Pi / Codex / Claude to query data under budgets, edit cells, materialize snapshots, and
  validate specs), and live hot-reload in `omo-app` honoring `received` → `saved` state
  boundaries with human data inspection & CSV/Parquet export on every cell.
- **Outcome:** External Agents can inspect data, author/update a Notebook, materialize frozen
  snapshots, and push live preview updates into `omo-app`; humans can review diffs, confirm
  save, inspect underlying SQL/tables, and export provenance-backed data.
- **Scope (in):** Notebook schema (`omo-notebook/1`), isolated Report Worker & pre-check
  isolation suite (design §6.3, §7.2), `omo-nb` CLI & MCP Server, `omo-app` Notebook host
  reload & data inspection/export UX.
- **Scope (out):** Rich L1 scientific chart/map components (006); TSX/QuickJS `AppView` (007);
  in-app LLM chat runtime (external Agent first per OQ-8b).
- **Depends on:** 004; the L1 isolation pre-check passing.

### 006 — L1 Declarative Interactive Science Views  [status: planned]

- **Description:** Pure-Rust, allow-listed interactive `ViewCell` components rendered in
  `omo-app` from frozen Notebook snapshots via the isolated Report Worker: interactive
  `ParamBar` (sample/year selectors, sign-consistency threshold sliders, season/variable
  switches), upgraded `GeoMap` (gridded anomaly fill + significance stippling overlay +
  province/basin choropleth polygons + synchronized small-multiples grids + click drill-down),
  `MultiSeriesPlot` (multi-event comparison trajectories with highlight & reference thresholds),
  `MatrixHeatmap`, `MetricCard`, `Callout`, `DataTable`, and atomic Notebook report export
  (static archive + data bundle + provenance).
- **Outcome:** 80%+ of quantitative meteorological/energy research reports (on par with
  *El Niño & Impact Statistics*) render interactively in pure Rust with zero QuickJS linkage,
  sub-second parameter re-slicing over local snapshots, and one-click underlying data export.
- **Scope (in):** design §6.3 extended to Notebook interactive science components; reuses M1
  plot/table and converges `GeoMap` onto `009`'s unified `DataSourceSpec` / `NumericBlockRef`
  data plane (superseding M2 per-tile `.rgba` files).
- **Scope (out):** TSX/QuickJS generative UI (007).
- **Depends on:** 003, 005, 009 (Phases 1–2).

### 007 — L2 Generative NSH TSX Views (`AppView` Sandbox) & El Niño Benchmark  [status: planned]

- **Description:** Unlocks `kind: "nsh_tsx"` inside Notebook `ViewCell`s so external Agents can
  author custom interactive native views (e.g., schematic circulation diagrams, custom linked
  exploration panels) compiled, headlessly tested (`nsh check` / `nsh test`), locally signed as
  `.nshpkg`, and mounted in `omo-app` via NSH `AppView` under tightened capabilities (no network,
  no filesystem, no process, bounded JS heap/call timeout/node count) exposing only a read-only
  `omo.*` host API (`omo.dataset`, `omo.params`, `omo.select`, `omo.theme`). Includes a
  mandatory pre-gate Spike resolving the `S0-NSH070` Spark X11 window-mapping regression (e.g.,
  evaluating `nsh-* =0.7.1+`) and ratifying the Constitution II/V amendment permitting QuickJS
  solely for sandboxed L2 `AppView`. Closes with an end-to-end external-Agent benchmark
  generating a full interactive *El Niño & Impact Statistics* Notebook from Open-Meteo S3 ERA5.
- **Outcome:** External Agents can combine L1 declarative views and L2 generative NSH TSX views
  in one interactive Notebook with strict sandbox/crash isolation and full data provenance.
- **Scope (in):** design §6.4; NSH `0.7.x` X11 + `AppView` pre-spike; `omo-nb view`
  build/test/sign loop; read-only `#[native_module]` host bridge; end-to-end El Niño benchmark.
- **Scope (out):** Untrusted third-party unsigned packages; native `.so`/`.dylib` plugins inside
  `.nshpkg`; network/filesystem capabilities inside TSX views.
- **Depends on:** 006; NSH `0.7.x` X11 & L2 `AppView` pre-spike; OQ-8d decision; Constitution
  II/V amendment.
- **Notes:** QuickJS is first allowed here (C-02, Constitution II/V). Whether `AppView` runs in
  a separate process remains tracked under OQ-8d / R14.

### 008 — M3 Dynamical Icechunk Source  [status: needs-info]

- **Description:** Plugs `IcechunkSource` (`DataSourceSpec::ZarrChunk`) and STAC discovery
  into `009`'s unified `BlockSource` abstraction, producing the same `station_series` /
  Notebook snapshot output and recording the Icechunk snapshot id in export sidecars.
- **Outcome:** Icechunk-backed series and grids flow through unchanged UI, WGSL map compute,
  Notebook, export, and reports. (Design §7.6)
- **Scope (in):** design §7.6 aligned with `009`'s `DataSourceSpec` / `BlockSource` contract.
- **Depends on:** 002, 009 (Phase 1–2 `BlockSource` contract; STAC/reader spike may run in
  parallel at any point).
- **Notes:** Previously numbered 005; renumbered to 008 on 2026-11-27 because Open-Meteo S3
  ERA5 (`004`) fulfills the immediate historical reanalysis requirement without waiting on
  Icechunk reader placement (OQ-7).

### 009 — Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport  [status: specced]

- **Description:** Three-phase upgrade of the map and gridded data plane superseding M2's
  per-tile `tile_*.rgba` transport: Phase 1 introduces `NumericBlockRef` + single-file
  generation-scoped `BlockArena` (`mmap`) and app-side scalar recoloring; Phase 2 introduces
  `DataSourceSpec`, shared `ValueDecoderSpec` (`IdentityFloat`, `LinearRgb`, `PaletteLut`,
  `DisplayOnly`), a worker-confined single-file SQLite WAL `TileProxy` (`tile_cache.sqlite`),
  and `CpuValueDecoder` → Arrow IPC `ResultRef` export for DuckDB SQL / local inference;
  Phase 3 adds worker loopback binary HTTP (`127.0.0.1` + per-session token), WGSL
  `ComputeGraph` cross-layer calculation, `InferenceTensor` streaming, and a pinned
  Chromium/CEF + MapLibre GL JS WebGPU viewport inside `omo-app::ui`.
- **Outcome:** Zero per-tile `.rgba` file fragmentation, mainstream Web map layers usable as
  CORS-free cached numeric data sources for both GPU live math and DuckDB/AI analysis, and
  60 fps WGSL compute/rendering with strict provenance propagation.
- **Scope (in):** `NumericBlockRef` / `BlockArena`, `TileProxy` + SQLite WAL cache,
  `ValueDecoderSpec` / `CpuValueDecoder`, `ComputeGraph` WGSL pipeline, `InferenceTensor`
  ingestion, pinned CEF/MapLibre WebGPU viewport (`omo-app::ui` only), atomic provenance export.
- **Scope (out):** Modifying frozen `001`–`003` specs; running heavy AI model inference inside
  browser WebGPU; allowing direct non-loopback network requests from the map viewport; WebKitGTK
  WebGPU on Linux.
- **Depends on:** 003 (supersedes `RenderedTile.rgba_path`); Phases 1–2 comply with
  Constitution `v1.4.0`; Phase 3 is gated on user ratification of
  `docs/decisions/constitution-2.0.0-amendment.md` and a passing Phase 3 pre-spike on
  `lizhan-spark` + CI.
- **Spec dir:** specs/009-unified-tile-source-wgsl-map/ (draft 2026-12-16)

Sequence (updated 2026-12-16): 001 → 002 → 003 → 004 → 005 → 006 → 007, with 009 Phases 1–2
runnable immediately in parallel under Constitution `1.4.0` (feeding `006` `GeoMap` and `008`
`IcechunkSource`), 009 Phase 3 gated on Constitution `2.0.0` ratification + pre-spike, and 008
Icechunk runnable in parallel once OQ-7 is decided.

## Open Questions

From design §10. OQ-8e has been resolved for M0 with the user's approval; the other design questions listed here remain open.

- **OQ-1** Final repo name/org. The design suggests `omobench`; work happens in `chorust/OmO`.
  No repo is created or renamed.
- **OQ-2** Whether to later factor Duckling `connector` DuckDB/Studio code into a shared crate.
  That would require changing Duckling, which is not authorised.
- **OQ-3** Whether to file duckomo upstream requests (series regions/nearest, a version
  function, error taxonomy, **`read_om_series` hybrid `year_YYYY.om` + `chunk_N.om` historical
  archive routing**, and **default registration of `copernicus_era5*` in `SERIES_MODELS`**),
  and whether to tell duckomo that `docs/community-extensions.md` is stale. *(2026-11-27 note:
  `read_om_series` in `duckomo v0.4.0` generates `chunk_0904.om`, while the Open-Meteo key is
  `chunk_904.om`. Unpadded-name support joins hybrid routing on the upstream request list. OmO
  uses direct reads on the affected objects. See `specs/004-era5-archive-cache-spatial/research.md`.)*
- ~~**OQ-4** If the signed channel passes M0, does it become the default with unsigned fully
  off? Who updates the lock on the next duckomo bump?~~ **Resolved (2026-11-23, user):**
  `community-signed` is preferred; `github-release-unsigned` remains allowed by explicit
  selection (not disabled); no silent fallback. See `docs/m0/decisions/channel.md`.
  Lock ownership: the user decides whether to upgrade; the lock is never bumped without the
  user's explicit confirmation. After confirmation, both channels × three locked platforms are
  refreshed and must pass `scripts/ci-verify-duckomo.py` in CI before release.
- **OQ-5** Intel Mac: not supported for M0 runtime acceptance or `artifacts/duckomo.lock.json`
  (community has no `osx_amd64` build, and NSH needs macOS 14+) — confirm? Note: the GitHub
  Release v0.4.0 *does* include an unsigned `duckdb-v2.0.0-osx_amd64` build (2026-11-16).
  *Constitution 1.2.0 amendment (2026-11-21):* `macos-15-intel` (`x86_64-apple-darwin`) is
  included in `.github/workflows/ci.yml` and `.github/workflows/release.yml` for build/archive
  coverage only; this does not imply Intel Mac runtime acceptance.
- ~~**OQ-6** M1 default product, variable, and time window. Duckling's catalog entries are all
  pending.~~ **Resolved (2026-11-23, user):** ECMWF IFS HRES, 2 m air temperature, forecast
  horizon 0–7 days. The exact OM identifiers will be determined during 002 research.
- **OQ-7** Where the M3 Icechunk reader lives: an omobench crate, a standalone DuckDB
  extension, or duckomo.
- **OQ-8** Report / Notebook form and permissions:
  - ~~**8a** custom `ReportSpec` vs an existing protocol (A2UI / OpenUI / json-render);~~
    **Resolved (2026-11-27, user):** Directory-based interactive Data Notebook (`omo-notebook/1`)
    with unified `ViewCell`s supporting both versioned declarative L1 specs (`005`/`006`) and
    Agent-authored NSH TSX `AppView` views (`007`).
  - ~~**8b** agent integration (file import / in-app LLM / MCP);~~
    **Resolved (2026-11-27, user):** External Agent first via headless `omo-nb` CLI + MCP Server
    (Pi / Codex / Claude query data, edit Notebook cells, materialize snapshots, and validate;
    `omo-app` hot-reloads into `received` state for human inspection/confirmation).
  - ~~**8c** snapshot-only vs budgeted new reads;~~
    **Resolved (2026-11-27, user):** Two-tier execution boundary — budgeted remote S3 reads
    (e.g. Open-Meteo S3 ERA5) run in the supervised acquisition/materialization worker to
    produce local hash-verified Parquet snapshots (`004`), while interactive Notebook view
    rendering and parameter re-slicing read strictly from frozen local snapshots via the
    isolated Report Worker (`005`).
  - **8d** L2 signing root (local-only vs team) and AppView process isolation (deferred to `007`
    pre-spike);
  - ~~**8e** M0 NSH thresholds (N2/N3 numbers, N6 IME coverage) and which failures trigger the
    §7.3 fallback.~~ **Resolved for M0 (2026-11-16):** The user approved the D8 blocking
    examples: spark build failure, an unusable N6 GTK IME path without a viable fix, or an
    unusable million-row N2 table. N2/N3 workload sizes and N6 coverage remain as specified;
    N7 records maximum stall and operability without a numeric threshold. See spec FR-022.

Historical blockers found while writing this roadmap (2026-11-16, read-only checks; resolutions annotated):

- **OQ-B1 — resolved for feature 001.** The original 2026-11-16 finding remains historical:
  ~~the design §3.2 extraction sources were not in any local Duckling commit. This covered
  `connector/src/dialect/duckdb/{session,bootstrap}.rs`, `connector/src/studio/*`, and
  `scripts/studio/duckomo-artifacts.json`. At Duckling `main` `8ec3bec` (2026-10-26), they
  existed only in the uncommitted working tree, as did the `duckdb =1.20000.1` pin (committed:
  `1.20000.0`). The check used `git cat-file -e HEAD:<path>` and `git log --all -- <path>`.
  The options were to wait for an upstream commit, approve a hash-recorded snapshot, or
  reimplement using Duckling only as reference.~~ **Resolution (2026-11-16):** The user
  approved the narrow snapshot route for feature 001. The 25 selected source files, hashes,
  source-to-destination mapping, and adaptations are retained under
  `vendor-provenance/snapshots/duckling-8ec3bec-20261116/` and documented in
  `vendor-provenance/DUCKLING.md`; `scripts/verify-duckling-snapshot.py` verifies the bytes.
- **OQ-B2 — resolved (2026-11-17).** ~~The design's reference data for the nearest-series
  spike (Duckling `specs/008` fixture revision 2, or duckomo test reference CSVs) had not been
  checked for presence in a committed tree.~~ The M0 spike uses retained Duckomo v0.4.0
  fixture values plus an independently derived timestamp/nearest-cell oracle. Source commit,
  bytes, hashes, and derivation are recorded in `fixtures/PROVENANCE.md` and
  `fixtures/reference/station_series_manifest.json`; both plans matched the oracle in EXIT-2.
- **OQ-B3** Test hardware: availability of a macOS 14+ arm64 host and a Linux x86_64 host with
  Wayland and X11 sessions is unknown. `lizhan-spark` is aarch64, runs an X11 session
  (`XDG_SESSION_TYPE=x11` at check time), and has no GTK4 dev packages.

## Cross-Cutting Notes

- The NSH capability table (design §5.1) was built from `main`-branch docs. Treat every item
  as unverified on the v0.5.1 tag until M0 confirms it.
- crates.io facts (2026-11-16):
  - `nsh-platform-{linux,macos} 0.5.1` default features include `js` → `nsh-engine/js-core` →
    `nsh-js` → `quickjs-jit`.
  - `nsh-platform-linux` also requires gtk4 0.11, pango 0.22, and gstreamer 0.25.
  So L0's "no QuickJS" means `default-features = false` with explicit features (e.g.
  `editor`, `highlight`, `plot`). This must be proven in M0 N9.
- Community vs GitHub-release duckomo 0.4.0 are not shown to be the same build. The `.gz`
  sizes differ (linux_arm64 v2.0.0: 8,846,401 vs 8,783,732 bytes); signing alone may account
  for this, but it is unverified. Use cross-channel golden-query comparison.

---

**Version**: 1.2.0 | **Ratified**: 2026-11-16 | **Last Amended**: 2026-12-16
