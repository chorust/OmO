# Phase 0 Research: Open-Meteo S3 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation

**Feature**: `004-era5-archive-cache-spatial`  
**Date**: 2026-12-06  
**Host**: `lizhan-spark` (`aarch64-unknown-linux-gnu`, Ubuntu 24.04, Rust `1.100.0`, DuckDB `v2.0.0` / `duckdb =1.20000.1`, pinned `duckomo v0.4.0`)

Phase 0 uses recorded Spark probes for the locked `github-release-unsigned` artifact, public Open-Meteo S3 and the R4 spatial path. Design choices below specify what implementation must validate. The narrow probes do not cover SC-001–SC-009 end to end.

---

## R-01: Thin `duckomo v0.4.0` Archive Adapter & `read_om_series` Padding Finding

### Observed Facts (2026-12-06, `lizhan-spark`, live `omo-worker` + `duckomo v0.4.0`)

1. **Mandatory `dimensions` argument for `copernicus_era5`**:
   - Calling `om_grid_info(url, domain := 'copernicus_era5')` or `read_om(url, domain := 'copernicus_era5')` without `dimensions` fails with:
     `Binder Error: read_om domain 'copernicus_era5' requires complete ordered lat/lon axes from coordinates metadata or dimensions`.
   - Passing `dimensions := map(['/'], [['lat','lon','time']])` succeeds on both `year_2021.om` (`shape: [721, 1440, 8760]`) and `chunk_904.om` (`shape: [721, 1440, 504]`), returning `grid_type = "regular_latlon"`, `nx = 1440`, `ny = 721`, `lat0 = -90`, `lon0 = -180`, `dlat = 0.25`, `dlon = 0.25`, `earth.radius_m = 6371229`.
2. **Critical `read_om_series` zero-padding behavior in `duckomo v0.4.0`**:
   - `duckdb_functions()` confirms `read_om_series` accepts `[col0, model, chunk_time_length, time_step, valid_times, start, end, dimensions, grid, spatial_axes, domain, strict, include_source, variable, axes]` and exposes **no** chunk-filename pattern argument.
   - Executing `read_om_series('https://openmeteo.s3.amazonaws.com/data/copernicus_era5/temperature_2m/', chunk_time_length := 504, time_step := INTERVAL '1 hour', domain := 'copernicus_era5', dimensions := map(['/'], [['lat','lon','time']]), start := TIMESTAMP '2021-12-31 22:00:00', "end" := TIMESTAMP '2021-12-31 23:00:00', strict := true)` failed with:
     `remote OM open failed for 'https://openmeteo.s3.amazonaws.com/data/copernicus_era5/temperature_2m/chunk_0904.om' [object_not_found] (HTTP 404)`.
   - With default `strict := false`, `read_om_series` silently ignored the 404 on `chunk_0904.om` and returned `0` rows (`bind_bytes = 0`).
   - Direct HTTP `HEAD` verified Open-Meteo S3 stores `chunk_904.om` (`200`, `240,258,072` bytes) and does **not** have `chunk_0904.om` (`404`). Once chunk indices reach 4 digits (`chunk_1000.om`, starting `2027-07-01T00:00:00Z`), `chunk_{:04}.om` and `chunk_{index}.om` coincide.
3. **Selective `read_om` and `read_om_regions` parity & bandwidth**:
   - Executing `read_om('.../year_2021.om', domain := 'copernicus_era5', dimensions := map(['/'], [['lat','lon','time']]), axes := {'time': {'axis': 'time', 'start': TIMESTAMP '2021-01-01 00:00:00', 'step': INTERVAL '1 hour'}})` with `WHERE lat >= 30.0 AND lat <= 30.25 AND lon >= 120.0 AND lon <= 120.25 AND valid_time >= TIMESTAMP '2021-12-31 22:00:00' AND valid_time <= TIMESTAMP '2021-12-31 23:00:00'` succeeded in `< 1 s` with `axis_restricted` selection (`exact_candidate_records = 8`, `ranges = 4`, `decoded_chunks = 4`, `data_bytes = 13,486`, `index_bytes = 327` out of a `4.24 GiB` file).
   - Executing the same slice against `chunk_904.om` (`axes.time.start = TIMESTAMP '2021-12-23 00:00:00'`) returned **bit-exact identical values** (`4.15, 3.8, 3.6, 4.1, 5.1, 4.0, 5.45, 5.3` across the 4 cells × 2 hours; `max |Δ| == 0.0`).
   - Executing `read_om_regions(..., method := 'nearest', region_crs := 'grid_lonlat', out_of_bounds := 'null', include_source := true)` on `year_2021.om` succeeded cleanly (`hangzhou` → `(30.25, 120.25)`, `distance_m = 9605.757512116616`, values `5.45`, `5.3`).
   - `om_source.object_version` returned `NULL` (`version_strength: unverifiable`) on S3 `read_om` calls; `read_text()` MUST NOT be called on multi-GB `.om` binaries (unlike small forecast files), whereas `read_text()` on `static/meta.json` (~440 bytes) safely returns `data_end_time` and `last_run_modification_time`.

### Decision

Isolate all `duckomo v0.4.0` archive SQL generation inside a single internal trait/module boundary: `omo_engine::archive::adapter::ArchiveSqlAdapter` (implemented by `DuckomoV04Adapter`, satisfying `FR-024`):
- **Pre-cutover (`< cutover_utc`)**: route each required `year_{YYYY}.om` via `read_om` (regional grid) or `read_om_regions(method := 'nearest')` (stations) with `dimensions := map(['/'], [['lat','lon','time']])` and exact UTC `axes` (`YYYY-01-01 00:00:00`, `INTERVAL '<step> seconds'`).
- **Post-cutover (`>= cutover_utc`)**:
  - When `chunk_index_pad == 4` (e.g., local 4-digit test fixtures) **or** every planned chunk index is `>= 1000` (4-digit `chunk_1000.om`+ on S3), delegate directly to `duckomo v0.4.0`'s `read_om_series(..., strict := true, chunk_time_length := ..., time_step := ..., domain := ..., dimensions := ..., start := ..., "end" := ...)`.
  - When `chunk_index_pad == 0` and a chunk index is `< 1000` (Open-Meteo S3 `chunk_904.om`..`chunk_999.om`), route that chunk through the same `read_om` / `read_om_regions` SQL with exact chunk origin `TIMESTAMP` (`chunk_index * chunk_time_length * step_s`), still using pinned `duckomo v0.4.0` (Constitution Principles III & VII). Nearest-station extraction uses `read_om_regions` for all object names. The 528-hour seam case ends inside `chunk_904.om`; `chunk_905.om` starts at 2022-01-13T00:00:00Z.
- **Cutover deduplication (`FR-004`, `SC-001`)**: Planner strictly clamps each object segment's `[seg_start, seg_end]` so `year_YYYY.om` never emits `>= cutover_utc` and `chunk_N.om` never emits `< cutover_utc`.
- **Upstream `duckomo` request (`OQ-3`)**: Record unpadded `chunk_{index}.om` support (e.g., `chunk_name_pattern` or unpadded fallback) alongside hybrid `year_YYYY.om` + `chunk_N.om` routing for a future upstream `duckomo` release; never modify `~/repo/github/duckomo`.

### Alternatives Considered

- **Calling `read_om_series` unconditionally for `chunk_904..999.om`**: Rejected — empirically proven to fail with HTTP 404 (`chunk_0904.om`) under `strict := true` or silently return 0 rows under `strict := false`.
- **Modifying `duckomo` to add unpadded chunk filenames**: Rejected — forbidden by Constitution Principle VII (*Hands Off Neighbouring Repositories*) and `spec.md` out-of-scope boundary.
- **Writing an OM decoder or HTTP client in OmO**: Rejected — forbidden by Constitution Principle III, `spec.md` FR-003, and `scripts/check-boundaries.sh` (`ENGINE_FORBIDDEN_RE`).

---

## R-02: Verified S3 Layout & Backward-Compatible `omo-catalog/1` Extension

### Observed Facts (2026-12-06, HTTP `HEAD` & `static/meta.json` on `openmeteo.s3.amazonaws.com`)

| Domain | `static/meta.json` | Grid | Verified `year_YYYY.om` | Verified `chunk_N.om` | Cutover UTC |
|---|---|---|---|---|---|
| `copernicus_era5` (11 core vars) | `chunk_time_length: 504`, `temporal_resolution_seconds: 3600`, `BBOX[-90,-180,90,179.75]` | `0.25°`, `1440×721` | `year_1940.om`..`year_2021.om` (`200`), `year_2022.om` (`404`) | `chunk_904.om`..latest (`200`), `chunk_0904.om` (`404`) | `2022-01-01T00:00:00Z` |
| `copernicus_era5.sea_surface_temperature` | same | `0.25°`, `1440×721` | none (`year_2021.om` `404`) | `chunk_961.om` (`404`), `chunk_962.om` (`200`, starts `2025-04-24T00:00:00Z`) | `2025-04-24T00:00:00Z` |
| `copernicus_era5_land.temperature_2m` | `chunk_time_length: 504`, `3600s`, `BBOX[-90,-180,90,179.9]` | `0.1°`, `3600×1801` | `year_1950.om`..`year_2021.om` (`200`), `year_2022.om` (`404`) | `chunk_904.om`..latest (`200`) | `2022-01-01T00:00:00Z` |
| `copernicus_era5_ocean.wave_height` | `chunk_time_length: 504`, `3600s`, `BBOX[-90,-180,90,179.5]` | `0.5°`, `720×361` | `year_1950.om`..`year_2022.om` (`200`), `year_2023.om` (`404`) | `chunk_921.om`..latest (`200`, `chunk_904.om` `404`) | `2023-01-01T00:00:00Z` |

All 11 core `copernicus_era5` variables named in FR-001 (`temperature_2m`, `precipitation`, `shortwave_radiation`, `direct_radiation`, `cloud_cover`, `wind_u_component_100m`, `wind_v_component_100m`, `wind_u_component_10m`, `wind_v_component_10m`, `snowfall_water_equivalent`, `pressure_msl`) returned `HTTP 200` on `year_1940.om`.

### Decision

Extend `omo-catalog/1` **additively** (preserving 100% compatibility with M1/M2 `data_run` entries, existing tests, and `.omoproj` files):
- Allow `layout.kind = "archive_om"` alongside `"data_run"`.
- Keep `DataLayout.{latest, object, meta}` optional (`#[serde(default)]`) so `archive_om` entries omit forecast-run templates and instead carry `archive_layout: Option<ArchiveLayout>` (declaring `static_meta_path`, `dimensions`, `temporal_resolution_seconds`, `chunk_time_length`, optional `year_archive: { start_year, end_year, object }`, `chunk_archive: { cutover_utc, min_chunk_index, object, index_pad }`, `default_rollup_op: "mean" | "sum"`, and optional `static_elevation_path`).
- Extend `GridSpec` with optional regular-grid geometry (`nx`, `ny`, `lat0`, `lon0`, `dlat`, `dlon`) so dry-run planning computes exact regional cell counts offline in `< 1 ms` without remote `om_grid_info` calls.
- Make `cycles` and `default_window_h` validated only for `layout.kind == "data_run"`. Keep `ecmwf_ifs.temperature_2m` as the single `is_default: true` entry (`archive_om` entries have `is_default: false`).
- Support vector wind magnitude (`sqrt(u^2 + v^2)`) via a typed `ArchiveVariableSpec::VectorMagnitude { u_entry_id, v_entry_id, output_name }` in archive requests, reading paired `u`/`v` objects aligned on `(lat, lon, valid_time)` before temporal rollup.

### Alternatives Considered

- **Bumping catalog schema to `omo-catalog/2`**: Rejected — unnecessary churn across M1/M2 tests and `.omoproj` references when additive optional fields preserve full backward compatibility.
- **Hardcoding ERA5 variables in Rust instead of `catalog/products.json`**: Rejected — violates FR-001/FR-002 and blocks future catalog updates without recompiling.

---

## R-03: Temporal Rollup Pushdown, Dry-Run Planning & Hard `ReadBudget` Enforcement

### Findings

1. Multi-decade regional hourly ERA5 extracts would be huge in memory if unaggregated (e.g., China `145 × 249 = 36,105` cells × 70 years × 2,160 DJF hours ≈ `5.5 × 10^9` hourly values), whereas seasonal rollups collapse to `36,105 × 70 = 2.53 × 10^6` rows (~20 MiB Parquet!).
2. A single calendar month or meteorological season (`DJF`: Dec of year `Y-1` + Jan–Feb of year `Y`) can span object boundaries (`year_YYYY.om` → `year_{YYYY+1}.om`, `year_2021.om` → `chunk_904.om`, or 21-day `chunk_N.om` seams).
3. `duckomo_last_scan_metrics()` returns schema v4 JSON after each DuckDB query on a connection, reporting `reads.metadata.{bind_bytes,scan_bytes}`, `reads.value_totals.{index_bytes,data_bytes,index_requests,data_requests}`, and `remote_io.{physical_bytes,requests}`.

### Decision

1. **Per-object DuckDB SQL rollup + exact partial-aggregate merge**:
   - For `hourly`, each planned object writes directly into a local staging DuckDB table (or temp Parquet partition) filtered to its clamped `[seg_start, seg_end]`.
   - For `daily`, `monthly`, and `seasonal` (`DJF/MAM/JJA/SON` with explicit `djf_year_convention`: default `jan_feb_year` where Dec `Y-1` + Jan–Feb `Y` = season year `Y`, or `dec_year`), each object query pushes `GROUP BY (entity_or_grid, time_bucket)` into DuckDB to compute partial aggregates `(sum_val, valid_count, min_val, max_val)` in `DOUBLE` precision. After all objects complete, a single local DuckDB finalization query merges partial aggregates across object seams (`SUM(sum_val) / NULLIF(SUM(valid_count), 0)` for `mean`, `SUM(sum_val)` for `sum`, `MIN(min_val)`, `MAX(max_val)`, `SUM(valid_count) AS sample_count`), guaranteeing exactness across `year_YYYY.om` / `chunk_N.om` boundaries with tiny memory footprint.
   - For `VectorMagnitude`, each `(u_object, v_object)` pair is joined on `(lat, lon, valid_time)` (or `(station_id, valid_time)`) inside DuckDB as `sqrt(u.value * u.value + v.value * v.value)` **before** temporal aggregation (physically correct: mean wind speed ≠ speed of mean wind vector!).
2. **Pre-flight dry-run (`plan_archive_query`)**:
   - Compute target URIs, leap-year/chunk slot counts, normalized longitude spans, spatial counts and output rows. Report selected values × 4 as an uncompressed volume estimate. Actual I/O includes chunk amplification, bind reads and indexes.
   - Reject known coverage failures and over-budget object or row plans before OM reads. Dry run uses local inputs and reports a provisional coverage ceiling if the latest producer metadata is unavailable. SC-003 is the latency gate.
3. **Runtime budget watchdog and cancellation**
   - Execute serial bounded statements, one remote object per statement, staging both wind components locally before the join. Charge fresh query/scan IDs from `duckomo_last_scan_metrics()` on the same connection once. Use `remote_io.physical_bytes` for observed file-interface reads, including measured bind reads. Unknown or stale accounting stops the request before publication.
   - The locked source ref `1bc76c3a` records successful `FileSystem::Read` calls after interruption checks in `src/om/remote_file.cpp` and exposes completed scan history in `src/scan/read_om.cpp`. `src/include/duckomo/metrics.hpp` reports transport counters as incomplete. A scan can exceed the remaining budget before its metrics arrive, and retries or interrupted reads may be absent from accounting.
   - Upon a checkpoint crossing, report `BudgetExceeded`, stop scheduling additional remote statements and discard staged output. The deadline watchdog uses the existing interrupt, drain and kill path. A strict byte cap on actual transport requires additional transport capabilities.

### Alternatives Considered

- **Single giant `UNION ALL` SQL across 80 `year_YYYY.om` files**: Rejected — prevents per-object `duckomo_last_scan_metrics()` budget checks, prevents per-object progress reporting, and risks hitting DuckDB binder/memory limits on 80-way unions.
- **Aggregating hourly rows in Rust memory**: Rejected — OOMs on multi-decade regional extracts.

---

## R-04: Materialized Snapshot Store, Atomic Commit & Concurrency Control

### Findings

1. `open_bootstrapped` locks `SET allowed_directories = [data_dir, fixture_dir, ext_dir, db_dir, ...]`. Therefore, storing snapshots under `<data_dir>/snapshots/` and staged user inputs (polygons, aux tables) under `<data_dir>/inputs/` works seamlessly with zero weakening of DuckDB's filesystem sandbox.
2. `SupervisorCore::remove_result_if_owned` only reaps ephemeral files under `<data_dir>/results/`. Keeping durable snapshots under `<data_dir>/snapshots/` ensures stale-generation reaping and crash recovery NEVER delete committed snapshots.
3. Rust `1.100.0` stdlib provides `std::fs::File::lock()` (already used in `crates/omo-engine/src/bootstrap.rs:820`), so per-key concurrency serialization requires zero extra dependencies.
4. `omo_engine::export::commit_staged` already implements the exact M0/M1/M2 atomic commit protocol (`staging/.omo-owner` → `fsync` → optional `.omo-old` → `rename(data)` → `rename(sidecar)` + dir `fsync` → cleanup; EXDEV error without copy fallback).

### Decision

- **Store layout**:
  - `<data_dir>/snapshots/<snapshot_id>.parquet`
  - `<data_dir>/snapshots/<snapshot_id>.parquet.omo.json` (`schema: "omo-snapshot-sidecar/1"`)
  - `<data_dir>/snapshots/.locks/<canonical_request_hash>.lock` (exclusive OS advisory lock acquired before cache-check/staging/commit for that key, preventing concurrent duplicate races per Edge Case #7)
- **Canonical request hashing**: Serialize a versioned `CanonicalSnapshotKey` with sorted keys (`BTreeMap`) and `-0.0 → 0.0` float normalization (reusing `omo_project::map` canonicalization discipline), hash with SHA-256 to get the full request lookup key. Use a revision UUID in each published ID. A refresh publishes a separate immutable artifact and preserves prior IDs.
- **Shared recovery engine**: Extract `export_scan` recovery classification (`ExportVerdict::{Finished, Incomplete}`, `is_saved`, `scan_export_dir`) into UI-free `omo_protocol::export::recovery` (re-exported by `omo-app::host::export_scan` so zero UI code duplicates it) and register `"omo-snapshot-sidecar/1"` in `omo_protocol::export::is_supported_sidecar_schema`.
- **Cache hit verification**: A cache hit requires (a) valid `omo-snapshot-sidecar/1` sidecar, (b) matching `canonical_request_hash`, and (c) Parquet file streaming SHA-256 equal to `/data/sha256`. On `force_refresh: false`, hits return immediately with `cache_hit: true` and `0` remote calls.
- **Offline guarantee**: Typed projection/page queries (`snapshot_query`), metadata commands (`snapshot_list`, `snapshot_inspect`, `snapshot_verify`, `snapshot_export`, `snapshot_gc`), polygon aggregations (`spatial_aggregate`), and event composites (`event_composite`) operate strictly locally and succeed when `httpfs` is unavailable (`bwrap --unshare-net` / `no_network: true`). Uncached remote `archive_materialize` rejects immediately with `FailKind::Capability("remote data unavailable: ...")` before modifying any file.

---

## R-05: DuckDB `spatial` Polygon Aggregation & Multi-Event Consistency Oracle Spec

### Observed Facts (2026-12-06, `lizhan-spark`, DuckDB v2.0.0 `spatial` via R4)

- `open_bootstrapped` with `install_spatial_before_lock: true` followed by `conn.ensure_spatial()` succeeded (`spatial_preinstall: ok`, `spatial_after_lock: ok`).
- Verified all required `spatial` functions present: `st_read`, `st_covers`, `st_contains`, `st_intersects`, `st_centroid`, `st_pointonsurface`, `st_isvalid`, `st_makevalid`, `st_point`, `st_geomfromtext`, `st_geomfromgeojson`, `st_aswkb`, `st_distance`, `st_distance_spheroid`, `st_area_spheroid`, `st_xmin`, `st_xmax`, `st_ymin`, `st_ymax`.

### Decision

1. **Input staging (`<data_dir>/inputs/`)**:
   - Local polygon files (`.geojson`, `.json`, `.parquet`) and auxiliary tables (`.csv`, `.parquet`) are validated, SHA-256 fingerprinted in Rust, and content-addressed into `<data_dir>/inputs/boundaries/<sha256>.<ext>` and `<data_dir>/inputs/tables/<sha256>.<ext>`.
   - GeoJSON CRS inspection (in Rust JSON header check) and GeoParquet `geo` metadata check reject projected/non-WGS84 CRS (`EPSG:3857`, UTM, etc.) explicitly with `FailKind::InvalidGeometry`; geometry bounds MUST lie within `[-180.001, 180.001] × [-90.001, 90.001]`.
   - Invalid polygons (`NOT ST_IsValid(geom)`) follow explicit `invalid_geometry_policy`: `'make_valid'` (default: `ST_MakeValid(geom)` + record repaired `feature_id`s in sidecar `diagnostics`) or `'reject'` (`FailKind::InvalidGeometry`).
2. **Grid-to-polygon aggregation (`FR-017`, `SC-005`)**:
   - Precompute unique `(lat, lon)` grid points from the materialized gridded Parquet snapshot once (`DISTINCT lat, lon`) and compute `weight = cos(radians(lat))` (`DOUBLE`, clamped `>= 0.0`).
   - Primary assignment: `ST_Covers(poly.geom, ST_Point(grid.lon, grid.lat))` (`match_method = 'covers'`, `distance_m = 0.0`).
   - Small polygons (`0` covered grid points):
     - `'nearest_centroid'` (default): compute `c = ST_Centroid(poly.geom)` (`c_lat = ST_Y(c)`, `c_lon = ST_X(c)`), compute spherical Haversine distance (`R = 6,371,229 m`, matching `duckomo`'s `sphere_haversine_f64_v1`) to all distinct valid snapshot grid points, select the single minimum with deterministic tie-break `(distance_m ASC, lat ASC, lon ASC)`, and emit `match_method = 'nearest_centroid'`, `distance_m = <m>`.
     - `'strict_empty'`: emit `NULL` for all numeric aggregates, `cell_count = 0`, `match_method = 'strict_empty'`, `distance_m = NULL`.
   - Per `(feature_id, feature_name, time_bucket)` aggregate strictly over finite non-null grid values (`value IS NOT NULL AND NOT isnan(value)`), emitting `area_weighted_mean`, `unweighted_mean`, `sum`, `min`, `max`, `cell_count`, `match_method`, `distance_m`.
3. **Multi-event anomaly & sign-consistency (`FR-019`, `SC-006`)**:
   - Exact formulas (in `DOUBLE` precision) shared with the independent Python/NumPy test oracle:
     - **Baseline (`FixedPeriod { start_year, end_year }`)**: for each `(entity_key, slice_key)`, `μ = AVG(val)` and `σ = STDDEV_SAMP(val)` (`ddof = 1`, `NULL` if `n < 2`) over finite non-null rows with `year BETWEEN start_year AND end_year`.
     - **Baseline (`CenteredRollingWindow { half_window_years, exclude_event_year, min_baseline_years }`)**: for each `(entity_key, slice_key, event_year)`, baseline pool is finite non-null rows with `year BETWEEN event_year - half_window_years AND event_year + half_window_years` (and `year != event_year` if `exclude_event_year == true`). If baseline pool count `< min_baseline_years`, baseline `μ` and `σ` are `NULL`.
     - **Per-event anomaly**:
       - `anomaly = event_val - μ`
       - `z_score = CASE WHEN σ IS NOT NULL AND σ > 0.0 THEN anomaly / σ ELSE NULL END`
       - `rel_pct = CASE WHEN compute_rel_pct AND μ IS NOT NULL AND abs(μ) >= min_baseline_abs THEN (anomaly / μ) * 100.0 ELSE NULL END`
     - **Cross-event summary** per `(entity_key, slice_key)`:
       - `event_count` = total distinct target events in the event table (`N`);
       - `valid_count` = count of events with finite non-null `anomaly`;
       - `mean_anomaly = AVG(anomaly)`;
       - `std_anomaly = AVG(z_score)` (mean per-event standardized anomaly / z-score);
       - `rel_pct_change = AVG(rel_pct)` (when `compute_rel_pct == true`, else `NULL`);
       - `positive_count = COUNT(*) FILTER (WHERE anomaly > zero_epsilon)` (default `zero_epsilon = 0.0`);
       - `negative_count = COUNT(*) FILTER (WHERE anomaly < -zero_epsilon)`;
       - `zero_count = COUNT(*) FILTER (WHERE anomaly IS NOT NULL AND abs(anomaly) <= zero_epsilon)`;
       - `same_sign_count = GREATEST(positive_count, negative_count)`;
       - `dominant_sign = CASE WHEN valid_count = 0 OR positive_count = negative_count THEN 0 WHEN positive_count > negative_count THEN 1 ELSE -1 END`;
       - `consistency_ratio = CASE WHEN valid_count > 0 THEN same_sign_count::DOUBLE / valid_count::DOUBLE ELSE NULL END`;
       - `consistency_tier`: `'insufficient_data'` if `valid_count < min_valid_events`, else `'consistent'` if `consistency_ratio >= consistent_min_ratio` (and `same_sign_count >= consistent_min_count`), else `'leaning'` if `consistency_ratio >= leaning_min_ratio`, else `'inconsistent'`.
   - Zero new Rust dependencies required across the workspace!

---

## R-06: Headless CLI Surface & Workspace Crate Boundaries

### Decision

- Keep the exact 5-crate workspace (`omo-engine`, `omo-protocol`, `omo-worker`, `omo-project`, `omo-app`) with zero new workspace crates and zero new Cargo dependencies (`Cargo.lock` stays completely unchanged!).
- Expose all `004` operations via typed `omo-protocol` v1 worker messages handled in `omo-worker`, AND ship a dedicated UI-free headless CLI binary `omo-archive` (`crates/omo-worker/src/bin/omo-archive.rs`, reusing `clap.workspace = true`) that spawns and supervises `omo-worker` over framed stdio IPC (giving identical generation tracking, `Interrupt → Drain → Kill` cancellation, and stdout cleanliness for human operators, fault-injection scripts, CI smoke tests, and `005`'s future `omo-nb` / MCP bridge).
- Register the new request kinds in `omo-app::host::supervisor::is_tracked_request` so future `omo-app` panels (`005`/`006`) share the exact same supervision path with zero UI changes in `004`.
