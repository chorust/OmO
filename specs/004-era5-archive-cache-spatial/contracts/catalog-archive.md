# Contract: Catalog `omo-catalog/1` Archive Layout Extension (`archive_om`)

Extends [M1 catalog contract](../../002-m1-station-time-series/contracts/catalog.md) and [M2 catalog contract](../../003-m2-regional-tile-map/contracts/catalog-m2.md) **additively** without changing `schema = "omo-catalog/1"`. All existing M1/M2 `data_run` entries, `.omoproj` references, and tests remain 100% compatible.

## Additive Schema Shape (`catalog/products.json`)

```json
{
  "schema": "omo-catalog/1",
  "version": "2026-12-06.1",
  "entries": [
    {
      "id": "ecmwf_ifs.temperature_2m",
      "is_default": true,
      "...": "unchanged M1/M2 data_run + spatial_layout entry"
    },
    {
      "id": "copernicus_era5.temperature_2m",
      "is_default": false,
      "product": {
        "provider": "ECMWF / Copernicus C3S",
        "model": "ERA5 Reanalysis",
        "open_meteo_domain": "copernicus_era5"
      },
      "variable": {
        "name": "temperature_2m",
        "unit": "°C",
        "label": "2 m air temperature (ERA5)"
      },
      "layout": {
        "kind": "archive_om",
        "base": "s3://openmeteo/data/copernicus_era5/"
      },
      "archive_layout": {
        "static_meta_path": "static/meta.json",
        "static_elevation_path": "static/HSURF.om",
        "dimensions": ["lat", "lon", "time"],
        "temporal_resolution_seconds": 3600,
        "chunk_time_length": 504,
        "default_rollup_op": "mean",
        "year_archive": {
          "start_year": 1940,
          "end_year": 2021,
          "object": "{variable}/year_{YYYY}.om"
        },
        "chunk_archive": {
          "cutover_utc": "2022-01-01T00:00:00Z",
          "min_chunk_index": 904,
          "object": "{variable}/chunk_{chunk_index}.om",
          "index_pad": 0
        }
      },
      "grid": {
        "kind": "regular_latlon",
        "duckomo_domain": "copernicus_era5",
        "points": 1038240,
        "nx": 1440,
        "ny": 721,
        "lat0": -90.0,
        "lon0": -180.0,
        "dlat": 0.25,
        "dlon": 0.25
      },
      "max_distance_m": 20000,
      "attribution": [
        "Weather data by Open-Meteo.com (CC BY 4.0, https://open-meteo.com/en/licence)",
        "Generated using Copernicus Climate Change Service information (ERA5 reanalysis). Neither the European Commission nor ECMWF is responsible for any use that may be made of the Copernicus information or data it contains.",
        "Modified: historical archive extraction, temporal aggregation, and spatial analysis by omobench"
      ]
    }
  ]
}
```

## Required Initial `archive_om` Entries (`FR-001`)

| Entry ID | Domain | Unit | `default_rollup_op` | `year_archive` | `chunk_archive` (`cutover_utc` / `min_chunk_index`) | Grid |
|---|---|---|---|---|---|---|
| `copernicus_era5.temperature_2m` | `copernicus_era5` | `°C` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.precipitation` | `copernicus_era5` | `mm` | `sum` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.shortwave_radiation` | `copernicus_era5` | `W/m²` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.direct_radiation` | `copernicus_era5` | `W/m²` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.cloud_cover` | `copernicus_era5` | `%` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.wind_u_component_100m` | `copernicus_era5` | `m/s` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.wind_v_component_100m` | `copernicus_era5` | `m/s` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.wind_u_component_10m` | `copernicus_era5` | `m/s` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.wind_v_component_10m` | `copernicus_era5` | `m/s` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.snowfall_water_equivalent` | `copernicus_era5` | `mm` | `sum` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.pressure_msl` | `copernicus_era5` | `hPa` | `mean` | `1940..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.25°` `1440×721` |
| `copernicus_era5.sea_surface_temperature` | `copernicus_era5` | `°C` | `mean` | **`null`** | **`2025-04-24T00:00:00Z` / `962`** | `0.25°` `1440×721` |
| `copernicus_era5_land.temperature_2m` | `copernicus_era5_land` | `°C` | `mean` | `1950..=2021` | `2022-01-01T00:00:00Z` / `904` | `0.1°` `3600×1801` |
| `copernicus_era5_ocean.wave_height` | `copernicus_era5_ocean` | `m` | `mean` | `1950..=2022` | `2023-01-01T00:00:00Z` / `921` | `0.5°` `720×361` |

## Validation Rules (`CatalogDocument::parse`)

1. `KNOWN_LAYOUTS` accepts `"data_run"` and `"archive_om"`.
2. Exactly one entry in the catalog MUST have `is_default == true`, and it remains a `"data_run"` entry (`ecmwf_ifs.temperature_2m`).
3. For `layout.kind == "data_run"`: existing M1/M2 validation (`cycles`, `default_window_h`, optional `spatial_layout`) applies unchanged.
4. For `layout.kind == "archive_om"`:
   - `archive_layout` MUST be `Some(...)` (otherwise `CatalogValidationError::InvalidArchiveLayout`).
   - `layout.base` MUST be a non-empty `s3://`, `https://`, or absolute local fixture path ending with `/`.
   - `temporal_resolution_seconds > 0` and `chunk_time_length > 0`.
   - `dimensions` MUST contain `"lat"`, `"lon"`, and `"time"` with no duplicates.
   - `chunk_archive.cutover_utc` MUST parse as strict RFC 3339 UTC (`...Z`), and `chunk_archive.object` MUST contain `{chunk_index}`.
   - If `year_archive` is `Some(ya)`: `ya.start_year <= ya.end_year`, `ya.object` MUST contain `{YYYY}`, and `cutover_utc` MUST be after the first annual slot and at most one step after the last annual slot. The first available chunk slot MUST be at or before the cutover, and the cutover MUST align to the shared time grid.
   - If `year_archive` is `None`: effective `available_start_utc = max(cutover_utc, min_chunk_index * chunk_time_length * temporal_resolution_seconds)`.
   - `grid` MUST declare `kind == "regular_latlon"` with valid `nx > 0`, `ny > 0`, finite `lat0/lon0`, `dlat > 0`, `dlon > 0`, and `nx * ny == points`.
   - `attribution` MUST be non-empty.

## Thin Adapter Routing Boundary (`FR-003`, `FR-024`, Research R-01)

All `duckomo v0.4.0` archive SQL generation lives exclusively inside `omo_engine::archive::adapter`:
- Pre-cutover (`< cutover_utc`): generates `read_om` (grid) or `read_om_regions(method := 'nearest')` (stations) against `year_{YYYY}.om` with `domain`, `dimensions := map(['/'], [<dims>])`, and `axes := {'time': {'axis': 'time', 'start': TIMESTAMP '<YYYY>-01-01 00:00:00', 'step': INTERVAL '<step> seconds'}}`.
- Post-cutover (`>= cutover_utc`):
  - Uses strict `read_om_series` for a bounded grid segment if the resolved filename matches its padding rule.
  - Uses `read_om` for nonmatching grid chunk names and `read_om_regions(method := 'nearest')` for all station chunks. Both bind the catalog dimensions and UTC chunk origin (`index × chunk_time_length × step_s`).
- `static/meta.json` is read via `read_text(<https_url>)` (~440 bytes); `read_text` is **never** called on `.om` payload objects.
