mod archive;

use sha2::Digest;
use std::{fs, path::PathBuf, time::Duration};

use clap::{Parser, Subcommand, ValueEnum};
use omo_protocol::archive::{ArchiveSpatialScope, ArchiveVariableSpec, ReadBudget, TemporalRollup};
use serde_json::{Value, json};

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
    worker_bin: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Plan(PlanArgs),
    Materialize(PlanArgs),
    Snapshot {
        #[command(subcommand)]
        command: SnapshotCommand,
    },
    Spatial {
        #[command(subcommand)]
        command: SpatialCommand,
    },
}

#[derive(Subcommand)]
enum SpatialCommand {
    AuxRegister {
        path: PathBuf,
    },
    Aggregate {
        source_snapshot_id: String,
        boundary: PathBuf,
        #[arg(long)]
        id_column: String,
        #[arg(long)]
        name_column: Option<String>,
        #[arg(long, value_enum, default_value = "nearest-centroid")]
        small_polygon_policy: SmallPolygonArg,
        #[arg(long)]
        force_refresh: bool,
    },
    Composite {
        spec_json: PathBuf,
        #[arg(long)]
        force_refresh: bool,
    },
}
#[derive(Clone, Copy, ValueEnum)]
enum SmallPolygonArg {
    NearestCentroid,
    StrictEmpty,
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
struct PlanArgs {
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
    #[arg(long)]
    probe_remote_meta: bool,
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

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let bootstrap = cli
        .bootstrap
        .or_else(|| std::env::var_os("OMOBENCH_BOOTSTRAP_CONFIG").map(PathBuf::from))
        .ok_or("--bootstrap or OMOBENCH_BOOTSTRAP_CONFIG is required")?;
    let config: Value = serde_json::from_slice(&fs::read(&bootstrap)?)?;
    let worker = cli.worker_bin.unwrap_or_else(|| {
        std::env::current_exe()
            .unwrap()
            .with_file_name("omo-worker")
    });
    let mut client = archive::client::ArchiveWorkerClient::spawn(
        worker.to_str().ok_or("worker path is not UTF-8")?,
        config,
    )?;
    match cli.command {
        Command::Plan(args) => dispatch_plan(&mut client, args, false),
        Command::Materialize(args) => dispatch_plan(&mut client, args, true),
        Command::Snapshot { command } => dispatch_snapshot(&mut client, command),
        Command::Spatial { command } => dispatch_spatial(&mut client, command),
    }
}

fn dispatch_plan(
    client: &mut archive::client::ArchiveWorkerClient,
    args: PlanArgs,
    materialize: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let variable = match (&args.v_entry, &args.output_name) {
        (Some(v), Some(name)) => ArchiveVariableSpec::VectorMagnitude {
            u_entry_id: args.entry.clone(),
            v_entry_id: v.clone(),
            output_name: name.clone(),
        },
        (None, None) => ArchiveVariableSpec::Single {
            entry_id: args.entry.clone(),
        },
        _ => return Err("vector requests need --v-entry and --output-name".into()),
    };
    let scope = if let Some(bbox) = args.bbox {
        let coords: Result<Vec<f64>, _> = bbox.split(',').map(str::parse).collect();
        let coords = coords?;
        if coords.len() != 4 {
            return Err("--bbox requires lat_min,lat_max,lon_min,lon_max".into());
        }
        ArchiveSpatialScope::RegionalBbox {
            lat_min: coords[0],
            lat_max: coords[1],
            lon_min: coords[2],
            lon_max: coords[3],
        }
    } else if let Some(path) = args.stations {
        let path = fs::canonicalize(path)?;
        let bytes = fs::read(&path)?;
        let digest = format!("{:x}", sha2::Sha256::digest(bytes));
        ArchiveSpatialScope::Stations {
            stations_ref: path.to_string_lossy().into_owned(),
            stations_sha256: digest,
            max_distance_m: args.max_distance_m,
        }
    } else {
        return Err("provide --bbox or --stations".into());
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
    // Resolve the shipped catalog entry locally to keep caller input ID-based.
    let catalog: Value = serde_json::from_str(include_str!("../../../../catalog/products.json"))?;
    let _entry = catalog["entries"]
        .as_array()
        .and_then(|entries| entries.iter().find(|e| e["id"] == args.entry))
        .ok_or("catalog entry not found")?;
    let catalog_version = catalog["version"]
        .as_str()
        .ok_or("catalog version missing")?;
    let body = if materialize {
        json!({"catalog_entry_id":args.entry,"catalog_version":catalog_version,"variable":variable,"spatial_scope":scope,"start_utc":args.start,"end_utc":args.end,"rollup":rollup,"budget":budget,"force_refresh":false})
    } else {
        json!({"catalog_entry_id":args.entry,"catalog_version":catalog_version,"variable":variable,"spatial_scope":scope,"start_utc":args.start,"end_utc":args.end,"rollup":rollup,"budget":budget,"probe_remote_meta":args.probe_remote_meta})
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
    println!("{}", serde_json::to_string_pretty(&event.body)?);
    Ok(())
}
fn dispatch_snapshot(
    client: &mut archive::client::ArchiveWorkerClient,
    command: SnapshotCommand,
) -> Result<(), Box<dyn std::error::Error>> {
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
    println!("{}", serde_json::to_string_pretty(&event.body)?);
    Ok(())
}

fn dispatch_spatial(
    client: &mut archive::client::ArchiveWorkerClient,
    command: SpatialCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    let (kind, body) = match command {
        SpatialCommand::AuxRegister { path } => (
            "aux_register",
            json!({"path":fs::canonicalize(path)?.to_string_lossy()}),
        ),
        SpatialCommand::Aggregate {
            source_snapshot_id,
            boundary,
            id_column,
            name_column,
            small_polygon_policy,
            force_refresh,
        } => {
            let policy = match small_polygon_policy {
                SmallPolygonArg::NearestCentroid => {
                    omo_protocol::spatial::SmallPolygonPolicy::NearestCentroid
                }
                SmallPolygonArg::StrictEmpty => {
                    omo_protocol::spatial::SmallPolygonPolicy::StrictEmpty
                }
            };
            (
                "spatial_aggregate",
                json!({"source_snapshot_id":source_snapshot_id,"boundary":{"path":fs::canonicalize(boundary)?.to_string_lossy(),"id_column":id_column,"name_column":name_column},"small_polygon_policy":policy,"force_refresh":force_refresh}),
            )
        }
        SpatialCommand::Composite {
            spec_json,
            force_refresh,
        } => {
            let mut value: Value = serde_json::from_slice(&fs::read(spec_json)?)?;
            value["force_refresh"] = json!(force_refresh);
            ("event_composite", value)
        }
    };
    let event = client.request(kind, body, Duration::from_secs(300))?;
    println!("{}", serde_json::to_string_pretty(&event.body)?);
    Ok(())
}

fn op(value: OpArg) -> omo_protocol::archive::RollupOp {
    match value {
        OpArg::Mean => omo_protocol::archive::RollupOp::Mean,
        OpArg::Sum => omo_protocol::archive::RollupOp::Sum,
    }
}
