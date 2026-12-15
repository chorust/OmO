---
description: "Implementation tasks for the ERA5 archive adapter, materialized cache and spatial aggregation"
---

# Tasks: Open-Meteo S3 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation

**Input** — [plan](plan.md), [specification](spec.md), [research](research.md), [data model](data-model.md), [quickstart](quickstart.md), and [constitution v1.4.0](../../.specify/memory/constitution.md).

**Tests** — The specification requests seam, offline, oracle, fault and CI acceptance. Add the contract and integration tests at the start of each story and confirm they expose the missing behavior before implementing it. Live checks use the pinned artifact on Spark and the specified CI hosts.

## Format and paths

- IDs are sequential. `[P]` tasks in the same listed group may run concurrently after the named predecessors finish. Story labels apply only to story phases.
- Paths in task lines are repository-relative. New modules, tests and scripts have their intended final paths.
- Keep the existing five crates, NSH `=0.7.2`, DuckDB `=1.20000.1`, duckomo `v0.4.0`, and worker protocol v1. Use `--locked`. Keep DuckDB out of the desktop release and QuickJS deferred. Engine work runs in the supervised worker. Neighboring repositories are read-only.

## Phase 1 — Setup

**Purpose** — Record the locked starting point and make checks reproducible.

- [X] T001 Record the exact revision, Rust `1.100.0`, locked build and test baseline, both boundary checks, and any pre-existing failures in `docs/004/evidence/baseline.md` using `rust-toolchain.toml`, `Cargo.lock` and `scripts/check-boundaries.sh`.
- [X] T002 Document the explicit artifact channel and digest from `artifacts/duckomo.lock.json`, online and `no_network` bootstrap inputs, R4 spatial provisioning, and the retained OM and confirmed-station fixtures from `fixtures/PROVENANCE.md` in `docs/004/evidence/environment.md`. Use temporary data directories for the archive probes.

## Phase 2 — Foundation

**Purpose** — Provide shared schemas, immutable publication and headless process supervision for the story increments.

- [X] T003 [P] Define typed archive requests, variable and spatial scopes, UTC rollups, `ReadBudget` defaults (24 objects, 512 MiB observed reads, 300 s, 5 million output rows), plan segments and plan diagnostics in `crates/omo-protocol/src/archive.rs` following `specs/004-era5-archive-cache-spatial/data-model.md`.
- [X] T004 [P] Define snapshot kinds, full canonical lookup hash, revision ID and typed lineage, summaries, sidecar and snapshot messages in `crates/omo-protocol/src/snapshot.rs` following `specs/004-era5-archive-cache-spatial/contracts/snapshot-store.md` and `specs/004-era5-archive-cache-spatial/contracts/worker-protocol-004.md`.
- [X] T005 [P] Add the five domain failure variants in `crates/omo-protocol/src/state.rs`. Preserve existing serialized variants and use the existing capability error for disabled remote or spatial support.
- [X] T006 [P] Extract `is_saved`, `scan_export_dir` and recovery result types to `crates/omo-protocol/src/export/recovery.rs`, register `omo-snapshot-sidecar/1` in `crates/omo-protocol/src/export.rs`, and re-export the existing API from `crates/omo-app/src/host/export_scan.rs`. Keep the M0–M2 ownership and cleanup behavior covered by `crates/omo-app/tests/export_scan.rs`.
- [X] T007 Register `archive` and `snapshot` in `crates/omo-protocol/src/lib.rs` after T003–T004. Keep existing envelopes, generation fields and the 16 MiB `crates/omo-protocol/src/frame.rs` limit.
- [X] T008 Implement the shared publication and reuse primitives in `crates/omo-engine/src/snapshot/mod.rs` and register the module in `crates/omo-engine/src/lib.rs`. Canonicalize keys, normalize finite floats, exclude budget and refresh controls, serialize by full request hash, select the highest committed revision, verify its Parquet digest, and reuse `crates/omo-engine/src/export.rs::commit_staged` with overwrite disabled. Preserve the prior revision during refresh and coordinate publication and parent reads with GC. Use the locked DuckDB `uuid()` on the verified connection for the UUID suffix so the format and dependency lock agree.
- [X] T009 Implement the headless worker client in `crates/omo-worker/src/bin/archive/client.rs` using `crates/omo-protocol/src/frame.rs` and `crates/omo-protocol/src/generation.rs`. Spawn the sibling worker, complete the existing handshake/bootstrap, match results to generation and request IDs, and supervise one active task through `Interrupt`, drain up to 10 s, and kill if needed. Preserve the original cancellation cause and keep child diagnostics off CLI stdout. Use `crates/omo-app/src/host/supervisor.rs` as the reference for lifecycle behavior.

**Checkpoint** — Recovery stays UI-free, verified snapshot publication is reusable, and downstream tasks have stable schemas and a supervised entry point.

## Phase 3 — User Story 1: Seamless ERA5 historical time-window queries (P1, MVP)

**Goal** — Materialize station and bbox queries through the year/chunk cutover and rolling chunks with continuous timestamps, physical rollups and source provenance.

**Independent test** — Run V1–V2 from [quickstart](quickstart.md). Require 528 unique hourly slots per point for the year/chunk seam, bit-exact direct-reader parity, a separate `chunk_904`/`chunk_905` case, and local SST coverage rejection before OM I/O.

### Tests

- [X] T010 [P] [US1] Add archive catalog contract tests in `crates/omo-protocol/tests/archive_catalog.rs` for all 14 initial entries, layout and time-grid validation, and unchanged `data_run` defaults and round trips.
- [X] T011 [P] [US1] Add archive plan and adapter tests in `crates/omo-engine/tests/archive_plan.rs` for unpadded and padded names, all reader routes, leap-year and partial-tail bounds, wrap and polar boxes, wind coverage intersection, and 2020 SST rejection. Reuse the retained padded object in `fixtures/reference/duckomo-regions-v0.4.0/series/value/chunk_0000.om` with its declared axes for the strict series probe.
- [X] T012 [P] [US1] Add the ignored live test in `crates/omo-engine/tests/archive_seam_live.rs` using pinned direct `read_om` queries as the value oracle. Cover both seams, the 528-hour grid/station counts, source URIs, chunk-only unpadded reads, DJF across an object seam, and wind magnitude before aggregation.
- [X] T013 [P] [US1] Add framed `archive_plan` and `archive_materialize` contract cases in `crates/omo-worker/tests/archive_handlers.rs` for typed results and failures, catalog ID resolution, rejection of caller-supplied URIs, and stdout framing.

### Implementation

- [X] T014 [US1] Implement the additive `archive_om` catalog types and validators in `crates/omo-protocol/src/series.rs` and `crates/omo-engine/src/catalog/mod.rs`. Keep forecast default selection and validation intact. Add all 14 ERA5, ERA5-Land and ERA5-Ocean entries to `catalog/products.json` with explicit dimensions, units, physical aggregation, coverage, and attribution. Keep archive entries out of the existing forecast selector in `crates/omo-app/src/host/series_host.rs`.
- [X] T015 [US1] Implement checked UTC slot, cutover, leap-year and longitude span arithmetic in `crates/omo-engine/src/archive/planner.rs`. Resolve catalog entries, read and verify the confirmed station set with the canonical reader in `crates/omo-engine/src/series/mod.rs`, and plan the intersection of valid paired-component coverage. Emit exact objects, logical slot counts, cell counts, estimated output rows and informational selected-value bytes. Gate object and row counts before OM access.
- [X] T016 [US1] Isolate all archive SQL in `crates/omo-engine/src/archive/adapter.rs`. Bind ordered dimensions and UTC origin for annual and direct chunk reads, use `read_om_regions(method := 'nearest')` for stations, and use strict `read_om_series` only for a grid segment whose key matches the pinned formatter. Clamp reads to planned slots, validate returned slot bounds, and map missing objects to coverage diagnostics.
- [X] T017 [US1] Implement bounded execution in `crates/omo-engine/src/archive/mod.rs` and register `archive` in `crates/omo-engine/src/lib.rs`. Run one remote object per statement on a verified connection. Charge `remote_io.physical_bytes` once per fresh query/scan ID across the entire request. Stop on excess observed bytes or missing accounting, check runtime rows, and interrupt at the deadline. Stage paired wind components locally, join at hourly resolution, then combine `sum`, count, min and max by day, month or season across object boundaries. Use null-aware reductions and the selected DJF year convention. Publish via T008 only after checks pass.
- [X] T018 [US1] Wire `archive_plan` and `archive_materialize` into `crates/omo-worker/src/main.rs` and `crates/omo-worker/src/server.rs`. Load the local catalog on worker launch, resolve the request entry IDs against it, return structured `CoverageUnavailable` or `BudgetExceeded`, and include sources, scan metrics and attribution in materialization provenance.
- [X] T019 [US1] Register `omo-archive` in `crates/omo-worker/Cargo.toml` and implement `plan` and `materialize` in `crates/omo-worker/src/bin/omo-archive.rs` using T009. Expose catalog, station or bbox, UTC, rollup, vector and budget options. Do local preflight by default and preserve cache-hit behavior on verified snapshots. Apply the supervisor deadline before publishing the MVP.
- [X] T020 [US1] Run T010–T013 and V1–V2 on the locked build. Record route selection, both seam results, SST failure and zero payload reads for the rejected request in `docs/004/evidence/archive-seams.md`.

**Checkpoint** — The supervised CLI can plan and materialize ERA5 data with enforced read controls and durable provenance.

## Phase 4 — User Story 2: Immutable local Parquet snapshots and offline reuse (P1)

**Goal** — Reuse, inspect, query, verify, export and prune frozen snapshots with deterministic recovery and no remote traffic on local paths.

**Independent test** — Seed a temporary store with a small deterministic Parquet result and sidecar. Run V4 and the store-specific V7 cases with remote capability disabled. Verify cache hit counters, digest integrity, immutable refresh, safe concurrent commit and the Spark regional p95 target.

### Tests

- [X] T021 [P] [US2] Add snapshot contract and lifecycle cases in `crates/omo-engine/tests/snapshot_store.rs` for canonical hash equivalence, matching/malformed sidecars, digest mismatch, concurrent identical requests, immutable refresh, interrupted stages, and lineage-aware GC. Seed small Parquet data through the publication primitive.
- [X] T022 [P] [US2] Add independent worker and CLI contract tests for six `snapshot_*` operations in `crates/omo-worker/tests/snapshot_handlers.rs`. Use seeded snapshots and `no_network: true`. Check typed pages, `ResultLimits`, atomic exports, cache hits and offline uncached materialization errors.

### Implementation

- [X] T023 [US2] Complete committed-sidecar pagination, inspect, verification of parent digests, atomic export, dry-run GC and ownership-checked recovery in `crates/omo-engine/src/snapshot/mod.rs`. Run startup recovery under request locks, skip active writers, keep incomplete stages out of catalog results, remove sidecars before GC data deletion and reject pruning parents retained by derivatives.
- [X] T024 [US2] Implement bounded `snapshot_query` in `crates/omo-engine/src/snapshot/query.rs` and register it in `crates/omo-engine/src/snapshot/mod.rs`. Resolve store IDs, verify under the request lock, validate selected columns, page by the documented kind-specific key and write Arrow IPC within `ResultLimits` using `crates/omo-engine/src/results.rs`.
- [X] T025 [US2] Wire `snapshot_list`, `snapshot_inspect`, `snapshot_verify`, `snapshot_export`, `snapshot_gc` and `snapshot_query` into `crates/omo-worker/src/main.rs`, `crates/omo-worker/src/server.rs` and `crates/omo-worker/src/bin/omo-archive.rs`. Keep snapshot reads local and check a verified materialization hit before requiring `httpfs`.
- [X] T026 [US2] Implement the V4 benchmark mode in `scripts/perf-004.py` and record Spark results in `docs/004/evidence/snapshot-offline.md`. Use the specified 2000–2020 regional seasonal fixture, 4,096-row page and at least 30 request-to-result timings in each network mode, including digest verification and Arrow write. Assert p95 below 200 ms and record network-isolation evidence, file size and cache state. The live 21-object materialization completed in 8,474.739 s (731,018,585 file-interface bytes; 51,765 rows; 699,108-byte Parquet, SHA-256 `48f7a104f5d9edd499df71164cf9348556129ae054ab70f0916325006c4afc72`). Thirty live queries per mode passed with p95 45.53 ms online and 41.99 ms `no_network`; full evidence and digest verification are in `docs/004/evidence/snapshot-offline.md` and `docs/004/evidence/perf-v4-21year-live.json`.

**Checkpoint** — A snapshot seeded locally can be managed and queried offline without rerunning discovery or a live archive scan.

## Phase 5 — User Story 3: Province and watershed aggregation and multi-event consistency (P2)

**Goal** — Produce offline polygon aggregates and grid or polygon composites as verified snapshots linked to their input data.

**Independent test** — Run V5–V6 against deterministic, locally seeded snapshots, boundary fixtures and event tables. Require exact integer counts, match methods and consistency tiers, and floating-point error at most `1e-5` against independent oracles.

### Tests

- [X] T027 [P] [US3] Add polygon contract tests in `crates/omo-engine/tests/spatial_aggregate.rs` with deterministic fixtures under `fixtures/era5/polygons/` for GeoJSON and GeoParquet, province and basin shapes, boundary points, valid multipolygons, centroid ties, empty cells, geometry repair and rejection, and projected CRS rejection.
- [X] T028 [P] [US3] Add composite contract tests in `crates/omo-engine/tests/event_composite.rs` and the deterministic event input `fixtures/era5/events.csv`. Cover both baselines and entity modes, event-year inclusion and exclusion, duplicate source keys, duplicate and missing events, zero variance, near-zero baselines, and classification thresholds.
- [X] T029 [P] [US3] Add framed contracts for `spatial_aggregate`, `aux_register` and `event_composite` in `crates/omo-worker/tests/spatial_handlers.rs`. Assert local capability and geometry failures, committed lineage, and offline success when `spatial` is already provisioned.

### Implementation

- [X] T030 [US3] Define `PolygonBoundarySpec`, `SmallPolygonPolicy`, `AuxiliaryTableRef`, `EventCompositeSpec`, selectors, baseline modes and consistency thresholds in `crates/omo-protocol/src/spatial.rs` and export the module in `crates/omo-protocol/src/lib.rs`.
- [X] T031 [US3] Implement content-addressed boundary and auxiliary staging in `crates/omo-engine/src/snapshot/inputs.rs` and register it in `crates/omo-engine/src/snapshot/mod.rs`. Atomically stage and hash bytes within allowed directories. Validate CSV/Parquet auxiliary types and return schema, row count and stable table reference.
- [X] T032 [US3] Implement R4 `ensure_spatial`, WGS 84 validation and repair diagnostics for GeoJSON and GeoParquet in `crates/omo-engine/src/spatial/mod.rs` and register the module in `crates/omo-engine/src/lib.rs`. Reject non-polygons and invalid IDs, revalidate repaired output, and persist boundary hash and repaired feature IDs.
- [X] T033 [P] [US3] Implement `ST_Covers` assignment, cosine latitude weights, deterministic Haversine nearest-centroid and strict-empty policies, and null-aware per-slice reductions in `crates/omo-engine/src/spatial/aggregate.rs` following `specs/004-era5-archive-cache-spatial/contracts/spatial-and-composite.md`. Publish `polygon_aggregate` with parent and boundary digests.
- [X] T034 [P] [US3] Implement local fixed and centered rolling baselines, declarative event selection, anomaly/z-score/guarded percentage and sign metrics in `crates/omo-engine/src/spatial/composite.rs` following `specs/004-era5-archive-cache-spatial/contracts/spatial-and-composite.md`. Publish `event_composite` with parent and auxiliary digests.
- [X] T035 [US3] Register both spatial operators in `crates/omo-engine/src/spatial/mod.rs` and connect all three local operations in `crates/omo-worker/src/server.rs`, `crates/omo-worker/src/main.rs` and `crates/omo-worker/src/bin/omo-archive.rs`. Wire the CLI flags and forward derived snapshots through the common store.
- [X] T036 [US3] Implement independent Shapely/NumPy checks in `scripts/verify-004-oracles.py`, record fixture provenance in `fixtures/PROVENANCE.md`, and capture V5–V6 oracle tolerances, exact count checks, and local isolation in `docs/004/evidence/spatial-oracles.md`.

**Checkpoint** — Both operators are testable with seeded store fixtures and a pre-provisioned offline worker.

## Phase 6 — User Story 4: Budget visibility, dry-run and fault-tolerant headless operation (P3)

**Goal** — Verify that analysts and agents can predict reads and observe, interrupt and recover budgeted work without exposing partial snapshots.

**Independent test** — Run V3 and V7. The 80-year global plan reports an over-budget verdict in under 500 ms with zero OM payload. Fault trials show structured causes, no further scan after byte-budget detection, zero partial or corrupt hits, and preserved earlier snapshot IDs.

### Tests

- [X] T037 [P] [US4] Add budget contract tests in `crates/omo-worker/tests/archive_budgets.rs` for the over-budget dry-run URI list, the materialize rejection, optional metadata-probe capability, cumulative bytes crossing on a later object or wind component, stale or missing accounting, progress details and structured output/deadline failures.
- [X] T038 [P] [US4] Add supervision tests in `crates/omo-worker/tests/archive_supervision.rs` for stale generation events, heartbeat or process failure, interrupt/drain/kill escalation, retaining the timeout cause on kill, and preserving committed artifacts beyond the generation-scoped results directory.

### Implementation

- [X] T039 [US4] Implement optional `static/meta.json` probing in `crates/omo-engine/src/archive/adapter.rs` and `crates/omo-engine/src/archive/planner.rs`. Use a bounded metadata path, report `data_end_time`, distinguish known coverage from provisional upper bounds, and keep default dry-run local. Add the flag and structured plan diagnostics in `crates/omo-worker/src/bin/omo-archive.rs` and `crates/omo-worker/src/main.rs`.
- [X] T040 [US4] Publish `planning`, `reading`, `writing` and `committing` progress in `crates/omo-worker/src/server.rs` and `crates/omo-engine/src/archive/mod.rs`. Report measured file-interface bytes and completed objects/output rows, mark transport totals unavailable, and recheck cancellation, deadline and accounting before entering the atomic commit path.
- [X] T041 [US4] Thread the gated test-only commit-step callbacks through `crates/omo-worker/src/main.rs` into `crates/omo-engine/src/snapshot/mod.rs`, using the three `ExportStep` values in `crates/omo-engine/src/export.rs`. Confirm production requests reject the injection field and refresh leaves the prior revision readable at each kill point.
- [X] T042 [US4] Extend `scripts/perf-004.py` with the V3 local dry-run benchmark and `scripts/fault-inject-004.py` with at least 10 trials per V7 fault class and commit step. Include concurrent duplicate requests, startup classification, retry, testing for no additional scan after crossing and checking cleanup or owned incomplete staging as appropriate. Record timings, outcomes and any single-scan overrun in `docs/004/evidence/budget-and-recovery.md`.

**Checkpoint** — The stated budget, progress and recovery guarantees are measured through the supervised path used by callers.

## Phase 7 — Polish and cross-cutting acceptance

- [X] T043 [P] Implement V8 smoke orchestration in `scripts/ci-verify-era5.py` for live seam, SST coverage, offline reuse and both spatial operators. Distinguish source outage from pass and failure. Run it on Linux x86_64, Linux arm64 and macOS arm64 in `.github/workflows/ci.yml`, keeping Intel Mac build-only and existing locked bootstrap gates. Hosted run [49090107247](https://github.com/chorust/OmO/actions/runs/49090107247) passed all four matrix legs on predecessor revision `5765629219c68cf84eb7a3953fe3a41a9523de8f`; run [49093333459](https://github.com/chorust/OmO/actions/runs/49093333459) passed all four matrix legs on `18e49705c05c7ca9dd070462829ae9fa244b5f69`; V8 passed on Linux x86_64, Linux arm64 and macOS arm64, and Intel Mac passed its build/tests-only leg.
- [X] T044 [P] Run the locked workspace suite and both `scripts/check-boundaries.sh` modes. Verify release linkage and unchanged engine and shell pins against `Cargo.lock` and `artifacts/duckomo.lock.json`. Record the results in `docs/004/evidence/boundaries.md`.
- [X] T045 Complete `docs/004/acceptance.md` after T043–T044. Link V1–V8 evidence and map `FR-001`–`FR-024` and `SC-001`–`SC-009` to results with host, revision and artifact digests. Record skipped, failed or unverified gates with reasons and keep outstanding acceptance visible. Hosted run `49090107247` passed on the predecessor; run `49093333459` passed for revision `18e49705c05c7ca9dd070462829ae9fa244b5f69`; final acceptance and V8 evidence are recorded in `docs/004/acceptance.md` and `docs/004/evidence/ci-era5-smoke.md`. The direct DuckDB join-predicate issue remains a documented dependency follow-up; the production path and exact debug integration pass.

## Dependencies and execution order

```mermaid
flowchart LR
    Setup --> Foundation
    Foundation --> US1[US1 P1: Archive]
    Foundation --> US2[US2 P1: Snapshots]
    Foundation --> US3[US3 P2: Spatial and composite]
    US1 --> US4[US4 P3: Budget and supervision]
    US2 --> US4
    US1 --> Polish
    US2 --> Polish
    US3 --> Polish
    US4 --> Polish
```

- Complete T001–T002 before the foundation. T003–T006 may run together. T007 requires the schemas, and T008 requires T006–T007. Complete T009 before wiring the CLI.
- US1 and US2 share the foundation and the same public entry points. Land tasks touching `crates/omo-worker/src/main.rs`, `crates/omo-worker/src/server.rs`, `crates/omo-worker/src/bin/omo-archive.rs` and the engine module registries in story order. US2 store work and acceptance can otherwise use a seeded artifact. Its **online-to-offline** materialization check uses the US1 entry point.
- US3 can develop against seeded snapshots after foundation. Run T033 and T034 after T032 creates the spatial parent module. Their integration and the headless CLI check use the same worker wiring as US1/US2. Run offline verification with pre-provisioned `spatial`.
- US4 qualification needs the US1 scan loop and US2 recovery path. US1 already enforces the safeguards needed to run remote reads. US4 adds optional metadata, progress and fault verification.
- For discrepancies in the design inputs, use ID-based host catalog resolution for both archive operations as specified by the worker contract. Use the contract's headless dispatch and preserve existing desktop request tracking. Use the locked DuckDB UUID function in T008 to retain the sidecar format and unchanged dependency graph.

## Parallel execution examples

| Story | Tasks that can run together | Join point |
|---|---|---|
| US1 | T010 catalog, T011 planner/adapter, T012 live oracle and T013 framed request tests each own separate files | T014–T019 implement the tested paths before T020 records results |
| US2 | T021 snapshot lifecycle tests and T022 snapshot worker/CLI tests use separate files and seeded stores | T023–T025 implement the store and endpoints before the T026 benchmark |
| US3 | T027 polygon, T028 composite and T029 framed tests use disjoint fixtures and files. After T030–T032, T033 and T034 own separate operators | T035 registers and exposes both operators, followed by the independent oracle in T036 |
| US4 | T037 budget contract cases and T038 process-supervision cases use separate harnesses | T039–T041 land before T042 runs the full fault and timing suite |

## Acceptance coverage

| Requirements | Validation | Implementation tasks |
|---|---|---|
| FR-001–FR-006, FR-024 | SC-001, SC-002, V1–V2 | T010–T020 |
| FR-007–FR-010 | SC-003, SC-007, V3 and V7 | T003, T009, T015–T019, T037–T042 |
| FR-011–FR-015 | SC-004, SC-007, V4 and V7 | T004, T006, T008, T021–T026, T041–T042 |
| FR-016–FR-020 | SC-005, SC-006, V5–V6 | T027–T036 |
| FR-021–FR-023 | SC-008, SC-009, V4 and V8 | T005, T007, T009, T018–T019, T025, T035, T043–T045 |

## Implementation strategy

1. **MVP** — Complete Setup, Foundation and US1. Demonstrate a supervised `plan` and `materialize` with the grid and station seam oracle and local SST rejection. Publication, preflight, scan accounting and deadline escalation are part of this increment.
2. **Offline workflow** — Complete US2 and demonstrate verified local reuse and a fresh publication with the earlier revision intact.
3. **Research workflow** — Complete US3 and demonstrate reproducible polygon aggregation and event composites from local fixtures. Complete US4 and the final phase to qualify the combined workflow on Spark and the CI matrix.
