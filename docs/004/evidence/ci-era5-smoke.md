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

The runner prints `skipped(network)` separately from `passed` and `failed`, uses a temporary data directory, and verifies archive parent/boundary and composite parent/auxiliary lineage. Linux arm64 also passed locally on `lizhan-spark`, including after the in-flight deadline-interrupt fix. The bounded local seam materialization reported 9,567 ms for 58,514 file-interface bytes over two objects using the same debug worker profile as CI.

## Hosted workflow run — 2026-12-13

GitHub Actions [run 49078724404](https://github.com/chorust/OmO/actions/runs/49078724404) was triggered by `push` on candidate revision `c3fbdf311041bc74aa58e5ec34965dbdd6589785` (`feature/004-era5-archive-cache-spatial-ci`) and concluded `success`.

| Runner | V8 / build result | Job duration | Hosted seam |
|---|---|---:|---:|
| Linux x86_64 (`linux_amd64`) | V8 passed | 14m02s | 4,819 ms; 58,514 file-interface bytes |
| Linux arm64 (`linux_arm64`) | V8 passed | 27m53s | 7,593 ms; 62,760 file-interface bytes |
| macOS arm64 (`osx_arm64`) | V8 passed | 20m47s | 4,856 ms; 60,637 file-interface bytes |
| Intel Mac (`x86_64-apple-darwin`) | build-only passed | 22m56s | Smoke intentionally not run |

All three V8 JSON reports ended with `status: passed`; each reported 441 seam rows, zero grid/station/chunk/DJF/wind direct-reader mismatches, 325 seasonal rows, zero remote bytes on offline reuse, SST coverage rejection before remote reads, 52 spatial aggregate rows, 50 composite rows and valid lineage. M1 and M2 smoke steps also passed on all three smoke platforms. Intel Mac built and tested the workspace but remained build-only for Duckomo smoke, as configured. No hosted gate was skipped for source-network outage.

## Hosted workflow run — 2026-12-13 (final code candidate)

GitHub Actions [run 49093333459](https://github.com/chorust/OmO/actions/runs/49093333459) was triggered by `push` on candidate revision `18e49705c05c7ca9dd070462829ae9fa244b5f69` (`feature/004-era5-archive-cache-spatial-ci`) and concluded `success` across all four matrix jobs.

| Runner | Build and locked tests | V8 result | Locked Duckomo artifact SHA-256 | Seam rows / file-interface bytes / elapsed |
|---|---|---|---|---:|
| Linux x86_64 (`linux_amd64`) | passed | passed | `13c4a6bc3db26a6b846dc189174c617f810db280d5c4cac760bf80185a833ac9` | 441 / 60,637 / 7,253 ms |
| Linux arm64 (`linux_arm64`) | passed | passed | `8fc579a83eccd25729c7f345e70295e3b466d81a2aaeb34d3d2a59d277cb6c2e` | 441 / 51,319 / 5,912 ms |
| macOS arm64 (`osx_arm64`) | passed | passed | `2b5b275f31d9cccbd55fac9ffd384d96f033c36a3c25795fec89e6ffa286168c` | 441 / 58,101 / 4,837 ms |
| Intel Mac (`x86_64-apple-darwin`) | passed | intentionally skipped (build-only) | Not applicable; no artifact was fetched | — |

All three V8 reports ended with `status: passed`. Each verified 4,752 grid seam rows, 1,056 station seam rows with exact direct-reader parity, 432 unpadded chunk rows, DJF and paired-wind parity, 325 seasonal snapshot rows, offline cache reuse with zero remote bytes, 52 polygon aggregate rows with parent/boundary lineage, and 50 event composite rows with parent/auxiliary lineage. Each rejected the unsupported 2020 SST request before remote reads and rejected projected CRS aggregation before publishing a snapshot. The M1 series and M2 map smoke steps also passed on all three smoke platforms. Intel Mac passed its locked workspace tests and boundary checks; the bootstrap, M1, M2 and V8 steps were skipped by the configured build-only matrix leg. None of the V8 smoke legs reported `skipped(network)`.
