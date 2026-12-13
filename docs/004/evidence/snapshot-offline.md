# Feature 004 offline snapshot-query latency smoke

Host: `lizhan-spark`, Linux arm64, Rust `1.100.0`  
Mode: `no_network: true`, persistent release `omo-worker`, 30 requests; each request verifies the snapshot digest and writes Arrow IPC with a 4,096-row limit.

Test artifact is the live 9-cell, 528-hour seam snapshot documented in [archive-seams.md](archive-seams.md), containing 4,752 rows and 15,043 Parquet bytes. This is a query-path smoke measurement, not the specified 2000–2020 regional seasonal fixture.

- Release worker: 30/30 requests passed; p50 `40.81 ms`, p95 `46.10 ms`, max `46.18 ms`; all Arrow pages were 468,058 bytes.
- Debug worker: 30 requests measured p50 `212.83 ms`, p95 `233.40 ms`, max `234.78 ms`. The locked requirement uses a production worker; the debug timing is retained for comparison.
- Release results: [perf-004-smoke-release.json](perf-004-smoke-release.json)
- Debug results: [perf-004-smoke.json](perf-004-smoke.json)

## V4 dual-network-mode harness check

The revised benchmark script now runs 30 request-to-result queries in each of online and `no_network` bootstraps, verifies digests, writes Arrow IPC pages capped at 4,096 rows/16 MiB, records Parquet/page sizes, and advises `POSIX_FADV_DONTNEED` before the first query. On a one-month January 2000 East China seasonal snapshot (609 rows, 11,530 Parquet bytes), both modes passed the 200 ms p95 gate:

- Online: p95 `45.72 ms`, max `46.76 ms`, Arrow pages 53,330 bytes.
- `no_network`: p95 `42.54 ms`, max `46.05 ms`, Arrow pages 53,330 bytes.
- The first query after the eviction advisory took about `41 ms` in both modes; subsequent warm p95s were `45.72 ms` and `42.54 ms`.
- Full request results: [perf-v4-short-smoke.json](perf-v4-short-smoke.json). OS cache eviction is best-effort, so this is not a guaranteed cold-disk measurement.

## V4 21-year query-path diagnostic

A release worker ran the dual-mode harness against a deterministic **synthetic** snapshot with the exact requested East China grid extent (`30..35°N, 115..122°E`), 609 cells, 21 years, 85 season rows per cell (including the partial `2021-DJF` bucket created by the Jan/Feb-year convention at the 2000–2020 window edge), and 51,765 rows. The fixture was generated through `publish_snapshot` by `cargo +1.100.0 test --release -p omo-engine --test perf_004_fixture --features test-support --locked -- --ignored --nocapture`; the generator reads the Parquet back and asserts an exact 51,765-row count. It uses realistic nonconstant deterministic values and is marked synthetic in its sidecar; it is not ERA5 data. The Parquet file is 580,940 bytes with SHA-256 `669fbd46698387cdc06dc5bf52f5904f8a32c7c8d964cd50db6049ddbe1a5779`.

- Online: 30/30 request-to-result pages; p95 `46.00 ms`, max `46.41 ms`.
- `no_network`: 30/30 pages; p95 `45.56 ms`, max `45.93 ms`; the bootstrap is explicitly `no_network: true`.
- Each query verified the snapshot digest and wrote a 4,096-row Arrow IPC page of 438,266 bytes. Cache eviction remains advisory and best-effort.
- Full measurements: [perf-v4-21year-synthetic.json](perf-v4-21year-synthetic.json).

## V4 live 2000–2020 ERA5 acceptance

Host: `lizhan-spark`, Linux arm64, Rust `1.100.0`; workspace base `2fdacaeb5473fcfdfd76b1de92dbaf6bc2cf9e77`. The live request used the pinned Duckomo v0.4.0 `linux_arm64` artifact (SHA-256 `8fc579a83eccd25729c7f345e70295e3b466d81a2aaeb34d3d2a59d277cb6c2e`) and catalog version `2026-12-06.1`.

- Request: `copernicus_era5.temperature_2m`, bbox `30..35°N, 115..122°E`, `2000-01-01T00:00:00Z` through `2020-12-31T23:00:00Z`, seasonal mean with Jan/Feb-year DJF convention.
- Materialization completed all 21 annual objects in `8,474.739 s`. The sidecar records 8,474,663 ms of scan time, 731,018,585 file-interface bytes, 21 read calls, 51,765 rows and 699,108 Parquet bytes. Independent Parquet metadata reports 51,765 rows; the file SHA-256 matches the sidecar: `48f7a104f5d9edd499df71164cf9348556129ae054ab70f0916325006c4afc72`.
- Snapshot ID: `snap-8593c472811782558637b17331220cdf1d004bc01b9051b8c5c635f352bcf53e-9c6f1528-c8fc-4256-8501-9ad003b41f89`. The sidecar records all 21 annual source objects, the requested time coverage and the Jan/Feb-year rollup.
- A repeated `archive_materialize` under the same canonical request and `no_network: true` returned the same snapshot ID with `cache_hit: true`, `remote_bytes: 0` and `objects_completed: 0`.
- The release worker then passed 30/30 online and 30/30 `no_network` request-to-result queries. Online p95 was `45.53 ms`; `no_network` p95 was `41.99 ms`. Every query verified the snapshot digest and wrote a 4,096-row Arrow IPC page of 339,946 bytes. The offline bootstrap explicitly set `no_network: true`; the eviction advisory remains best-effort.
- Full results: [perf-v4-21year-live.json](perf-v4-21year-live.json). The independent synthetic row-shape diagnostic remains in [perf-v4-21year-synthetic.json](perf-v4-21year-synthetic.json).

This passes V4's live seasonal ERA5 materialization and end-to-end p95 gate. Earlier 300 s and 1,800 s attempts, plus the 300 s one-year attempt, are retained as historical diagnostics; they were superseded by this bounded 14,400 s run.
