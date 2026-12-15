# Feature 004 archive smoke evidence

Run date: 2026-12-11 UTC  
Host: Linux arm64 (`aarch64-unknown-linux-gnu`)  
Artifact: pinned Duckomo `v0.4.0`, verified against `artifacts/duckomo.lock.json`; data stored under an isolated temporary directory

## Local plan and coverage checks

- `omo-archive plan` for `temperature_2m`, bbox `30.0..30.5, 120.0..120.5`, `2021-12-20T00:00:00Z..2022-01-10T23:00:00Z` returned 528 logical hourly slots, 9 cells, 4,752 estimated rows, and exactly two segments: `year_2021.om` through `2021-12-31T23:00:00Z`, followed by `chunk_904.om` from `2022-01-01T00:00:00Z`.
- The same small-bbox archive materialization completed and published 4,752 rows. It reported two completed object reads, 58,514 bytes at the Duckomo file interface, and `transport_bytes: null`.
- Independent Parquet inspection with PyArrow found 4,752 unique `(variable, lat, lon, valid_time)` keys; 9 grid cells each had 528 observations. Every pre-cutover row named `year_2021.om`, and every post-cutover row named `chunk_904.om`.
- Two separate direct `read_om` query sets (year file and chunk_904) matched all 4,752 materialized Float32 values exactly.
- A second 48-hour materialization spanning `2022-01-12T00:00:00Z..2022-01-13T23:00:00Z` read both unpadded `chunk_904.om` and `chunk_905.om`, produced 432 rows for 9 cells, and matched all 432 values exactly against separate direct reads from each chunk.
- Offline `snapshot inspect`, `snapshot verify`, and a 10-row `snapshot query` succeeded. An identical offline materialization returned the same snapshot ID with `cache_hit: true`, `file_read_calls: 0`, and `remote_bytes: 0`.
- An uncached offline materialization failed with the explicit remote capability diagnostic. The 2020 SST plan failed with `CoverageUnavailable` and floor `2025-04-24T00:00:00Z`.

Snapshot: `snap-79ac257fc68ae473fc0489fb68f933b1a8dbd3c81fec34c79fe5d03662600894-daf9ebf4-57ab-4325-b4a0-fd02ffc7464c`  
Parquet SHA-256: `7b98ac7acd35249945f0d566e43aa3dfcd5808eae0af07b4c1b1340b6359fa4f`

## Additional locked V8 cross-checks (2026-12-12)

The expanded `scripts/ci-verify-era5.py` run completed on the same Linux arm64 host and pinned artifact:

- The 528-hour grid seam produced 4,752 rows for 9 cells across `year_2021.om` and `chunk_904.om`; an independent `read_om` query for each segment had zero `EXCEPT ALL` differences.
- A 48-hour chunk-only request produced 432 rows across unpadded `chunk_904.om` and `chunk_905.om`; direct-reader comparison had zero differences.
- The station seam produced 1,056 rows for two stations and 528 hourly slots per station across the same year/chunk objects. The independent `read_om_regions(method := 'nearest')` oracle had zero differences for station ID, time, value, nearest grid coordinates, distance and source object.
- The strict `read_om_series` probe read all 150 values from the retained `chunk_0000.om` fixture using its manifest-declared `[member,time,lat,lon]` axes and three-slot chunk length.
- DJF aggregation across five year/chunk objects returned 9 rows under the Jan/Feb-year convention (`2022-DJF`) and matched a direct hourly `read_om` reduction exactly. The paired wind request read four component objects, returned 36 hourly rows, and matched direct U/V reads combined into magnitude before aggregation.
- The 2020 SST rejection reported zero reading-stage events.

The station route correction converts canonical CSV stations into Duckomo region WKB values, projects the nested sampling fields, and loads the spatial capability only after a cache miss. This avoids passing the `read_csv_auto` table function as a scalar `read_om_regions` argument.

## Limits of this evidence

The live checks validate both archive seams, station and grid row continuity, exact direct-reader parity, seasonal cross-object reduction, paired-wind magnitude, local coverage rejection, snapshot verification, cache reuse, and offline failure behavior. The live 2000–2020 seasonal ERA5 materialization and its end-to-end V4 acceptance passed; hosted Linux x86_64, Linux arm64 and macOS arm64 CI also passed, with Intel Mac build-only success. The 21-year synthetic query-path diagnostic and expanded polygon oracle are recorded in [snapshot-offline](snapshot-offline.md) and [spatial-oracles](spatial-oracles.md). The successful live run also exposed that Duckomo `scan_id` is zero-based and can remain `0`; archive accounting uses the unique `legacy_v3.query_id` when available and rejects missing or repeated query identity.
