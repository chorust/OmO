# Feature 004 acceptance status

This file records current evidence and keeps unverified acceptance gates visible. It is not a completion sign-off.

- Workspace base revision: `2fdacaeb5473fcfdfd76b1de92dbaf6bc2cf9e77` (current `HEAD`; Feature 004 changes remain in the shared worktree, and an isolated feature-only candidate passed the original-lock validation)
- Run host: `lizhan-spark`, Linux arm64 (`aarch64-unknown-linux-gnu`), Rust `1.100.0`
- Locked Duckomo artifact manifest SHA-256: `ae0ae48a4a1bee256e8a92b9eccd28601d3b47c92ba8c59d37094f3e2580dfb0`
- Evidence index: V1–V2 [archive seams](evidence/archive-seams.md), V3/V7 [budget and recovery](evidence/budget-and-recovery.md), V4 [snapshot/offline](evidence/snapshot-offline.md), V5–V6 [spatial oracles](evidence/spatial-oracles.md), V8 [CI smoke](evidence/ci-era5-smoke.md), and [locked boundaries](evidence/boundaries.md).

## Requirement map

| Requirement | Status | Evidence |
|---|---|---|
| FR-001 | Pass | `catalog/products.json`; catalog contract tests cover all 14 initial archive entries and unchanged forecast default. |
| FR-002 | Pass | Catalog validators enforce archive dimensions, time grids, coverage, units, aggregation semantics, and attribution. |
| FR-003 | Pass | `archive-seams.md` records annual/direct chunk/strict padded routes and exact direct-reader parity. |
| FR-004 | Pass | Grid and station seam oracles verify unique continuous timestamps and exact source split. |
| FR-005 | Pass | Planner/adapter tests cover station and bbox scopes, rollups, and paired-wind magnitude. |
| FR-006 | Pass | Live SST 2020 request returns `CoverageUnavailable` before the read stage. |
| FR-007 | Pass | Worker request schemas and budget contract tests cover all four explicit limits. |
| FR-008 | Pass | V3 global preflight reports exact 130-segment plan and rejects before payload reads. |
| FR-009 | Pass | Worker path, verified connection, scan accounting, progress, generation tests, and cooperative cancel evidence. |
| FR-010 | Pass | First/later object budget crossings, deadline, and fail-closed missing accounting tests; 10-trial V7 evidence. |
| FR-011 | Pass | Canonical immutable snapshot store and lifecycle tests. |
| FR-012 | Pass | Atomic publish/recovery tests, including all three commit fault points and SIGKILL restart trials. |
| FR-013 | Pass | Sidecar schema and live provenance checks cover source URIs, scan metrics, digest, schema, coverage, and attribution. |
| FR-014 | Pass | Live cache reuse and immutable refresh preserve prior snapshot IDs with zero remote reads. |
| FR-015 | Pass | Six worker/CLI snapshot operations, pagination, export digest, verify, and GC dry-run smoke. |
| FR-016 | Pass | GeoJSON/GeoParquet CRS, bounds, geometry, ID, repair and digest validation tests. |
| FR-017 | Pass | Polygon operator, exact counts/methods, independent 4-feature Shapely oracle, and offline zero-remote lineage. |
| FR-018 | Pass | Auxiliary table staging, schema, content hash, and registration tests. |
| FR-019 | Pass | Fixed/rolling composite oracles and integer/classification contract coverage. |
| FR-020 | Pass | Parent, boundary, and auxiliary lineage validated by integration and V8 checks. |
| FR-021 | Pass | Typed worker protocol and headless `omo-archive` routes cover all Feature 004 operations. |
| FR-022 | Pass | Locked workspace checks, release linkage exclusion, and both dependency boundary checks. |
| FR-023 | Pass | Offline local operations succeed; uncached offline archive request fails closed with capability error. |
| FR-024 | Pass | Annual archive route is isolated in the archive adapter module and does not alter catalog/protocol contracts. |

The V4/SC-004 live ERA5 2000–2020 materialization and end-to-end performance gate passed. Hosted run [49090107247](https://github.com/chorust/OmO/actions/runs/49090107247) passed all four matrix legs on predecessor revision `5765629219c68cf84eb7a3953fe3a41a9523de8f`; this follow-up adds cleanup handling and explicit false-candidate coverage, so hosted revalidation remains pending.

| Requirement group | Current status | Evidence and remaining gate |
|---|---|---|
| FR-001–FR-006 / SC-001–SC-002 | Pass | Catalog and planner tests pass. Live seam materialization produced 528 unique hours for each of 9 grid cells and for each of 2 stations. The grid seam and the unpadded `chunk_904`→`chunk_905` window matched direct `read_om` values exactly; station results matched direct `read_om_regions` in values, nearest grid points, distance and provenance. DJF rollup across five objects matched direct hourly reduction, and paired wind matched direct U/V component magnitude before output. SST 2020 failed with `CoverageUnavailable` at `2025-04-24T00:00:00Z` and zero read-stage events. The retained padded OM fixture passed a strict 150-row series probe using its declared axes.
| FR-007–FR-010 / SC-003 | Pass | The release worker planned the 80-year global request in 40.42 ms with 0 OM reads and returned `max_objects` exceeded (130 planned vs 24 allowed); the offline smoke verifies all 130 planned segments and rejects materialization before reading. A 1-row output cap also rejects before reading, and offline metadata probing returns the expected capability failure. Ten live trials each passed for first-object byte crossing, calibrated second-object cumulative crossing, deadline enforcement, offline uncached rejection, startup recovery, SIGKILL during remote read, retry/cache reuse, concurrent duplicate requests, and each commit step. Every first-object crossing stopped before object two; the measured single-statement overrun was 15,596–19,842 bytes. Unit tests cover stale query IDs and missing byte accounting. The CLI supervision test retains the timeout cause through the 10-second drain and forced kill, and confirms committed artifacts survive. See [budget and recovery evidence](evidence/budget-and-recovery.md). |
| FR-011–FR-015 / SC-004 | Pass | Snapshot lifecycle tests and six live worker/CLI operations pass; exported bytes match sidecar digest, GC previews are read-only, cache hits make zero remote reads, and uncached offline materialization fails with the expected capability error. Repeating this exact 21-year request under `no_network: true` returned the same snapshot with zero remote bytes. The live 2000–2020 regional seasonal request completed 21/21 annual objects in 8,474.739 s: 731,018,585 file-interface bytes, 51,765 rows, 699,108-byte Parquet, independently verified SHA-256 `48f7a104f5d9edd499df71164cf9348556129ae054ab70f0916325006c4afc72`. The real snapshot passed 30 online and 30 `no_network` queries (p95 45.53/41.99 ms); each query verified the digest and wrote a 4,096-row Arrow page. The synthetic exact-shape diagnostic also passes (p95 46.00/45.56 ms). Earlier timed-out runs are historical and superseded. See [snapshot-offline evidence](evidence/snapshot-offline.md). |
| FR-016–FR-020 / SC-005–SC-006 | Pending hosted revalidation | Local debug and release integration covers GeoJSON/GeoParquet, province and basin shapes, boundary `ST_Covers`, centroid ties, strict-empty, invalid geometry repair/rejection, repaired-feature lineage, and local-only scans. The edge/fallback triangle test covers one boundary cell and two cells inside its bounding box but outside the polygon, then forces a repeat refresh on the same connection. Both independent Shapely/NumPy oracles pass the 2-row edge/fallback case and all 4 province/basin features with exact counts/match methods and `1e-5` floating tolerance. The full locked workspace suite passes with no spatial test skip. Hosted run `49090107247` passed its predecessor revision; revalidation of the additional scratch cleanup and false-candidate regression coverage is pending. Composite tests and independent fixed/rolling oracles pass with event years included/excluded and `1e-5` tolerance; see [spatial oracle evidence](evidence/spatial-oracles.md).
| FR-021–FR-024 / SC-008 | Pending hosted revalidation | Workspace tests, all-target check, worker fault-feature check, release app build, both boundary checks, app dependency-tree exclusion, and artifact lock integrity passed on Linux arm64. Hosted run `49090107247` passed on the predecessor revision; the new candidate's locked matrix is pending. |
| SC-007 | Pass | On `lizhan-spark`, the V7 runner passed 10 trials per class: offline uncached, startup recovery, first-object byte crossing with no follow-up scan, calibrated later-object cumulative crossing, deadline, cooperative cancellation during remote read, SIGKILL mid-read recovery, retry/cache reuse, concurrent duplicate requests, and all three gated commit steps. Each commit profile retained the prior snapshot. Cooperative cancellation returned typed `Cancelled(Interrupt)` and preserved the earlier revision in all trials. The CLI supervision test covers Interrupt, the full drain timeout, forced kill, timeout-cause retention and preservation of committed artifacts. Owned partial archive staging was removed on all 10 SIGKILL/retry trials. See [fault evidence](evidence/fault-inject-004.json) and [recovery notes](evidence/budget-and-recovery.md). |
| SC-009 | Pending hosted revalidation | `scripts/ci-verify-era5.py` passed locally on Linux arm64 and distinguishes `skipped(network)` from pass/failure. Hosted run [49090107247](https://github.com/chorust/OmO/actions/runs/49090107247) completed all V8 legs on predecessor revision `5765629`; the new candidate revision must rerun Linux x86_64, Linux arm64 and macOS arm64 smoke, with Intel macOS build-only. See [V8 smoke evidence](evidence/ci-era5-smoke.md).

## Current workspace checks

- `cargo +1.100.0 fmt --all -- --check`, Python `py_compile` for all Feature 004 scripts, and `cargo +1.100.0 test --workspace --locked` — passed on the final local tree; live-only archive tests are ignored by default.
- `cargo +1.100.0 test --release -p omo-engine --test spatial_aggregate --features test-support --locked -- --nocapture` — passed after extending the independent four-feature polygon fixture.
- `cargo +1.100.0 test --release -p omo-engine --test perf_004_fixture --features test-support --locked -- --ignored --nocapture` — passed; generated the synthetic 51,765-row V4 query-path artifact documented above.
- The independent Shapely/NumPy polygon oracle passed on both the 2-row edge/fallback case and the 4-feature province/basin case. The synthetic V4 benchmark passed 30 online and 30 `no_network` requests, p95 46.00/45.56 ms. The live V4 benchmark passed 30/30 in both modes, p95 45.53/41.99 ms, with digest verification and Arrow IPC writes.
- `cargo +1.100.0 check --workspace --all-targets --locked`, `cargo +1.100.0 test --workspace --locked`, `cargo +1.100.0 check -p omo-worker --features test-fault-injection --locked`, both release builds, both boundary checks, Rust formatting and Feature 004 script `py_compile` passed. The self-test detected all 21 forbidden boundary injections. App dependency-tree exclusion, artifact lock integrity, and `python3 scripts/ci-verify-map.py` passed in the recorded platform evidence. The exact debug and release edge/fallback integrations and both independent oracles pass with false bbox candidates and repeated same-key refresh. Hosted run `49090107247` passed the predecessor; revalidation of the latest follow-up is pending.

## Completion decision

Feature 004 is not fully accepted. Live grid/station and chunk seams, DJF rollup, paired-wind parity, SST preflight rejection, the full 2000–2020 seasonal ERA5 materialization and its dual-mode V4 p95 gate, spatial lineage, projected CRS rejection, both polygon oracles, and 10-trial V7 fault classes are evidenced. FR-001–FR-024 and SC-001–SC-009 have an explicit evidence index above. T026 and T044 are complete; T043 and T045 await hosted CI for the follow-up that adds scratch-table cleanup and bbox false-candidate coverage. The direct DuckDB C API `ST_Covers` join-predicate assertion remains a documented dependency follow-up; the production path avoids that plan shape and the exact debug integration passes.
