//! Content addressed local input staging for boundaries and auxiliary tables.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use omo_protocol::spatial::{AuxTableFormat, AuxiliaryColumn, AuxiliaryTableRef};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{conn::BootstrappedConn, snapshot::SnapshotError};

#[derive(Debug, Error)]
pub enum InputError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error("invalid local input: {0}")]
    Invalid(String),
    #[error("DuckDB could not inspect auxiliary input: {0}")]
    DuckDb(String),
}

#[derive(Clone, Debug)]
pub struct StagedInput {
    pub path: PathBuf,
    pub sha256: String,
    pub format: AuxTableFormat,
}

pub fn stage_boundary(data_dir: &Path, source: &Path) -> Result<StagedInput, InputError> {
    stage(
        data_dir,
        source,
        "boundaries",
        &["geojson", "json", "parquet"],
    )
}

pub fn stage_auxiliary(
    conn: &BootstrappedConn,
    data_dir: &Path,
    source: &Path,
) -> Result<AuxiliaryTableRef, InputError> {
    let staged = stage(data_dir, source, "tables", &["csv", "parquet"])?;
    let read = read_sql(&staged);
    let connection = conn
        .connection()
        .map_err(|e| InputError::DuckDb(e.to_string()))?;
    let mut statement = connection
        .prepare(&format!("DESCRIBE SELECT * FROM {read}"))
        .map_err(|e| InputError::DuckDb(e.to_string()))?;
    let columns = statement
        .query_map([], |row| {
            Ok(AuxiliaryColumn {
                name: row.get(0)?,
                data_type: row.get(1)?,
            })
        })
        .map_err(|e| InputError::DuckDb(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| InputError::DuckDb(e.to_string()))?;
    if columns.is_empty() {
        return Err(InputError::Invalid("auxiliary table has no columns".into()));
    }
    let row_count = connection
        .query_row(&format!("SELECT count(*) FROM {read}"), [], |row| {
            row.get::<_, u64>(0)
        })
        .map_err(|e| InputError::DuckDb(e.to_string()))?;
    Ok(AuxiliaryTableRef {
        table_id: staged.sha256.clone(),
        staged_path: staged.path.to_string_lossy().into_owned(),
        source_path: source.to_string_lossy().into_owned(),
        format: staged.format,
        sha256: staged.sha256,
        row_count,
        columns,
    })
}

pub fn stage(
    data_dir: &Path,
    source: &Path,
    category: &str,
    extensions: &[&str],
) -> Result<StagedInput, InputError> {
    if !source.is_absolute() {
        return Err(InputError::Invalid("input path must be absolute".into()));
    }
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| InputError::Invalid("input extension is missing".into()))?;
    if !extensions.contains(&ext.as_str()) {
        return Err(InputError::Invalid(format!("unsupported .{ext} input")));
    }
    let format = if ext == "csv" {
        AuxTableFormat::Csv
    } else if ext == "parquet" {
        AuxTableFormat::Parquet
    } else {
        AuxTableFormat::Parquet
    };
    let mut input = fs::File::open(source)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let hash = format!("{:x}", hasher.finalize());
    let dir = data_dir.join("inputs").join(category);
    fs::create_dir_all(&dir)?;
    let target = dir.join(format!("{hash}.{ext}"));
    if target.exists() {
        let metadata = fs::symlink_metadata(&target)?;
        if !metadata.file_type().is_file() || hash_path(&target)? != hash {
            return Err(InputError::Invalid(
                "content-addressed staging target is not the expected regular file".into(),
            ));
        }
    } else {
        let temp = tempfile::Builder::new()
            .prefix(&format!(".{hash}.omo-tmp-"))
            .tempfile_in(&dir)?;
        fs::copy(source, temp.path())?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&target) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(InputError::Io(error.error)),
        }
        fs::File::open(&dir)?.sync_all()?;
    }
    Ok(StagedInput {
        path: target,
        sha256: hash,
        format,
    })
}

fn hash_path(path: &Path) -> Result<String, InputError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn read_sql(input: &StagedInput) -> String {
    let path = crate::series::quote_sql_literal(&input.path.to_string_lossy());
    match input.format {
        AuxTableFormat::Csv => format!("read_csv_auto({path}, header=true)"),
        AuxTableFormat::Parquet => format!("read_parquet({path})"),
    }
}
