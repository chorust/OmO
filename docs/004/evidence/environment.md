# Feature 004 Environment and Fixture Inputs

## Artifact channel and digest

Bootstrap must select one channel explicitly; the runtime must not fall back between channels. The lock file SHA-256 is `ae0ae48a4a1bee256e8a92b9eccd28601d3b47c92ba8c59d37094f3e2580dfb0` (`artifacts/duckomo.lock.json`). For the current host platform `linux_arm64`, it records:

| Explicit channel | Locked Duckomo | Compressed artifact SHA-256 | Source |
|---|---|---|---|
| `community-signed` | `v0.4.0`, DuckDB `v2.0.0` | `a5429c62ec03142f4190d16959dd15584387da240bdf7dbe34e1b3d99007c9ac` | DuckDB community extension registry, ref `1bc76c3a36d26607b463909153cff9c255e19919` |
| `github-release-unsigned` | `v0.4.0`, DuckDB `v2.0.0` | `8fc579a83eccd25729c7f345e70295e3b466d81a2aaeb34d3d2a59d277cb6c2e` | OmO's pinned GitHub release `v0.4.0` |

The environment has no feature-specific bootstrap config selecting a channel. A real online or offline bootstrap must use the artifact object for the chosen channel and must not infer a selection from availability.

## Bootstrap modes

Bootstrap input is a `BootstrapConfig` JSON with absolute `data_dir`, `ext_cache_dir`, `artifact_path`, and `fixture_path`, plus the explicit locked `artifact` and `platform` fields.

- Online archive probes: `no_network: false`; the selected pinned artifact and golden fixture are available locally; `install_spatial_before_lock: true` for R4 spatial provisioning. Network access to `s3://openmeteo` is required for live archive reads. The repository configuration includes the locked HTTP read limits (`4 MiB` request, `64 KiB` merge gap) unless explicitly overridden before the connection lock.
- Offline checks: `no_network: true`; use isolated temporary `data_dir` and a separately bootstrapped connection/configuration. Local fixtures, DuckDB runtime assets, and the explicitly selected extension must already be provisioned. Local snapshot checks must not rely on network access or shared archive-probe data.
- Archive probes must use temporary data directories so the benchmark and live probes do not contaminate user or persistent application state.

The live archive probes on `lizhan-spark` used the pinned `github-release-unsigned` Duckomo artifact and isolated temporary data directories. Offline snapshot checks, release-mode GeoJSON/GeoParquet spatial execution, and the repeated V7 fault probes also ran on this host. The spatial extension was pre-provisioned from the locked artifact before spatial operations.

## Retained fixtures

- OM series fixture: `fixtures/reference/duckomo-regions-v0.4.0/series/value/chunk_0000.om`, 488 bytes, SHA-256 `264fe0905d0681d0fedd08d60a43bf7974cbd161319df77e919f08b4cb582e36`. It is the retained Duckomo v0.4.0 `regions.om` object renamed to its four-digit chunk form. The declared `[member,time,lat,lon]` axes and shape `[2,3,5,5]` are in `fixtures/reference/station_series_manifest.json`; source commit and independent reader provenance are in `fixtures/PROVENANCE.md`.
- Confirmed-station fixture: `fixtures/stations/m1-oracle.csv`, SHA-256 `3e7b8e7cb71e6a99390273c40b49e21758b3f1a80f655f5bc31e748b1ededa14`. It contains the 57-station M1 oracle set described in `fixtures/PROVENANCE.md` and is the retained station fixture available to archive probes.
- `fixtures/era5/polygons/miniatures.geojson` and `fixtures/era5/events.csv` were added for deterministic spatial and composite checks. Their geometry/event coverage, sizes, and SHA-256 hashes are recorded in `fixtures/PROVENANCE.md`; the polygons are synthetic and do not claim production province or basin boundaries.
