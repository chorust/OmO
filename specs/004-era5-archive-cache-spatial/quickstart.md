# Quickstart: Validating 004 ERA5 Archive Adapter, Materialized Cache & Spatial Aggregation

Run these validation scenarios after implementing `004`. The new binaries, fixtures and verification scripts named below are deliverables of implementation.

- [catalog `archive_om` extension](contracts/catalog-archive.md)
- [materialized snapshot store & `omo-snapshot-sidecar/1`](contracts/snapshot-store.md)
- [spatial polygon aggregation & multi-event statistics](contracts/spatial-and-composite.md)
- [worker protocol (004) & `omo-archive` CLI](contracts/worker-protocol-004.md)

All recorded evidence goes to `docs/004/evidence/` per Constitution Principle VI.

---

## Prerequisites

- Reference host `lizhan-spark` (`aarch64-unknown-linux-gnu`), Rust `1.100.0`, locked `duckomo v0.4.0` artifacts (`artifacts/duckomo.lock.json`), `BootstrapConfig` JSON (`install_spatial_before_lock: true`), and network access to `s3://openmeteo` (plus `bwrap --unshare-net` or `no_network: true` for offline tests).
- Baseline workspace & boundary checks (`SC-008`):
  ```bash
  cargo +1.100.0 build --workspace --locked
  cargo +1.100.0 test --workspace --locked
  scripts/check-boundaries.sh && scripts/check-boundaries.sh --self-test
  ```

---

## V1 — 2021/2022 Archive Seam Continuity & Bit-Exact Parity (`US1`; `SC-001`)

1. Materialize a live `copernicus_era5.temperature_2m` hourly slice across the 2021/2022 overlap seam (`2021-12-20T00:00:00Z` to `2022-01-10T23:00:00Z`) over a small regional bbox (`30.0..30.5`, `120.0..120.5`) and a test station CSV via `omo-archive materialize`:
   ```bash
   ./target/debug/omo-archive materialize \
     --bootstrap "$BOOTSTRAP_JSON" \
     --entry copernicus_era5.temperature_2m \
     --bbox 30.0,30.5,120.0,120.5 \
     --start 2021-12-20T00:00:00Z --end 2022-01-10T23:00:00Z \
     --rollup hourly
   ```
2. Run the parity verification test (`cargo +1.100.0 test -p omo-engine --test archive_seam_live -- --ignored --nocapture`):
   - **Expected**:
     - Exact hourly count: `22 × 24 = 528` timestamps per grid cell/station, `0` duplicate timestamps, `0` missing hours;
     - Timestamps `<= 2021-12-31T23:00:00Z` sourced exclusively from `year_2021.om`; timestamps `>= 2022-01-01T00:00:00Z` sourced exclusively from `chunk_904.om`; repeat across `2022-01-13T00:00:00Z` to verify `chunk_904.om` → `chunk_905.om`;
     - Bit-exact numerical parity (`max |Δ| == 0.0`) against independent direct `duckomo v0.4.0` single-file `read_om` queries.

---

## V2 — Coverage Validation on Partial History (`US1`; `SC-002`)

1. Run dry-run and materialization against `copernicus_era5.sea_surface_temperature` for `2020-01-01T00:00:00Z`..`2020-12-31T23:00:00Z`:
   ```bash
   ./target/debug/omo-archive plan \
     --bootstrap "$BOOTSTRAP_JSON" \
     --entry copernicus_era5.sea_surface_temperature \
     --bbox=-5.0,5.0,-170.0,-120.0 \
     --start 2020-01-01T00:00:00Z --end 2020-12-31T23:00:00Z
   ```
2. **Expected**:
   - Exits non-zero with structured `FailKind::CoverageUnavailable` reporting the actual coverage floor (`2025-04-24T00:00:00Z` / `chunk_962.om`);
   - `0` remote OM payload bytes transferred and `0` zero-filled or truncated rows emitted.

---

## V3 — Fast Dry-Run Planning & Pre-Flight Budget Rejection (`US4`; `SC-003`)

1. Run dry-run on an 80-year global hourly scan under default budgets (`max_objects: 24`):
   ```bash
   ./target/debug/omo-archive plan \
     --bootstrap "$BOOTSTRAP_JSON" \
     --entry copernicus_era5.temperature_2m \
     --bbox=-90.0,90.0,-180.0,179.75 \
     --start 1945-01-01T00:00:00Z --end 2024-12-31T23:00:00Z \
     --rollup hourly
   ```
2. **Expected**:
   - Completes in **< 500 ms** locally with **0 OM payload bytes read**;
   - Enumerates exact planned `year_YYYY.om` and `chunk_N.om` URIs, leap-year accurate slot count, and cell count;
   - Returns `budget_check = Exceeded` (and rejects `materialize` with `FailKind::BudgetExceeded` before starting any remote read).
3. Also verify antimeridian-wrapped bbox (e.g., `--bbox -5,5,170,-120`) splits into `[[170.0, 179.75], [-180.0, -120.0]]`.

---

## V4 — Content-Addressed Materialization, Cache Hit & Offline Isolation (`US2`; `SC-004`)

1. Materialize a seasonal ERA5 snapshot once (online) and record `snapshot_id`.
2. Repeat the identical `omo-archive materialize` command without `--force-refresh`:
   - **Expected**: returns immediately with `cache_hit: true`, `file_read_calls: 0`, `remote_bytes: 0`.
3. Verify offline operation under `bwrap --unshare-net` (or `no_network: true` bootstrap config):
   ```bash
   bwrap --unshare-net --bind / / ./target/debug/omo-archive snapshot query "$SNAP_ID" \
     --bootstrap "$OFFLINE_BOOTSTRAP_JSON"
   ```
   - **Expected**:
     - Local `snapshot query`, `snapshot list`, `snapshot inspect`, `snapshot verify`, and `snapshot export` succeed with **0 network requests**;
     - Regional seasonal `snapshot query` p95 latency **< 200 ms** (`scripts/perf-004.py`). On Spark, measure from request to result on an already bootstrapped worker, including integrity verification and Arrow IPC write. Use a seasonal East China `30..35°N, 115..122°E` fixture for `2000..2020`, `--max-rows 4096`, and at least 30 timed requests per network mode. Record file size, row count and whether the filesystem cache was warm;
     - Requesting an uncached remote `archive materialize` under offline mode fails cleanly with `FailKind::Capability("remote data unavailable: ...")` without corrupting any existing snapshot.

---

## V5 — Spatial Polygon Aggregation vs Python/NumPy Oracle (`US3`; `SC-005`)

1. Run the deterministic spatial aggregation test suite & oracle script:
   ```bash
   cargo +1.100.0 test -p omo-engine --test spatial_aggregate --locked
   python3 scripts/verify-004-oracles.py --spatial
   ```
2. **Expected**:
   - Covers both GeoJSON and GeoParquet fixtures (including multi-polygon, small sub-grid polygon under both `nearest_centroid` and `strict_empty`, invalid self-intersecting ring under `make_valid` vs `reject`, and projected non-WGS84 rejection);
   - Matches independent Python/Shapely/NumPy oracle with `100%` exact `cell_count` and `match_method`, and `max |Δ| ≤ 1e-5` across `area_weighted_mean`, `unweighted_mean`, `sum`, `min`, `max`, and `distance_m`;
   - Output persisted as a committed `polygon_aggregate` snapshot whose sidecar records parent snapshot SHA-256 and boundary file SHA-256.

---

## V6 — Multi-Event Anomaly & Sign-Consistency vs Python/NumPy Oracle (`US3`; `SC-006`)

1. Register a local auxiliary event-index table (e.g., synthetic/historical Niño 3.4 event-year CSV) via `omo-archive aux register` and run `omo-archive stats composite` in both `fixed_period` (e.g. `1991..=2020`) and `centered_rolling_window` (`±10` years, `exclude_event_year: true` and `false`) modes, with `compute_rel_pct: true` and explicit `min_baseline_abs`.
2. Run the automated oracle verification:
   ```bash
   cargo +1.100.0 test -p omo-engine --test event_composite --locked
   python3 scripts/verify-004-oracles.py --composite
   ```
3. **Expected**:
   - `100%` exact integer parity on `event_count`, `valid_count`, `positive_count`, `negative_count`, `zero_count`, `same_sign_count`, `dominant_sign`, and `consistency_tier`;
   - `max |Δ| ≤ 1e-5` on `mean_anomaly`, `std_anomaly`, `rel_pct_change`, and `consistency_ratio`;
   - Near-zero baseline cells emit `NULL` for `rel_pct_change` (zero `±Inf`/`NaN` artifacts);
   - Output persisted as a committed `event_composite` snapshot recording full lineage DAG (parent snapshot SHA-256 + auxiliary table SHA-256).

---

## V7 — Fault Injection, Concurrency & Commit-Kill Recovery (`US2`, `US4`; `SC-007`)

Run `python3 scripts/fault-inject-004.py --trials 10`:

- **10 trials** each of observed byte-budget exceedance and deadline abort. Include a two-object or two-component request where the later query crosses the cumulative threshold. Check `BudgetExceeded`, zero further remote scans after detection, zero published partial snapshots, and staging cleanup on cooperative cancellation. Record any single-scan byte overrun;
- **10 trials** mid-flight `Interrupt → Drain → Kill` cancel during remote ERA5 read → `Cancelled`, `0` corrupt commits;
- **10 trials** `SIGKILL` (`kill -9`) of `omo-worker` mid-materialization → clean restart, startup recovery classifies leftovers as `Incomplete`, retry succeeds;
- **10 trials** offline uncached remote materialization → `FailKind::Capability`, existing snapshots untouched;
- **10 trials** each commit-kill at `step1`, `step2`, `step3` → recovery scan reports `Incomplete` (`step1`/`step2`, never a cache hit) and `Finished` (`step3`, valid cache hit with leftovers removed). During refresh, verify the previous ID and its digest remain readable at all three kill points;
- **Concurrent duplicate materialization**: two parallel callers targeting the same canonical key serialize cleanly via `.locks/<hash>.lock` with zero corrupt commits.

---

## V8 — Cross-Platform CI Smoke (`SC-008`, `SC-009`)

1. Verify `scripts/check-boundaries.sh` and `scripts/check-boundaries.sh --self-test` pass with `0` UI crates in core crates, `0` DuckDB/QuickJS in `omo-app`, and `0` edits to neighbouring repos (`duckomo`, `Duckling`).
2. Run `python3 scripts/ci-verify-era5.py` locally on Spark (`linux_arm64`) and via `.github/workflows/ci.yml` on `linux_amd64`, `linux_arm64`, and `osx_arm64`:
   - Exercises live 2021/2022 seam `archive_plan` + `archive_materialize`, SST `CoverageUnavailable`, offline cache hit + `snapshot_query`, `spatial_aggregate`, and `event_composite` (reporting remote outages as `skipped(network)`, never as a false pass).
