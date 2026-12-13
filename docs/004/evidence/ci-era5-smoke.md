# Feature 004 V8 CI smoke evidence

Host: `lizhan-spark`, Linux arm64 (`aarch64`), Rust `1.100.0`. The script selects the locked `github-release-unsigned` Duckomo v0.4.0 artifact for `linux_arm64` (`8fc579a83eccd25729c7f345e70295e3b466d81a2aaeb34d3d2a59d277cb6c2e`).

Command:

```text
python3 scripts/ci-verify-era5.py --worker target/debug/omo-worker --timeout 900
```

Result: `passed`.

- Archive smoke seam `2021-12-31` through `2022-01-02`: 441 rows, two objects completed, 60,637 file-interface bytes; provenance lists `year_2021.om` and `chunk_904.om`.
- Full grid seam: 4,752 rows (9 cells × 528 hours) from `year_2021.om` and `chunk_904.om`, with zero direct `read_om` oracle differences. Chunk-only window: 432 rows across unpadded `chunk_904.om` and `chunk_905.om`, also with zero direct oracle differences.
- Station seam: 1,056 rows (2 stations × 528 hours) across the year/chunk boundary; direct `read_om_regions(method := 'nearest')` comparison had zero differences in station, time, value, grid coordinate, distance or object provenance. The strict padded-series fixture probe read 150 declared-axis values.
- DJF across five year/chunk segments returned 9 grid rows under `jan_feb_year` (`2022-DJF`) and matched the direct hourly reduction. Paired wind read four U/V component objects, returned 36 hourly values and matched the direct component magnitude oracle.
- SST request for 2020: rejected locally with `coverage_unavailable`, floor `2025-04-24T00:00:00Z`.
- Seasonal regional snapshot for 2018–2020: 325 rows.
- Offline reuse: `cache_hit=true`, `remote_bytes=0`, snapshot digest verification passed with `no_network=true`. Worker operations and the `omo-archive` CLI each exercised list, inspect, verify, query, export and dry-run GC. Query returned 325 rows; exports matched the sidecar Parquet digest, and the snapshot remained verifiable after GC previews.
- Budget preflight: the global plan returned all 130 segments over the 24-object budget; materialization and a 1-row output cap both rejected before entering `reading`. An offline request for optional metadata probing returned the typed capability failure.
- Polygon aggregation: 52 rows from the checked-in miniature GeoJSON fixture; inspection verified the parent snapshot and boundary digests in lineage. A projected-CRS GeoJSON request was rejected before publication; no snapshot was emitted.
- Auxiliary registration staged the checked-in event CSV as 7 rows with SHA-256 `336d32440211899ca00d96e5ee288c863f6f8311cac5114d3b7f8e75c87600cf`.
- Event composite: 50 rows from the checked-in event CSV; inspection verified parent and auxiliary lineage.

The runner prints `skipped(network)` separately from `passed` and `failed`, uses a temporary data directory, verifies archive parent/boundary and composite parent/auxiliary lineage, and is wired into CI for Linux x86_64, Linux arm64, and macOS arm64. The GitHub-hosted matrix has not run from this workspace; hosted Linux x86_64 and macOS arm64 results remain pending. Linux arm64 passed on `lizhan-spark`, including after the in-flight deadline-interrupt fix. The bounded seam materialization reported 9,567 ms for 58,514 file-interface bytes over two objects in the latest candidate rerun using the same debug worker profile as CI. Intel Mac remains build-only.
