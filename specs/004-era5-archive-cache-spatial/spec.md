# Feature Specification: Open-Meteo S3 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation (004 ERA5 历史归档薄适配、本地物化缓存与空间面统计)

**Feature Branch**: `004-era5-archive-cache-spatial` (spec directory only; no git branch was created)

**Created**: 2026-11-27

**Status**: Draft

**Input**: User decisions (2026-11-27): build toward an interactive, external-Agent-editable Data Notebook capable of producing and surpassing quantitative meteorological/energy research reports (modeled on *观察 | 厄尔尼诺与影响面统计*), using **Open-Meteo S3 ERA5** (`s3://openmeteo/data/copernicus_era5/`) as the historical reanalysis data source, while respecting strict engine boundaries—do **not** rebuild an Open-Meteo low-level storage engine inside OmO and do **not** modify `duckomo` (Constitution Principle VII). Instead, leverage pinned `duckomo v0.4.0` (strict `read_om_series` for compatible grid chunk names and direct `read_om` / `read_om_regions` for annual files, unpadded chunks and nearest-station sampling), and invest OmO's core engineering in remote read budgeting, content-addressed local Parquet materialization with atomic provenance sidecars, and DuckDB `spatial` province/watershed aggregation & multi-event consistency statistics.

Sources of truth:
- omobench constitution v1.4.0 ([constitution.md](../../.specify/memory/constitution.md)), Principles I–VII;
- omobench roadmap v1.1.0 ([roadmap.md](../../.specify/memory/roadmap.md)), entries 004–007 and OQ-3/OQ-8;
- verified M0–M2 foundations:
  - R4 `ensure_spatial` before configuration lock ([r4.md](../../docs/m0/decisions/r4.md));
  - channel & lock policy ([channel.md](../../docs/m0/decisions/channel.md), [duckomo.lock.json](../../artifacts/duckomo.lock.json));
  - M1 `station_series` contract and atomic sidecar export ([002 spec](../002-m1-station-time-series/spec.md));
  - M2 `omo-worker` supervision and `EPSG:3857` / `WGS 84` grid handling ([003 spec](../003-m2-regional-tile-map/spec.md)).

## Context

Through M0–M2 (`v0.1.0-m2`), OmO supports single-run short-range forecasts (`ecmwf_ifs` 9 km, 0–7 days) for station time series and regional tile maps. However, producing analytical research Notebooks like *El Niño & Impact Statistics* requires three foundational data capabilities that single-run forecasts cannot provide:

1. **Multi-decade historical reanalysis access** (e.g., 1957–2026 seasonal precipitation, solar radiation, 2 m air temperature, 100 m wind, snowfall, and sea-level pressure) to compute climatological baselines, standardized anomalies, and historical analog comparisons.
2. **Local materialized Parquet snapshots under explicit remote read budgets** so expensive remote S3 range reads execute once with explicit cost visibility and cancellation, while downstream Notebook authoring (005), interactive L1 parameter re-slicing (006), and L2 NSH generative TSX views (007) query frozen local Parquet files in milliseconds with zero network access.
3. **Polygon-level spatial aggregation and multi-event sign-consistency statistics** (e.g., province-level PV/wind impact, 19 major watershed areal rainfall, and `≥ k / N` same-sign consistency counts across historical events).

Crucially, `004` maintains a strict **separation of concerns** between `duckomo` and `OmO`:
- Generic `.om` decoding, HTTP range merging, async I/O, coordinate grids, and `chunk_N.om` series reading belong to **`duckomo`** (currently pinned at `v0.4.0`).
- OmO adds only a **thin catalog & archive-window adapter** on top of `duckomo v0.4.0`—selecting the compatible reader for each object and spatial scope, as documented in [R-01](research.md#r-01-thin-duckomo-v040-archive-adapter--read_om_series-padding-finding)—designed to be cleanly simplified once upstream `duckomo` adds native hybrid `year_YYYY.om` + `chunk_N.om` routing (`OQ-3`).

### Source facts (observed 2026-11-27, public `s3://openmeteo` & pinned `duckomo v0.4.0`)

- **Open-Meteo S3 ERA5 archive (`s3://openmeteo/data/copernicus_era5/`)**:
  - `static/meta.json` reports: `chunk_time_length: 504` (hours = 21 days), `temporal_resolution_seconds: 3600` (hourly), `CRS`: WGS 84 (`BBOX[-90.0,-180.0,90.0,179.75]`, regular `0.25° × 0.25°`, `1440 × 721` grid), `update_interval_seconds: 86400`.
  - Core climate/energy variables confirmed present with full historical + rolling coverage (`year_1940.om`..`year_2021.om`, ~4.2 GB/year uncompressed-scale object size, plus `chunk_904.om`..`chunk_989.om`, ~240 MB/chunk covering `2021-12-23T00:00:00Z` through late November 2026):
    - `temperature_2m`, `precipitation`, `shortwave_radiation`, `direct_radiation`, `cloud_cover`, `dew_point_2m`, `snowfall_water_equivalent`, `pressure_msl`, `wind_u_component_100m`, `wind_v_component_100m`, `wind_u_component_10m`, `wind_v_component_10m`, `total_column_integrated_water_vapour`, `wind_gusts_10m`, and soil layers.
  - Static elevation is available at `data/copernicus_era5/static/HSURF.om`.
  - **Observed partial-coverage exception**: `data/copernicus_era5/sea_surface_temperature/` currently begins at `chunk_962.om` (~May 2025, ~26 MB/chunk) and has **no** `year_1940..2021.om` files. Therefore, historical climate-event definitions (such as 1957–2026 Niño 3.4 / ONI monthly indices) MUST be supported via local auxiliary tables (CSV/Parquet) rather than assuming full-history ERA5 SST on Open-Meteo S3.
  - Companion domains also exist on the same S3 bucket: `data/copernicus_era5_land/` (`0.1°`, `3600 × 1801`) and `data/copernicus_era5_ocean/` (`0.5°`, `720 × 361`, wave variables).
- **Pinned `duckomo v0.4.0` capabilities (read-only verification of locked release)**:
  - Domain registry already includes `copernicus_era5` (`1440×721`, `-90..90`, `-180..180`, `0.25°`), `copernicus_era5_land` (`3600×1801`, `0.1°`), `copernicus_era5_ocean` (`720×361`, `0.5°`), and `copernicus_era5_ensemble` (`720×361`, `0.5°`).
  - `read_om_series` in `v0.4.0` generates zero-padded chunk names, such as `chunk_0904.om`. The public S3 key is `chunk_904.om`. Use direct reads with ordered dimensions and object UTC axes for the unpadded objects and annual files. [Phase 0 research](research.md)
- **Year/chunk seam overlap**:
  - `year_2021.om` covers `2021-01-01T00:00:00Z` through `2021-12-31T23:00:00Z`, while `chunk_904.om` starts at `904 × 504 × 3600 = 1640217600` (`2021-12-23T00:00:00Z`). Any query crossing the 2021/2022 boundary MUST resolve this 9-day overlap deterministically without duplicating or dropping timestamps.

---

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Seamless ERA5 Historical Time-Window Query Across `year_YYYY.om` and `chunk_N.om` (Priority: P1)

An analyst (or an external Agent calling the headless worker/CLI) specifies an ERA5 catalog variable (e.g., `copernicus_era5.precipitation` or `copernicus_era5.temperature_2m`), a geographic scope (either a confirmed station set or a WGS 84 bounding box), a UTC time window (including windows spanning before and after 2022-01-01), and an optional temporal aggregation (`hourly`, `daily`, `monthly`, or `seasonal`). OmO plans the minimal set of remote S3 objects, dispatches each segment through the pinned duckomo reader appropriate to its object name and spatial scope, resolves the 2021/2022 overlap cleanly, and returns a normalized Arrow/Parquet result with exact provenance.

**Why this priority**: Without reliable, deduplicated multi-year ERA5 reads over pinned `duckomo v0.4.0`, neither local caching nor historical climate statistics can function.

**Independent Test**: Run a headless worker query for `copernicus_era5.temperature_2m` over a small regional bbox and a station list across `2021-12-20T00:00Z` to `2022-01-10T23:00Z`, verifying exact hourly count (`22 × 24 = 528` timestamps per point), zero duplicate timestamps, and `0.0` numerical delta against direct `duckomo` single-file reads.

**Acceptance Scenarios**:

1. **Given** a bootstrapped worker and an ERA5 catalog entry, **When** a query requests a 2023–2024 window, **Then** the adapter targets unpadded chunk objects and returns exact UTC timestamps and values. A compatible padded fixture exercises strict `read_om_series`.
2. **Given** a query spanning `2021-12-20` through `2022-01-10`, **When** OmO plans and executes the window, **Then** timestamps through `2021-12-31T23:00:00Z` come from `year_2021.om` and timestamps from `2022-01-01T00:00:00Z` onward come from `chunk_904.om`, with zero duplicated or missing hours.
3. **Given** a query requesting `copernicus_era5.sea_surface_temperature` for `2020-01-01` to `2020-12-31` (outside S3's observed availability starting at `chunk_962.om`), **When** OmO validates the archive plan, **Then** it fails immediately with a structured coverage error reporting the variable's available range and missing object(s) rather than returning partial or zero-filled data.

---

### User Story 2 - Content-Addressed Local Parquet Materialization & Offline Reuse (Priority: P1)

An analyst or external Agent materializes an ERA5 query (e.g., 1957–2026 winter China precipitation seasonal totals at `0.25°`, or 100-station historical daily series) into OmO's local Materialized Snapshot Store. The worker writes the Parquet file to a temporary path and commits it atomically via a `.parquet.omo.json` provenance sidecar. Any subsequent query, spatial aggregation, or future Notebook View referencing that snapshot reads strictly from local disk with zero remote requests, even when offline.

**Why this priority**: Multi-decade ERA5 S3 scans are too slow and costly to run repeatedly during interactive analysis or AI exploration; local Parquet snapshots are the exact data foundation required by Notebook Core (`005`) and L1/L2 views (`006`/`007`).

**Independent Test**: Materialize a pinned ERA5 fixture/live slice into the snapshot store, verify atomic sidecar creation and SHA-256 integrity, disable network access (`bwrap --unshare-net` or degraded `httpfs`), and re-query the materialized snapshot by its snapshot ID/key in `< 200 ms` with `0` network requests.

**Acceptance Scenarios**:

1. **Given** an ERA5 materialization request with a defined spatial/temporal/aggregation spec, **When** execution finishes, **Then** OmO writes `<snapshot>.parquet` and commits `<snapshot>.parquet.omo.json` via atomic rename (same filesystem; EXDEV fails explicitly), recording canonical request hash, source S3 object URLs, observed scan metrics, row count, SHA-256, and CC BY 4.0 / Copernicus ERA5 attribution.
2. **Given** an identical materialization request already committed in the store with matching canonical request hash and valid SHA-256, **When** requested again without `--force-refresh`, **Then** OmO returns the cached snapshot immediately with `cache_hit: true` and `0` remote HTTP requests.
3. **Given** network access is disabled, **When** a user or headless client queries an existing materialized snapshot, **Then** local SQL reads succeed cleanly, whereas attempting a new uncached remote materialization returns an explicit `"remote data unavailable"` capability error without corrupting existing snapshots.

---

### User Story 3 - Province / Watershed Polygon Aggregation & Multi-Event Consistency Statistics (Priority: P2)

An analyst supplies a local vector polygon dataset (e.g., China provinces or 19 major watersheds in GeoJSON or GeoParquet) and an optional auxiliary event-index table (e.g., historical El Niño event years/strengths in CSV or Parquet). Using DuckDB `spatial` inside `omo-worker`, OmO aggregates a materialized ERA5 gridded snapshot onto each polygon (with cosine-latitude area weighting and explicit handling of small polygons) and computes per-polygon and per-grid-cell anomaly statistics plus same-sign event consistency counts (`positive_count`, `negative_count`, `valid_event_count`, `consistency_ratio`, `consistent_direction`).

**Why this priority**: This directly enables the quantitative analytical core of reports like *El Niño & Impact Statistics* (basin areal rainfall, provincial solar/wind impacts, and `12/15` or `10/11` stippling/consistency classification).

**Independent Test**: Run spatial polygon aggregation and multi-event anomaly/consistency operators on a deterministic gridded fixture + synthetic province/basin GeoJSON + event-year CSV, verifying bit-exact integer counts (`k`, `N`) and `≤ 1e-5` floating-point agreement against an independent Python/NumPy oracle.

**Acceptance Scenarios**:

1. **Given** a materialized `0.25°` gridded ERA5 snapshot and a valid WGS 84 GeoJSON or GeoParquet polygon file with feature IDs/names, **When** OmO executes polygon aggregation (`area_weighted_mean`, `sum`, `min`, `max`), **Then** DuckDB `spatial` assigns grid cells to polygons deterministically, weights grid-cell averages by `cos(lat)` (configurable to unweighted), and writes a provenance-backed polygon-series Parquet snapshot.
2. **Given** a small polygon whose interior contains zero grid-cell centers at `0.25°`, **When** polygon aggregation runs with `small_polygon_policy := 'nearest_centroid'` (default) or `'strict_empty'`, **Then** OmO either samples the nearest valid grid cell with `match_method = 'nearest_centroid'` and `distance_m` recorded, or emits `NULL` with `cell_count = 0`—never silently dropping the polygon or filling `0.0`.
3. **Given** a materialized seasonal grid or polygon table and an auxiliary event table (e.g., 15 El Niño seasons + baseline definition such as `±10-year centered rolling climatology` or `fixed climatology period`), **When** OmO runs the multi-event composite & consistency operator, **Then** it outputs mean anomaly, standardized anomaly (`z-score`), relative percent change (when requested for non-negative variables like precipitation/radiation), `same_sign_count`, `event_count`, and consistency classification (`consistent` / `leaning` / `inconsistent` per configurable thresholds) without cross-horizon leakage or silent missing-event dropping.

---

### User Story 4 - Remote Read Budgeting, Dry-Run Cost Estimation & Headless Supervision (Priority: P3)

Before running a multi-decade remote ERA5 scan, an analyst or external Agent runs a dry-run plan check (via headless CLI or worker IPC) to inspect the exact S3 objects, time-slot counts, geographic subset size, and an estimate of scan cost. Every remote materialization executes under explicit budgets (`max_objects`, `max_remote_bytes`, `max_duration_s`, `max_output_rows`) and existing 3-level worker cancellation (`Interrupt` → `Drain` → `Kill`), preventing runaway S3 scans.

**Why this priority**: In `005`, external AI Agents will issue exploratory and materialization queries autonomously; explicit budgets and fast dry-run planning are mandatory safety rails before exposing data queries to Agents.

**Independent Test**: Submit a global 80-year hourly ERA5 request with a tight budget (`max_objects: 10`), verify dry-run rejects it locally in `< 500 ms` with `0` payload bytes transferred; then run a valid budgeted scan and inject cancellation and `kill -9` mid-flight across ≥ 10 fault trials, verifying zero leaked temp files and zero corrupt cache commits.

**Acceptance Scenarios**:

1. **Given** an ERA5 archive request, **When** invoked in `dry_run` mode, **Then** OmO returns the exact planned `year_YYYY.om` and `chunk_N.om` URI list, expected time slots, spatial grid cell count, and budget pass/fail diagnostics in `< 500 ms` without downloading OM data chunks.
2. **Given** a remote materialization whose actual bytes read (measured via `duckomo_last_scan_metrics()` or per-object progress) or wall duration exceeds the configured budget, **When** the byte threshold is observed at a scan checkpoint or a deadline expires, **Then** the worker stops further scans, discards staged output, reports `BudgetExceeded`, and preserves committed snapshots. An in-flight scan can overrun the observed byte threshold.
3. **Given** `omo-worker` crashes or is killed (`SIGKILL`) at any step during materialization staging or sidecar commit, **When** OmO restarts and runs startup recovery scan, **Then** interrupted materializations are classified identically to M0/M1/M2 (`incomplete` vs `finished`) and never exposed as valid cache hits.

---

### Edge Cases

- **2021/2022 archive overlap seam**: `year_2021.om` covers up to `2021-12-31T23:00:00Z` while `chunk_904.om` starts at `2021-12-23T00:00:00Z`. Planner MUST enforce a single canonical cutover timestamp (`2022-01-01T00:00:00Z` UTC, configurable per catalog entry) so timestamps `< cutover` read exclusively from `year_YYYY.om` and timestamps `>= cutover` read exclusively from `chunk_N.om`.
- **Leap years and partial trailing chunks**: `year_2020.om` contains 8,784 hourly slots while `year_2021.om` contains 8,760, and the latest `chunk_N.om` (e.g., `chunk_989.om`) is partially populated up to `static/meta.json`'s `data_end_time`. Time-axis construction MUST validate slot bounds against object metadata and reject/flag out-of-range timestamps explicitly.
- **Partial variable history (e.g., `sea_surface_temperature`)**: Variables without `year_YYYY.om` archives MUST declare their `archive_coverage` in the catalog (or probe cleanly) and reject requests outside available history with a structured `CoverageUnavailable` error—never zero-filling or silently shrinking the requested year range.
- **Antimeridian & polar bboxes**: Regions crossing `±180°` (such as Niño 3.4 `170°W–120°W` if expressed in `0..360` vs `-180..180`) MUST normalize longitude unambiguously onto `copernicus_era5`'s `[-180, 179.75]` grid and split wrapped intervals when `lon_min > lon_max`.
- **Polygon CRS & invalid geometries**: Local GeoJSON/GeoParquet inputs with non-WGS84 CRS or invalid self-intersecting rings MUST be explicitly rejected or normalized with recorded diagnostic warnings rather than silently misaligning with the `0.25°` WGS 84 grid.
- **Relative percentage anomalies near zero**: When computing relative percentage changes (e.g., dry-season precipitation or zero-radiation nighttime hours), divisions by near-zero climatology baselines MUST apply an explicit, provenance-recorded minimum baseline floor (`min_baseline_abs`) and emit `NULL` rather than `±Inf` or extreme artifacts.
- **Concurrent materializations targeting the same canonical key**: Two concurrent requests for the same canonical snapshot key MUST serialize or use unique temp staging paths so one cannot corrupt the other's atomic rename commit.

---

## Requirements *(mandatory)*

### Functional Requirements

**Catalog & Thin Open-Meteo S3 ERA5 Adapter (`duckomo v0.4.0`)**

- **FR-001**: `catalog/products.json` MUST be extended (preserving backward compatibility with M1/M2 `omo-catalog/1` entries or bumping cleanly with v1 compatibility) to support Open-Meteo S3 archive products (`layout.kind = "archive_om"`), including initial entries for `copernicus_era5` (`temperature_2m`, `precipitation`, `shortwave_radiation`, `direct_radiation`, `cloud_cover`, `wind_u_component_100m`, `wind_v_component_100m`, `wind_u_component_10m`, `wind_v_component_10m`, `snowfall_water_equivalent`, `pressure_msl`, and `sea_surface_temperature` with its observed `chunk_962` availability floor) plus `copernicus_era5_land` and `copernicus_era5_ocean` metadata definitions.
- **FR-002**: Every `archive_om` catalog entry MUST declare its `duckomo_domain`, grid parameters, `temporal_resolution_seconds`, `chunk_time_length`, `static_meta_path` (`static/meta.json`), optional `year_archive` range (`start_year..=end_year`, URI pattern `year_{YYYY}.om`), `chunk_archive` cutover UTC timestamp and URI pattern (`chunk_{index}.om`), units, aggregation semantics (`sum` for hourly precipitation depth and `mean` for irradiance in W/m²), and Copernicus ERA5 + Open-Meteo CC BY 4.0 attribution.
- **FR-003**: For any requested UTC time range `[start, end]`, OmO's thin archive planner (`omo-engine`) MUST partition the window deterministically around the entry's chunk cutover:
  - Timestamps `>= cutover` MUST use the pinned duckomo adapter. Use strict `read_om_series` for grid reads when it generates the catalog object name, direct `read_om` for other grid reads, and `read_om_regions` for nearest-station sampling. Both direct paths bind the UTC object origin and the ordered dimensions.
  - Timestamps `< cutover` MUST route via a thin, self-contained SQL adapter over `duckomo v0.4.0`'s `read_om` / `read_om_regions` targeting `year_{YYYY}.om` with exact UTC time axes (`YYYY-01-01T00:00:00Z`, `INTERVAL '1 hour'`).
  - OmO MUST NOT reimplement `.om` binary decoding, custom HTTP range transport, or modify `duckomo` (Constitution Principles III & VII).
- **FR-004**: Archive queries crossing the `year_YYYY.om` / `chunk_N.om` boundary MUST deduplicate strictly by the canonical cutover timestamp so no timestamp is duplicated or omitted.
- **FR-005**: Archive queries MUST support both **station-set extraction** (reusing confirmed station snapshots and emitting the canonical `station_series` schema where applicable) and **regional grid extraction** (WGS 84 bbox with longitude normalization and optional antimeridian split), plus optional temporal rollups (`hourly`, `daily`, `monthly`, `seasonal`) respecting each variable's physical aggregation rule (`sum` for `precipitation`, `mean` for `temperature_2m`, vector magnitude `sqrt(u^2 + v^2)` helper for `wind_u/v`).
- **FR-006**: Requests whose time range extends outside a variable's declared or probed archive coverage (e.g., `sea_surface_temperature` prior to `chunk_962.om`, or dates beyond `static/meta.json`'s `data_end_time`) MUST fail cleanly with a structured `CoverageUnavailable` error reporting the available window rather than returning silently truncated or zero-filled output.

**Remote Read Budgeting, Dry-Run Planning & Worker Supervision**

- **FR-007**: Every remote ERA5 query or materialization request MUST carry an explicit `ReadBudget` (with safe defaults overridable per request): `max_objects`, `max_remote_bytes`, `max_duration_s`, and `max_output_rows`.
- **FR-008**: `omo-engine` and `omo-worker` MUST provide a fast `plan_archive_query` (`dry_run`) operation that returns the exact list of target S3 object URIs (`year_YYYY.om` and `chunk_N.om`), planned time-slot count, spatial cell count, and pre-flight budget check (`ok` vs `BudgetExceeded`) without downloading OM payload data.
- **FR-009**: Remote ERA5 execution MUST run exclusively inside the supervised `omo-worker` child process on a per-connection verified bootstrapped connection (`open_bootstrapped`), record `duckomo_last_scan_metrics()` per executed batch, emit progress updates (objects/years completed, cumulative bytes read), and honor OmO's 3-level cancellation (`Interrupt` → `Drain` → `Kill`) and generation-isolation rules (Constitution Principles III & IV).
- **FR-010**: The worker MUST enforce the object count and output row limits and interrupt at the wall-clock deadline. `max_remote_bytes` applies to cumulative file-interface bytes at completed scan checkpoints. Crossing it MUST prevent any further remote work or publication and return `BudgetExceeded` with observed metrics. Missing scan accounting MUST also prevent publication. Transport-level byte totals and single-scan overshoot are outside the pinned interface.

**Materialized Local Parquet Cache & Atomic Provenance**

- **FR-011**: `omo-engine` MUST implement a local **Materialized Snapshot Store** that persists completed ERA5 extractions and derived spatial/statistical tables as Parquet files keyed by a deterministic canonical request hash (covering catalog entry, catalog version, variable(s), spatial scope/station hash/polygon hash, UTC window, temporal rollup, and aggregation parameters).
- **FR-012**: Every materialized Parquet snapshot MUST be committed using OmO's atomic export protocol: write data to a temporary path on the target filesystem, write the provenance sidecar (`<snapshot>.parquet.omo.json`), and perform an atomic rename of the sidecar as the single commit point (EXDEV is an error, never a copy fallback). Startup recovery scan MUST classify interrupted materializations (`incomplete` vs `finished`).
- **FR-013**: Each materialized snapshot sidecar (`omo-snapshot-sidecar/1`, extending `omo-export-sidecar/2`) MUST record:
  - `snapshot_id` and `canonical_request_hash`;
  - catalog entry ID, version, variable(s), units, and physical rollup mode;
  - exact source object URIs (`year_YYYY.om` and/or `chunk_N.om`) and observed `data_end_time` / object ETag or version tokens where available;
  - cumulative scan metrics (`remote_requests`, `remote_bytes`, `elapsed_ms`);
  - spatial scope (bbox, station snapshot SHA-256, or polygon boundary SHA-256);
  - output Parquet SHA-256, row count, column schema, and time coverage `[min_time, max_time]`;
  - DuckDB & `duckomo` versions, distribution channel, and full attribution strings (Open-Meteo CC BY 4.0 + Copernicus Climate Change Service / ERA5 + omobench modification notice).
- **FR-014**: Subsequent requests matching an existing committed snapshot (verified via sidecar existence and Parquet SHA-256 check) MUST return the local snapshot directly with `cache_hit: true` and zero network calls unless `force_refresh: true` is explicitly passed. A refresh MUST publish a new immutable snapshot ID and preserve previously committed IDs.
- **FR-015**: Users and headless callers MUST be able to list, inspect metadata/summary of, verify integrity of, export/copy (with sidecar), and garbage-collect/prune local materialized snapshots without requiring network access.

**Spatial Polygon Aggregation & Multi-Event Climate Statistics**

- **FR-016**: `omo-engine` MUST support ingesting local vector polygon files (`.geojson`, `.json`, `.parquet` / GeoParquet) via DuckDB `spatial` (loaded strictly via the verified R4 `ensure_spatial` bootstrap path prior to configuration lock), validating WGS 84 geometry bounds, unique feature identifier column, and polygon integrity, and recording the boundary file's SHA-256 in downstream provenance.
- **FR-017**: `omo-engine` MUST provide a deterministic **grid-to-polygon spatial aggregation** operator over materialized ERA5 gridded Parquet snapshots (100% local execution, zero remote requests), supporting:
  - `area_weighted_mean` (weighted by `cos(radians(lat))`), `unweighted_mean`, `sum`, `min`, `max`, and `cell_count`;
  - configurable `small_polygon_policy`: `'nearest_centroid'` (records `match_method = 'nearest_centroid'` and `distance_m`) or `'strict_empty'` (emits `NULL` and `cell_count = 0`), never silently dropping polygons or filling `0.0`.
- **FR-018**: `omo-engine` MUST support registering local auxiliary tables (CSV or Parquet, e.g., 1957–2026 Niño 3.4 / ONI monthly indices or event catalogs) with SHA-256 fingerprinting so historical climate event lists can be joined with materialized ERA5 grids and polygon aggregates without hardcoding climate indices in engine code.
- **FR-019**: `omo-engine` MUST provide a deterministic **multi-event anomaly & sign-consistency operator** over local materialized tables (grid cells or polygons) supporting:
  - baseline climatology modes: `fixed_period` (e.g., 1991–2020) and `centered_rolling_window` (e.g., `±10` years around each event year excluding or including the event year per explicit parameter, matching detrended climate analyses);
  - outputs per `(entity_id_or_grid_cell, season_or_slice)`: `event_count` (`N`), `valid_count`, `mean_anomaly`, `std_anomaly` (standardized anomaly / z-score), optional `rel_pct_change` (guarded by explicit `min_baseline_abs` to prevent divide-by-zero), `positive_count`, `negative_count`, `same_sign_count` (`max(pos, neg)`), `dominant_sign` (`+1` / `-1` / `0`), and configurable consistency tier (`consistent` / `leaning` / `inconsistent` from explicit thresholds such as `12/15` or `0.80`).
- **FR-020**: Every derived polygon-aggregation or multi-event composite result MUST itself be persistable as a provenance-backed materialized Parquet snapshot referencing its parent snapshot SHA-256(s), boundary file SHA-256, and auxiliary event-table SHA-256 (forming a verifiable data lineage DAG ready for `005` Notebooks).

**Headless Core, Protocol & Architecture Boundaries**

- **FR-021**: All `004` archive planning, materialization, spatial aggregation, and composite statistics logic MUST live strictly inside the UI-free core crates (`omo-engine`, `omo-protocol`, `omo-worker`, `omo-project`), exposing typed worker protocol messages and a headless CLI surface (`omo-worker` / dedicated headless CLI subcommands) so both future `omo-app` panels and `005`'s external Agent CLI/MCP reuse the exact same execution path.
- **FR-022**: All existing architectural invariants MUST remain green on every build: core crates have zero `nsh-*`/`gpui*`/`tauri*` dependencies, `omo-app` release build does not link DuckDB or QuickJS, `omo-app::host` does not import `nsh_*`, and `scripts/check-boundaries.sh` + `--self-test` pass.
- **FR-023**: All `004` operations MUST degrade honestly when `httpfs` is unavailable: local materialized snapshot queries, polygon aggregations, and multi-event statistics run with zero errors, while uncached remote ERA5 materializations fail with an explicit `"remote data unavailable"` capability error.
- **FR-024**: All `004` code MUST keep the pre-2022 `year_YYYY.om` routing logic isolated behind a single internal trait/module boundary so that when upstream `duckomo` adds native hybrid archive routing (`OQ-3`), replacing the thin adapter requires changes in one module only without changing catalog contracts, snapshot schemas, or worker protocols.

### Key Entities

- **ArchiveCatalogEntry**: A versioned catalog record for an Open-Meteo S3 archive dataset (`copernicus_era5`, `copernicus_era5_land`, `copernicus_era5_ocean`) specifying domain, grid geometry, variable metadata, physical rollup semantics, `year_YYYY.om` coverage, `chunk_N.om` cutover and `chunk_time_length`, `static/meta.json` path, and attribution.
- **ArchiveWindowPlan**: The output of dry-run planning for a requested `(entry, spatial_scope, [start, end], rollup)`—listing exact `year_YYYY.om` and `chunk_N.om` URIs, cutover split, slot counts, estimated cell/row volume, and `ReadBudget` validation status.
- **ReadBudget**: Explicit execution guardrails (`max_objects`, `max_remote_bytes`, `max_duration_s`, `max_output_rows`) enforced before and during remote S3 scans.
- **MaterializedSnapshot**: A content-addressed local Parquet artifact paired with an atomically committed `.parquet.omo.json` provenance sidecar recording canonical request hash, source URIs, scan metrics, parent lineage hashes, schema, and attributions.
- **PolygonBoundarySet**: A validated local WGS 84 GeoJSON or GeoParquet collection of administrative regions or river basins identified by feature ID, name, geometry, and file SHA-256.
- **EventCompositeSpec**: A declarative specification defining an auxiliary event table (with SHA-256), baseline climatology window (`fixed_period` or `centered_rolling_window`), variable anomaly formula, and sign-consistency classification thresholds.

---

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On a live query spanning the 2021/2022 archive seam (`2021-12-20T00:00Z` to `2022-01-10T23:00Z`) for `copernicus_era5.temperature_2m`, OmO returns exact hourly continuity (`528` timestamps per grid point/station, `0` duplicates, `0` missing hours) with **bit-exact parity** (`max |Δ| == 0.0`) against direct `duckomo v0.4.0` single-file reads of `year_2021.om` and `chunk_904.om`. A second test spanning `2022-01-13T00:00:00Z` MUST cover `chunk_904.om` to `chunk_905.om` independently.
- **SC-002**: Requesting a variable/window outside actual S3 archive coverage (specifically `copernicus_era5.sea_surface_temperature` for year `2020`, prior to `chunk_962.om`) fails deterministically with `CoverageUnavailable` reporting the actual coverage floor and produces **0** zero-filled or silently truncated rows.
- **SC-003**: Dry-run archive planning (`plan_archive_query`) completes in **under 500 ms** locally with **0 OM payload bytes read**, enumerating exact target URIs and rejecting over-budget requests (e.g., an 80-year global hourly scan under default budgets) before any remote OM read begins.
- **SC-004**: Querying an already-materialized local ERA5 Parquet snapshot (both under normal online operation and under network-isolated offline execution via `bwrap --unshare-net` or degraded `httpfs`) incurs **0 remote network requests** and completes regional seasonal queries in **under 200 ms** (p95 on the Spark reference host).
- **SC-005**: Spatial polygon aggregation via DuckDB `spatial` (`area_weighted_mean`, `sum`, `min`, `max`, plus `nearest_centroid` vs `strict_empty` small-polygon handling) matches an independent Python/NumPy geometric oracle across synthetic and China province/basin test fixtures (`max |Δ| ≤ 1e-5`, `100%` exact `cell_count` and `match_method`).
- **SC-006**: Multi-event anomaly and sign-consistency computation (`fixed_period` and `±10-year centered_rolling_window` baselines) matches an independent Python/NumPy oracle with **100% exact** integer counts (`event_count`, `positive_count`, `negative_count`, `same_sign_count`, consistency tier) and `max |Δ| ≤ 1e-5` on anomaly/z-score/percentage values.
- **SC-007**: Under fault injection on the reference host (≥ 10 trials each of budget abort, cancel during S3 read, `kill -9` of worker during materialization, offline remote materialization, and commit-kill at staging steps 1–3), **100%** of trials preserve state-boundary and atomic-commit invariants with **0** corrupt or partially committed cache hits and clean startup recovery classification.
- **SC-008**: `scripts/check-boundaries.sh` and `scripts/check-boundaries.sh --self-test` pass on every change with **0** UI crates in core crates, **0** DuckDB/QuickJS linkage in `omo-app` release builds, and **0** modifications to neighbouring repositories (`duckomo`, `Duckling`).
- **SC-009**: Headless ERA5 archive/cache/spatial tests pass on the Spark reference host (`linux_arm64`), and an automated live-network ERA5 smoke verification passes on `linux_amd64`, `linux_arm64`, and `osx_arm64` in GitHub Actions CI (Constitution 1.4.0).

---

## Assumptions

- **Thin-adapter boundary with `duckomo v0.4.0`**:
  - `duckomo` remains pinned at `v0.4.0` in `artifacts/duckomo.lock.json` throughout `004`. No changes to `chorust/duckomo` are performed or required.
  - Pre-2022 `year_YYYY.om` routing is intentionally minimal and isolated behind a single internal adapter module; if/when `duckomo` later releases native hybrid `year_YYYY.om + chunk_N.om` support in `read_om_series` (`OQ-3`), OmO swaps only that adapter after user-approved lock refresh.
- **Data availability & external climate indices**:
  - Open-Meteo S3 public bucket (`s3://openmeteo/data/copernicus_era5/`) remains anonymously readable via `httpfs` with `year_1940..2021.om` + `chunk_904..latest.om` layout for core atmospheric variables.
  - Because `copernicus_era5/sea_surface_temperature` on S3 begins at `chunk_962.om` (~May 2025), historical multi-decade climate event indices (e.g., 1957–2026 Niño 3.4 / ONI) are supplied by users or external Agents as local CSV/Parquet auxiliary tables with SHA-256 provenance rather than fetched from Open-Meteo S3 SST.
- **No bundled proprietary boundary polygons**:
  - OmO ships only small Public Domain synthetic/fixture polygons for automated testing. Production China province or watershed polygons (GeoJSON / GeoParquet) are supplied locally by the user/workspace with SHA-256 recorded in provenance.
- **Out of scope for `004`**:
  - Modifying `duckomo` or building a custom `.om` binary reader/HTTP transport in OmO (Constitution Principle VII);
  - Directory-based Notebook document format (`.omonb/`), isolated read-only Report Worker, and external Agent MCP server (`005`);
  - L1 interactive science views such as stippled maps, choropleths, small multiples, and parameter bars (`006`);
  - NSH `0.7.x` upgrade, QuickJS enablement, and L2 generative TSX `AppView` sandboxing (`007`);
  - Dynamical Icechunk STAC/reader integration (`008`);
  - Domain-specific power-grid load/generation conversion models or trading strategies (Constitution Technology Constraints; such formulas can be expressed in user/Agent SQL cells in `005`+).
