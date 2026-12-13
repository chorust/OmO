# Contract: Spatial Polygon Aggregation & Multi-Event Consistency Statistics

Specifies the exact local DuckDB `spatial` and statistical semantics for `FR-016`..`FR-020`, `SC-005`, and `SC-006`. Both operators execute **100% locally** over committed materialized Parquet snapshots (`0` remote HTTP calls) and persist their outputs as provenance-backed `MaterializedSnapshot`s.

---

## 1. Vector Polygon Ingestion & Validation (`FR-016`)

1. **Extension gate**: Calls `conn.ensure_spatial()` (R4 post-lock load). If unavailable, fails with `FailKind::Capability("capability `spatial` is unavailable")`.
2. **Staging & fingerprinting**:
   - Accepts absolute paths ending in `.geojson`, `.json`, or `.parquet` (GeoParquet).
   - Computes SHA-256 of raw input bytes in Rust and stages atomically to `<data_dir>/inputs/boundaries/<sha256>.<ext>` (deduplicated).
3. **CRS & Bounds validation**:
   - **GeoJSON**: inspects top-level `"crs"` member if present; rejects non-WGS84 projected CRS (`EPSG:3857`, UTM, etc.) with `FailKind::InvalidGeometry`. (RFC 7946 GeoJSON omits `"crs"` and is WGS 84 by definition.)
   - **GeoParquet**: inspects Parquet `"geo"` key-value metadata if present; rejects non-geographic CRS with `FailKind::InvalidGeometry`.
   - **Coordinate range**: verifies every feature satisfies `ST_XMin(geom) >= -180.001 AND ST_XMax(geom) <= 180.001 AND ST_YMin(geom) >= -90.001 AND ST_YMax(geom) <= 90.001`; fails with `FailKind::InvalidGeometry` otherwise.
4. **Geometry type & validity**:
   - Every feature MUST be `POLYGON` or `MULTIPOLYGON` (non-empty); points/lines/empty geometries fail with `FailKind::InvalidGeometry`.
   - `id_column` MUST exist, be non-null for all features, and have zero duplicates across features.
   - If `NOT ST_IsValid(geom)`:
     - `invalid_geometry_policy == "reject"` → fail immediately with `FailKind::InvalidGeometry` listing offending feature IDs.
     - `invalid_geometry_policy == "make_valid"` (default) → apply `ST_MakeValid(geom)`, re-verify non-empty polygon geometry, and append `"repaired invalid polygon geometry for feature_id=<id>"` to `sidecar.diagnostics` and `lineage.boundary.repaired_features`.

---

## 2. Grid-to-Polygon Spatial Aggregation (`FR-017`, `SC-005`)

### Input
- Verified committed gridded snapshot (`archive_grid_hourly` or `archive_grid_rollup`) containing columns `(variable, lat, lon, <time_cols>, value)`.
- Validated `PolygonBoundarySpec`.
- `small_polygon_policy`: `"nearest_centroid"` (default) or `"strict_empty"`.

### Exact Mapping Algorithm (Matched by Python/NumPy Oracle)

1. **Distinct grid cell set**:
   - `G = SELECT DISTINCT lat::DOUBLE AS lat, lon::DOUBLE AS lon FROM read_parquet(<snapshot>)`
   - Cell area weight: `w(lat) = GREATEST(cos(radians(lat)), 0.0)`.
2. **Primary containment match**:
   - For each polygon `P` and cell `g ∈ G`: `g` belongs to `P` iff `ST_Covers(P.geom, ST_Point(g.lon, g.lat))` is true (`match_method = 'covers'`, `distance_m = 0.0`).
3. **Small-polygon handling (when `P` has 0 covered cells in `G`)**:
   - **`"nearest_centroid"`**:
     - Compute centroid `c = ST_Centroid(P.geom)` → `(c_lat = ST_Y(c), c_lon = ST_X(c))`.
     - Compute spherical Haversine distance on sphere `R = 6_371_229.0 m` (`2 * R * asin(sqrt(sin²(Δlat/2) + cos(lat1)*cos(lat2)*sin²(Δlon/2)))`) between `(c_lat, c_lon)` and every cell `g ∈ G`.
     - Pick the unique minimum cell with deterministic tie-breaking: `ORDER BY distance_m ASC, lat ASC, lon ASC LIMIT 1`.
     - Emit `match_method = 'nearest_centroid'`, `distance_m = <min_distance_m>`.
   - **`"strict_empty"`**:
     - Assign no grid cell; cross-join `P` with all distinct time slices in the snapshot and emit `NULL` for `area_weighted_mean`, `unweighted_mean`, `sum`, `min`, `max`, with `cell_count = 0`, `match_method = 'strict_empty'`, `distance_m = NULL`.
     - Polygons are **never** silently dropped and **never** zero-filled.
4. **Value aggregation per `(feature_id, feature_name, variable, time_bucket, year, season)`**:
   - Filter out non-finite / `NULL` grid values (`value IS NOT NULL AND NOT isnan(value) AND isfinite(value)`).
   - `area_weighted_mean = SUM(value * w(lat)) / NULLIF(SUM(w(lat)), 0.0)`
   - `unweighted_mean = AVG(value)`
   - `sum = SUM(value)`
   - `min = MIN(value)`
   - `max = MAX(value)`
   - `cell_count = COUNT(value)` (0 when all matched cells are NULL/NaN or `strict_empty`)
   - For `match_method == 'covers'`, `distance_m = 0.0` (or `NULL` if `strict_empty`).
5. **Deterministic ordering**: `ORDER BY feature_id ASC, time_bucket ASC`.
6. **Oracle tolerance (`SC-005`)**: `100%` exact `cell_count` and `match_method`; `max |Δ| ≤ 1e-5` on all floating-point columns (`area_weighted_mean`, `unweighted_mean`, `sum`, `min`, `max`, `distance_m`).

---

## 3. Auxiliary Event Table Registration (`FR-018`)

- Accepts absolute local `.csv` or `.parquet` file path.
- Validates readability via DuckDB (`read_csv_auto` / `read_parquet`), computes streaming SHA-256 in Rust, stages content-addressed copy into `<data_dir>/inputs/tables/<sha256>.<ext>`, and returns `AuxiliaryTableRef { table_id, staged_path, format, sha256, row_count, columns }`.

---

## 4. Multi-Event Anomaly & Sign-Consistency Operator (`FR-019`, `FR-020`, `SC-006`)

### Inputs
- Verified committed snapshot (`archive_grid_rollup` or `polygon_aggregate`) with a `year` (`INTEGER`) column, numeric `value_column`, optional `slice_column` (e.g., `season`), and entity key (`(lat, lon)` for grids or `(feature_id, feature_name)` for polygons).
- Auxiliary event table + declarative `EventTableSelector`:
  - `year_column` (castable to `INTEGER`), optional `slice_column`, optional declarative `filter: Vec<ColumnFilter>`.
  - Target event list is deduplicated on `(event_year, slice_key)` so duplicate rows in an auxiliary table cannot double-count an event; `event_count = N` is the exact distinct target event count per slice.

### Exact Statistical Formulas (Matched by Python/NumPy Oracle)

Calculations use finite `DOUBLE` values. `min_baseline_abs` must be finite and positive when relative change is enabled. The source must provide one value per entity, year and slice. Reject duplicate source keys before computing baselines.

1. **Baseline Climatology `(μ, σ, b_n)` for `(entity_key, slice_key, event_year)`**:
   - **`FixedPeriod { start_year, end_year }`**:
     - Baseline pool `B = { val(y) : start_year <= y <= end_year }`.
     - `b_n = |B|`, `μ = mean(B)` (if `b_n >= 1`, else `NULL`), `σ = stddev_samp(B)` (`ddof = 1`; if `b_n >= 2`, else `NULL`).
   - **`CenteredRollingWindow { half_window_years, exclude_event_year, min_baseline_years }`**:
     - Baseline pool `B(event_year) = { val(y) : event_year - half_window_years <= y <= event_year + half_window_years AND (NOT exclude_event_year OR y != event_year) }`.
     - If `|B| < min_baseline_years`: `μ = NULL`, `σ = NULL`.
     - Else: `μ = mean(B)`, `σ = stddev_samp(B)` (`ddof = 1`, `NULL` if `|B| < 2`).
     - Zero cross-horizon leakage: events never see future years beyond `event_year + half_window_years`, and `exclude_event_year = true` guarantees the event year never contaminates its own baseline.

2. **Per-Event Anomalies** for each target event `e ∈ E` (left-joined onto entity values so missing event years are tracked as `NULL`, never silently dropped from `event_count`):
   - `anomaly(e) = val(e) - μ(e)` (`NULL` if `val(e)` or `μ(e)` is `NULL`)
   - `z_score(e) = anomaly(e) / σ(e)` if `anomaly(e)` is non-null and `σ(e) > 0.0`, else `NULL`
   - `rel_pct(e) = (anomaly(e) / μ(e)) * 100.0` if `compute_rel_pct == true` and `anomaly(e)` is non-null and `abs(μ(e)) >= min_baseline_abs`, else `NULL`

3. **Multi-Event Composite & Sign-Consistency Output** per `(entity_key, slice_key)`:
   - `event_count`: `BIGINT` = `|E|` (total target events in slice)
   - `valid_count`: `BIGINT` = count of events with non-null `anomaly(e)`
   - `mean_anomaly`: `DOUBLE` = `AVG(anomaly(e))` over valid events
   - `std_anomaly`: `DOUBLE` = `AVG(z_score(e))` over events with non-null `z_score(e)`
   - `rel_pct_change`: `DOUBLE` = `AVG(rel_pct(e))` when `compute_rel_pct == true`, else `NULL`
   - `positive_count`: `BIGINT` = count of events where `anomaly(e) > zero_epsilon`
   - `negative_count`: `BIGINT` = count of events where `anomaly(e) < -zero_epsilon`
   - `zero_count`: `BIGINT` = count of events where `anomaly(e) IS NOT NULL AND abs(anomaly(e)) <= zero_epsilon`
   - `same_sign_count`: `BIGINT` = `GREATEST(positive_count, negative_count)`
   - `dominant_sign`: `INTEGER` = `1` if `positive_count > negative_count`, `-1` if `negative_count > positive_count`, `0` otherwise
   - `consistency_ratio`: `DOUBLE` = `same_sign_count::DOUBLE / valid_count::DOUBLE` if `valid_count > 0`, else `NULL`
   - `consistency_tier`: `VARCHAR`:
     - `'insufficient_data'` if `valid_count < consistency.min_valid_events`
     - else `'consistent'` if `consistency_ratio >= consistency.consistent_min_ratio` AND (`consistency.consistent_min_count` is `None` OR `same_sign_count >= consistent_min_count`)
     - else `'leaning'` if `consistency_ratio >= consistency.leaning_min_ratio`
     - else `'inconsistent'`

4. **Deterministic ordering**:
   - Grid mode: `ORDER BY slice_key ASC, lat ASC, lon ASC`.
   - Polygon mode: `ORDER BY slice_key ASC, feature_id ASC`.
5. **Oracle tolerance (`SC-006`)**: `100%` exact integer counts (`event_count`, `valid_count`, `positive_count`, `negative_count`, `zero_count`, `same_sign_count`, `dominant_sign`) and `consistency_tier`; `max |Δ| ≤ 1e-5` on `mean_anomaly`, `std_anomaly`, `rel_pct_change`, and `consistency_ratio`.
