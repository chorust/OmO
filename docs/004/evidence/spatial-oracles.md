# Feature 004 spatial operator evidence

Host: `lizhan-spark`, Linux arm64, Rust `1.100.0`.

## Polygon release integration

`cargo +1.100.0 test --release -p omo-engine --test spatial_aggregate --features test-support --locked -- --nocapture` passed. The synthetic 3-cell Parquet fixture produced two polygon rows; the test checked one covered cell, one nearest-centroid fallback, strict-empty null/count/method behavior, exact counts/match methods, the expected area-weighted mean, invalid-polygon rejection, `ST_MakeValid` repair with repaired feature IDs in lineage, and a committed boundary lineage reference. The test exports deterministic source, boundary, and actual CSV files under `target/feature004-spatial-oracle/`.

After installing `scripts/requirements-oracle.txt` in a temporary virtual environment, the independent Shapely/NumPy oracle passed both the 2-row edge/fallback case and the broader 4-feature province/basin GeoJSON fixture. The broader case uses six geographically aligned cells, including a boundary-covered province cell, both basin multipolygon islands, a nearest-centroid fallback, and a cell within the repaired self-intersecting feature. It compares exact counts and match methods plus all aggregate floating fields at `1e-5`; invalid geometry is independently repaired with Shapely `make_valid` before coverage calculation.

The integration also round-trips the fixture boundary through GeoParquet, checks the 4-feature province-shaped polygon/basin multipolygon fixture, checks `ST_Covers` for cells on polygon boundaries and deterministic nearest-centroid tie resolution, and validates strict-empty and invalid geometry reject/make-valid behavior. It is ignored in debug builds because the pre-provisioned DuckDB spatial extension triggers an allocator assertion in that profile; release mode passes with the locked DuckDB dependency and local extension.

## Composite fixed and rolling baselines

`cargo +1.100.0 test --release -p omo-engine --test event_composite --features test-support --locked -- --nocapture` passed. It exports source/events/actual CSVs under `target/feature004-composite-oracle/` and exercises fixed plus centered rolling baselines with the event year excluded and included. Contract cases also cover duplicate and missing events, duplicate source keys, zero-variance and near-zero baselines, an inclusive 1.0 consistency threshold, grid and polygon entities, and parent/auxiliary lineage.

`verify-004-oracles.py composite` passed for all three exported outputs (fixed, rolling-exclude, rolling-include). Each comparison reported 1 row, exact integer and classification fields, and `1e-5` floating tolerance against NumPy.

## Remaining coverage

The independent polygon oracle now covers both the 2-feature edge/fallback case and all 4 province/basin miniature features against geographically aligned source cells. The V8 worker path rejects a projected CRS through a full aggregation request before publishing a snapshot; unit-level CRS validation also rejects projected GeoJSON metadata.
