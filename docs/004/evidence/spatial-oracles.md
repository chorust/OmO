# Feature 004 spatial operator evidence

Host: `lizhan-spark`, Linux arm64, Rust `1.100.0`.

## Polygon release integration

`cargo +1.100.0 test --release -p omo-engine --test spatial_aggregate --features test-support --locked -- --nocapture` passed. The synthetic 3-cell Parquet fixture produced two polygon rows; the test checked one covered cell, one nearest-centroid fallback, strict-empty null/count/method behavior, exact counts/match methods, the expected area-weighted mean, invalid-polygon rejection, `ST_MakeValid` repair with repaired feature IDs in lineage, and a committed boundary lineage reference. The test exports deterministic source, boundary, and actual CSV files under `target/feature004-spatial-oracle/`.

After installing `scripts/requirements-oracle.txt` in a temporary virtual environment, the independent Shapely/NumPy oracle passed both the 2-row edge/fallback case and the broader 4-feature province/basin GeoJSON fixture. The broader case uses six geographically aligned cells, including a boundary-covered province cell, both basin multipolygon islands, a nearest-centroid fallback, and a cell within the repaired self-intersecting feature. It compares exact counts and match methods plus all aggregate floating fields at `1e-5`; invalid geometry is independently repaired with Shapely `make_valid` before coverage calculation.

The integration also round-trips the fixture boundary through GeoParquet, checks the 4-feature province-shaped polygon/basin multipolygon fixture, checks `ST_Covers` for cells on polygon boundaries and deterministic nearest-centroid tie resolution, and validates strict-empty and invalid geometry reject/make-valid behavior.

The original debug integration exposed an allocator assertion in locked DuckDB 1.2.0: `allocation_count >= size` at `src/common/allocator/allocator.cpp:279` (`AllocatorDebugInfo::FreeData`). GDB traced the assertion through `AllocatedData::Reset` → `ArenaChunk` / `ArenaAllocator` → `PhysicalPlan` / `PreparedStatementData` → DuckDB `duckdb_destroy_prepare` → Rust `RawStatement::drop`. A direct DuckDB C API repro then isolated the failing query shape: `ST_Covers` in a join predicate. The SQL below aborts in a debug build; a scalar projection and a materialized boolean projection followed by filtering pass:

```sql
SELECT p.feature_id
FROM (VALUES ('covers', ST_GeomFromText('POLYGON((-0.1 -0.1,0.1 -0.1,0.1 0.1,-0.1 0.1,-0.1 -0.1))'))) p(feature_id,geom)
JOIN (VALUES (0.0::DOUBLE,0.0::DOUBLE)) c(lat,lon)
  ON ST_Covers(p.geom, ST_Point(c.lon,c.lat));
```

The production operator avoids that plan shape. It precomputes inclusive geometry bounds, joins candidate cells on numeric longitude/latitude ranges, projects exact `ST_Covers` results into a temporary boolean column, then filters that stored column. The edge/fallback test uses a triangle whose bounding box contains all three source cells while only the `(0,0)` boundary cell is covered; the other two cells are false candidates inside the box. It also forces a repeat refresh on the same connection and request key. Scratch tables for the same key are cleared before use, and the coverage-candidate table is cleaned after successful or failed projection/filtering. The exact debug and release integration, full locked workspace suite, and both independent Shapely/NumPy oracles pass.

The direct DuckDB C API join-predicate issue remains in the dependency; this implementation avoids it on the production path. No upstream issue has been filed. Hosted CI run [49090107247](https://github.com/chorust/OmO/actions/runs/49090107247) passed all four matrix legs on predecessor revision `5765629219c68cf84eb7a3953fe3a41a9523de8f`; run [49093333459](https://github.com/chorust/OmO/actions/runs/49093333459) passed all four matrix legs on revision `18e49705c05c7ca9dd070462829ae9fa244b5f69`, including V8 on Linux x86_64, Linux arm64 and macOS arm64, with Intel Mac build-only.

## Composite fixed and rolling baselines

`cargo +1.100.0 test --release -p omo-engine --test event_composite --features test-support --locked -- --nocapture` passed. It exports source/events/actual CSVs under `target/feature004-composite-oracle/` and exercises fixed plus centered rolling baselines with the event year excluded and included. Contract cases also cover duplicate and missing events, duplicate source keys, zero-variance and near-zero baselines, an inclusive 1.0 consistency threshold, grid and polygon entities, and parent/auxiliary lineage.

`verify-004-oracles.py composite` passed for all three exported outputs (fixed, rolling-exclude, rolling-include). Each comparison reported 1 row, exact integer and classification fields, and `1e-5` floating tolerance against NumPy.

## Remaining coverage

The independent polygon oracle now covers both the 2-feature edge/fallback case and all 4 province/basin miniature features against geographically aligned source cells. The V8 worker path rejects a projected CRS through a full aggregation request before publishing a snapshot; unit-level CRS validation also rejects projected GeoJSON metadata.
