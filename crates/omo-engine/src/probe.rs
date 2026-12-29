use duckdb::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    bootstrap::BootstrapError,
    config::{BootstrapConfig, Channel},
};

pub const REQUIRED_FUNCTIONS: [&str; 4] = [
    "read_om",
    "read_om_series",
    "om_grid_info",
    "duckomo_last_scan_metrics",
];
pub const DUCKICE_REQUIRED_FUNCTIONS: [&str; 4] = [
    "read_icechunk",
    "read_icechunk_regions",
    "icechunk_catalog",
    "icechunk_variables",
];
pub const EXPECTED_DUCKDB_VERSION: &str = "v2.0.0";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProbeReport {
    pub duckdb_version: String,
    pub platform: String,
    pub duckomo_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duckice_version: Option<String>,
    pub channel: Channel,
    pub functions_present: Vec<String>,
}

pub fn verify_extension_version(expected: &str, actual: &str) -> Result<(), BootstrapError> {
    if expected == actual {
        return Ok(());
    }
    Err(BootstrapError::ProbeFailed {
        probe: "duckomo_version",
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    })
}

pub fn verify_duckice_version(expected: &str, actual: &str) -> Result<(), BootstrapError> {
    if expected == actual {
        return Ok(());
    }
    Err(BootstrapError::ProbeFailed {
        probe: "duckice_version",
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    })
}

pub fn verify_duckdb_version(actual: &str) -> Result<(), BootstrapError> {
    if actual == EXPECTED_DUCKDB_VERSION {
        return Ok(());
    }
    Err(BootstrapError::ProbeFailed {
        probe: "duckdb_version",
        expected: EXPECTED_DUCKDB_VERSION.to_owned(),
        actual: actual.to_owned(),
    })
}

pub fn verify_platform(expected: &str, actual: &str) -> Result<(), BootstrapError> {
    if expected == actual {
        return Ok(());
    }
    Err(BootstrapError::ProbeFailed {
        probe: "platform",
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    })
}

pub(crate) fn collect_bootstrap_probes(
    conn: &Connection,
    config: &BootstrapConfig,
    channel: Channel,
    duckice_loaded: bool,
) -> Result<ProbeReport, BootstrapError> {
    let duckdb_version = conn
        .query_row("SELECT version()", [], |row| row.get::<_, String>(0))
        .map_err(|error| BootstrapError::DuckDb {
            stage: "duckdb_version",
            reason: error.to_string(),
        })?;
    verify_duckdb_version(&duckdb_version)?;

    let platform = conn
        .query_row("PRAGMA platform", [], |row| row.get::<_, String>(0))
        .map_err(|error| BootstrapError::DuckDb {
            stage: "platform",
            reason: error.to_string(),
        })?;
    verify_platform(config.platform.as_str(), &platform)?;

    let duckomo_version = conn
        .query_row(
            "SELECT extension_version FROM duckdb_extensions() WHERE extension_name = 'duckomo'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(|error| BootstrapError::ProbeFailed {
            probe: "duckomo_version",
            expected: config.artifact.version.clone(),
            actual: format!("duckomo is not installed: {error}"),
        })?
        .ok_or_else(|| BootstrapError::ProbeFailed {
            probe: "duckomo_version",
            expected: config.artifact.version.clone(),
            actual: "DuckDB reported no extension version".to_owned(),
        })?;
    verify_extension_version(&config.artifact.version, &duckomo_version)?;

    let duckice_version = if duckice_loaded {
        let expected = config
            .duckice
            .as_ref()
            .map(|cfg| cfg.artifact.version.as_str())
            .unwrap_or_default();
        let actual = conn
            .query_row(
                "SELECT extension_version FROM duckdb_extensions() WHERE extension_name = 'duckice'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(|error| BootstrapError::ProbeFailed {
                probe: "duckice_version",
                expected: expected.to_owned(),
                actual: format!("duckice is not installed: {error}"),
            })?
            .ok_or_else(|| BootstrapError::ProbeFailed {
                probe: "duckice_version",
                expected: expected.to_owned(),
                actual: "DuckDB reported no duckice extension version".to_owned(),
            })?;
        verify_duckice_version(expected, &actual)?;
        Some(actual)
    } else {
        None
    };

    let functions_present = verify_required_functions_for(conn, duckice_loaded)?;
    Ok(ProbeReport {
        duckdb_version,
        platform,
        duckomo_version,
        duckice_version,
        channel,
        functions_present,
    })
}

pub(crate) fn verify_required_functions_for(
    conn: &Connection,
    require_duckice: bool,
) -> Result<Vec<String>, BootstrapError> {
    let mut statement = conn
        .prepare("SELECT function_name FROM duckdb_functions() WHERE function_name = ? LIMIT 1")
        .map_err(|error| BootstrapError::DuckDb {
            stage: "function_probe",
            reason: error.to_string(),
        })?;
    let required: Vec<&str> = if require_duckice {
        REQUIRED_FUNCTIONS
            .iter()
            .chain(DUCKICE_REQUIRED_FUNCTIONS.iter())
            .copied()
            .collect()
    } else {
        REQUIRED_FUNCTIONS.to_vec()
    };
    let mut present = Vec::with_capacity(required.len());
    let mut missing = Vec::new();
    for name in &required {
        let found = statement
            .query_map([*name], |row| row.get::<_, String>(0))
            .map_err(|error| BootstrapError::DuckDb {
                stage: "function_probe",
                reason: error.to_string(),
            })?
            .next()
            .transpose()
            .map_err(|error| BootstrapError::DuckDb {
                stage: "function_probe",
                reason: error.to_string(),
            })?;
        if found.is_some() {
            present.push((*name).to_owned());
        } else {
            missing.push(*name);
        }
    }
    if !missing.is_empty() {
        return Err(BootstrapError::ProbeFailed {
            probe: "required_functions",
            expected: required.join(", "),
            actual: format!("missing {}", missing.join(", ")),
        });
    }
    Ok(present)
}

/// Offline bind-only golden check for DuckIce: hashes column schemas returned by `DESCRIBE`
/// across `read_icechunk` (4D point + 5D batch points with `statistic`),
/// `icechunk_catalog`, and `icechunk_variables`. Exercises both C++ bind and Rust FFI
/// argument validation with zero outbound network requests.
pub(crate) fn duckice_golden_bind_hash(
    conn: &Connection,
) -> Result<(String, usize), BootstrapError> {
    let probes = [
        "DESCRIBE SELECT * FROM read_icechunk('https://example.invalid/golden.icechunk', variable := 'temperature_2m', init_time := TIMESTAMPTZ '2025-01-01 00:00:00+00', lead_hours := 0, latitude := 0.0, longitude := 0.0)",
        "DESCRIBE SELECT * FROM read_icechunk('https://example.invalid/golden.icechunk', variable := 'wind_speed_100m', statistic := 'mean', init_time := TIMESTAMPTZ '2025-01-01 00:00:00+00', lead_hours := 1, points := [struct_pack(id := 's1', latitude := 0.0, longitude := 0.0)], match := 'nearest')",
        "DESCRIBE SELECT * FROM icechunk_catalog('https://example.invalid/catalog.json')",
        "DESCRIBE SELECT * FROM icechunk_variables('noaa-gfs-forecast', catalog_url := 'https://example.invalid/catalog.json')",
    ];
    let mut hasher = Sha256::new();
    let mut count = 0usize;
    for sql in probes {
        let mut statement = conn.prepare(sql).map_err(|error| BootstrapError::DuckDb {
            stage: "duckice_golden_bind",
            reason: error.to_string(),
        })?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| BootstrapError::DuckDb {
                stage: "duckice_golden_bind",
                reason: error.to_string(),
            })?;
        hasher.update(b"--probe--\n");
        for row in rows {
            let (col_name, col_type) = row.map_err(|error| BootstrapError::DuckDb {
                stage: "duckice_golden_bind",
                reason: error.to_string(),
            })?;
            hasher.update(col_name.as_bytes());
            hasher.update(b":");
            hasher.update(col_type.as_bytes());
            hasher.update(b"\n");
            count += 1;
        }
    }
    if count == 0 {
        return Err(BootstrapError::ProbeFailed {
            probe: "duckice_golden_bind",
            expected: "non-empty DESCRIBE schema rows".to_owned(),
            actual: "zero rows".to_owned(),
        });
    }
    Ok((hex::encode(hasher.finalize()), count))
}

pub(crate) fn golden_result_hash(
    conn: &Connection,
    fixture_path: &std::path::Path,
) -> Result<(String, usize), BootstrapError> {
    let fixture = fixture_path.to_string_lossy().replace('\'', "''");
    let sql =
        format!("SELECT value FROM read_om('{fixture}') ORDER BY value ASC NULLS FIRST LIMIT 64");
    let mut statement = conn.prepare(&sql).map_err(|error| BootstrapError::DuckDb {
        stage: "golden_query",
        reason: error.to_string(),
    })?;
    let rows = statement
        .query_map([], |row| row.get::<_, Option<f32>>(0))
        .map_err(|error| BootstrapError::DuckDb {
            stage: "golden_query",
            reason: error.to_string(),
        })?;
    let mut hasher = Sha256::new();
    let mut count = 0usize;
    for row in rows {
        let value = row.map_err(|error| BootstrapError::DuckDb {
            stage: "golden_query",
            reason: error.to_string(),
        })?;
        match value {
            Some(value) => {
                hasher.update([1]);
                hasher.update(value.to_bits().to_be_bytes());
            }
            None => hasher.update([0]),
        }
        count += 1;
    }
    if count == 0 {
        return Err(BootstrapError::ProbeFailed {
            probe: "golden_query",
            expected: "at least one ordered result row".to_owned(),
            actual: "zero rows".to_owned(),
        });
    }
    Ok((hex::encode(hasher.finalize()), count))
}
