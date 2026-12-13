//! Shared export transaction constants, recovery, and path helpers.

pub mod recovery;

use std::path::{Path, PathBuf};

/// Marker written to `.omo-owner` inside every export staging directory.
pub const STAGING_OWNER_MARKER: &[u8] = b"omo-export-staging/1\n";

/// Schema identifier stored in `<target>.omo.json` export provenance sidecars (M0).
pub const SIDECAR_SCHEMA: &str = "omo-export-sidecar/1";
/// M1 export provenance sidecar schema.
pub const SIDECAR_SCHEMA_V2: &str = "omo-export-sidecar/2";

/// M2 composite map PNG export provenance sidecar schema.
pub const SIDECAR_SCHEMA_V3: &str = "omo-export-sidecar/3";
/// Materialized snapshot sidecar schema (feature 004).
pub const SNAPSHOT_SIDECAR_SCHEMA: &str = "omo-snapshot-sidecar/1";

/// Return true if `schema` is a supported export or snapshot sidecar schema.
pub fn is_supported_sidecar_schema(schema: &str) -> bool {
    schema == SIDECAR_SCHEMA
        || schema == SIDECAR_SCHEMA_V2
        || schema == SIDECAR_SCHEMA_V3
        || schema == SNAPSHOT_SIDECAR_SCHEMA
}

/// Filename suffix appended to an export target to name its provenance sidecar.
pub const SIDECAR_SUFFIX: &str = ".omo.json";

/// Return the provenance sidecar path `<target>.omo.json` beside `target`.
pub fn sidecar_path(target: &Path) -> PathBuf {
    let mut path = target.as_os_str().to_os_string();
    path.push(SIDECAR_SUFFIX);
    path.into()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::sidecar_path;

    #[test]
    fn sidecar_path_appends_suffix_to_target() {
        assert_eq!(
            sidecar_path(Path::new("/tmp/report.csv")),
            Path::new("/tmp/report.csv.omo.json")
        );
    }
}
