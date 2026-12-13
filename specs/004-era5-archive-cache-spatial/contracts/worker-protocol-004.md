# Contract: Worker Protocol Extensions (004) & Headless CLI (`omo-archive`)

Extends [M0 worker protocol](../../001-m0-skeleton-engine/contracts/worker-protocol.md), [M1 worker protocol](../../002-m1-station-time-series/contracts/worker-protocol-m1.md), and [M2 worker protocol](../../003-m2-regional-tile-map/contracts/worker-protocol-m2.md).
`PROTOCOL_VERSION` stays `1`, framing remains `u32` little-endian length-prefixed UTF-8 JSON (`MAX_FRAME_LEN = 16 MiB`), stdout emits protocol frames only, logs go to stderr, and the single-active-request rule stays in force.

---

## 1. New Worker Request Kinds (`App / CLI → omo-worker`)

Register the request kinds below in worker dispatch and the headless supervisor. Keep existing desktop request tracking as-is until the desktop consumes 004 operations. IDs and catalog entries resolve through the host catalog and store. Caller input cannot override object URIs or pass SQL fragments.

| `kind` | Network? | Request `body` | Response `result` `body` |
|---|---|---|---|
| `archive_plan` | Optional (`probe_remote_meta`) | `{ catalog_entry_id, catalog_version, variable: ArchiveVariableSpec, spatial_scope, start_utc, end_utc, rollup, budget?, probe_remote_meta?: bool }` | `{ request_id, plan: ArchiveWindowPlan }` |
| `archive_materialize` | Remote on cache miss; Local on hit | `{ catalog_entry, catalog_version, variable: ArchiveVariableSpec, spatial_scope, start_utc, end_utc, rollup, budget?, force_refresh?: bool, fault_inject_commit_step?: "step1"\|"step2"\|"step3" }` | `{ request_id, snapshot: MaterializedSnapshotSummary, cache_hit: bool, scan_metrics }` |
| `snapshot_list` | Local only | `{ include_recovery?: bool, cursor?: String, limit?: u32 }` | `{ request_id, snapshots: Vec<MaterializedSnapshotSummary>, recovery: Vec<ExportRecoverySummary>, next_cursor?: String }` |
| `snapshot_inspect` | Local only | `{ snapshot_id }` | `{ request_id, sidecar: serde_json::Value, parquet_path }` |
| `snapshot_verify` | Local only | `{ snapshot_id?: String }` (`None` verifies all) | `{ request_id, results: Vec<SnapshotVerifyEntry>, all_ok: bool }` |
| `snapshot_export` | Local only | `{ snapshot_id, target, overwrite_confirmed: bool }` | `{ request_id, target, sidecar_path, data_sha256, bytes }` |
| `snapshot_gc` | Local only | `{ snapshot_ids?: Vec<String>, remove_incomplete?: bool, dry_run?: bool }` | `{ request_id, removed_snapshots: Vec<String>, removed_incomplete: Vec<String>, reclaimed_bytes: u64 }` |
| `snapshot_query` | Local only | `{ snapshot_id, columns?: Vec<String>, offset?: u64, limits: ResultLimits }` (default all columns, offset 0) | `{ request_id, result_ref, scan_metrics }` |
| `spatial_aggregate` | Local only (`ensure_spatial`) | `{ source_snapshot_id, boundary: PolygonBoundarySpec, small_polygon_policy, force_refresh?: bool }` | `{ request_id, snapshot: MaterializedSnapshotSummary, cache_hit: bool, diagnostics: Vec<String> }` |
| `aux_register` | Local only | `{ path: String }` | `{ request_id, table: AuxiliaryTableRef }` |
| `event_composite` | Local only | `{ spec: EventCompositeSpec }` | `{ request_id, snapshot: MaterializedSnapshotSummary, cache_hit: bool, diagnostics: Vec<String> }` |

---

## 2. Additive `FailKind` Variants (`omo-protocol::state`)

| `FailKind` | Meaning & Structured Diagnostics |
|---|---|
| `CoverageUnavailable(String)` | Requested time window falls outside declared/probed archive history (e.g., `sea_surface_temperature` before `2025-04-24T00:00:00Z`, date past `data_end_time`, or unexpected S3 HTTP 404). Message/detail includes variable, available window, and missing object URI(s). |
| `BudgetExceeded(String)` | Pre-flight or runtime enforcement detected an exceedance of `max_objects`, `max_remote_bytes`, `max_duration_s`, or `max_output_rows`. Message includes limit name, threshold, and observed metrics. |
| `InvalidGeometry(String)` | Polygon boundary file has non-WGS84 CRS, out-of-range coordinates, non-polygon geometry, duplicate/null `id_column`, or invalid ring under `invalid_geometry_policy = "reject"`. |
| `SnapshotNotFound(String)` | Requested `snapshot_id` does not exist in `<data_dir>/snapshots/`. |
| `SnapshotCorrupt(String)` | Committed sidecar exists but Parquet SHA-256 verification failed or sidecar JSON is unreadable. |

### Capability Degradation (`FR-023`)

- When `httpfs` is unavailable (`!conn.capabilities().remote`):
  - `archive_plan` with `probe_remote_meta: false`, `snapshot_*`, `spatial_aggregate`, `aux_register`, and `event_composite` MUST succeed cleanly.
  - `archive_materialize` on a verified local cache hit (`force_refresh: false`) MUST succeed cleanly with `cache_hit: true` and `0` network calls.
  - `archive_materialize` on a cache miss (or `force_refresh: true`) and `archive_plan` with `probe_remote_meta: true` MUST fail immediately with `FailKind::Capability("remote data unavailable: ...")`.

---

## 3. Progress & Cancellation Semantics (`FR-009`, `FR-010`)

- During `archive_materialize`, `omo-worker` emits `progress` frames across stages: `"planning"` → `"reading"` (carrying optional `detail`: `objects_completed`, `objects_total`, `remote_bytes`, `output_rows`) → `"writing"` → `"committing"`.
- Cancellation uses the existing 3-level protocol (`Interrupt` → `Drain (≤ 10 s)` → `Kill`):
  - `interrupt` triggers `SeriesCancel::cancel()` + `InterruptHandle::interrupt()` on all active DuckDB connections and aborts the object loop cleanly before staging/commit.
  - A deadline triggers the interrupt/drain/kill path. Completed remote scans are charged once by fresh query/scan ID. Crossing `max_remote_bytes` stops additional scans and publication and reports measured bytes, with a possible single in-flight scan overrun. Missing accounting fails closed. An output that exceeds its row cap is discarded. The supervisor reports the budget cause if escalation kills the worker before it can respond.
- `snapshot_query` pages rows in the snapshot kind’s canonical key order. Reject unknown columns and enforce `ResultLimits` on encoded output. See [snapshot store](snapshot-store.md).
- `fault_inject_commit_step` (`step1` | `step2` | `step3`) is gated behind an explicit test/harness option so `SC-007` commit-kill trials can terminate `omo-worker` at each `ExportStep` boundary deterministically without affecting production calls.

---

## 4. Headless CLI Binary: `omo-archive` (`crates/omo-worker/src/bin/omo-archive.rs`)

`omo-archive` is a UI-free CLI binary in `omo-worker` (zero UI crates, reuses `clap.workspace = true`). Every engine execution command spawns and supervises `omo-worker` over framed stdio IPC (so DuckDB never runs unsupervised, and all commands share the exact same worker code path as `005` `omo-nb` / MCP and future `omo-app` panels).

### Common Flags
- `--bootstrap <path>` (or `OMOBENCH_BOOTSTRAP_CONFIG` env var) — path to `BootstrapConfig` JSON
- `--catalog <path>` — path to a local catalog passed to the worker at launch (defaults to the shipped catalog). Request frames select entries by ID.
- `--worker-bin <path>` — path to `omo-worker` binary (defaults to sibling `omo-worker` executable)
- `--json` — emit machine-readable JSON output on stdout (default `true` for scripting/Agents; human summary with `--pretty`)

### Subcommands

```text
omo-archive plan \
  --entry <catalog_entry_id> [--v-entry <v_entry_id> --output-name <name>] \
  (--bbox <lat_min,lat_max,lon_min,lon_max> | --stations <csv_path> [--max-distance-m <m>]) \
  --start <rfc3339_utc> --end <rfc3339_utc> \
  [--rollup hourly|daily|monthly|seasonal] [--op mean|sum] [--seasons DJF,MAM] \
  [--max-objects N] [--max-remote-bytes B] [--max-duration-s S] [--max-output-rows R] \
  [--probe-remote-meta]

omo-archive materialize \
  <same query + budget flags except --probe-remote-meta> [--force-refresh]

omo-archive snapshot list [--include-recovery] [--cursor TOKEN] [--limit N]
omo-archive snapshot inspect <snapshot_id>
omo-archive snapshot verify [<snapshot_id>]
omo-archive snapshot export <snapshot_id> --target <abs_path> [--overwrite]
omo-archive snapshot gc [--id <snapshot_id>...] [--remove-incomplete] [--dry-run]
omo-archive snapshot query <snapshot_id> [--columns <col,...>] [--offset N] [--max-rows N]

omo-archive spatial aggregate \
  --snapshot <snapshot_id> --boundary <geojson_or_geoparquet> \
  --id-col <col> [--name-col <col>] \
  [--small-polygon nearest_centroid|strict_empty] \
  [--invalid-geom make_valid|reject] [--force-refresh]

omo-archive aux register --path <csv_or_parquet>

omo-archive stats composite \
  --snapshot <snapshot_id> --events <csv_or_parquet_or_aux_id> \
  --year-col <col> [--value-col <col>] [--slice-col <col>] [--slices DJF,...] \
  [--filter col=val ...] \
  (--baseline-fixed <start_year:end_year> | --baseline-rolling <half_window> [--include-event-year] [--min-baseline-years N]) \
  [--rel-pct --min-baseline-abs <val>] [--zero-epsilon <val>] \
  [--consistent-ratio 0.80] [--consistent-min-count N] [--leaning-ratio 0.65] [--min-valid-events N] [--force-refresh]
```

Exit codes: `0` on success, `1` on domain/validation/budget/coverage/capability failure (with structured JSON error on stdout/stderr), `2` on CLI argument error, `78` on worker bootstrap failure.
