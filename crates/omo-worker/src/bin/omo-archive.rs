mod archive;

use sha2::Digest;
use std::{fs, path::PathBuf, time::Duration};

use clap::{Parser, Subcommand, ValueEnum};
use omo_protocol::{
    archive::{ArchiveSpatialScope, ArchiveVariableSpec, ReadBudget, TemporalRollup},
    spatial::{
        BaselineMode, ColumnFilter, ConsistencyThresholds, EventCompositeSpec, EventTableSelector,
        InvalidGeometryPolicy, SmallPolygonPolicy,
    },
};
use serde_json::{Value, json};

const EXIT_DOMAIN_ERROR: i32 = 1;
const EXIT_BOOTSTRAP_ERROR: i32 = 78;

#[derive(Parser)]
#[command(
    name = "omo-archive",
    version,
    about = "Headless ERA5 archive planner and snapshot client"
)]
struct Cli {
    #[arg(long, global = true)]
    bootstrap: Option<PathBuf>,
    #[arg(long, global = true)]
    catalog: Option<PathBuf>,
    #[arg(long, global = true)]
    worker_bin: Option<PathBuf>,
    #[arg(long, global = true, default_value_t = true, action = clap::ArgAction::Set)]
    json: bool,
    #[arg(long, global = true)]
    pretty: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Plan(PlanArgs),
    Materialize(MaterializeArgs),
    Snapshot {
        #[command(subcommand)]
        command: SnapshotCommand,
    },
    Spatial {
        #[command(subcommand)]
        command: SpatialCommand,
    },
    Aux {
        #[command(subcommand)]
        command: AuxCommand,
    },
    Stats {
        #[command(subcommand)]
        command: StatsCommand,
    },
}

#[derive(Subcommand)]
enum AuxCommand {
    Register {
        #[arg(long)]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum StatsCommand {
    Composite(CompositeArgs),
}

#[derive(clap::Args)]
struct CompositeArgs {
    #[arg(long)]
    snapshot: Option<String>,
    #[arg(long)]
    events: Option<String>,
    #[arg(long)]
    year_col: Option<String>,
    #[arg(long, default_value = "value")]
    value_col: String,
    #[arg(long)]
    slice_col: Option<String>,
    #[arg(long, value_delimiter = ',')]
    slices: Option<Vec<String>>,
    #[arg(long = "filter")]
    filters: Vec<String>,
    #[arg(long, conflicts_with = "baseline_rolling")]
    baseline_fixed: Option<String>,
    #[arg(long, conflicts_with = "baseline_fixed")]
    baseline_rolling: Option<u32>,
    #[arg(long)]
    include_event_year: bool,
    #[arg(long, default_value_t = 5)]
    min_baseline_years: u32,
    #[arg(long)]
    rel_pct: bool,
    #[arg(long)]
    min_baseline_abs: Option<f64>,
    #[arg(long, default_value_t = 0.0)]
    zero_epsilon: f64,
    #[arg(long, default_value_t = 0.80)]
    consistent_ratio: f64,
    #[arg(long)]
    consistent_min_count: Option<u64>,
    #[arg(long, default_value_t = 0.65)]
    leaning_ratio: f64,
    #[arg(long, default_value_t = 1)]
    min_valid_events: u64,
    #[arg(long)]
    spec_json: Option<PathBuf>,
    #[arg(long)]
    force_refresh: bool,
}

#[derive(Subcommand)]
enum SpatialCommand {
    AuxRegister {
        path: PathBuf,
    },
    Aggregate {
        #[arg(long = "snapshot")]
        snapshot: Option<String>,
        #[arg(long = "boundary")]
        boundary: Option<PathBuf>,
        #[arg(long = "id-col", alias = "id-column")]
        id_column: String,
        #[arg(long = "name-col", alias = "name-column")]
        name_column: Option<String>,
        #[arg(
            long = "small-polygon",
            alias = "small-polygon-policy",
            value_enum,
            default_value = "nearest-centroid"
        )]
        small_polygon_policy: SmallPolygonArg,
        #[arg(long = "invalid-geom", value_enum, default_value = "make-valid")]
        invalid_geom: InvalidGeometryArg,
        #[arg(long)]
        force_refresh: bool,
        #[arg(value_name = "SOURCE_SNAPSHOT_ID", requires = "positional_boundary")]
        positional_snapshot: Option<String>,
        #[arg(value_name = "BOUNDARY_PATH")]
        positional_boundary: Option<PathBuf>,
    },
    Composite {
        spec_json: PathBuf,
        #[arg(long)]
        force_refresh: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum SmallPolygonArg {
    #[value(alias = "nearest_centroid")]
    NearestCentroid,
    #[value(alias = "strict_empty")]
    StrictEmpty,
}

#[derive(Clone, Copy, ValueEnum)]
enum InvalidGeometryArg {
    #[value(alias = "make_valid")]
    MakeValid,
    Reject,
}

#[derive(Subcommand)]
enum SnapshotCommand {
    List {
        #[arg(long)]
        include_recovery: bool,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    Inspect {
        snapshot_id: String,
    },
    Verify {
        snapshot_id: Option<String>,
    },
    Export {
        snapshot_id: String,
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        overwrite: bool,
    },
    Gc {
        #[arg(long = "id")]
        snapshot_ids: Vec<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        remove_incomplete: bool,
    },
    Query {
        snapshot_id: String,
        #[arg(long, value_delimiter = ',')]
        columns: Option<Vec<String>>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 4096)]
        max_rows: u64,
    },
}

#[derive(clap::Args)]
struct QueryCommonArgs {
    #[arg(long)]
    entry: String,
    #[arg(long, requires = "entry")]
    v_entry: Option<String>,
    #[arg(long, requires = "v_entry")]
    output_name: Option<String>,
    #[arg(long, conflicts_with = "stations")]
    bbox: Option<String>,
    #[arg(long, conflicts_with = "bbox")]
    stations: Option<PathBuf>,
    #[arg(long, default_value_t = 20_000)]
    max_distance_m: u32,
    #[arg(long)]
    start: String,
    #[arg(long)]
    end: String,
    #[arg(long, value_enum, default_value = "hourly")]
    rollup: RollupArg,
    #[arg(long, value_enum)]
    op: Option<OpArg>,
    #[arg(long, value_delimiter = ',')]
    seasons: Option<Vec<String>>,
    #[arg(long, value_enum, default_value = "jan-feb-year")]
    djf_year_convention: DjfConventionArg,
    #[arg(long, default_value_t = 24)]
    max_objects: u32,
    #[arg(long, default_value_t = 536_870_912)]
    max_remote_bytes: u64,
    #[arg(long, default_value_t = 300)]
    max_duration_s: u64,
    #[arg(long, default_value_t = 5_000_000)]
    max_output_rows: u64,
}

#[derive(clap::Args)]
struct PlanArgs {
    #[command(flatten)]
    query: QueryCommonArgs,
    #[arg(long)]
    probe_remote_meta: bool,
}

#[derive(clap::Args)]
struct MaterializeArgs {
    #[command(flatten)]
    query: QueryCommonArgs,
    #[arg(long)]
    force_refresh: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum RollupArg {
    Hourly,
    Daily,
    Monthly,
    Seasonal,
}

#[derive(Clone, Copy, ValueEnum)]
enum OpArg {
    Mean,
    Sum,
}

#[derive(Clone, Copy, ValueEnum)]
enum DjfConventionArg {
    JanFebYear,
    DecYear,
}

enum CliError {
    Bootstrap(String),
    Domain(String),
}

impl<E: std::fmt::Display> From<E> for CliError {
    fn from(error: E) -> Self {
        Self::Domain(error.to_string())
    }
}

fn main() {
    match run() {
        Ok(()) => {}
        Err(CliError::Bootstrap(message)) => {
            eprintln!("{message}");
            std::process::exit(EXIT_BOOTSTRAP_ERROR);
        }
        Err(CliError::Domain(message)) => {
            eprintln!("{message}");
            std::process::exit(EXIT_DOMAIN_ERROR);
        }
    }
}

fn run() -> Result<(), CliError> {
    let cli = Cli::parse();
    let bootstrap = cli
        .bootstrap
        .or_else(|| std::env::var_os("OMOBENCH_BOOTSTRAP_CONFIG").map(PathBuf::from))
        .ok_or_else(|| {
            CliError::Bootstrap("--bootstrap or OMOBENCH_BOOTSTRAP_CONFIG is required".into())
        })?;
    let config: Value = serde_json::from_slice(
        &fs::read(&bootstrap)
            .map_err(|e| CliError::Bootstrap(format!("cannot read bootstrap config: {e}")))?,
    )
    .map_err(|e| CliError::Bootstrap(format!("invalid bootstrap config JSON: {e}")))?;
    let catalog_path = cli.catalog.map(fs::canonicalize).transpose()?;
    let worker = cli.worker_bin.unwrap_or_else(|| {
        std::env::current_exe()
            .unwrap()
            .with_file_name("omo-worker")
    });
    let mut client = archive::client::ArchiveWorkerClient::spawn(
        worker
            .to_str()
            .ok_or_else(|| CliError::Bootstrap("worker path is not UTF-8".into()))?,
        config,
        catalog_path.as_deref(),
    )
    .map_err(|error| match error {
        archive::client::ClientError::Bootstrap(message) => CliError::Bootstrap(message),
        archive::client::ClientError::Spawn(err) => CliError::Bootstrap(err.to_string()),
        other => CliError::Domain(other.to_string()),
    })?;
    let pretty = cli.pretty || cli.json;
    let body = match cli.command {
        Command::Plan(args) => dispatch_plan(
            &mut client,
            &args.query,
            catalog_path.as_deref(),
            false,
            args.probe_remote_meta,
            false,
        )?,
        Command::Materialize(args) => dispatch_plan(
            &mut client,
            &args.query,
            catalog_path.as_deref(),
            true,
            false,
            args.force_refresh,
        )?,
        Command::Snapshot { command } => dispatch_snapshot(&mut client, command)?,
        Command::Spatial { command } => dispatch_spatial(&mut client, command)?,
        Command::Aux { command } => dispatch_aux(&mut client, command)?,
        Command::Stats { command } => dispatch_stats(&mut client, command)?,
    };
    if pretty {
        println!("{}", serde_json::to_string_pretty(&body)?);
    } else {
        println!("{}", serde_json::to_string(&body)?);
    }
    Ok(())
}

fn dispatch_plan(
    client: &mut archive::client::ArchiveWorkerClient,
    args: &QueryCommonArgs,
    catalog_path: Option<&std::path::Path>,
    materialize: bool,
    probe_remote_meta: bool,
    force_refresh: bool,
) -> Result<Value, CliError> {
    let variable = match (&args.v_entry, &args.output_name) {
        (Some(v), Some(name)) => ArchiveVariableSpec::VectorMagnitude {
            u_entry_id: args.entry.clone(),
            v_entry_id: v.clone(),
            output_name: name.clone(),
        },
        (None, None) => ArchiveVariableSpec::Single {
            entry_id: args.entry.clone(),
        },
        _ => {
            return Err(CliError::Domain(
                "vector requests need --v-entry and --output-name".into(),
            ));
        }
    };
    let scope = if let Some(bbox) = &args.bbox {
        let coords: Result<Vec<f64>, _> = bbox.split(',').map(str::parse).collect();
        let coords = coords?;
        if coords.len() != 4 {
            return Err(CliError::Domain(
                "--bbox requires lat_min,lat_max,lon_min,lon_max".into(),
            ));
        }
        ArchiveSpatialScope::RegionalBbox {
            lat_min: coords[0],
            lat_max: coords[1],
            lon_min: coords[2],
            lon_max: coords[3],
        }
    } else if let Some(path) = &args.stations {
        let path = fs::canonicalize(path)?;
        let bytes = fs::read(&path)?;
        let digest = format!("{:x}", sha2::Sha256::digest(bytes));
        ArchiveSpatialScope::Stations {
            stations_ref: path.to_string_lossy().into_owned(),
            stations_sha256: digest,
            max_distance_m: args.max_distance_m,
        }
    } else {
        return Err(CliError::Domain("provide --bbox or --stations".into()));
    };
    let seasons = args
        .seasons
        .as_ref()
        .map(|values| {
            values
                .iter()
                .map(|value| match value.to_ascii_lowercase().as_str() {
                    "djf" => Ok(omo_protocol::archive::Season::Djf),
                    "mam" => Ok(omo_protocol::archive::Season::Mam),
                    "jja" => Ok(omo_protocol::archive::Season::Jja),
                    "son" => Ok(omo_protocol::archive::Season::Son),
                    _ => Err(format!("unknown season `{value}`")),
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let djf_year_convention = match args.djf_year_convention {
        DjfConventionArg::JanFebYear => omo_protocol::archive::DjfYearConvention::JanFebYear,
        DjfConventionArg::DecYear => omo_protocol::archive::DjfYearConvention::DecYear,
    };
    let rollup = match args.rollup {
        RollupArg::Hourly => TemporalRollup::Hourly,
        RollupArg::Daily => TemporalRollup::Daily {
            op: args.op.map(op),
        },
        RollupArg::Monthly => TemporalRollup::Monthly {
            op: args.op.map(op),
        },
        RollupArg::Seasonal => TemporalRollup::Seasonal {
            op: args.op.map(op),
            seasons,
            djf_year_convention,
        },
    };
    let budget = ReadBudget {
        max_objects: args.max_objects,
        max_remote_bytes: args.max_remote_bytes,
        max_duration_s: args.max_duration_s,
        max_output_rows: args.max_output_rows,
    };
    let catalog_raw = match catalog_path {
        Some(path) => fs::read_to_string(path)?,
        None => include_str!("../../../../catalog/products.json").to_owned(),
    };
    let catalog: Value = serde_json::from_str(&catalog_raw)?;
    let _entry = catalog["entries"]
        .as_array()
        .and_then(|entries| entries.iter().find(|e| e["id"] == args.entry))
        .ok_or_else(|| CliError::Domain("catalog entry not found".into()))?;
    let catalog_version = catalog["version"]
        .as_str()
        .ok_or_else(|| CliError::Domain("catalog version missing".into()))?;
    let body = if materialize {
        json!({
            "catalog_entry_id": args.entry,
            "catalog_version": catalog_version,
            "variable": variable,
            "spatial_scope": scope,
            "start_utc": args.start,
            "end_utc": args.end,
            "rollup": rollup,
            "budget": budget,
            "force_refresh": force_refresh,
        })
    } else {
        json!({
            "catalog_entry_id": args.entry,
            "catalog_version": catalog_version,
            "variable": variable,
            "spatial_scope": scope,
            "start_utc": args.start,
            "end_utc": args.end,
            "rollup": rollup,
            "budget": budget,
            "probe_remote_meta": probe_remote_meta,
        })
    };
    let event = client.request(
        if materialize {
            "archive_materialize"
        } else {
            "archive_plan"
        },
        body,
        Duration::from_secs(budget.max_duration_s.saturating_add(15)),
    )?;
    Ok(event.body)
}

fn dispatch_snapshot(
    client: &mut archive::client::ArchiveWorkerClient,
    command: SnapshotCommand,
) -> Result<Value, CliError> {
    use omo_protocol::result_ref::ResultLimits;
    let (kind, body) = match command {
        SnapshotCommand::List {
            include_recovery,
            cursor,
            limit,
        } => (
            "snapshot_list",
            json!({"include_recovery":include_recovery,"cursor":cursor,"limit":limit}),
        ),
        SnapshotCommand::Inspect { snapshot_id } => {
            ("snapshot_inspect", json!({"snapshot_id":snapshot_id}))
        }
        SnapshotCommand::Verify { snapshot_id } => {
            ("snapshot_verify", json!({"snapshot_id":snapshot_id}))
        }
        SnapshotCommand::Export {
            snapshot_id,
            target,
            overwrite,
        } => (
            "snapshot_export",
            json!({"snapshot_id":snapshot_id,"target":target,"overwrite_confirmed":overwrite}),
        ),
        SnapshotCommand::Gc {
            snapshot_ids,
            dry_run,
            remove_incomplete,
        } => (
            "snapshot_gc",
            json!({"snapshot_ids":if snapshot_ids.is_empty(){None::<Vec<String>>}else{Some(snapshot_ids)},"dry_run":dry_run,"remove_incomplete":remove_incomplete}),
        ),
        SnapshotCommand::Query {
            snapshot_id,
            columns,
            offset,
            max_rows,
        } => (
            "snapshot_query",
            json!({"snapshot_id":snapshot_id,"columns":columns,"offset":offset,"limits":ResultLimits{rows:max_rows,bytes:16*1024*1024}}),
        ),
    };
    let event = client.request(kind, body, Duration::from_secs(60))?;
    Ok(event.body)
}

fn dispatch_aux(
    client: &mut archive::client::ArchiveWorkerClient,
    command: AuxCommand,
) -> Result<Value, CliError> {
    match command {
        AuxCommand::Register { path } => {
            let event = client.request(
                "aux_register",
                json!({"path": fs::canonicalize(path)?.to_string_lossy()}),
                Duration::from_secs(300),
            )?;
            Ok(event.body)
        }
    }
}

fn dispatch_stats(
    client: &mut archive::client::ArchiveWorkerClient,
    command: StatsCommand,
) -> Result<Value, CliError> {
    match command {
        StatsCommand::Composite(args) => {
            let spec = build_composite_spec(args)?;
            let event = client.request(
                "event_composite",
                json!({ "spec": spec }),
                Duration::from_secs(300),
            )?;
            Ok(event.body)
        }
    }
}

fn build_composite_spec(args: CompositeArgs) -> Result<EventCompositeSpec, CliError> {
    if let Some(path) = args.spec_json {
        let mut spec: EventCompositeSpec = serde_json::from_slice(&fs::read(path)?)?;
        if args.force_refresh {
            spec.force_refresh = true;
        }
        return Ok(spec);
    }
    let source_snapshot_id = args.snapshot.ok_or_else(|| {
        CliError::Domain("--snapshot is required unless --spec-json is set".into())
    })?;
    let events_raw = args
        .events
        .ok_or_else(|| CliError::Domain("--events is required unless --spec-json is set".into()))?;
    let path_or_table_id = if PathBuf::from(&events_raw).exists() {
        fs::canonicalize(&events_raw)?
            .to_string_lossy()
            .into_owned()
    } else {
        events_raw
    };
    let year_column = args.year_col.ok_or_else(|| {
        CliError::Domain("--year-col is required unless --spec-json is set".into())
    })?;
    let baseline = if let Some(fixed) = args.baseline_fixed {
        let (start, end) = fixed.split_once(':').ok_or_else(|| {
            CliError::Domain("--baseline-fixed requires start_year:end_year".into())
        })?;
        BaselineMode::FixedPeriod {
            start_year: start.parse()?,
            end_year: end.parse()?,
        }
    } else if let Some(half_window_years) = args.baseline_rolling {
        BaselineMode::CenteredRollingWindow {
            half_window_years,
            exclude_event_year: !args.include_event_year,
            min_baseline_years: args.min_baseline_years,
        }
    } else {
        return Err(CliError::Domain(
            "provide either --baseline-fixed or --baseline-rolling".into(),
        ));
    };
    let filter = args
        .filters
        .iter()
        .map(|raw| {
            let (col, val) = raw
                .split_once('=')
                .ok_or_else(|| CliError::Domain(format!("--filter `{raw}` must use col=val")))?;
            let parsed = serde_json::from_str::<Value>(val)
                .unwrap_or_else(|_| Value::String(val.to_owned()));
            Ok(ColumnFilter::Eq {
                column: col.to_owned(),
                value: parsed,
            })
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    Ok(EventCompositeSpec {
        source_snapshot_id,
        value_column: args.value_col,
        slice_column: args.slice_col.clone(),
        slice_filter: args.slices,
        event_table: EventTableSelector {
            path_or_table_id,
            year_column,
            slice_column: args.slice_col,
            filter,
        },
        baseline,
        compute_rel_pct: args.rel_pct,
        min_baseline_abs: args.min_baseline_abs,
        zero_epsilon: args.zero_epsilon,
        consistency: ConsistencyThresholds {
            consistent_min_ratio: args.consistent_ratio,
            leaning_min_ratio: args.leaning_ratio,
            consistent_min_count: args.consistent_min_count,
            min_valid_events: args.min_valid_events,
        },
        force_refresh: args.force_refresh,
    })
}

fn dispatch_spatial(
    client: &mut archive::client::ArchiveWorkerClient,
    command: SpatialCommand,
) -> Result<Value, CliError> {
    let (kind, body) = match command {
        SpatialCommand::AuxRegister { path } => (
            "aux_register",
            json!({"path": fs::canonicalize(path)?.to_string_lossy()}),
        ),
        SpatialCommand::Aggregate {
            snapshot,
            boundary,
            id_column,
            name_column,
            small_polygon_policy,
            invalid_geom,
            force_refresh,
            positional_snapshot,
            positional_boundary,
        } => {
            let source_snapshot_id = snapshot.or(positional_snapshot).ok_or_else(|| {
                CliError::Domain("--snapshot (or positional snapshot ID) is required".into())
            })?;
            let boundary_path = boundary.or(positional_boundary).ok_or_else(|| {
                CliError::Domain("--boundary (or positional boundary path) is required".into())
            })?;
            let policy = match small_polygon_policy {
                SmallPolygonArg::NearestCentroid => SmallPolygonPolicy::NearestCentroid,
                SmallPolygonArg::StrictEmpty => SmallPolygonPolicy::StrictEmpty,
            };
            let invalid_geometry_policy = match invalid_geom {
                InvalidGeometryArg::MakeValid => InvalidGeometryPolicy::MakeValid,
                InvalidGeometryArg::Reject => InvalidGeometryPolicy::Reject,
            };
            (
                "spatial_aggregate",
                json!({
                    "source_snapshot_id": source_snapshot_id,
                    "boundary": {
                        "path": fs::canonicalize(boundary_path)?.to_string_lossy(),
                        "id_column": id_column,
                        "name_column": name_column,
                        "invalid_geometry_policy": invalid_geometry_policy,
                    },
                    "small_polygon_policy": policy,
                    "force_refresh": force_refresh,
                }),
            )
        }
        SpatialCommand::Composite {
            spec_json,
            force_refresh,
        } => {
            let mut spec: EventCompositeSpec = serde_json::from_slice(&fs::read(spec_json)?)?;
            if force_refresh {
                spec.force_refresh = true;
            }
            ("event_composite", json!({ "spec": spec }))
        }
    };
    let event = client.request(kind, body, Duration::from_secs(300))?;
    Ok(event.body)
}

fn op(value: OpArg) -> omo_protocol::archive::RollupOp {
    match value {
        OpArg::Mean => omo_protocol::archive::RollupOp::Mean,
        OpArg::Sum => omo_protocol::archive::RollupOp::Sum,
    }
}
