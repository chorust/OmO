# Data Model: Open-Meteo S3 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation

**Feature**: `004-era5-archive-cache-spatial`  
**Date**: 2026-12-06  
**Sources**: [spec.md](spec.md), [research.md](research.md)

All entities below reside in UI-free core crates (`omo-protocol` for wire/schema/catalog/sidecar types; `omo-engine` for planner, store, spatial, and statistical execution).

---

## 1. Archive Catalog Extensions (`omo-protocol::series` / `omo-protocol::archive`)

### `ArchiveLayout` (optional field on `CatalogEntry` when `layout.kind == "archive_om"`)

| Field | Type | Constraints / Validation |
|---|---|---|
| `static_meta_path` | `String` | Relative path under `layout.base`, e.g. `"static/meta.json"`; non-empty, no `..` |
| `static_elevation_path` | `Option<String>` | Optional static elevation path, e.g. `"static/HSURF.om"` |
| `dimensions` | `Vec<String>` | Ordered array axes for `duckomo`, e.g. `["lat", "lon", "time"]`; must contain `"lat"`, `"lon"`, `"time"` |
| `temporal_resolution_seconds` | `u32` | Positive integer (`3600` for hourly ERA5) |
| `chunk_time_length` | `u32` | Positive integer (`504` = 21 days for ERA5) |
| `year_archive` | `Option<YearArchiveSpec>` | `None` for chunk-only variables such as `sea_surface_temperature` |
| `chunk_archive` | `ChunkArchiveSpec` | Required; defines rolling chunk cutover and URI template |
| `default_rollup_op` | `RollupOp` | `"mean"` (temperature, radiation rate, wind, pressure, cloud, SST) or `"sum"` (precipitation, snowfall) |

### `YearArchiveSpec`

| Field | Type | Constraints |
|---|---|---|
| `start_year` | `i32` | Inclusive first year (e.g. `1940` for `copernicus_era5`, `1950` for `copernicus_era5_land`/`_ocean`) |
| `end_year` | `i32` | Inclusive last year (`>= start_year`; e.g. `2021` for ERA5/Land, `2022` for Ocean) |
| `object` | `String` | Relative URI template containing `{variable}` and `{YYYY}`, e.g. `"{variable}/year_{YYYY}.om"` |

### `ChunkArchiveSpec`

| Field | Type | Constraints |
|---|---|---|
| `cutover_utc` | `String` | Canonical RFC 3339 UTC timestamp (`...Z`). Timestamps `< cutover_utc` come strictly from `year_archive`; timestamps `>= cutover_utc` come strictly from `chunk_archive`. |
| `min_chunk_index` | `u64` | First existing chunk index on S3 (`904` for ERA5/Land, `962` for SST, `921` for Ocean) |
| `object` | `String` | Relative URI template containing `{variable}` and `{chunk_index}`, e.g. `"{variable}/chunk_{chunk_index}.om"` |
| `index_pad` | `u8` | Minimum zero-pad width (`0` for Open-Meteo S3 unpadded `chunk_904.om`; `4` for padded fixtures `chunk_0000.om`) |

### `RegularGridParams` (optional on `GridSpec` when `grid.kind == "regular_latlon"`)

| Field | Type | Constraints |
|---|---|---|
| `nx` | `u32` | Longitude count (`1440` for ERA5, `3600` for Land, `720` for Ocean) |
| `ny` | `u32` | Latitude count (`721` for ERA5, `1801` for Land, `361` for Ocean) |
| `lat0` | `f64` | Southernmost latitude (`-90.0`) |
| `lon0` | `f64` | Westernmost longitude (`-180.0`) |
| `dlat` | `f64` | Positive latitude step (`0.25`, `0.1`, `0.5`) |
| `dlon` | `f64` | Positive longitude step (`0.25`, `0.1`, `0.5`) |

---

## 2. Archive Query Request, Plan & Budget (`omo-protocol::archive`)

### `ArchiveVariableSpec`

```text
ArchiveVariableSpec =
  | Single { entry_id: String }
  | VectorMagnitude { u_entry_id: String, v_entry_id: String, output_name: String }
```

- Both entries in `VectorMagnitude` MUST share identical `duckomo_domain`, grid parameters, `temporal_resolution_seconds`, and `cutover_utc`.

### `ArchiveSpatialScope`

```text
ArchiveSpatialScope =
  | Stations { stations_ref: String, stations_sha256: String, max_distance_m: u32 }
  | RegionalBbox { lat_min: f64, lat_max: f64, lon_min: f64, lon_max: f64 }
```

- `RegionalBbox` validation: finite coordinates, `-90.0 <= lat_min <= lat_max <= 90.0`. Longitudes are normalized onto `[-180.0, 180.0)`; if normalized `lon_min > lon_max`, planner splits into two canonical `LonSpan` intervals `[[lon_min, lon_grid_max], [-180.0, lon_max]]`.

### `TemporalRollup`

```text
TemporalRollup =
  | Hourly
  | Daily { op?: RollupOp }
  | Monthly { op?: RollupOp }
  | Seasonal {
      op?: RollupOp,
      seasons?: Vec<Season>,           // optional filter subset of [DJF, MAM, JJA, SON]
      djf_year_convention: DjfYearConvention  // default: JanFebYear (Dec Y-1 + Jan/Feb Y -> Y)
    }
```

- When `op` is omitted, defaults to the catalog entry's `default_rollup_op` (or `"mean"` for `VectorMagnitude`).

### `ReadBudget`

| Field | Type | Default | Semantics |
|---|---|---|---|
| `max_objects` | `u32` | `24` | Hard pre-flight cap on distinct planned `.om` objects |
| `max_remote_bytes` | `u64` | `536_870_912` (`512 MiB`) | Cumulative file-interface byte threshold checked after each measured remote scan |
| `max_duration_s` | `u64` | `300` | Hard runtime wall-clock deadline enforced by watchdog + `SeriesCancel` |
| `max_output_rows` | `u64` | `5_000_000` | Hard pre-flight and runtime output row cap |

### `ArchiveWindowPlan` (dry-run output of `plan_archive_query`)

| Field | Type | Description |
|---|---|---|
| `canonical_request_hash` | `String` | Deterministic 64-char hex SHA-256 of canonical request |
| `normalized_lon_spans` | `Vec<[f64; 2]>` | 1 or 2 canonical longitude intervals on `[-180, lon_max]` |
| `cutover_utc` | `String` | Effective year/chunk split timestamp |
| `available_start_utc` | `String` | Effective archive lower bound |
| `available_end_utc` | `Option<String>` | `data_end_time` from `static/meta.json` if probed, else `None` |
| `segments` | `Vec<PlannedObjectSegment>` | Ordered non-overlapping list of `year_YYYY.om` and `chunk_N.om` reads |
| `total_objects` | `u32` | Total distinct `.om` objects (doubled for `VectorMagnitude`) |
| `total_time_slots` | `u64` | Exact hourly slot count across the logical window, counted once for paired components and antimeridian spans |
| `spatial_cell_count` | `u64` | Exact regular grid cell count (bbox) or station count |
| `estimated_output_rows` | `u64` | Exact or upper-bound output row count after rollup |
| `estimated_selected_value_bytes` | `u64` | Uncompressed selected-value volume heuristic. It excludes chunk amplification and is informational |
| `budget_check` | `BudgetVerdict` | `Pass` or `Exceeded { limit, estimated, allowed, detail }` |
| `cache_candidate` | `Option<String>` | Latest committed sidecar candidate. Integrity is verified on actual lookup |

### `PlannedObjectSegment`

| Field | Type | Description |
|---|---|---|
| `kind` | `ArchiveObjectKind` | `Year { year: i32 }` or `Chunk { index: u64 }` |
| `adapter_route` | `AdapterRoute` | `ReadOm` / `ReadOmRegions` / `ReadOmSeries` (reflects R-01 padding rule) |
| `variable_name` | `String` | Catalog variable name |
| `object_url` | `String` | Canonical `s3://openmeteo/...` URL (translated to HTTPS at execution) |
| `object_origin_utc` | `String` | Exact UTC origin for slot index 0 (`YYYY-01-01T00:00:00Z` or `chunk_index * chunk_time_length * step_s`) |
| `object_slot_count` | `u32` | `8760`/`8784` for years, `<= chunk_time_length` for chunks |
| `clamped_start_utc` | `String` | Inclusive start UTC strictly within this segment's cutover side |
| `clamped_end_utc` | `String` | Inclusive end UTC strictly within this segment's cutover side |
| `selected_slots` | `u32` | Exact number of hourly slots requested from this object |

---

## 3. Materialized Snapshot Store & Provenance Lineage (`omo-protocol::snapshot`)

### Snapshot Kinds & Output Parquet Schemas

| `snapshot_kind` | Produced By | Output Parquet Columns |
|---|---|---|
| `archive_station_series` | `archive_materialize` (`Stations`, `Hourly`) | Canonical M1 `station_series`: `(station_id VARCHAR, variable VARCHAR, valid_time TIMESTAMP, value DOUBLE, grid_lat DOUBLE, grid_lon DOUBLE, distance_m DOUBLE, source_object VARCHAR, object_version VARCHAR)` |
| `archive_station_rollup` | `archive_materialize` (`Stations`, `Daily/Monthly/Seasonal`) | `(station_id VARCHAR, variable VARCHAR, time_bucket VARCHAR, year INTEGER, season VARCHAR, value DOUBLE, sample_count BIGINT, min_value DOUBLE, max_value DOUBLE, grid_lat DOUBLE, grid_lon DOUBLE, distance_m DOUBLE)` |
| `archive_grid_hourly` | `archive_materialize` (`RegionalBbox`, `Hourly`) | `(variable VARCHAR, lat DOUBLE, lon DOUBLE, valid_time TIMESTAMP, value DOUBLE, source_object VARCHAR)` |
| `archive_grid_rollup` | `archive_materialize` (`RegionalBbox`, `Daily/Monthly/Seasonal`) | `(variable VARCHAR, lat DOUBLE, lon DOUBLE, time_bucket VARCHAR, year INTEGER, season VARCHAR, value DOUBLE, sample_count BIGINT, min_value DOUBLE, max_value DOUBLE)` |
| `polygon_aggregate` | `spatial_aggregate` | `(feature_id VARCHAR, feature_name VARCHAR, variable VARCHAR, time_bucket VARCHAR, year INTEGER, season VARCHAR, area_weighted_mean DOUBLE, unweighted_mean DOUBLE, sum DOUBLE, min DOUBLE, max DOUBLE, cell_count BIGINT, match_method VARCHAR, distance_m DOUBLE)` |
| `event_composite` | `event_composite` | Grid mode: `(lat DOUBLE, lon DOUBLE, slice_key VARCHAR, ...)` / Polygon mode: `(feature_id VARCHAR, feature_name VARCHAR, slice_key VARCHAR, ...)` followed by `(event_count BIGINT, valid_count BIGINT, mean_anomaly DOUBLE, std_anomaly DOUBLE, rel_pct_change DOUBLE, positive_count BIGINT, negative_count BIGINT, zero_count BIGINT, same_sign_count BIGINT, dominant_sign INTEGER, consistency_ratio DOUBLE, consistency_tier VARCHAR)` |

### Snapshot Lifecycle State Machine

```text
[Absent]
   │ archive_materialize / spatial_aggregate / event_composite
   ▼
[Staging]   (.<snapshot_id>.parquet.omo-tmp-<id>/ + .omo-owner; per-key .locks/<hash>.lock held)
   │  ├── error / BudgetExceeded / Cancelled ──► [Absent] after staging cleanup
   │  ├── SIGKILL before commit ──► [Incomplete] (excluded from cache hits)
   │  └── fsync(data, sidecar) → rename(data) → rename(sidecar) + dir fsync
   ▼
[Committed] (<snapshot_id>.parquet + <snapshot_id>.parquet.omo.json with matching /data/sha256)
   │  ├── verify detects SHA-256 mismatch or corrupt JSON ──► [Corrupt] (rejected on cache lookup; reported by verify)
   │  ├── force_refresh: true ──► [Committed] plus a separate new [Staging] revision
   │  └── snapshot_gc (sidecar deleted first, then Parquet) ──► [Absent]
```

### Lineage DAG

Every derived `MaterializedSnapshot` sidecar (`omo-snapshot-sidecar/1`) carries an explicit `lineage` object:
- `parent_snapshots: Vec<{ snapshot_id, parquet_sha256, canonical_request_hash }>`
- `stations: Option<{ path, sha256, count }>`
- `boundary: Option<{ path, sha256, format, id_column, name_column?, feature_count, repaired_features: Vec<String> }>`
- `auxiliary_table: Option<{ path, sha256, format, row_count, columns: Vec<String> }>`

---

## 4. Spatial Polygon & Multi-Event Entities (`omo-protocol::spatial`)

### `PolygonBoundarySpec`

| Field | Type | Validation |
|---|---|---|
| `path` | `String` | Absolute path to `.geojson`, `.json`, or `.parquet` (GeoParquet); staged into `<data_dir>/inputs/boundaries/<sha256>.<ext>` |
| `id_column` | `String` | Required non-empty column name; every feature MUST have a non-null unique string/integer ID |
| `name_column` | `Option<String>` | Optional display name column (defaults to `id_column` if omitted) |
| `invalid_geometry_policy` | `InvalidGeometryPolicy` | `"make_valid"` (default; repairs self-intersections and records feature IDs in diagnostics) or `"reject"` |

### `SpatialAggregateRequest`

| Field | Type | Validation |
|---|---|---|
| `source_snapshot_id` | `String` | Must reference a verified committed `archive_grid_hourly` or `archive_grid_rollup` snapshot |
| `boundary` | `PolygonBoundarySpec` | Validated local WGS 84 polygon file |
| `small_polygon_policy` | `SmallPolygonPolicy` | `"nearest_centroid"` (default) or `"strict_empty"` |
| `force_refresh` | `bool` | Default `false` |

### `AuxiliaryTableRef`

| Field | Type | Description |
|---|---|---|
| `table_id` | `String` | `"aux-" + sha256[..16]` |
| `staged_path` | `String` | `<data_dir>/inputs/tables/<sha256>.<ext>` |
| `source_path` | `String` | Original absolute path |
| `format` | `AuxTableFormat` | `"csv"` or `"parquet"` |
| `sha256` | `String` | 64-char hex content hash |
| `row_count` | `u64` | Exact row count |
| `columns` | `Vec<{ name, data_type }>` | Verified DuckDB schema |

### `EventCompositeSpec`

| Field | Type | Validation / Semantics |
|---|---|---|
| `source_snapshot_id` | `String` | Verified committed gridded (`archive_grid_rollup`) or polygon (`polygon_aggregate`) snapshot |
| `value_column` | `String` | Numeric column to analyze (default `"value"` for grids, `"area_weighted_mean"` for polygons) |
| `slice_column` | `Option<String>` | Optional season/month grouping column (e.g., `"season"`) |
| `slice_filter` | `Option<Vec<String>>` | Optional subset of slices (e.g., `["DJF"]`) |
| `event_table` | `EventTableSelector` | `{ path_or_table_id, year_column, slice_column?, filter?: Vec<ColumnFilter> }` |
| `baseline` | `BaselineMode` | `FixedPeriod { start_year, end_year }` or `CenteredRollingWindow { half_window_years, exclude_event_year, min_baseline_years }` |
| `compute_rel_pct` | `bool` | Default `false`; when `true`, requires `min_baseline_abs > 0.0` |
| `min_baseline_abs` | `Option<f64>` | Required positive finite floor when `compute_rel_pct == true` (prevents near-zero division blowup) |
| `zero_epsilon` | `f64` | Non-negative threshold (`>= 0.0`, default `0.0`); anomalies with `|a| <= zero_epsilon` count as `zero_count` |
| `consistency` | `ConsistencyThresholds` | `{ consistent_min_ratio: f64, leaning_min_ratio: f64, consistent_min_count?: u64, min_valid_events: u64 }` (`0.0 < leaning_min_ratio <= consistent_min_ratio <= 1.0`) |
| `force_refresh` | `bool` | Default `false` |

### `ColumnFilter` (declarative, injection-free event selection)

```text
ColumnFilter =
  | Eq { column: String, value: serde_json::Value }
  | In { column: String, values: Vec<serde_json::Value> }
  | Gte { column: String, value: f64 }
  | Lte { column: String, value: f64 }
```
