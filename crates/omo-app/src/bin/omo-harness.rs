//! Development harness utilities used by the M0 workbench and stress runs.

use std::{
    collections::VecDeque,
    fs::OpenOptions,
    io::{self, Write},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use arrow::{
    array::{Array, ArrayRef, Float64Array, Int64Array, RecordBatch},
    datatypes::{DataType, Field, Schema},
};
use arrow_ipc::{reader::FileReader, writer::FileWriter};
use clap::{Args, Parser, Subcommand, ValueEnum};
use omo_app::host::{
    cancel::{CancelAction, CancelController},
    supervisor::{EngineSupervisor, WorkerEvent, WorkerFactory, WorkerPoll, WorkerProcess},
};
use omo_protocol::{
    messages::{Envelope, failed_body, parse_fail_kind},
    state::{CancelLevel, FailKind},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(name = "omo-harness", about = "M0 development and acceptance harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write a synthetic Arrow IPC file for table or plot paging.
    GenResult(GenResultArgs),
    /// Emit a timed progress stream to stdout as newline-delimited JSON.
    Progress(ProgressArgs),
    /// Run worker crash recovery against a deterministic fake process.
    CrashInject(CrashInjectArgs),
    /// Exercise worker cancellation levels against host state and a fake process.
    Cancel(CancelArgs),
    /// Inject a process failure at one of the atomic export commit points.
    ExportKill(ExportKillArgs),
    /// Run export startup recovery in a separate process (internal harness command).
    #[cfg(feature = "in-process-engine")]
    #[command(hide = true)]
    ExportRecover(ExportRecoverArgs),
    /// SIGKILL the real worker during a map field load or tile render and check generation
    /// rollover, tile-file reaping and recovery (`SC-007`).
    MapCrash(MapCrashArgs),
    /// Measure native Zarr series request/response latency and worker scan metrics.
    ZarrProfile(ZarrProfileArgs),
    /// Measure native Zarr map first-load, hour switching and cached-block reuse.
    ZarrMapProfile(ZarrMapProfileArgs),
}

#[derive(Debug, Args)]
struct GenResultArgs {
    /// Number of table rows; incompatible with --series/--points.
    #[arg(long)]
    rows: Option<u64>,
    /// Number of table columns; incompatible with --series/--points.
    #[arg(long)]
    cols: Option<u32>,
    /// Number of numeric plot series; use with --points.
    #[arg(long, requires = "points", conflicts_with_all = ["rows", "cols"])]
    series: Option<u32>,
    /// Number of points per numeric series; use with --series.
    #[arg(long, requires = "series", conflicts_with_all = ["rows", "cols"])]
    points: Option<u64>,
    /// Output path. Defaults to a unique file in the system temporary directory.
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct ProgressArgs {
    /// Progress events per second (1..=1000).
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=1000))]
    hz: u32,
    /// Duration in minutes (1..=1440).
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=1440))]
    minutes: u32,
}

#[derive(Debug, Args)]
struct CrashInjectArgs {
    /// Number of crash and restart cycles (1..=1000).
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    iterations: u32,
}

#[derive(Debug, Args)]
struct MapCrashArgs {
    /// The real `omo-worker` executable.
    #[arg(long)]
    worker: PathBuf,
    /// Worker bootstrap config (JSON); its `data_dir/results` is the supervised result root.
    #[arg(long)]
    config: PathBuf,
    /// `map_load_field` request body (JSON), used for the `load` kill point.
    #[arg(long)]
    load_body: PathBuf,
    /// A `.pmtiles` archive rendered before the kill (to leave tile files behind) and after
    /// recovery (to prove the new generation works).
    #[arg(long)]
    archive: PathBuf,
    /// Kill during the field load or during a tile render.
    #[arg(long, value_enum)]
    at: MapCrashPoint,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=1000))]
    trials: u32,
    /// Seconds to wait for each worker step.
    #[arg(long, default_value_t = 300)]
    timeout_s: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum MapCrashPoint {
    Load,
    Render,
}

#[derive(Debug, Args)]
struct ZarrProfileArgs {
    /// The real `omo-worker` executable.
    #[arg(long)]
    worker: PathBuf,
    /// Worker bootstrap config JSON using local ADC and the 010 catalog/data environment.
    #[arg(long)]
    config: PathBuf,
    /// JSON containing worker-validated `discover` and `series` request bodies.
    #[arg(long)]
    live_input: PathBuf,
    /// Optional station CSV; its SHA-256 is calculated and bound into each request.
    #[arg(long)]
    station_file: Option<PathBuf>,
    /// Independent fixed-run oracle JSON; only value match counts are reported.
    #[arg(long)]
    reference_file: Option<PathBuf>,
    /// Number of measured requests (1..=1000).
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    iterations: u32,
    /// `cold` starts a fresh worker/data directory per sample; `warm` reuses one worker.
    #[arg(long, value_enum, default_value = "cold")]
    mode: ZarrProfileMode,
    /// Maximum accepted station-to-grid distance in meters.
    #[arg(long, default_value_t = 10_000, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    max_distance_m: u32,
    /// Inclusive lead-hour range to request.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=360))]
    start_h: u32,
    #[arg(long, default_value_t = 360, value_parser = clap::value_parser!(u32).range(1..=360))]
    end_h: u32,
    /// Seconds allowed for discovery and each measured request (1..=3600).
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=3600))]
    timeout_s: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ZarrProfileMode {
    Cold,
    Warm,
    Sc002,
}

#[derive(Debug, Args)]
struct ZarrMapProfileArgs {
    /// The real `omo-worker` executable.
    #[arg(long)]
    worker: PathBuf,
    /// Worker bootstrap config JSON using local ADC.
    #[arg(long)]
    config: PathBuf,
    /// JSON containing `discover` and `series` (for `catalog_entry` and `catalog_version`).
    #[arg(long)]
    live_input: PathBuf,
    /// Independent oracle JSON with 360 lead values at the anchor grid cell `(34.3, 108.9)`.
    #[arg(long)]
    reference_file: Option<PathBuf>,
    /// `cold` fresh-worker first map; `switch` hour sequence; `reuse` repeated-load cache reuse.
    #[arg(long, value_enum, default_value = "cold")]
    mode: ZarrMapProfileMode,
    /// `cold`: sample count; `switch`: number of 48-transition sequences; `reuse`: ignored.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=200))]
    iterations: u32,
    /// Lead hour for `cold` and `reuse` modes (SC-002 uses 24).
    #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..=360))]
    lead_h: u32,
    /// Seconds allowed for each map worker request (1..=3600).
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=3600))]
    timeout_s: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ZarrMapProfileMode {
    Cold,
    Switch,
    Reuse,
    Sc002,
}

#[derive(Debug, Args)]
struct ExportKillArgs {
    /// Commit boundary after which to inject the failure.
    #[arg(long, value_enum)]
    at: ExportKillPoint,
    /// Isolated output directory for this export and its recovery files (one per fault case).
    #[arg(long)]
    directory: Option<PathBuf>,
    /// What is being exported: fixture/series/map use the in-process fault harness; zarr-csv,
    /// zarr-parquet, and zarr-png use trusted routes in a real worker subprocess.
    #[arg(long, value_enum, default_value = "fixture")]
    source: ExportKillSource,
    /// Worker executable built with `--features test-fault-injection` (native Zarr sources only).
    #[arg(long, requires = "config", requires = "live_input")]
    worker: Option<PathBuf>,
    /// Worker bootstrap config JSON using local ADC and the 010 catalog/data environment. Never
    /// put service-account keys or credential material in this file or the live-input JSON.
    #[arg(long, requires = "worker")]
    config: Option<PathBuf>,
    /// JSON with `discover` and either a full real `series` body plus `job_snapshot`, or a native
    /// `map_load` plus `map_export` body. Zarr run_ref and map field_id come from worker replies;
    /// attribution is left to the trusted worker. Build with `cargo build -p omo-worker --features
    /// test-fault-injection`; --at step1|step2|step3 selects the post-rename abort point.
    #[arg(long, requires = "worker")]
    live_input: Option<PathBuf>,
    /// Internal mode: create a trusted prior export without injecting a crash.
    #[arg(long, hide = true)]
    seed_only: bool,
}

#[cfg(feature = "in-process-engine")]
#[derive(Debug, Args)]
struct ExportRecoverArgs {
    /// Directory containing the interrupted export.
    #[arg(long)]
    directory: PathBuf,
    /// Export filename relative to --directory.
    #[arg(long)]
    target: String,
    /// Expected startup recovery verdict.
    #[arg(long, value_enum)]
    expect: ExportRecoveryVerdict,
}

#[cfg(feature = "in-process-engine")]
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum ExportRecoveryVerdict {
    Incomplete,
    Finished,
}

#[cfg(feature = "in-process-engine")]
impl ExportRecoveryVerdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::Finished => "finished",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum ExportKillSource {
    Fixture,
    Series,
    /// A composite map PNG with `omo-export-sidecar/3`, rendered by the real compositor.
    Map,
    /// Trusted native Zarr series export through a real worker subprocess.
    ZarrCsv,
    /// Trusted native Zarr series export through a real worker subprocess.
    ZarrParquet,
    /// Trusted native Zarr map export through a real worker subprocess.
    ZarrPng,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ExportKillPoint {
    Step1,
    Step2,
    Step3,
}

#[cfg(feature = "in-process-engine")]
impl ExportKillSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fixture => "fixture",
            Self::Series => "series",
            Self::Map => "map",
            Self::ZarrCsv => "zarr-csv",
            Self::ZarrParquet => "zarr-parquet",
            Self::ZarrPng => "zarr-png",
        }
    }
}

#[cfg(feature = "in-process-engine")]
impl ExportKillPoint {
    fn as_str(self) -> &'static str {
        match self {
            Self::Step1 => "step1",
            Self::Step2 => "step2",
            Self::Step3 => "step3",
        }
    }
}

#[derive(Debug, Args)]
struct CancelArgs {
    /// Cancellation levels to exercise (comma-separated subset of 1,2,3).
    #[arg(long, default_value = "1,2,3")]
    levels: String,
}

#[derive(Serialize)]
struct ProgressEvent {
    kind: &'static str,
    sequence: u64,
    elapsed_ms: u128,
}

#[derive(Serialize)]
struct HarnessReport {
    status: &'static str,
    scenario: &'static str,
    iterations: u32,
    recoveries: u32,
    generation: u64,
    details: Vec<String>,
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::GenResult(args) => gen_result(args),
        Command::Progress(args) => emit_progress(args),
        Command::CrashInject(args) => crash_inject(args),
        Command::Cancel(args) => cancel(args),
        Command::ExportKill(args) => export_kill(args),
        #[cfg(feature = "in-process-engine")]
        Command::ExportRecover(args) => export_recover(args),
        Command::MapCrash(args) => map_crash(args),
        Command::ZarrProfile(args) => zarr_profile(args),
        Command::ZarrMapProfile(args) => zarr_map_profile(args),
    };
    if let Err(error) = result {
        eprintln!("omo-harness: {error:#}");
        std::process::exit(2);
    }
}

fn gen_result(args: GenResultArgs) -> anyhow::Result<()> {
    let (rows, columns) = match (args.series, args.points) {
        (Some(series), Some(points)) => (points, series),
        (None, None) => (args.rows.unwrap_or(1_000), args.cols.unwrap_or(4)),
        _ => anyhow::bail!("--series and --points must be supplied together"),
    };
    anyhow::ensure!(rows > 0, "--rows/--points must be greater than zero");
    anyhow::ensure!(columns > 0, "--cols/--series must be greater than zero");
    anyhow::ensure!(
        rows <= 10_000_000,
        "row count exceeds the 10,000,000 fixture limit"
    );
    anyhow::ensure!(columns <= 256, "column count exceeds the 256 fixture limit");

    let path = args.output.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("omo-harness-{}.arrow", uuid::Uuid::new_v4()))
    });
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let schema = Arc::new(Schema::new(
        (0..columns)
            .map(|column| Field::new(format!("series_{column:02}"), DataType::Int64, false))
            .collect::<Vec<_>>(),
    ));
    let mut writer = FileWriter::try_new(file, &schema)?;
    const BATCH_ROWS: u64 = 8_192;
    let mut start = 0u64;
    while start < rows {
        let batch_rows = (rows - start).min(BATCH_ROWS) as usize;
        let arrays: Vec<ArrayRef> = (0..columns)
            .map(|column| {
                let offset = i64::from(column);
                let values = (0..batch_rows)
                    .map(|row| (start + row as u64) as i64 + offset)
                    .collect::<Vec<_>>();
                Arc::new(Int64Array::from(values)) as ArrayRef
            })
            .collect();
        let batch = RecordBatch::try_new(Arc::clone(&schema), arrays)?;
        writer.write(&batch)?;
        start += batch_rows as u64;
    }
    writer.finish()?;
    println!("{}", path.display());
    Ok(())
}

fn emit_progress(args: ProgressArgs) -> anyhow::Result<()> {
    let period = Duration::from_nanos(1_000_000_000 / u64::from(args.hz));
    let duration = Duration::from_secs(u64::from(args.minutes) * 60);
    let started = Instant::now();
    let mut sequence = 0u64;
    let stdout = io::stdout();
    let mut output = stdout.lock();

    while started.elapsed() < duration {
        let event = ProgressEvent {
            kind: "progress",
            sequence,
            elapsed_ms: started.elapsed().as_millis(),
        };
        serde_json::to_writer(&mut output, &event)?;
        output.write_all(b"\n")?;
        output.flush()?;
        sequence = sequence.saturating_add(1);
        let next_tick = period.saturating_mul(u32::try_from(sequence).unwrap_or(u32::MAX));
        if let Some(wait) = next_tick.checked_sub(started.elapsed()) {
            thread::sleep(wait);
        }
    }
    Ok(())
}

fn crash_inject(args: CrashInjectArgs) -> anyhow::Result<()> {
    let root = temporary_result_root()?;
    let mut supervisor = EngineSupervisor::start(
        FakeWorkerFactory::new(FakeMode::CrashOnQuery),
        json!({"mode":"deterministic-fake"}),
        &root,
    )?;
    let mut details = Vec::with_capacity(args.iterations as usize);

    for iteration in 0..args.iterations {
        let generation = supervisor.generation();
        supervisor.send_request(Envelope::new(
            generation,
            1,
            u64::from(iteration) + 1,
            "query",
            json!({"inject_crash":true}),
        ))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.generation() == generation && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let next_generation = supervisor.generation();
        anyhow::ensure!(
            next_generation > generation,
            "fake worker did not restart after crash iteration {}",
            iteration + 1
        );
        details.push(format!("generation {generation} -> {next_generation}"));
    }

    let report = HarnessReport {
        status: "passed",
        scenario: "fake_worker_crash_recovery",
        iterations: args.iterations,
        recoveries: details.len() as u32,
        generation: supervisor.generation(),
        details,
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    supervisor.shutdown();
    std::fs::remove_dir_all(root)?;
    Ok(())
}

fn cancel(args: CancelArgs) -> anyhow::Result<()> {
    let levels = parse_cancel_levels(&args.levels)?;
    let root = temporary_result_root()?;
    let mut supervisor = EngineSupervisor::start(
        FakeWorkerFactory::new(FakeMode::AcknowledgeInterrupt),
        json!({"mode":"deterministic-fake"}),
        &root,
    )?;
    let generation = supervisor.generation();
    let job_id = 7u64;
    let request_id = 11u64;
    supervisor.send_request(Envelope::new(
        generation,
        job_id,
        request_id,
        "query",
        json!({"hold_open":true}),
    ))?;

    let mut details = Vec::with_capacity(levels.len());
    if levels.contains(&1) {
        supervisor.cancel(job_id, request_id)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut acknowledged = false;
        while Instant::now() < deadline {
            if let Some(event) = supervisor.try_recv()?
                && event.0.kind == "failed"
                && matches!(
                    parse_fail_kind(&event.0.body),
                    Some(FailKind::Cancelled(CancelLevel::Interrupt))
                )
            {
                acknowledged = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        anyhow::ensure!(
            acknowledged,
            "fake worker did not acknowledge interrupt cancellation"
        );
        details.push("level 1: fake worker acknowledged interrupt".to_owned());
    }
    for level in levels.iter().copied().filter(|level| *level != 1) {
        let now = Instant::now();
        let mut controller = CancelController::new(Duration::from_secs(10));
        anyhow::ensure!(
            matches!(
                controller.request(request_id, false, now),
                CancelAction::SendInterrupt { .. }
            ),
            "cancel controller did not request interrupt"
        );
        let deadline = match controller.begin_drain(now) {
            CancelAction::DrainUntil(deadline) => deadline,
            action => anyhow::bail!("unexpected cancel drain action: {action:?}"),
        };
        let outcome = if level == 2 {
            controller.completed(CancelLevel::Drain { timeout_ms: 1_000 });
            controller
                .phase_level()
                .expect("completed drain has a level")
        } else {
            anyhow::ensure!(
                matches!(controller.poll(deadline), CancelAction::KillWorker),
                "cancel controller did not escalate an expired drain to kill"
            );
            controller
                .phase_level()
                .expect("killed controller has a level")
        };
        details.push(format!(
            "level {level}: cancel state-machine outcome {outcome:?}"
        ));
    }

    let report = HarnessReport {
        status: "passed",
        scenario: "fake_worker_cancel_and_host_state_machine",
        iterations: levels.len() as u32,
        recoveries: 0,
        generation: supervisor.generation(),
        details,
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    supervisor.shutdown();
    std::fs::remove_dir_all(root)?;
    Ok(())
}

fn zarr_profile(args: ZarrProfileArgs) -> anyhow::Result<()> {
    #[cfg(feature = "in-process-engine")]
    {
        zarr_profile_enabled(args)
    }
    #[cfg(not(feature = "in-process-engine"))]
    {
        let _ = args;
        anyhow::bail!("zarr-profile requires omo-app feature `in-process-engine`")
    }
}

fn zarr_map_profile(args: ZarrMapProfileArgs) -> anyhow::Result<()> {
    #[cfg(feature = "in-process-engine")]
    {
        zarr_map_profile_enabled(args)
    }
    #[cfg(not(feature = "in-process-engine"))]
    {
        let _ = args;
        anyhow::bail!("zarr-map-profile requires omo-app feature `in-process-engine`")
    }
}

fn map_profile_valid_time(reference_utc: &str, lead_h: u32) -> anyhow::Result<String> {
    let reference = omo_protocol::utc::parse_utc_rfc3339(reference_utc)
        .ok_or_else(|| anyhow::anyhow!("invalid reference_time_utc `{reference_utc}`"))?;
    let seconds = i64::from(lead_h)
        .checked_mul(3600)
        .and_then(|delta| reference.checked_add(delta))
        .ok_or_else(|| anyhow::anyhow!("valid_time_utc overflow"))?;
    Ok(omo_protocol::utc::format_utc_rfc3339(seconds))
}

fn map_profile_web_mercator_xy(lon: f64, lat: f64, zoom: u8) -> (u32, u32) {
    let n = f64::from(1u32 << zoom.min(20));
    let x = (((lon + 180.0) / 360.0) * n).floor().clamp(0.0, n - 1.0) as u32;
    let radians = lat.clamp(-85.05, 85.05).to_radians();
    let y = (((1.0 - (radians.tan() + 1.0 / radians.cos()).ln() / std::f64::consts::PI)
        / 2.0)
        * n)
        .floor()
        .clamp(0.0, n - 1.0) as u32;
    (x, y)
}

/// Slippy-map z=5 tiles covering the Shaanxi sample rectangle `[31, 40] x [105, 112]`.
fn map_profile_tiles(zoom: u8) -> Vec<omo_protocol::map::TileCoord> {
    let (x_min, y_north) = map_profile_web_mercator_xy(105.0, 40.0, zoom);
    let (x_max, y_south) = map_profile_web_mercator_xy(112.0, 31.0, zoom);
    let mut tiles = Vec::new();
    for x in x_min.min(x_max)..=x_max.max(x_min) {
        for y in y_north.min(y_south)..=y_north.max(y_south) {
            tiles.push(omo_protocol::map::TileCoord { z: zoom.min(20), x, y });
        }
    }
    tiles
}

fn map_profile_latency(sample: &Value, key: &str) -> Option<u64> {
    (sample.get("status").and_then(Value::as_str) == Some("ok"))
        .then(|| sample.get(key).and_then(Value::as_u64))
        .flatten()
}

fn map_profile_ratio_at_least(count: u64, total: u64, pct: u64) -> bool {
    total > 0 && count.saturating_mul(100) >= total.saturating_mul(pct)
}

fn map_profile_cache_reused(sample: &Value) -> bool {
    sample.get("bytes_read").and_then(Value::as_u64) == Some(0)
        && sample.get("range_requests").and_then(Value::as_u64) == Some(0)
        && sample.get("reused_blocks").and_then(Value::as_u64).unwrap_or(0) > 0
}

fn map_profile_oracle_lead(point: &[Option<f64>], lead_h: u32) -> Option<f64> {
    if lead_h == 0 {
        return None;
    }
    point.get((lead_h - 1) as usize).copied().flatten()
}

#[cfg(feature = "in-process-engine")]
fn map_profile_spawn_worker(
    worker: &std::path::Path,
    config: &Value,
) -> anyhow::Result<(EngineSupervisor, PathBuf)> {
    let root = std::env::temp_dir().join(format!("omo-zarr-map-profile-{}", uuid::Uuid::new_v4()));
    let result_root = root.join("worker-data").join("results");
    if let Err(error) = std::fs::create_dir_all(&result_root) {
        return Err(error.into());
    }
    let mut worker_config = config.clone();
    worker_config["data_dir"] = json!(root.join("worker-data"));
    match EngineSupervisor::start_child(worker, worker_config, &result_root) {
        Ok(supervisor) => Ok((supervisor, root)),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&root);
            Err(error.into())
        }
    }
}

#[cfg(feature = "in-process-engine")]
struct MapProfileContext {
    reference_utc: String,
    catalog_entry: omo_protocol::series::CatalogEntry,
    catalog_version: String,
    oracle_point: Option<Vec<Option<f64>>>,
    timeout: Duration,
}

#[cfg(feature = "in-process-engine")]
impl MapProfileContext {
    fn load_body(&self, lead_h: u32, field_id: &str, run_ref: Option<String>) -> anyhow::Result<Value> {
        let metric = omo_protocol::zarr::ZarrMetric {
            group: omo_protocol::zarr::ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".into(),
            variable: "temperature_2m".into(),
            statistic: omo_protocol::zarr::ZarrStatistic::Mean,
        };
        let req = omo_protocol::map::LoadFieldRequest {
            field_id: field_id.to_owned(),
            catalog_entry: self.catalog_entry.clone(),
            catalog_version: self.catalog_version.clone(),
            run: omo_protocol::map::MapRunSelector::Explicit(self.reference_utc.clone()),
            valid_time_utc: Some(map_profile_valid_time(&self.reference_utc, lead_h)?),
            bbox: omo_protocol::map::MapBbox {
                lat_min: 31.0,
                lat_max: 40.0,
                lon_spans: vec![[105.0, 112.0]],
            },
            force_data_run: false,
            zarr: Some(omo_protocol::map::ZarrMapRequest {
                active_array: metric.array_name.clone(),
                metrics: vec![metric],
                run_ref: run_ref.map(omo_protocol::zarr::RunRef),
                window: omo_protocol::zarr::ZarrLeadWindow {
                    start_h: 1,
                    end_h: 49u32.max(lead_h),
                },
            }),
        };
        Ok(serde_json::to_value(req)?)
    }

    fn truth_at(&self, lead_h: u32) -> Option<f64> {
        self.oracle_point
            .as_ref()
            .and_then(|point| map_profile_oracle_lead(point, lead_h))
    }

    fn cycle(&self, supervisor: &EngineSupervisor, req_base: u64, lead_h: u32, load_body: Value) -> Value {
        let generation = supervisor.generation();
        let cycle_started = Instant::now();
        let expected_valid = load_body
            .get("valid_time_utc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let (kind, load_reply) = match zarr_profile_request(
            supervisor,
            generation,
            req_base,
            "map_load_field",
            load_body,
            self.timeout,
        ) {
            Ok(reply) => reply,
            Err(error) => {
                return json!({
                    "status": "failed", "stage": "map_load_field",
                    "error": format!("{error:#}"), "truth_mismatches": 0, "truth_checked": false
                });
            }
        };
        let load_ms = cycle_started.elapsed().as_millis() as u64;
        if kind != "result" {
            return json!({
                "status": "failed", "stage": "map_load_field",
                "failure": load_reply, "load_ms": load_ms,
                "truth_mismatches": 0, "truth_checked": false
            });
        }
        let parsed: omo_protocol::map::LoadFieldResult =
            match serde_json::from_value(load_reply.clone()) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return json!({
                        "status": "failed", "stage": "map_load_field_parse",
                        "error": error.to_string(), "load_ms": load_ms,
                        "truth_mismatches": 0, "truth_checked": false
                    });
                }
            };
        let scan = &parsed.scan_metrics;
        let region_cells = scan.get("region_cells").and_then(Value::as_u64);
        let bytes_read = scan.get("bytes_read").and_then(Value::as_u64);
        let index_bytes = scan.get("index_bytes").and_then(Value::as_u64);
        let payload_bytes = scan.get("payload_bytes").and_then(Value::as_u64);
        let extra_bytes = scan.get("extra_bytes").and_then(Value::as_u64);
        let reused_blocks = scan.get("reused_blocks").and_then(Value::as_u64);
        let range_requests = scan.get("range_requests").and_then(Value::as_u64);
        let validation_bytes = scan.get("validation_bytes").and_then(Value::as_u64);

        let render_req = omo_protocol::map::RenderTilesRequest {
            result_id: format!("map-render-{req_base}"),
            field_id: Some(parsed.field_id.clone()),
            revision: 1,
            color_scale: omo_protocol::map::ColorScale {
                palette: "viridis".into(),
                min: parsed.stats.min,
                max: parsed.stats.max.max(parsed.stats.min + 1.0),
            },
            layers: vec![omo_protocol::map::RenderLayerRequest {
                layer_id: "forecast".into(),
                kind: omo_protocol::map::RenderLayerKind::ForecastField,
                path: None,
            }],
            tiles: map_profile_tiles(5),
        };
        let render_body = serde_json::to_value(&render_req).unwrap_or_else(|_| json!({}));
        let render_started = Instant::now();
        let render_result = zarr_profile_request(
            supervisor,
            generation,
            req_base + 1,
            "map_render_tiles",
            render_body,
            self.timeout,
        );
        let render_ms = render_started.elapsed().as_millis() as u64;
        let submit_to_rendered_ms = cycle_started.elapsed().as_millis() as u64;
        let run_ref = parsed.zarr.as_ref().map(|z| z.run_ref.0.clone());
        let valid_time_utc = parsed.valid_time_utc.clone();
        let reference_time_utc = parsed.run.reference_time_utc.clone();
        let time_label_ok = !expected_valid.is_empty() && valid_time_utc == expected_valid;

        let (render_ok, render_error): (bool, Option<Value>) = match render_result {
            Ok((render_kind, render_reply)) if render_kind == "result" => {
                match serde_json::from_value::<omo_protocol::map::RenderTilesResult>(render_reply) {
                    Ok(rendered) if rendered.layer_errors.is_empty() && !rendered.tiles.is_empty() => {
                        (true, None)
                    }
                    Ok(rendered) => (false, Some(json!({"layer_errors": rendered.layer_errors}))),
                    Err(error) => (false, Some(json!({"parse_error": error.to_string()}))),
                }
            }
            Ok((_, reply)) => (false, Some(reply)),
            Err(error) => (false, Some(json!({"error": format!("{error:#}")}))),
        };

        let inspect_req = omo_protocol::map::InspectRequest {
            field_id: parsed.field_id.clone(),
            latitude: 34.3,
            longitude: 108.9,
            max_distance_m: 20_000,
        };
        let inspect_body = serde_json::to_value(&inspect_req).unwrap_or_else(|_| json!({}));
        let inspect_result =
            zarr_profile_request(supervisor, generation, req_base + 2, "map_inspect", inspect_body, self.timeout);
        let mut inspect_value = None;
        let mut inspect_stale = None;
        let mut inspect_error = None;
        match inspect_result {
            Ok((inspect_kind, inspect_reply)) if inspect_kind == "result" => {
                match serde_json::from_value::<omo_protocol::map::InspectResult>(inspect_reply) {
                    Ok(inspected) => match inspected.sample {
                        omo_protocol::map::ForecastSampleState::Value {
                            value, stale, ..
                        } => {
                            inspect_value = Some(value);
                            inspect_stale = Some(stale);
                        }
                        other => inspect_error = Some(json!({"sample": format!("{other:?}")})),
                    },
                    Err(error) => inspect_error = Some(json!({"parse_error": error.to_string()})),
                }
            }
            Ok((_, reply)) => inspect_error = Some(reply),
            Err(error) => inspect_error = Some(json!({"error": format!("{error:#}")})),
        }

        let truth_point = self.truth_at(lead_h);
        let truth_checked = truth_point.is_some() && inspect_value.is_some();
        let truth_mismatches = match (truth_point, inspect_value) {
            (Some(expected), Some(actual)) if (f64::from(actual) - expected).abs() < 1e-3 => 0u64,
            (None, _) => 0u64,
            _ => 1u64,
        };
        let status = if render_ok
            && time_label_ok
            && truth_mismatches == 0
            && inspect_stale == Some(false)
            && region_cells.is_some_and(|cells| cells > 0)
        {
            "ok"
        } else {
            "incomplete"
        };

        json!({
            "status": status,
            "lead_h": lead_h,
            "field_id": parsed.field_id,
            "valid_time_utc": valid_time_utc,
            "expected_valid_time_utc": expected_valid,
            "time_label_ok": time_label_ok,
            "reference_time_utc": reference_time_utc,
            "run_ref": run_ref,
            "load_ms": load_ms,
            "render_ms": render_ms,
            "submit_to_rendered_ms": submit_to_rendered_ms,
            "region_cells": region_cells,
            "bytes_read": bytes_read,
            "index_bytes": index_bytes,
            "payload_bytes": payload_bytes,
            "extra_bytes": extra_bytes,
            "reused_blocks": reused_blocks,
            "range_requests": range_requests,
            "validation_bytes": validation_bytes,
            "group_cache_hit": scan.get("group_cache_hit").and_then(Value::as_bool),
            "catalog_ms": scan.get("catalog_ms").and_then(Value::as_u64),
            "resolve_ms": scan.get("resolve_ms").and_then(Value::as_u64),
            "chunk_read_ms": scan.get("chunk_read_ms").and_then(Value::as_u64),
            "scan_duration_ms": scan.get("duration_ms").and_then(Value::as_u64),
            "render_ok": render_ok,
            "render_error": render_error,
            "inspect_value_k": inspect_value.map(f64::from),
            "oracle_value_k": truth_point,
            "inspect_stale": inspect_stale,
            "inspect_error": inspect_error,
            "truth_checked": truth_checked,
            "truth_mismatches": truth_mismatches
        })
    }

}

#[cfg(feature = "in-process-engine")]
fn zarr_map_profile_enabled(args: ZarrMapProfileArgs) -> anyhow::Result<()> {
    let config: Value = serde_json::from_slice(&std::fs::read(&args.config)?)?;
    let input: Value = serde_json::from_slice(&std::fs::read(&args.live_input)?)?;
    let reference_utc = input
        .get("discover")
        .and_then(|discover| discover.pointer("/run/reference_time_utc"))
        .and_then(Value::as_str)
        .unwrap_or("2026-12-22T00:00:00Z")
        .to_owned();
    let catalog_entry: omo_protocol::series::CatalogEntry = serde_json::from_value(
        input
            .pointer("/series/catalog_entry")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("live input omitted series.catalog_entry"))?,
    )?;
    let catalog_version = input
        .pointer("/series/catalog_version")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("live input omitted series.catalog_version"))?
        .to_owned();
    let oracle_point = match &args.reference_file {
        Some(path) => {
            let oracle: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let points: Vec<Option<f64>> = serde_json::from_value(
                oracle
                    .get("point")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("oracle omitted `point` series"))?,
            )?;
            anyhow::ensure!(points.len() >= 49, "oracle point series has fewer than 49 leads");
            Some(points)
        }
        None => None,
    };
    let ctx = MapProfileContext {
        reference_utc,
        catalog_entry,
        catalog_version,
        oracle_point,
        timeout: Duration::from_secs(args.timeout_s),
    };
    let mode_name = match args.mode {
        ZarrMapProfileMode::Cold => "cold",
        ZarrMapProfileMode::Switch => "switch",
        ZarrMapProfileMode::Reuse => "reuse",
        ZarrMapProfileMode::Sc002 => "sc002",
    };

    match args.mode {
        ZarrMapProfileMode::Cold => {
            let mut loads = Vec::new();
            let mut renders = Vec::new();
            let mut totals = Vec::new();
            let mut downloads = Vec::new();
            let mut successes = 0u64;
            let mut truth_mismatches = 0u64;
            let mut truth_checked = 0u64;
            for sample in 1..=args.iterations {
                let (mut supervisor, root) =
                    map_profile_spawn_worker(&args.worker, &config)?;
                let result = ctx.load_body(args.lead_h, "map-cold-field", None);
                let mut cycle = match result {
                    Ok(body) => ctx.cycle(&supervisor, u64::from(sample) * 10 + 1, args.lead_h, body),
                    Err(error) => json!({"status": "failed", "error": error.to_string()}),
                };
                supervisor.shutdown();
                let _ = std::fs::remove_dir_all(&root);
                cycle["kind"] = json!("map_sample");
                cycle["mode"] = json!(mode_name);
                cycle["sample"] = json!(sample);
                if cycle.get("status").and_then(Value::as_str) == Some("ok") {
                    successes += 1;
                }
                loads.push(map_profile_latency(&cycle, "load_ms"));
                renders.push(map_profile_latency(&cycle, "render_ms"));
                totals.push(map_profile_latency(&cycle, "submit_to_rendered_ms"));
                downloads.push(
                    cycle
                        .get("bytes_read")
                        .and_then(Value::as_u64)
                        .filter(|_| cycle.get("status").and_then(Value::as_str) == Some("ok")),
                );
                truth_mismatches += cycle
                    .get("truth_mismatches")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                truth_checked += u64::from(
                    cycle
                        .get("truth_checked")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
                println!("{}", serde_json::to_string(&cycle)?);
            }
            let max_download = downloads.iter().flatten().copied().max();
            let all_downloads_within = max_download.is_some_and(|max| max <= 2_000_000)
                && downloads.iter().flatten().count() > 0
                && downloads.iter().flatten().all(|bytes| *bytes <= 2_000_000);
            let summary = json!({
                "kind": "summary",
                "scenario": "native_zarr_map_first_worker",
                "mode": mode_name,
                "lead_h": args.lead_h,
                "bbox": [31.0, 40.0, 105.0, 112.0],
                "attempts": args.iterations,
                "successes": successes,
                "failures": args.iterations as u64 - successes,
                "success_ratio_percent": 100.0 * successes as f64 / f64::from(args.iterations),
                "success_ratio_at_least_95": map_profile_ratio_at_least(successes, u64::from(args.iterations), 95),
                "median_load_ms": nearest_rank_ms(&loads, 50),
                "p95_load_ms": nearest_rank_ms(&loads, 95),
                "median_render_ms": nearest_rank_ms(&renders, 50),
                "p95_render_ms": nearest_rank_ms(&renders, 95),
                "median_submit_to_rendered_ms": nearest_rank_ms(&totals, 50),
                "p95_submit_to_rendered_ms": nearest_rank_ms(&totals, 95),
                "max_download_bytes": max_download,
                "download_limit_bytes": 2_000_000,
                "all_downloads_within_limit": all_downloads_within,
                "truth_checked": truth_checked,
                "truth_mismatches_total": truth_mismatches,
                "scope": "worker map_load_field and map_render_tiles (arena blocks) wall time, plus untimed map_inspect truth spot-check; excludes desktop UI compositing"
            });
            println!("{}", serde_json::to_string(&summary)?);
            Ok(())
        }
        ZarrMapProfileMode::Sc002 => {
            let (mut supervisor, root) = map_profile_spawn_worker(&args.worker, &config)?;
            let (cache_kind, _) = zarr_profile_request(
                &supervisor,
                supervisor.generation(),
                900_000,
                "zarr_cache",
                json!({"action": "configure", "enabled": true, "capacity_bytes": 134_217_728}),
                ctx.timeout,
            )?;
            anyhow::ensure!(cache_kind == "result", "sc002 map cache configure failed");
            let warm_body = ctx.load_body(args.lead_h, "sc002-warm", None)?;
            let warmup = ctx.cycle(&supervisor, 1, args.lead_h, warm_body);
            anyhow::ensure!(
                warmup.get("status").and_then(Value::as_str) == Some("ok"),
                "sc002 map warmup failed: {warmup}"
            );
            println!(
                "{}",
                serde_json::to_string(&json!({"kind": "warmup", "result": warmup}))?
            );
            let run_ref = warmup
                .get("run_ref")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut loads = Vec::new();
            let mut renders = Vec::new();
            let mut totals = Vec::new();
            let mut downloads = Vec::new();
            let mut successes = 0u64;
            let mut precondition_samples = 0u64;
            let mut truth_mismatches = 0u64;
            let mut truth_checked = 0u64;
            for sample in 1..=args.iterations {
                let clear_req = 900_000 + u64::from(sample);
                let (clear_kind, _) = zarr_profile_request(
                    &supervisor,
                    supervisor.generation(),
                    clear_req,
                    "zarr_cache",
                    json!({"action": "clear"}),
                    ctx.timeout,
                )?;
                anyhow::ensure!(clear_kind == "result", "sc002 map cache clear failed");
                let body = ctx.load_body(
                    args.lead_h,
                    &format!("sc002-field-{sample}"),
                    run_ref.clone(),
                )?;
                let mut cycle =
                    ctx.cycle(&supervisor, u64::from(sample) * 10 + 1, args.lead_h, body);
                let group_hit =
                    cycle.get("group_cache_hit").and_then(Value::as_bool) == Some(true);
                let bytes = cycle.get("bytes_read").and_then(Value::as_u64).unwrap_or(0);
                let precondition = group_hit && bytes > 0;
                if precondition {
                    precondition_samples += 1;
                } else if cycle.get("status").and_then(Value::as_str) == Some("ok") {
                    cycle["status"] = json!("incomplete");
                    cycle["precondition_unmet"] =
                        json!({"group_cache_hit": group_hit, "bytes_read": bytes});
                }
                if cycle.get("status").and_then(Value::as_str) == Some("ok") {
                    successes += 1;
                }
                loads.push(map_profile_latency(&cycle, "load_ms"));
                renders.push(map_profile_latency(&cycle, "render_ms"));
                totals.push(map_profile_latency(&cycle, "submit_to_rendered_ms"));
                downloads.push(
                    cycle
                        .get("bytes_read")
                        .and_then(Value::as_u64)
                        .filter(|_| cycle.get("status").and_then(Value::as_str) == Some("ok")),
                );
                truth_mismatches += cycle
                    .get("truth_mismatches")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                truth_checked += u64::from(
                    cycle
                        .get("truth_checked")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
                cycle["kind"] = json!("map_sample");
                cycle["mode"] = json!(mode_name);
                cycle["sample"] = json!(sample);
                cycle["sc002_precondition"] = json!(precondition);
                println!("{}", serde_json::to_string(&cycle)?);
            }
            supervisor.shutdown();
            let _ = std::fs::remove_dir_all(&root);
            let max_download = downloads.iter().flatten().copied().max();
            let all_downloads_within = max_download.is_some_and(|max| max <= 2_000_000)
                && downloads.iter().flatten().count() > 0
                && downloads.iter().flatten().all(|bytes| *bytes <= 2_000_000);
            let median_total = nearest_rank_ms(&totals, 50);
            let summary = json!({
                "kind": "summary",
                "scenario": "native_zarr_map_sc002_worker",
                "mode": mode_name,
                "lead_h": args.lead_h,
                "bbox": [31.0, 40.0, 105.0, 112.0],
                "attempts": args.iterations,
                "successes": successes,
                "failures": args.iterations as u64 - successes,
                "sc002_precondition_samples": precondition_samples,
                "sc002_precondition_met": precondition_samples == u64::from(args.iterations),
                "success_ratio_percent": 100.0 * successes as f64 / f64::from(args.iterations),
                "success_ratio_at_least_95": map_profile_ratio_at_least(successes, u64::from(args.iterations), 95),
                "median_load_ms": nearest_rank_ms(&loads, 50),
                "p95_load_ms": nearest_rank_ms(&loads, 95),
                "median_render_ms": nearest_rank_ms(&renders, 50),
                "p95_render_ms": nearest_rank_ms(&renders, 95),
                "median_submit_to_rendered_ms": median_total,
                "p95_submit_to_rendered_ms": nearest_rank_ms(&totals, 95),
                "sc002_median_4s_met": median_total.is_some_and(|ms| ms <= 4_000),
                "max_download_bytes": max_download,
                "download_limit_bytes": 2_000_000,
                "all_downloads_within_limit": all_downloads_within,
                "truth_checked": truth_checked,
                "truth_mismatches_total": truth_mismatches,
                "scope": "SC-002 precondition: session catalog/coords warm (group_cache_hit=true) and inner-block cache cleared before each sample (target values not held); worker map_load_field + map_render_tiles wall time, excludes desktop UI compositing"
            });
            println!("{}", serde_json::to_string(&summary)?);
            Ok(())
        }
        ZarrMapProfileMode::Switch => {
            let (mut supervisor, root) = map_profile_spawn_worker(&args.worker, &config)?;
            let first_body = ctx.load_body(1, "switch-field", None)?;
            let first = ctx.cycle(&supervisor, 1, 1, first_body);
            anyhow::ensure!(
                first.get("status").and_then(Value::as_str) == Some("ok"),
                "initial warm load failed: {first}"
            );
            let run_ref = first
                .get("run_ref")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("initial load omitted run_ref"))?;
            let log = json!({
                "kind": "warmup", "phase": "start-hour-1", "result": first
            });
            println!("{}", serde_json::to_string(&log)?);
            // Preload hours 2..=49 once so region inner blocks for the sequence are local.
            let mut warmup_req = 100u64;
            for lead_h in 2..=49u32 {
                let body = ctx.load_body(lead_h, "switch-field", Some(run_ref.clone()))?;
                let cycle = ctx.cycle(&supervisor, warmup_req, lead_h, body);
                warmup_req += 10;
                let log = json!({
                    "kind": "warmup", "phase": "preload", "lead_h": lead_h,
                    "status": cycle.get("status").cloned().unwrap_or(Value::Null),
                    "submit_to_rendered_ms": cycle.get("submit_to_rendered_ms").cloned().unwrap_or(Value::Null)
                });
                println!("{}", serde_json::to_string(&log)?);
            }

            let mut sequences: Vec<Vec<Value>> = Vec::new();
            let mut req_id = 10_000u64;
            for sequence in 1..=args.iterations {
                let reset_body = ctx.load_body(1, "switch-field", Some(run_ref.clone()))?;
                let reset = ctx.cycle(&supervisor, req_id, 1, reset_body);
                req_id += 10;
                let log = json!({
                    "kind": "warmup", "phase": "sequence-reset", "sequence": sequence,
                    "status": reset.get("status").cloned().unwrap_or(Value::Null)
                });
                println!("{}", serde_json::to_string(&log)?);
                let mut steps = Vec::new();
                for lead_h in 2..=49u32 {
                    let body = ctx.load_body(lead_h, "switch-field", Some(run_ref.clone()))?;
                    let mut cycle = ctx.cycle(&supervisor, req_id, lead_h, body);
                    req_id += 10;
                    cycle["kind"] = json!("map_sample");
                    cycle["mode"] = json!("switch");
                    cycle["sequence"] = json!(sequence);
                    cycle["step"] = json!(lead_h - 1);
                    cycle["from_lead"] = json!(lead_h - 1);
                    cycle["to_lead"] = json!(lead_h);
                    cycle["is_cross_48_to_49"] = json!(lead_h == 49);
                    println!("{}", serde_json::to_string(&cycle)?);
                    steps.push(cycle);
                }
                sequences.push(steps);
            }
            supervisor.shutdown();
            let _ = std::fs::remove_dir_all(&root);

            let mut sequence_summaries = Vec::new();
            let mut all_switch_latencies = Vec::new();
            let mut cross_latencies = Vec::new();
            let mut under_total = 0u64;
            let mut transitions_total = 0u64;
            let mut sequences_meeting_95 = 0u64;
            let mut wrong_time_total = 0u64;
            let mut truth_mismatches_total = 0u64;
            let mut truth_checked_total = 0u64;
            for (index, steps) in sequences.iter().enumerate() {
                let mut under = 0u64;
                let mut wrong = 0u64;
                let mut cross_ms = None;
                for step in steps {
                    transitions_total += 1;
                    if map_profile_latency(step, "submit_to_rendered_ms").is_some_and(|ms| ms < 100) {
                        under += 1;
                        under_total += 1;
                    }
                    all_switch_latencies.push(map_profile_latency(step, "submit_to_rendered_ms"));
                    if !step
                        .get("time_label_ok")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        wrong += 1;
                        wrong_time_total += 1;
                    }
                    if step
                        .get("is_cross_48_to_49")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        cross_ms = map_profile_latency(step, "submit_to_rendered_ms");
                        cross_latencies.push(cross_ms);
                    }
                    truth_mismatches_total += step
                        .get("truth_mismatches")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    truth_checked_total += u64::from(
                        step.get("truth_checked").and_then(Value::as_bool).unwrap_or(false),
                    );
                }
                let meets_95 = map_profile_ratio_at_least(under, steps.len() as u64, 95);
                if meets_95 {
                    sequences_meeting_95 += 1;
                }
                sequence_summaries.push(json!({
                    "sequence": index + 1,
                    "transitions": steps.len(),
                    "under_100ms": under,
                    "meets_95_percent": meets_95,
                    "wrong_time_labels": wrong,
                    "cross_48_to_49_ms": cross_ms
                }));
            }
            let cross_vec: Vec<Option<u64>> = cross_latencies;
            let summary = json!({
                "kind": "summary",
                "scenario": "native_zarr_map_hour_switch",
                "mode": mode_name,
                "sequences": args.iterations,
                "transitions_per_sequence": 48,
                "transitions_total": transitions_total,
                "under_100ms_total": under_total,
                "under_100ms_percent": 100.0 * under_total as f64 / transitions_total.max(1) as f64,
                "sequences_meeting_95_percent": sequences_meeting_95,
                "wrong_time_labels_total": wrong_time_total,
                "truth_checked_total": truth_checked_total,
                "truth_mismatches_total": truth_mismatches_total,
                "median_switch_ms": nearest_rank_ms(&all_switch_latencies, 50),
                "p95_switch_ms": nearest_rank_ms(&all_switch_latencies, 95),
                "cross_48_to_49_median_ms": nearest_rank_ms(&cross_vec, 50),
                "cross_48_to_49_values_ms": cross_vec,
                "sequence_details": sequence_summaries,
                "sc004_switch_ratio_met": sequences_meeting_95 == u64::from(args.iterations),
                "sc004_zero_wrong_time_labels": wrong_time_total == 0,
                "sc004_spot_reads_match": truth_checked_total > 0 && truth_mismatches_total == 0,
                "scope": "worker map_load_field + map_render_tiles wall time after region preloading, with untimed post-switch map_inspect truth read; excludes desktop UI compositing"
            });
            println!("{}", serde_json::to_string(&summary)?);
            Ok(())
        }
        ZarrMapProfileMode::Reuse => {
            let (mut supervisor, root) = map_profile_spawn_worker(&args.worker, &config)?;
            let (cache_kind, cache_reply) = zarr_profile_request(
                &supervisor,
                supervisor.generation(),
                1,
                "zarr_cache",
                json!({"action": "configure", "enabled": true, "capacity_bytes": 134_217_728}),
                ctx.timeout,
            )?;
            let log = json!({
                "kind": "cache_config", "reply_kind": cache_kind, "body": cache_reply
            });
            println!("{}", serde_json::to_string(&log)?);
            let mut samples = Vec::new();
            let mut run_ref: Option<String> = None;
            for pass in 1..=3u32 {
                let body = ctx.load_body(args.lead_h, &format!("reuse-field-{pass}"), run_ref.clone())?;
                let mut cycle = ctx.cycle(&supervisor, u64::from(pass) * 100, args.lead_h, body);
                if run_ref.is_none() {
                    run_ref = cycle
                        .get("run_ref")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                let cache_reused = pass > 1 && map_profile_cache_reused(&cycle);
                cycle["kind"] = json!("reuse_sample");
                cycle["pass"] = json!(pass);
                cycle["cache_reused"] = json!(cache_reused);
                println!("{}", serde_json::to_string(&cycle)?);
                samples.push(cycle);
            }
            supervisor.shutdown();
            let _ = std::fs::remove_dir_all(&root);
            let reuse_verified = samples.len() == 3
                && samples[1].get("cache_reused").and_then(Value::as_bool) == Some(true)
                && samples[2].get("cache_reused").and_then(Value::as_bool) == Some(true)
                && samples[1].get("status").and_then(Value::as_str) == Some("ok")
                && samples[2].get("status").and_then(Value::as_str) == Some("ok");
            let summary = json!({
                "kind": "summary",
                "scenario": "native_zarr_map_cache_reuse",
                "mode": mode_name,
                "lead_h": args.lead_h,
                "reuse_verified": reuse_verified,
                "samples": samples.iter().map(|sample| json!({
                    "pass": sample.get("pass").cloned().unwrap_or(Value::Null),
                    "status": sample.get("status").cloned().unwrap_or(Value::Null),
                    "bytes_read": sample.get("bytes_read").cloned().unwrap_or(Value::Null),
                    "range_requests": sample.get("range_requests").cloned().unwrap_or(Value::Null),
                    "reused_blocks": sample.get("reused_blocks").cloned().unwrap_or(Value::Null),
                    "validation_bytes": sample.get("validation_bytes").cloned().unwrap_or(Value::Null),
                    "submit_to_rendered_ms": sample.get("submit_to_rendered_ms").cloned().unwrap_or(Value::Null),
                    "cache_reused": sample.get("cache_reused").cloned().unwrap_or(Value::Null),
                })).collect::<Vec<_>>(),
                "scope": "distinct field_id per pass so worker field cache cannot serve; measures inner-block cache reuse and separates validation metadata bytes"
            });
            println!("{}", serde_json::to_string(&summary)?);
            Ok(())
        }
    }
}

#[cfg(feature = "in-process-engine")]
fn profile_station_count(series: &Value) -> anyhow::Result<usize> {
    let path = series
        .get("stations_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("series request must contain a local stations_ref"))?;
    let stations = std::fs::read_to_string(path)?;
    let count = stations
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
        .saturating_sub(1);
    anyhow::ensure!(count > 0, "station file contains no station records");
    Ok(count)
}

#[cfg(feature = "in-process-engine")]
fn zarr_profile_enabled(args: ZarrProfileArgs) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};

    anyhow::ensure!(
        args.start_h <= args.end_h,
        "--start-h must be less than or equal to --end-h"
    );
    let config: Value = serde_json::from_slice(&std::fs::read(&args.config)?)?;
    let input: Value = serde_json::from_slice(&std::fs::read(&args.live_input)?)?;
    let discover_body = input
        .get("discover")
        .filter(|body| body.is_object())
        .ok_or_else(|| anyhow::anyhow!("live input must contain a Zarr discover request"))?;
    let mut series_template = input
        .get("series")
        .filter(|body| body.is_object())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("live input must contain a Zarr series request"))?;
    if let Some(station_file) = &args.station_file {
        let path = std::fs::canonicalize(station_file)?;
        let bytes = std::fs::read(&path)?;
        series_template["stations_ref"] = json!(path.to_string_lossy());
        series_template["stations_sha256"] = json!(format!("{:x}", Sha256::digest(&bytes)));
    }
    anyhow::ensure!(
        series_template.get("window").is_some_and(Value::is_object),
        "series request must contain a window object"
    );
    series_template["window"]["start_h"] = json!(args.start_h);
    series_template["window"]["end_h"] = json!(args.end_h);
    series_template["max_distance_m"] = json!(args.max_distance_m);
    series_template["limits"] = json!({"rows": 100_000, "bytes": 67_108_864});
    let station_count = profile_station_count(&series_template)?;
    let truth_values = if let Some(path) = &args.reference_file {
        let reference: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let station_path = series_template["stations_ref"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("series request omitted stations_ref"))?;
        let metric = discover_body
            .pointer("/metrics/0/variable")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("discovery request omitted its selected metric"))?;
        Some(profile_truth_values(
            &reference,
            std::path::Path::new(station_path),
            station_count,
            metric,
            args.start_h,
            args.end_h,
        )?)
    } else {
        None
    };

    let mode = zarr_profile_mode_name(args.mode);
    let mut end_to_end_latencies = Vec::with_capacity(args.iterations as usize);
    let mut series_latencies = Vec::with_capacity(args.iterations as usize);
    let mut discovery_latencies = Vec::with_capacity(args.iterations as usize);
    let mut download_bytes = Vec::with_capacity(args.iterations as usize);
    let mut total_scheduler_retries = 0u64;
    let mut successes = 0u32;
    let mut group_cache_hit_samples = 0u64;
    let mut uncached_target_samples = 0u64;
    match args.mode {
        ZarrProfileMode::Cold => {
            for sample in 1..=args.iterations {
                let result = zarr_profile_cold_sample(
                    &args.worker,
                    &config,
                    discover_body,
                    &series_template,
                    station_count,
                    args.timeout_s,
                    mode,
                    sample,
                    truth_values.as_deref(),
                );
                record_zarr_profile_sample(
                    result,
                    &mut end_to_end_latencies,
                    &mut series_latencies,
                    &mut discovery_latencies,
                    &mut download_bytes,
                    &mut total_scheduler_retries,
                    &mut successes,
                    &mut group_cache_hit_samples,
                    &mut uncached_target_samples,
                )?;
            }
        }
        ZarrProfileMode::Warm => {
            let root =
                std::env::temp_dir().join(format!("omo-zarr-profile-{}", uuid::Uuid::new_v4()));
            let result_root = root.join("worker-data").join("results");
            if let Err(error) = std::fs::create_dir_all(&result_root) {
                let _ = std::fs::remove_dir_all(&root);
                return Err(error.into());
            }
            let mut worker_config = config;
            worker_config["data_dir"] = json!(root.join("worker-data"));
            let mut supervisor =
                match EngineSupervisor::start_child(&args.worker, worker_config, &result_root) {
                    Ok(supervisor) => supervisor,
                    Err(error) => {
                        let _ = std::fs::remove_dir_all(&root);
                        return Err(error.into());
                    }
                };
            let samples = (|| -> anyhow::Result<()> {
                let warmup = zarr_profile_sample(
                    &supervisor,
                    discover_body,
                    &series_template,
                    station_count,
                    Duration::from_secs(args.timeout_s),
                    mode,
                    args.iterations + 1,
                    Instant::now(),
                    truth_values.as_deref(),
                );
                anyhow::ensure!(
                    warmup.get("status").and_then(Value::as_str) == Some("ok"),
                    "warm profile initialization failed: {warmup}"
                );
                let mut warmup = warmup;
                warmup["kind"] = json!("warmup");
                println!("{}", serde_json::to_string(&warmup)?);
                for sample in 1..=args.iterations {
                    let started = Instant::now();
                    let result = zarr_profile_sample(
                        &supervisor,
                        discover_body,
                        &series_template,
                        station_count,
                        Duration::from_secs(args.timeout_s),
                        mode,
                        sample,
                        started,
                        truth_values.as_deref(),
                    );
                    record_zarr_profile_sample(
                        result,
                        &mut end_to_end_latencies,
                        &mut series_latencies,
                        &mut discovery_latencies,
                        &mut download_bytes,
                        &mut total_scheduler_retries,
                        &mut successes,
                        &mut group_cache_hit_samples,
                        &mut uncached_target_samples,
                    )?;
                }
                Ok(())
            })();
            supervisor.shutdown();
            let cleanup = std::fs::remove_dir_all(root);
            samples?;
            cleanup?;
        }
        ZarrProfileMode::Sc002 => {
            let root = std::env::temp_dir()
                .join(format!("omo-zarr-sc002-{}", uuid::Uuid::new_v4()));
            let result_root = root.join("worker-data").join("results");
            std::fs::create_dir_all(&result_root)?;
            let mut worker_config = config.clone();
            worker_config["data_dir"] = json!(root.join("worker-data"));
            let mut supervisor =
                EngineSupervisor::start_child(&args.worker, worker_config, &result_root)?;
            let run = (|| -> anyhow::Result<()> {
                let (configure_kind, _) = zarr_profile_request(
                    &supervisor,
                    supervisor.generation(),
                    900_000,
                    "zarr_cache",
                    json!({"action": "configure", "enabled": true, "capacity_bytes": 134_217_728}),
                    Duration::from_secs(args.timeout_s),
                )?;
                anyhow::ensure!(configure_kind == "result", "sc002 series cache configure failed");
                let warmup = zarr_profile_sample(
                    &supervisor,
                    discover_body,
                    &series_template,
                    station_count,
                    Duration::from_secs(args.timeout_s),
                    mode,
                    0,
                    Instant::now(),
                    truth_values.as_deref(),
                );
                anyhow::ensure!(
                    warmup.get("status").and_then(Value::as_str) == Some("ok"),
                    "sc002 series warmup failed: {warmup}"
                );
                let warmup_metrics = warmup
                    .pointer("/zarr/metrics")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("sc002 warmup omitted zarr metrics"))?;
                let metric_count = warmup_metrics.as_array().map_or(0, Vec::len);
                let expected_rows = (station_count as u64)
                    .saturating_mul(u64::from(args.end_h - args.start_h + 1))
                    .saturating_mul(metric_count as u64);
                let mut warmup = warmup;
                warmup["kind"] = json!("warmup");
                println!("{}", serde_json::to_string(&warmup)?);
                for sample in 1..=args.iterations {
                    let (clear_kind, _) = zarr_profile_request(
                        &supervisor,
                        supervisor.generation(),
                        900_000 + u64::from(sample),
                        "zarr_cache",
                        json!({"action": "clear"}),
                        Duration::from_secs(args.timeout_s),
                    )?;
                    anyhow::ensure!(clear_kind == "result", "sc002 series cache clear failed");
                    let mut series = series_template.clone();
                    series["zarr"] = json!({"metrics": warmup_metrics, "run_ref": null});
                    series["result_id"] = json!(format!("zarr-profile-sc002-{sample}"));
                    let timeout = Duration::from_secs(args.timeout_s);
                    let cycle_started = Instant::now();
                    let series_started = Instant::now();
                    let response = zarr_profile_request(
                        &supervisor,
                        supervisor.generation(),
                        u64::from(sample).saturating_mul(2).saturating_add(1),
                        "series",
                        series,
                        timeout,
                    );
                    let series_roundtrip_ms = series_started.elapsed().as_millis() as u64;
                    let mut result = match response {
                        Ok((kind, body)) if kind == "result" => {
                            let rows = body.pointer("/result_ref/rows").and_then(Value::as_u64);
                            let truncated = body
                                .pointer("/result_ref/truncated")
                                .and_then(Value::as_bool);
                            let result_counts = body
                                .get("result_ref")
                                .and_then(|reference| profile_result_counts(reference, truth_values.as_deref()).ok());
                            let missing_values = result_counts.map(|counts| counts.0);
                            let truth_mismatches = result_counts.and_then(|counts| counts.1);
                            let complete = profile_complete(rows, expected_rows, truncated)
                                && missing_values.is_some()
                                && truth_values.as_ref().is_none_or(|_| truth_mismatches == Some(0));
                            let end_to_end_ms = cycle_started.elapsed().as_millis() as u64;
                            let download_bytes =
                                body.get("scan_metrics").and_then(profile_download_bytes);
                            json!({
                                "kind": "sample",
                                "scenario": "native_zarr_series_worker_roundtrip",
                                "mode": mode,
                                "sample": sample,
                                "status": if complete { "ok" } else { "incomplete" },
                                "worker_generation": supervisor.generation(),
                                "discovery_ms": 0,
                                "series_roundtrip_ms": series_roundtrip_ms,
                                "end_to_end_ms": end_to_end_ms,
                                "rows": rows,
                                "expected_rows": expected_rows,
                                "missing_values": missing_values,
                                "truth_checked_values": truth_values.as_ref().map(|values| values.len()),
                                "truth_mismatches": truth_mismatches,
                                "truncated": truncated,
                                "download_bytes": download_bytes,
                                "scan_metrics": body.get("scan_metrics").cloned(),
                            })
                        }
                        Ok((kind, body)) => json!({
                            "kind": "sample",
                            "scenario": "native_zarr_series_worker_roundtrip",
                            "mode": mode,
                            "sample": sample,
                            "status": "failed",
                            "worker_generation": supervisor.generation(),
                            "discovery_ms": 0,
                            "series_roundtrip_ms": series_roundtrip_ms,
                            "end_to_end_ms": cycle_started.elapsed().as_millis() as u64,
                            "failure_stage": "series",
                            "response_kind": kind,
                            "download_bytes": body.get("scan_metrics").and_then(profile_download_bytes),
                            "scan_metrics": body.get("scan_metrics").cloned(),
                            "failure": body
                        }),
                        Err(error) => json!({
                            "kind": "sample",
                            "scenario": "native_zarr_series_worker_roundtrip",
                            "mode": mode,
                            "sample": sample,
                            "status": "failed",
                            "worker_generation": supervisor.generation(),
                            "discovery_ms": 0,
                            "series_roundtrip_ms": series_roundtrip_ms,
                            "end_to_end_ms": cycle_started.elapsed().as_millis() as u64,
                            "failure_stage": "series",
                            "error": format!("{error:#}")
                        }),
                    };
                    let group_hit = result
                        .pointer("/scan_metrics/group_cache_hit")
                        .and_then(Value::as_bool)
                        == Some(true);
                    let bytes = result
                        .get("download_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if result.get("status").and_then(Value::as_str) == Some("ok")
                        && !(group_hit && bytes > 0)
                    {
                        result["status"] = json!("incomplete");
                        result["precondition_unmet"] =
                            json!({"group_cache_hit": group_hit, "download_bytes": bytes});
                    }
                    record_zarr_profile_sample(
                        result,
                        &mut end_to_end_latencies,
                        &mut series_latencies,
                        &mut discovery_latencies,
                        &mut download_bytes,
                        &mut total_scheduler_retries,
                        &mut successes,
                        &mut group_cache_hit_samples,
                        &mut uncached_target_samples,
                    )?;
                }
                Ok(())
            })();
            supervisor.shutdown();
            let cleanup = std::fs::remove_dir_all(&root);
            run?;
            cleanup?;
        }
    }
    let failures = args.iterations - successes;
    let max_download_bytes = download_bytes.iter().flatten().copied().max();
    let download_limit_bytes =
        profile_download_limit_bytes(station_count, args.start_h, args.end_h);
    let (all_downloads_within_limit, measured_downloads) =
        profile_downloads_within_limit(&download_bytes, download_limit_bytes);
    let (concurrency_limit, concurrency_source) = profile_concurrency();
    let (merge_ranges_enabled, merge_ranges_source) = profile_merge_ranges();
    let summary = json!({
        "kind": "summary",
        "scenario": "native_zarr_series_worker_roundtrip",
        "mode": mode,
        "attempts": args.iterations,
        "group_cache_hit_samples": group_cache_hit_samples,
        "uncached_target_samples": uncached_target_samples,
        "sc002_worker_precondition_met": mode == "sc002"
            && group_cache_hit_samples == u64::from(args.iterations)
            && uncached_target_samples == u64::from(args.iterations),
        "station_count": station_count,
        "requested_window_h": {"start_h": args.start_h, "end_h": args.end_h},
        "max_distance_m": args.max_distance_m,
        "successes": successes,
        "failures": failures,
        "success_ratio_percent": 100.0 * f64::from(successes) / f64::from(args.iterations),
        "median_end_to_end_ms": nearest_rank_ms(&end_to_end_latencies, 50),
        "p95_end_to_end_ms": nearest_rank_ms(&end_to_end_latencies, 95),
        "median_series_roundtrip_ms": nearest_rank_ms(&series_latencies, 50),
        "p95_series_roundtrip_ms": nearest_rank_ms(&series_latencies, 95),
        "median_discovery_ms": nearest_rank_ms(&discovery_latencies, 50),
        "p95_discovery_ms": nearest_rank_ms(&discovery_latencies, 95),
        "total_scheduler_retries": total_scheduler_retries,
        "download_metric_samples": measured_downloads,
        "max_download_bytes": max_download_bytes,
        "concurrency_limit": concurrency_limit,
        "concurrency_source": concurrency_source,
        "range_merge_enabled": merge_ranges_enabled,
        "range_merge_source": merge_ranges_source,
        "download_limit_bytes": download_limit_bytes,
        "all_downloads_within_limit": all_downloads_within_limit,
        "download_limit_scope": "successful tasks' measured downloads; failed attempts reported in failures and success_ratio_percent",
        "cache_scope": "cold uses a fresh worker and data directory; warm reuses one after an uncounted warmup; sc002 reuses one worker with prewarmed session catalog/coords and clears the inner-block cache before each measured sample so target forecast values are not held locally; OS/GCS caches are uncontrolled",
        "scope": "worker IPC and result publication; excludes desktop UI rendering"
    });
    println!("{}", serde_json::to_string(&summary)?);
    anyhow::ensure!(
        successes * 100 >= args.iterations * 95,
        "fewer than 95% of profile requests succeeded"
    );
    Ok(())
}

#[cfg(feature = "in-process-engine")]
fn zarr_profile_cold_sample(
    worker: &std::path::Path,
    config: &Value,
    discover_body: &Value,
    series_template: &Value,
    station_count: usize,
    timeout_s: u64,
    mode: &str,
    sample: u32,
    truth_values: Option<&[Option<f64>]>,
) -> Value {
    let started = Instant::now();
    let root = std::env::temp_dir().join(format!("omo-zarr-profile-{}", uuid::Uuid::new_v4()));
    let result_root = root.join("worker-data").join("results");
    if let Err(error) = std::fs::create_dir_all(&result_root) {
        let _ = std::fs::remove_dir_all(&root);
        return json!({
            "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode, "sample": sample, "status": "failed",
            "failure_stage": "startup", "error": error.to_string()
        });
    }
    let mut worker_config = config.clone();
    worker_config["data_dir"] = json!(root.join("worker-data"));
    let mut supervisor = match EngineSupervisor::start_child(worker, worker_config, &result_root) {
        Ok(supervisor) => supervisor,
        Err(error) => {
            let _ = std::fs::remove_dir_all(root);
            return json!({
                "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
                "mode": mode, "sample": sample, "status": "failed",
                "failure_stage": "startup", "error": format!("{error:#}")
            });
        }
    };
    let result = zarr_profile_sample(
        &supervisor,
        discover_body,
        series_template,
        station_count,
        Duration::from_secs(timeout_s),
        mode,
        sample,
        started,
        truth_values,
    );
    supervisor.shutdown();
    if let Err(error) = std::fs::remove_dir_all(root) {
        return json!({
            "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode, "sample": sample, "status": "failed",
            "failure_stage": "cleanup", "error": error.to_string()
        });
    }
    result
}

#[cfg(feature = "in-process-engine")]
fn zarr_profile_sample(
    supervisor: &EngineSupervisor,
    discover_body: &Value,
    series_template: &Value,
    station_count: usize,
    timeout: Duration,
    mode: &str,
    sample: u32,
    cycle_started: Instant,
    truth_values: Option<&[Option<f64>]>,
) -> Value {
    let generation = supervisor.generation();
    let discovery_started = Instant::now();
    let request_base = u64::from(sample.saturating_sub(1)) * 2 + 1;
    let discover = zarr_profile_request(
        supervisor,
        generation,
        request_base,
        "zarr_discover",
        discover_body.clone(),
        timeout,
    );
    let (discover_kind, discovered) = match discover {
        Ok(response) => response,
        Err(error) => {
            return json!({
                "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
                "mode": mode, "sample": sample, "status": "failed",
                "failure_stage": "discover", "worker_generation": generation,
                "error": format!("{error:#}")
            });
        }
    };
    if discover_kind != "result" {
        return json!({
            "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode, "sample": sample, "status": "failed",
            "failure_stage": "discover", "worker_generation": generation,
            "failure": discovered
        });
    }
    let discovery_ms = discovery_started.elapsed().as_millis() as u64;
    let Some(metrics) = discovered.get("metrics").cloned() else {
        return json!({
            "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode, "sample": sample, "status": "failed",
            "failure_stage": "discover", "worker_generation": generation,
            "error": "discovery response omitted worker-validated metrics"
        });
    };
    let metric_count = metrics.as_array().map_or(0, Vec::len);
    if metric_count == 0 {
        return json!({
            "kind": "sample", "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode, "sample": sample, "status": "failed",
            "failure_stage": "discover", "worker_generation": generation,
            "error": "discovery response contains no selected metrics"
        });
    }
    let requested_start = series_template["window"]["start_h"].as_u64().unwrap_or(0);
    let requested_end = series_template["window"]["end_h"].as_u64().unwrap_or(0);
    let expected_rows = (station_count as u64)
        .saturating_mul(
            requested_end
                .saturating_sub(requested_start)
                .saturating_add(1),
        )
        .saturating_mul(metric_count as u64);
    let mut series = series_template.clone();
    series["zarr"] = json!({"metrics": metrics, "run_ref": null});
    series["result_id"] = json!(format!("zarr-profile-{mode}-{sample}"));
    let series_started = Instant::now();
    let response = zarr_profile_request(
        supervisor,
        generation,
        request_base + 1,
        "series",
        series,
        timeout,
    );
    let series_roundtrip_ms = series_started.elapsed().as_millis() as u64;
    match response {
        Ok((kind, body)) if kind == "result" => {
            let rows = body.pointer("/result_ref/rows").and_then(Value::as_u64);
            let truncated = body
                .pointer("/result_ref/truncated")
                .and_then(Value::as_bool);
            let result_counts = body
                .get("result_ref")
                .and_then(|reference| profile_result_counts(reference, truth_values).ok());
            let missing_values = result_counts.map(|counts| counts.0);
            let truth_mismatches = result_counts.and_then(|counts| counts.1);
            let complete = profile_complete(rows, expected_rows, truncated)
                && missing_values.is_some()
                && truth_values.is_none_or(|_| truth_mismatches == Some(0));
            let end_to_end_ms = cycle_started.elapsed().as_millis() as u64;
            let download_bytes = body.get("scan_metrics").and_then(profile_download_bytes);
            let throughput_bytes_per_second = download_bytes.and_then(|bytes| {
                (end_to_end_ms > 0).then_some(bytes as f64 * 1000.0 / end_to_end_ms as f64)
            });
            json!({
            "kind": "sample",
            "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode,
            "sample": sample,
            "status": if complete { "ok" } else { "incomplete" },
            "worker_generation": generation,
            "discovery_ms": discovery_ms,
            "series_roundtrip_ms": series_roundtrip_ms,
            "end_to_end_ms": end_to_end_ms,
            "rows": rows,
            "expected_rows": expected_rows,
            "missing_values": missing_values,
            "truth_checked_values": truth_values.map(|values| values.len()),
            "truth_mismatches": truth_mismatches,
            "throughput_bytes_per_second": throughput_bytes_per_second,
            "truncated": truncated,
            "effective_window": body.get("effective_window").cloned(),
            "plan": body.get("plan").cloned(),
            "zarr": body.get("zarr").cloned(),
            "download_bytes": download_bytes,
            "scan_metrics": body.get("scan_metrics").cloned()
            })
        }
        Ok((kind, body)) => json!({
            "kind": "sample",
            "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode,
            "sample": sample,
            "status": "failed",
            "worker_generation": generation,
            "discovery_ms": discovery_ms,
            "series_roundtrip_ms": series_roundtrip_ms,
            "end_to_end_ms": cycle_started.elapsed().as_millis() as u64,
            "failure_stage": "series",
            "response_kind": kind,
            "download_bytes": body.get("scan_metrics").and_then(profile_download_bytes),
            "scan_metrics": body.get("scan_metrics").cloned(),
            "failure": body
        }),
        Err(error) => json!({
            "kind": "sample",
            "scenario": "native_zarr_series_worker_roundtrip",
            "mode": mode,
            "sample": sample,
            "status": "failed",
            "worker_generation": generation,
            "discovery_ms": discovery_ms,
            "series_roundtrip_ms": series_roundtrip_ms,
            "end_to_end_ms": cycle_started.elapsed().as_millis() as u64,
            "failure_stage": "series",
            "error": format!("{error:#}")
        }),
    }
}

#[cfg(feature = "in-process-engine")]
fn zarr_profile_request(
    supervisor: &EngineSupervisor,
    generation: u64,
    request_id: u64,
    kind: &str,
    body: Value,
    timeout: Duration,
) -> anyhow::Result<(String, Value)> {
    supervisor.send_request(Envelope::new(generation, 1, request_id, kind, body))?;
    wait_map_event(
        supervisor,
        request_id,
        Instant::now() + timeout,
        |kind, _| matches!(kind, "result" | "failed"),
    )
}

#[cfg(feature = "in-process-engine")]
fn zarr_profile_mode_name(mode: ZarrProfileMode) -> &'static str {
    match mode {
        ZarrProfileMode::Cold => "cold",
        ZarrProfileMode::Warm => "warm",
        ZarrProfileMode::Sc002 => "sc002",
    }
}

#[cfg(feature = "in-process-engine")]
fn profile_download_limit_bytes(station_count: usize, start_h: u32, end_h: u32) -> u64 {
    let window_h = end_h.saturating_sub(start_h).saturating_add(1);
    match (station_count, window_h) {
        (1, 1..=48) => 300_000,
        (1, _) => 2_000_000,
        _ => 8_000_000,
    }
}

#[cfg(feature = "in-process-engine")]
fn profile_download_bytes(scan_metrics: &Value) -> Option<u64> {
    scan_metrics.get("bytes_read").and_then(Value::as_u64)
}
#[cfg(feature = "in-process-engine")]
fn profile_downloads_within_limit(
    download_bytes: &[Option<u64>],
    limit_bytes: u64,
) -> (bool, usize) {
    let measured_downloads = download_bytes
        .iter()
        .filter(|value| value.is_some())
        .count();
    let within_limit = measured_downloads > 0
        && download_bytes
            .iter()
            .flatten()
            .all(|bytes| *bytes <= limit_bytes);
    (within_limit, measured_downloads)
}

#[cfg(feature = "in-process-engine")]
fn profile_complete(rows: Option<u64>, expected_rows: u64, truncated: Option<bool>) -> bool {
    rows == Some(expected_rows) && truncated == Some(false)
}

#[cfg(all(test, feature = "in-process-engine"))]
fn profile_missing_values(result_ref: &Value) -> anyhow::Result<u64> {
    let path = result_ref
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("result reference omitted its local Arrow path"))?;
    let reader = FileReader::try_new(std::fs::File::open(path)?, None)?;
    let value_index = reader.schema().index_of("value")?;
    reader.into_iter().try_fold(0_u64, |missing, batch| {
        Ok(missing.saturating_add(batch?.column(value_index).null_count() as u64))
    })
}

#[cfg(feature = "in-process-engine")]
fn profile_truth_values(
    reference: &Value,
    station_file: &std::path::Path,
    station_count: usize,
    metric: &str,
    start_h: u32,
    end_h: u32,
) -> anyhow::Result<Vec<Option<f64>>> {
    let position_key = match (station_count, metric) {
        (1, "temperature_2m") => "point",
        (1, "wind_speed_100m") => "wind",
        (50, "temperature_2m") => "stations",
        _ => anyhow::bail!("no fixed independent truth for this station/metric profile"),
    };
    if station_count == 50 {
        let text = std::fs::read_to_string(station_file)?;
        let mut lines = text.lines();
        let header = lines.next().unwrap_or_default().split(',').collect::<Vec<_>>();
        let lat_index = header.iter().position(|name| matches!(*name, "lat" | "latitude"))
            .ok_or_else(|| anyhow::anyhow!("station CSV has no latitude column"))?;
        let lon_index = header.iter().position(|name| matches!(*name, "lon" | "longitude"))
            .ok_or_else(|| anyhow::anyhow!("station CSV has no longitude column"))?;
        let positions = reference
            .get("positions")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("reference has no station positions"))?;
        anyhow::ensure!(positions.len() == 50, "reference station count is not 50");
        for (line, expected) in lines.zip(positions) {
            let fields = line.split(',').collect::<Vec<_>>();
            let expected_lat = expected[0].as_f64();
            let expected_lon = expected[1].as_f64();
            anyhow::ensure!(
                fields.get(lat_index).and_then(|value| value.parse::<f64>().ok()) == expected_lat
                    && fields.get(lon_index).and_then(|value| value.parse::<f64>().ok()) == expected_lon,
                "station order does not match independent reference positions"
            );
        }
    }
    let source = reference
        .get(position_key)
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("reference has no `{position_key}` positions"))?;
    let window_len = (end_h - start_h + 1) as usize;
    let mut expected = Vec::with_capacity(station_count * window_len);
    if station_count == 50 {
        for station in 0..station_count {
            for lead in start_h..=end_h {
                expected.push(source[station * 360 + lead as usize - 1].as_f64());
            }
        }
    } else {
        for lead in start_h..=end_h {
            expected.push(source[lead as usize - 1].as_f64());
        }
    }
    Ok(expected)
}

#[cfg(feature = "in-process-engine")]
fn profile_result_counts(
    result_ref: &Value,
    truth_values: Option<&[Option<f64>]>,
) -> anyhow::Result<(u64, Option<u64>)> {
    let path = result_ref
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("result reference omitted its local Arrow path"))?;
    let reader = FileReader::try_new(std::fs::File::open(path)?, None)?;
    let value_index = reader.schema().index_of("value")?;
    let mut missing = 0_u64;
    let mut mismatches = 0_u64;
    let mut row = 0_usize;
    for batch in reader {
        let batch = batch?;
        let values = batch
            .column(value_index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| anyhow::anyhow!("result value column is not Float64"))?;
        missing += values.null_count() as u64;
        if let Some(truth) = truth_values {
            for index in 0..values.len() {
                if row >= truth.len()
                    || values.is_null(index) != truth[row].is_none()
                    || (!values.is_null(index)
                        && truth[row].is_some_and(|expected| values.value(index) != expected))
                {
                    mismatches += 1;
                }
                row += 1;
            }
        }
    }
    if let Some(truth) = truth_values {
        anyhow::ensure!(row == truth.len(), "result row count differs from independent reference");
    }
    Ok((missing, truth_values.map(|_| mismatches)))
}

/// Mirrors `INITIAL_CONCURRENCY` in `crates/omo-worker/src/zarr/scheduler.rs` (separate process;
/// `scripts/verify-010-zarr.py --scope t032` asserts both constants stay equal).
#[cfg(feature = "in-process-engine")]
const PROFILE_SCHEDULER_DEFAULT_CONCURRENCY: usize = 8;

#[cfg(feature = "in-process-engine")]
fn profile_concurrency_value(value: Option<&str>) -> (usize, &'static str) {
    value
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=8).contains(value))
        .map_or((PROFILE_SCHEDULER_DEFAULT_CONCURRENCY, "scheduler_default"), |value| {
            (value, "OMOBENCH_ZARR_CONCURRENCY")
        })
}

#[cfg(feature = "in-process-engine")]
fn profile_concurrency() -> (usize, &'static str) {
    profile_concurrency_value(std::env::var("OMOBENCH_ZARR_CONCURRENCY").ok().as_deref())
}

#[cfg(feature = "in-process-engine")]
fn profile_merge_ranges_value(value: Option<&str>) -> (bool, &'static str) {
    match value {
        Some("0") => (false, "OMOBENCH_ZARR_MERGE_RANGES"),
        Some("1") => (true, "OMOBENCH_ZARR_MERGE_RANGES"),
        _ => (true, "default_enabled"),
    }
}

#[cfg(feature = "in-process-engine")]
fn profile_merge_ranges() -> (bool, &'static str) {
    profile_merge_ranges_value(std::env::var("OMOBENCH_ZARR_MERGE_RANGES").ok().as_deref())
}

#[cfg(all(test, feature = "in-process-engine"))]
mod zarr_profile_tests {
    use super::*;

    #[test]
    fn zarr_profile_counts_null_values_from_worker_arrow_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.arrow");
        let schema = Arc::new(Schema::new(vec![Field::new("value", DataType::Float64, true)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Float64Array::from(vec![Some(1.0), None, None]))],
        )
        .unwrap();
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = FileWriter::try_new(file, &schema).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
        assert_eq!(profile_missing_values(&json!({"path": path})).unwrap(), 2);
        let result_ref = json!({"path": path});
        assert_eq!(
            profile_result_counts(&result_ref, Some(&[Some(1.0), None, None])).unwrap(),
            (2, Some(0))
        );
        assert_eq!(
            profile_result_counts(&result_ref, Some(&[Some(1.0), Some(2.0), None])).unwrap(),
            (2, Some(1))
        );
    }

    #[test]
    fn zarr_profile_concurrency_override_is_bounded_and_source_labeled() {
        assert_eq!(profile_concurrency_value(Some("4")), (4, "OMOBENCH_ZARR_CONCURRENCY"));
        assert_eq!(
            profile_concurrency_value(Some("9")),
            (PROFILE_SCHEDULER_DEFAULT_CONCURRENCY, "scheduler_default")
        );
        assert_eq!(
            profile_concurrency_value(None),
            (PROFILE_SCHEDULER_DEFAULT_CONCURRENCY, "scheduler_default")
        );
    }

    #[test]
    fn zarr_profile_merge_override_reports_default_and_benchmark_settings() {
        assert_eq!(
            profile_merge_ranges_value(Some("0")),
            (false, "OMOBENCH_ZARR_MERGE_RANGES")
        );
        assert_eq!(
            profile_merge_ranges_value(Some("1")),
            (true, "OMOBENCH_ZARR_MERGE_RANGES")
        );
        assert_eq!(profile_merge_ranges_value(None), (true, "default_enabled"));
    }
}

#[cfg(feature = "in-process-engine")]
fn nearest_rank_ms(samples: &[Option<u64>], percentile: u8) -> Option<u64> {
    if samples.is_empty() || !(1..=100).contains(&percentile) {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable_by(|left, right| match (left, right) {
        (Some(left), Some(right)) => left.cmp(right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    let count = sorted.len();
    let percentile = usize::from(percentile);
    let rank = (count / 100) * percentile + ((count % 100) * percentile).div_ceil(100);
    sorted[rank - 1]
}

#[cfg(feature = "in-process-engine")]
fn record_zarr_profile_sample(
    sample: Value,
    end_to_end_latencies: &mut Vec<Option<u64>>,
    series_latencies: &mut Vec<Option<u64>>,
    discovery_latencies: &mut Vec<Option<u64>>,
    download_bytes: &mut Vec<Option<u64>>,
    total_scheduler_retries: &mut u64,
    successes: &mut u32,
    group_cache_hit_samples: &mut u64,
    uncached_target_samples: &mut u64,
) -> anyhow::Result<()> {
    let successful = sample.get("status").and_then(Value::as_str) == Some("ok");
    let group_hit = sample
        .pointer("/scan_metrics/group_cache_hit")
        .and_then(Value::as_bool)
        == Some(true);
    let downloaded = sample
        .get("download_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if successful && group_hit {
        *group_cache_hit_samples += 1;
    }
    if successful && group_hit && downloaded > 0 {
        *uncached_target_samples += 1;
    }
    if successful {
        *successes += 1;
    }
    end_to_end_latencies.push(
        successful
            .then(|| sample.get("end_to_end_ms").and_then(Value::as_u64))
            .flatten(),
    );
    series_latencies.push(
        successful
            .then(|| sample.get("series_roundtrip_ms").and_then(Value::as_u64))
            .flatten(),
    );
    discovery_latencies.push(
        successful
            .then(|| sample.get("discovery_ms").and_then(Value::as_u64))
            .flatten(),
    );
    *total_scheduler_retries += sample
        .pointer("/scan_metrics/scheduler_retries")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    download_bytes.push(sample.get("download_bytes").and_then(Value::as_u64));
    println!("{}", serde_json::to_string(&sample)?);
    Ok(())
}

#[cfg(feature = "in-process-engine")]
fn export_recover(args: ExportRecoverArgs) -> anyhow::Result<()> {
    use omo_app::host::export_scan::{ExportVerdict, is_saved, scan_export_dir};

    let root = std::fs::canonicalize(&args.directory)?;
    let target_name = PathBuf::from(&args.target);
    anyhow::ensure!(
        target_name.components().count() == 1 && target_name.file_name().is_some(),
        "--target must be one filename inside --directory"
    );
    let target = root.join(target_name);
    let entries = scan_export_dir(&root)?;
    anyhow::ensure!(
        entries.len() == 1 && entries[0].target == target,
        "recovery scan must return exactly the requested export"
    );
    let expected_verdict = match args.expect {
        ExportRecoveryVerdict::Incomplete => ExportVerdict::Incomplete,
        ExportRecoveryVerdict::Finished => ExportVerdict::Finished,
    };
    anyhow::ensure!(
        entries[0].verdict == expected_verdict,
        "recovery verdict mismatch: got {:?}, expected {:?}",
        entries[0].verdict,
        expected_verdict
    );
    let saved = is_saved(&target)?;
    let expected_saved = args.expect == ExportRecoveryVerdict::Finished;
    anyhow::ensure!(
        saved == expected_saved,
        "saved-state mismatch after fresh recovery: got {saved}, expected {expected_saved}"
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "status": "passed",
            "scenario": "export_recovery_fresh_process",
            "process_id": std::process::id(),
            "recovery": args.expect.as_str(),
            "saved": saved,
            "sidecar_digest_matches": saved,
            "target": target
        }))?
    );
    Ok(())
}

#[cfg(feature = "in-process-engine")]
fn run_fresh_export_recovery(
    root: &std::path::Path,
    target: &std::path::Path,
    expected: ExportRecoveryVerdict,
) -> anyhow::Result<(Value, Option<i32>)> {
    let target_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("export target must have a UTF-8 filename"))?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .arg("export-recover")
        .arg("--directory")
        .arg(root)
        .arg("--target")
        .arg(target_name)
        .arg("--expect")
        .arg(expected.as_str())
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fresh recovery process exited with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    let process_id = report
        .get("process_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("fresh recovery process omitted its process id"))?;
    anyhow::ensure!(
        process_id != u64::from(std::process::id())
            && report.get("status").and_then(Value::as_str) == Some("passed")
            && report.get("scenario").and_then(Value::as_str)
                == Some("export_recovery_fresh_process"),
        "recovery report did not come from a successful child process"
    );
    Ok((report, output.status.code()))
}

fn export_kill(args: ExportKillArgs) -> anyhow::Result<()> {
    #[cfg(feature = "in-process-engine")]
    {
        export_kill_enabled(args)
    }
    #[cfg(not(feature = "in-process-engine"))]
    {
        let _ = args;
        anyhow::bail!("export-kill requires omo-app feature `in-process-engine`")
    }
}

#[cfg(feature = "in-process-engine")]
fn run_native_zarr_seed(args: &ExportKillArgs, root: &std::path::Path) -> anyhow::Result<Value> {
    let worker = args
        .worker
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("native Zarr export requires --worker"))?;
    let config = args
        .config
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("native Zarr export requires --config"))?;
    let live_input = args
        .live_input
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("native Zarr export requires --live-input"))?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .arg("export-kill")
        .arg("--source")
        .arg(args.source.as_str())
        .arg("--at")
        .arg(args.at.as_str())
        .arg("--directory")
        .arg(root)
        .arg("--worker")
        .arg(worker)
        .arg("--config")
        .arg(config)
        .arg("--live-input")
        .arg(live_input)
        .arg("--seed-only")
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "trusted seed export process exited with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    let process_id = report
        .get("process_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("trusted seed process omitted its process id"))?;
    anyhow::ensure!(
        process_id != u64::from(std::process::id())
            && report.get("status").and_then(Value::as_str) == Some("passed")
            && report.get("scenario").and_then(Value::as_str) == Some("trusted_zarr_export_seed")
            && report.get("saved").and_then(Value::as_bool) == Some(true),
        "trusted seed process did not produce a verified export"
    );
    Ok(report)
}

#[cfg(feature = "in-process-engine")]
fn export_kill_zarr(args: ExportKillArgs) -> anyhow::Result<()> {
    use omo_app::host::export_scan::is_saved;
    let worker = args
        .worker
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("native Zarr export requires --worker"))?;
    let config_path = args
        .config
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("native Zarr export requires --config"))?;
    let input_path = args
        .live_input
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("native Zarr export requires --live-input"))?;
    let mut config: Value = serde_json::from_slice(&std::fs::read(config_path)?)?;
    let input: Value = serde_json::from_slice(&std::fs::read(input_path)?)?;
    anyhow::ensure!(
        input["discover"].is_object(),
        "live input must contain a real Zarr `discover` request body"
    );
    let output_dir = args.directory.as_ref().ok_or_else(|| {
        anyhow::anyhow!("native Zarr export interruption requires an isolated --directory per case")
    })?;
    std::fs::create_dir_all(output_dir)?;
    let root = std::fs::canonicalize(output_dir)?;
    let data_dir = root.join("worker-data");
    let result_root = data_dir.join("results");
    std::fs::create_dir_all(&result_root)?;
    config["data_dir"] = json!(data_dir);
    let target = root.join(match args.source {
        ExportKillSource::ZarrCsv => "report.csv",
        ExportKillSource::ZarrParquet => "report.parquet",
        ExportKillSource::ZarrPng => "map.png",
        _ => unreachable!("native source checked by caller"),
    });
    let format = match args.source {
        ExportKillSource::ZarrCsv => "csv",
        ExportKillSource::ZarrParquet => "parquet",
        ExportKillSource::ZarrPng => "png",
        _ => unreachable!("native source checked by caller"),
    };
    let seed_report = if args.seed_only {
        anyhow::ensure!(
            !target.exists(),
            "trusted seed mode refuses to overwrite an existing export"
        );
        None
    } else if target.exists() {
        anyhow::ensure!(
            is_saved(&target)?,
            "T057 refuses to overwrite an existing unverified {format} export at {}",
            target.display()
        );
        None
    } else {
        Some(run_native_zarr_seed(&args, &root)?)
    };
    if !args.seed_only {
        anyhow::ensure!(
            is_saved(&target)?,
            "trusted seed export did not produce a verified {format} file at {}",
            target.display()
        );
    }

    // Set this before spawning the child; the test-only worker feature is inert without it.
    if args.seed_only {
        unsafe {
            std::env::remove_var("OMO_TEST_EXPORT_FAULT_STEP");
        }
    } else {
        unsafe {
            std::env::set_var(
                "OMO_TEST_EXPORT_FAULT_STEP",
                format!("{:?}", args.at).to_lowercase(),
            );
        }
    }
    let mut supervisor = EngineSupervisor::start_child(worker, config, &result_root)?;
    unsafe {
        std::env::remove_var("OMO_TEST_EXPORT_FAULT_STEP");
    }
    let generation = supervisor.generation();
    let job = 1u64;
    let timeout = Duration::from_secs(300);
    let discover_id = 1u64;
    supervisor.send_request(Envelope::new(
        generation,
        job,
        discover_id,
        "zarr_discover",
        input["discover"].clone(),
    ))?;
    let (kind, discovered) = wait_map_event(
        &supervisor,
        discover_id,
        Instant::now() + timeout,
        |kind, _| matches!(kind, "result" | "failed"),
    )?;
    anyhow::ensure!(kind == "result", "live Zarr discovery failed: {discovered}");

    let export_body = if args.source == ExportKillSource::ZarrPng {
        let mut load_body = input
            .get("map_load")
            .ok_or_else(|| anyhow::anyhow!("zarr-png live input requires map_load body"))?
            .clone();
        anyhow::ensure!(
            load_body["zarr"].is_object(),
            "map_load must request a native Zarr source"
        );
        load_body["zarr"]["metrics"] = discovered.get("metrics").cloned().ok_or_else(|| {
            anyhow::anyhow!("discovery response omitted worker-validated metrics")
        })?;
        load_body["zarr"]["run_ref"] = Value::Null;
        let export_catalog_entry = load_body["catalog_entry"]["id"].clone();
        let export_catalog_version = load_body["catalog_version"].clone();
        let export_attribution = load_body["catalog_entry"]["attribution"].clone();
        let load_id = 2u64;
        supervisor.send_request(Envelope::new(
            generation,
            job,
            load_id,
            "map_load_field",
            load_body,
        ))?;
        let (kind, loaded) =
            wait_map_event(&supervisor, load_id, Instant::now() + timeout, |kind, _| {
                matches!(kind, "result" | "failed")
            })?;
        anyhow::ensure!(
            kind == "result",
            "native Zarr map field load failed: {loaded}"
        );
        let field_id = loaded
            .get("field_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!("map_load_field result omitted worker-issued field_id")
            })?;
        let mut map_export = input
            .get("map_export")
            .ok_or_else(|| anyhow::anyhow!("zarr-png live input requires map_export body"))?
            .clone();
        anyhow::ensure!(map_export.is_object(), "map_export must be an object");
        map_export["field_id"] = json!(field_id);
        map_export["catalog_entry"] = export_catalog_entry;
        map_export["catalog_version"] = export_catalog_version;
        map_export["attribution"] = export_attribution;
        map_export["forecast"] = json!({
            "reference_time_utc": loaded["run"]["reference_time_utc"].clone(),
            "cycle": loaded["run"]["cycle"].clone(),
            "valid_time_utc": loaded["valid_time_utc"].clone(),
            "source_layout": loaded["source_layout"].clone(),
            "source_object": loaded["source_object"].clone(),
            "object_version": loaded["object_version"].clone()
        });
        json!({"map_export": map_export, "target": target, "format": format, "overwrite_confirmed": true})
    } else {
        let mut series = input
            .get("series")
            .ok_or_else(|| anyhow::anyhow!("CSV/Parquet live input requires series request body"))?
            .clone();
        anyhow::ensure!(series.is_object(), "series must be an object");
        let metrics = discovered.get("metrics").cloned().ok_or_else(|| {
            anyhow::anyhow!("discovery response omitted worker-validated metrics")
        })?;
        series["zarr"] = json!({"metrics": metrics, "run_ref": null});
        let result_id = series
            .get("result_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("series request must include stable result_id"))?
            .to_owned();
        let series_id = 3u64;
        supervisor.send_request(Envelope::new(generation, job, series_id, "series", series))?;
        let (kind, result) = wait_map_event(
            &supervisor,
            series_id,
            Instant::now() + timeout,
            |kind, _| matches!(kind, "result" | "failed"),
        )?;
        anyhow::ensure!(kind == "result", "native Zarr series failed: {result}");
        let snapshot = input.get("job_snapshot").cloned().ok_or_else(|| {
            anyhow::anyhow!("CSV/Parquet live input requires accepted job_snapshot")
        })?;
        json!({"result_id": result_id, "target": target, "format": format, "overwrite_confirmed": true, "job_snapshot": snapshot})
    };
    let export_id = 4u64;
    let export_generation = supervisor.generation();
    supervisor.send_request(Envelope::new(
        export_generation,
        job,
        export_id,
        "export",
        export_body,
    ))?;
    let deadline = Instant::now() + timeout;
    if args.seed_only {
        while Instant::now() < deadline {
            match supervisor.try_recv()? {
                Some(event)
                    if event.0.request_id == export_id && event.0.kind == "export_committed" =>
                {
                    supervisor.shutdown();
                    anyhow::ensure!(
                        is_saved(&target)?,
                        "trusted seed export committed without a matching sidecar digest"
                    );
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "status": "passed",
                            "scenario": "trusted_zarr_export_seed",
                            "process_id": std::process::id(),
                            "format": format,
                            "saved": true,
                            "target": target
                        }))?
                    );
                    return Ok(());
                }
                Some(event) if event.0.request_id == export_id && event.0.kind == "failed" => {
                    anyhow::bail!("trusted seed export failed: {}", event.0.body)
                }
                Some(_) => {}
                None => thread::sleep(Duration::from_millis(5)),
            }
        }
        anyhow::bail!("trusted seed export timed out for {format}");
    }
    let mut saw_commit = false;
    let mut crash_reported = false;
    while Instant::now() < deadline && !crash_reported {
        match supervisor.try_recv()? {
            Some(event)
                if event.0.request_id == export_id
                    && event.0.kind == "progress"
                    && event.0.body.get("stage").and_then(Value::as_str) == Some("committing") =>
            {
                saw_commit = true
            }
            Some(event) if event.0.request_id == export_id && event.0.kind == "failed" => {
                crash_reported = matches!(
                    parse_fail_kind(&event.0.body),
                    Some(FailKind::WorkerCrashed)
                );
            }
            Some(event)
                if event.0.request_id == export_id && event.0.kind == "export_committed" =>
            {
                anyhow::bail!(
                    "fault hook did not terminate worker at {}",
                    format!("{:?}", args.at).to_lowercase()
                )
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    anyhow::ensure!(
        saw_commit,
        "worker never reported committing for native {format} export"
    );
    let recovery_deadline = Instant::now() + Duration::from_secs(60);
    while supervisor.generation() == generation && Instant::now() < recovery_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    anyhow::ensure!(
        supervisor.generation() > generation,
        "worker did not restart after selected fault step"
    );
    anyhow::ensure!(
        crash_reported,
        "worker restart occurred without a crash event for the export request"
    );
    let seed_process_id = seed_report
        .as_ref()
        .and_then(|report| report.get("process_id"))
        .and_then(Value::as_u64);
    let expected_recovery = if matches!(args.at, ExportKillPoint::Step3) {
        ExportRecoveryVerdict::Finished
    } else {
        ExportRecoveryVerdict::Incomplete
    };
    let expected_saved = expected_recovery == ExportRecoveryVerdict::Finished;
    let fresh_generation = supervisor.generation();
    supervisor.shutdown();
    let (recovery_report, recovery_exit_code) =
        run_fresh_export_recovery(&root, &target, expected_recovery)?;
    let recovery = recovery_report
        .get("recovery")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("fresh recovery process omitted its verdict"))?;
    let saved = recovery_report
        .get("saved")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("fresh recovery process omitted saved state"))?;
    let digest_matches = recovery_report
        .get("sidecar_digest_matches")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("fresh recovery process omitted digest state"))?;
    anyhow::ensure!(
        saved == expected_saved && digest_matches == expected_saved,
        "fresh recovery returned saved={saved}, digest_matches={digest_matches}; expected saved={expected_saved}"
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "status":"passed", "scenario":"trusted_zarr_export_process_kill", "format":format,
            "at":format!("{:?}", args.at).to_lowercase(), "worker_crash_reported":crash_reported,
            "committing_observed":saw_commit, "worker_generation":fresh_generation,
            "worker_termination":"abort observed by supervisor",
            "seed_process_id":seed_process_id,
            "recovery_process":{
                "pid":recovery_report["process_id"],
                "exit_code":recovery_exit_code,
                "status":"passed"
            },
            "recovery":recovery, "saved":saved, "sidecar_digest_matches":digest_matches,
            "sc005_violation": saved != expected_saved, "target":target
        }))?
    );
    Ok(())
}

#[cfg(feature = "in-process-engine")]
fn export_kill_enabled(args: ExportKillArgs) -> anyhow::Result<()> {
    if matches!(
        args.source,
        ExportKillSource::ZarrCsv | ExportKillSource::ZarrParquet | ExportKillSource::ZarrPng
    ) {
        return export_kill_zarr(args);
    }
    anyhow::ensure!(
        !args.seed_only,
        "--seed-only is supported only for trusted native Zarr exports"
    );
    use omo_app::host::export_scan::{ExportVerdict, is_saved, scan_export_dir};
    use omo_engine::export::{
        ExportStep, SIDECAR_SCHEMA, STAGING_OWNER_MARKER, commit_staged, sidecar_path,
    };
    use sha2::{Digest, Sha256};

    let (root, temporary) = match args.directory {
        Some(path) => {
            std::fs::create_dir_all(&path)?;
            (path, false)
        }
        None => {
            let path =
                std::env::temp_dir().join(format!("omo-export-kill-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path)?;
            (path, true)
        }
    };
    if matches!(args.source, ExportKillSource::Map) {
        return export_kill_map(args.at, root, temporary);
    }
    let target = root.join("report.csv");
    let old_data = b"old data";
    std::fs::write(&target, old_data)?;
    let old_hash = format!("{:x}", Sha256::digest(old_data));
    std::fs::write(
        sidecar_path(&target),
        serde_json::to_vec(&json!({
            "schema": SIDECAR_SCHEMA, "data":{"sha256":old_hash}
        }))?,
    )?;
    let suffix = uuid::Uuid::new_v4();
    let staging = root.join(format!(".report.csv.omo-tmp-{suffix}"));
    std::fs::create_dir(&staging)?;
    std::fs::write(staging.join(".omo-owner"), STAGING_OWNER_MARKER)?;
    let series_csv = b"station_id,valid_time,value\nA1,2026-11-23T06:00:00Z,12.5\nA1,2026-11-23T07:00:00Z,12.9\n";
    let new_data: &[u8] = match args.source {
        ExportKillSource::Fixture => b"new data",
        ExportKillSource::Series => series_csv,
        ExportKillSource::Map
        | ExportKillSource::ZarrCsv
        | ExportKillSource::ZarrParquet
        | ExportKillSource::ZarrPng => unreachable!("handled above"),
    };
    std::fs::write(staging.join("data"), new_data)?;
    let new_hash = format!("{:x}", Sha256::digest(new_data));
    let new_sidecar = match args.source {
        ExportKillSource::Fixture => json!({
            "schema":"omo-export-sidecar/1", "data":{"sha256":new_hash}
        }),
        ExportKillSource::Series => json!({
            "schema": omo_protocol::export::SIDECAR_SCHEMA_V2,
            "data": {"sha256": new_hash},
            "stations": {"sha256": "deadbeef", "count": 1},
            "catalog": {"entry_id": "ecmwf_ifs.temperature_2m", "version": "harness"},
            "run": {
                "reference_time_utc": "2026-11-23T06:00:00Z", "cycle": "06",
                "object_url": "https://openmeteo.s3.amazonaws.com/data_run/ecmwf_ifs/2026/11/23/0600Z/temperature_2m.om",
                "object_version": "harness"
            },
            "window": {"requested": [0, 168], "effective": [0, 144], "truncated": true},
            "plan": "G",
            "query": null,
            "attribution": ["Weather data by Open-Meteo.com (CC BY 4.0)", "Copyright © 2026 ECMWF"],
        }),
        ExportKillSource::Map
        | ExportKillSource::ZarrCsv
        | ExportKillSource::ZarrParquet
        | ExportKillSource::ZarrPng => unreachable!("handled above"),
    };
    std::fs::write(staging.join("sidecar"), serde_json::to_vec(&new_sidecar)?)?;

    let injected_at = match args.at {
        ExportKillPoint::Step1 => ExportStep::OldSidecarMoved,
        ExportKillPoint::Step2 => ExportStep::DataMoved,
        ExportKillPoint::Step3 => ExportStep::SidecarMoved,
    };
    let commit = commit_staged(&target, &staging, true, |step| {
        if step == injected_at {
            Err(io::Error::other("injected process termination"))
        } else {
            Ok(())
        }
    });
    anyhow::ensure!(
        commit.is_err(),
        "fault injection did not interrupt the commit"
    );
    let entries = scan_export_dir(&root)?;
    anyhow::ensure!(
        entries.len() == 1,
        "recovery did not report exactly one export"
    );
    let expected = if matches!(args.at, ExportKillPoint::Step3) {
        ExportVerdict::Finished
    } else {
        ExportVerdict::Incomplete
    };
    anyhow::ensure!(
        entries[0].verdict == expected,
        "unexpected recovery verdict: {:?}",
        entries[0].verdict
    );
    let saved = is_saved(&target)?;
    anyhow::ensure!(
        saved == matches!(expected, ExportVerdict::Finished),
        "saved predicate disagrees with recovery verdict"
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "status":"passed", "scenario":"export_kill_injection", "source":format!("{:?}", args.source).to_lowercase(), "at":format!("{:?}", args.at).to_lowercase(),
            "recovery":format!("{:?}", expected).to_lowercase(), "target":target,
            "saved":saved, "staging_preserved":staging.exists()
        }))?
    );
    if temporary {
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

/// `export-kill --source map`: render a real composite PNG, publish it over an existing map
/// export with `export_map_png`, and kill the commit at the requested step.
#[cfg(feature = "in-process-engine")]
fn export_kill_map(at: ExportKillPoint, root: PathBuf, temporary: bool) -> anyhow::Result<()> {
    use std::collections::HashMap;

    use omo_app::host::export_scan::{ExportVerdict, is_saved, scan_export_dir};
    use omo_engine::{
        export::{ExportStep, export_map_png, sidecar_path},
        map::compose_export::{build_sidecar, compose},
    };
    use omo_protocol::map::{
        ExportLayer, ExportLayerKind, ExportStation, ExportViewport, MapExportRequest,
    };
    use sha2::{Digest, Sha256};

    let layer = |id: &str, kind| ExportLayer {
        id: id.to_owned(),
        kind,
        path: None,
        opacity: 1.0,
    };
    let request = MapExportRequest {
        revision: 1,
        field_id: None,
        viewport: ExportViewport {
            center_lat: 35.0,
            center_lon: 118.0,
            zoom: 4,
            width: 640,
            height: 400,
        },
        stations: vec![ExportStation {
            id: "S001".into(),
            lat: 34.8,
            lon: 117.9,
            selected: true,
        }],
        stations_sha256: Some("deadbeef".into()),
        catalog_entry: "ecmwf_ifs.temperature_2m".into(),
        catalog_version: "harness".into(),
        forecast: None,
        color_scale: None,
        layers: vec![
            layer("coastlines", ExportLayerKind::BuiltinCoastlines),
            layer("stations", ExportLayerKind::StationOverlay),
        ],
        attribution: vec![
            omo_protocol::attribution::NATURAL_EARTH.to_owned(),
            omo_protocol::attribution::MODIFIED.to_owned(),
        ],
        title: "export-kill harness".into(),
        subtitle: "composite map PNG".into(),
    };
    let composed = compose(&request, None, &HashMap::new(), &mut || Ok(()))?;

    let target = root.join("map.png");
    let old_png = b"old composite";
    std::fs::write(&target, old_png)?;
    let old_hash = format!("{:x}", Sha256::digest(old_png));
    std::fs::write(
        sidecar_path(&target),
        serde_json::to_vec(&json!({
            "schema": omo_protocol::export::SIDECAR_SCHEMA_V3,
            "data": {"file": "map.png", "format": "png", "sha256": old_hash},
        }))?,
    )?;

    let injected_at = match at {
        ExportKillPoint::Step1 => ExportStep::OldSidecarMoved,
        ExportKillPoint::Step2 => ExportStep::DataMoved,
        ExportKillPoint::Step3 => ExportStep::SidecarMoved,
    };
    let commit = export_map_png(
        &target,
        &composed.png,
        |sha| {
            build_sidecar(
                &request,
                &composed,
                sha,
                "map.png",
                json!({"channel": "harness"}),
                "2026-11-26T00:00:00Z",
            )
        },
        true,
        |_| {},
        |step| {
            if step == injected_at {
                Err(io::Error::other("injected process termination"))
            } else {
                Ok(())
            }
        },
    );
    anyhow::ensure!(
        commit.is_err(),
        "fault injection did not interrupt the commit"
    );
    let entries = scan_export_dir(&root)?;
    anyhow::ensure!(
        entries.len() == 1,
        "recovery did not report exactly one export"
    );
    let expected = if matches!(at, ExportKillPoint::Step3) {
        ExportVerdict::Finished
    } else {
        ExportVerdict::Incomplete
    };
    anyhow::ensure!(
        entries[0].verdict == expected,
        "unexpected recovery verdict: {:?}",
        entries[0].verdict
    );
    let saved = is_saved(&target)?;
    anyhow::ensure!(
        saved == matches!(expected, ExportVerdict::Finished),
        "saved predicate disagrees with recovery verdict"
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "status": "passed", "scenario": "export_kill_injection", "source": "map",
            "at": format!("{:?}", at).to_lowercase(),
            "recovery": format!("{expected:?}").to_lowercase(), "target": target,
            "saved": saved,
            "png_bytes": composed.png.len(),
        }))?
    );
    if temporary {
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

fn parse_cancel_levels(raw: &str) -> anyhow::Result<Vec<u8>> {
    let mut levels = Vec::new();
    for part in raw.split(',') {
        let level: u8 = part.trim().parse()?;
        anyhow::ensure!((1..=3).contains(&level), "cancel levels must be 1, 2, or 3");
        if !levels.contains(&level) {
            levels.push(level);
        }
    }
    anyhow::ensure!(!levels.is_empty(), "at least one cancel level is required");
    Ok(levels)
}

fn count_files(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() { count_files(&path) } else { 1 }
        })
        .sum()
}

fn worker_child_pid() -> anyhow::Result<u32> {
    let output = std::process::Command::new("pgrep")
        .args(["-P", &std::process::id().to_string(), "omo-worker"])
        .output()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .and_then(|line| line.trim().parse().ok())
        .ok_or_else(|| anyhow::anyhow!("no omo-worker child process found"))
}

fn map_render_body(archive: &std::path::Path, tag: &str, tiles: u32) -> Value {
    let tiles: Vec<Value> = (0..tiles)
        .map(|index| json!({"z": 5, "x": index % 32, "y": 10 + index / 32}))
        .collect();
    json!({
        "result_id": tag,
        "revision": 1,
        "color_scale": {"palette": "turbo", "min": 0.0, "max": 1.0},
        "layers": [{"layer_id": "archive", "kind": "local_pmtiles", "path": archive}],
        "tiles": tiles,
    })
}

/// Wait until `done` accepts an event for `request_id`, or the deadline passes.
fn wait_map_event(
    supervisor: &EngineSupervisor,
    request_id: u64,
    deadline: Instant,
    mut done: impl FnMut(&str, &Value) -> bool,
) -> anyhow::Result<(String, Value)> {
    while Instant::now() < deadline {
        match supervisor.try_recv()? {
            Some(event) => {
                if event.0.request_id == request_id && done(&event.0.kind, &event.0.body) {
                    return Ok((event.0.kind, event.0.body));
                }
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    anyhow::bail!("timed out waiting for request {request_id}")
}

/// One `map-crash` trial: the real worker under the real supervisor, killed with SIGKILL.
fn map_crash_trial(
    args: &MapCrashArgs,
    trial: u32,
    config: &Value,
    load_body: &Value,
) -> anyhow::Result<Value> {
    let data_dir = std::env::temp_dir().join(format!("omo-map-crash-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&data_dir)?;
    let mut config = config.clone();
    config["data_dir"] = json!(data_dir);
    let result_root = data_dir.join("results");
    std::fs::create_dir_all(&result_root)?;
    let timeout = Duration::from_secs(args.timeout_s);
    let mut supervisor = EngineSupervisor::start_child(&args.worker, config, &result_root)?;
    let generation = supervisor.generation();
    let job = 1u64;

    // Leave generation-scoped tile files behind so a missed reap is visible.
    let seed_id = 1u64;
    supervisor.send_request(Envelope::new(
        generation,
        job,
        seed_id,
        "map_render_tiles",
        map_render_body(&args.archive, "seed", 8),
    ))?;
    let (kind, _) = wait_map_event(&supervisor, seed_id, Instant::now() + timeout, |kind, _| {
        matches!(kind, "result" | "failed")
    })?;
    anyhow::ensure!(kind == "result", "seed render failed");
    let files_before = count_files(&result_root.join(format!("g{generation}")));
    anyhow::ensure!(files_before > 0, "the seed render left no files to reap");

    let victim_id = 2u64;
    let in_flight = match args.at {
        MapCrashPoint::Load => {
            supervisor.send_request(Envelope::new(
                generation,
                job,
                victim_id,
                "map_load_field",
                load_body.clone(),
            ))?;
            let reached = wait_map_event(
                &supervisor,
                victim_id,
                Instant::now() + timeout,
                |kind, body| {
                    matches!(kind, "result" | "failed")
                        || (kind == "progress"
                            && body.get("stage").and_then(Value::as_str) == Some("reading"))
                },
            )?;
            reached.0 == "progress"
        }
        MapCrashPoint::Render => {
            supervisor.send_request(Envelope::new(
                generation,
                job,
                victim_id,
                "map_render_tiles",
                map_render_body(&args.archive, "victim", 96),
            ))?;
            // Kill a few milliseconds in; the delay varies per trial to sweep the render.
            thread::sleep(Duration::from_millis(u64::from(trial % 10) * 4 + 2));
            // Drain what arrived meanwhile: a finished render means the kill missed the request.
            let mut finished = false;
            while let Some(event) = supervisor.try_recv()? {
                if event.0.request_id == victim_id
                    && matches!(event.0.kind.as_str(), "result" | "failed")
                {
                    finished = true;
                }
            }
            !finished
        }
    };
    let pid = worker_child_pid()?;
    std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()?;

    let deadline = Instant::now() + Duration::from_secs(60);
    while supervisor.generation() == generation && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let next = supervisor.generation();
    anyhow::ensure!(
        next == generation + 1,
        "generation did not roll over ({generation} -> {next})"
    );
    let leaked = count_files(&result_root.join(format!("g{generation}")));
    let crashed = {
        let mut seen = false;
        let until = Instant::now() + Duration::from_secs(10);
        while !seen && Instant::now() < until {
            match supervisor.try_recv()? {
                Some(event) if event.0.request_id == victim_id && event.0.kind == "failed" => {
                    seen = matches!(
                        parse_fail_kind(&event.0.body),
                        Some(FailKind::WorkerCrashed)
                    );
                }
                Some(_) => {}
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
        seen
    };

    // Recovery: the new generation renders and writes into its own directory.
    let retry_id = 3u64;
    let retry_deadline = Instant::now() + timeout;
    let mut retried = false;
    while !retried && Instant::now() < retry_deadline {
        supervisor.send_request(Envelope::new(
            next,
            job,
            retry_id,
            "map_render_tiles",
            map_render_body(&args.archive, "retry", 4),
        ))?;
        let (kind, body) = wait_map_event(&supervisor, retry_id, retry_deadline, |kind, _| {
            matches!(kind, "result" | "failed")
        })?;
        // The replacement worker may still be bootstrapping; retry until it answers.
        if kind == "result" {
            retried = body["tiles"]
                .as_array()
                .is_some_and(|tiles| !tiles.is_empty());
        } else {
            thread::sleep(Duration::from_millis(500));
        }
    }
    let new_files = count_files(&result_root.join(format!("g{next}")));
    supervisor.shutdown();
    let after_shutdown = count_files(&result_root);
    let _ = std::fs::remove_dir_all(&data_dir);
    let ok = leaked == 0 && crashed && retried && new_files > 0 && after_shutdown == 0;
    Ok(json!({
        "trial": trial,
        "at": format!("{:?}", args.at).to_lowercase(),
        "ok": ok,
        "request_in_flight_at_kill": in_flight,
        "generation": [generation, next],
        "files_before_kill": files_before,
        "leaked_old_generation_files": leaked,
        "worker_crashed_reported": crashed,
        "retry_succeeded": retried,
        "new_generation_files": new_files,
        "files_after_shutdown": after_shutdown,
    }))
}

fn map_crash(args: MapCrashArgs) -> anyhow::Result<()> {
    let config: Value = serde_json::from_slice(&std::fs::read(&args.config)?)?;
    let load_body: Value = serde_json::from_slice(&std::fs::read(&args.load_body)?)?;
    let mut passed = 0u32;
    let mut trials = Vec::new();
    for trial in 0..args.trials {
        let outcome = map_crash_trial(&args, trial, &config, &load_body).unwrap_or_else(
            |error| json!({"trial": trial, "ok": false, "error": format!("{error:#}")}),
        );
        println!("{outcome}");
        if outcome["ok"] == json!(true) {
            passed += 1;
        }
        trials.push(outcome);
    }
    println!(
        "{}",
        json!({"scenario": "map_crash", "at": format!("{:?}", args.at).to_lowercase(), "trials": args.trials, "passed": passed})
    );
    anyhow::ensure!(
        passed == args.trials,
        "{} of {} trials failed",
        args.trials - passed,
        args.trials
    );
    Ok(())
}

fn temporary_result_root() -> anyhow::Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("omo-harness-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

#[derive(Clone, Copy)]
enum FakeMode {
    CrashOnQuery,
    AcknowledgeInterrupt,
}

struct FakeWorkerFactory {
    mode: FakeMode,
}

impl FakeWorkerFactory {
    fn new(mode: FakeMode) -> Self {
        Self { mode }
    }
}

impl WorkerFactory for FakeWorkerFactory {
    fn spawn(&mut self, generation: u64) -> Result<Box<dyn WorkerProcess>, String> {
        Ok(Box::new(FakeWorker {
            generation,
            mode: self.mode,
            events: VecDeque::new(),
            crash_pending: false,
            last_heartbeat: Instant::now(),
        }))
    }
}

struct FakeWorker {
    generation: u64,
    mode: FakeMode,
    events: VecDeque<WorkerEvent>,
    crash_pending: bool,
    last_heartbeat: Instant,
}

impl WorkerProcess for FakeWorker {
    fn send(&mut self, request: Envelope<Value>) -> Result<(), String> {
        match request.kind.as_str() {
            "query" if matches!(self.mode, FakeMode::CrashOnQuery) => {
                self.crash_pending = true;
            }
            "interrupt" if matches!(self.mode, FakeMode::AcknowledgeInterrupt) => {
                let target_id = request
                    .body
                    .get("target_request_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(request.request_id);
                self.events.push_back(WorkerEvent(Envelope::new(
                    self.generation,
                    request.job_id,
                    target_id,
                    "failed",
                    failed_body(
                        target_id,
                        &FailKind::Cancelled(CancelLevel::Interrupt),
                        "fake interrupt acknowledged",
                    ),
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<WorkerPoll, String> {
        if self.crash_pending {
            self.crash_pending = false;
            return Ok(WorkerPoll {
                exited: true,
                ..WorkerPoll::default()
            });
        }
        let mut events = self.events.drain(..).collect::<Vec<_>>();
        if self.last_heartbeat.elapsed() >= Duration::from_secs(1) {
            self.last_heartbeat = Instant::now();
            events.push(WorkerEvent(Envelope::new(
                self.generation,
                0,
                0,
                "heartbeat",
                json!({"t_ms":0}),
            )));
        }
        Ok(WorkerPoll {
            events,
            ..WorkerPoll::default()
        })
    }

    fn kill(&mut self) -> Result<(), String> {
        Ok(())
    }
}
#[cfg(all(test, feature = "in-process-engine"))]
mod profile_tests {
    use super::{
        nearest_rank_ms, profile_complete, profile_download_bytes, profile_downloads_within_limit,
    };

    #[test]
    fn profile_percentiles_sort_failures_after_successes() {
        let samples = [Some(18), Some(2), None, Some(9)];
        assert_eq!(nearest_rank_ms(&samples, 50), Some(9));
        assert_eq!(nearest_rank_ms(&samples, 95), None);
    }

    #[test]
    fn profile_percentiles_reject_empty_or_invalid_inputs() {
        assert_eq!(nearest_rank_ms(&[], 95), None);
        assert_eq!(nearest_rank_ms(&[Some(1)], 0), None);
        assert_eq!(nearest_rank_ms(&[Some(1)], 101), None);
    }

    #[test]
    fn profile_success_requires_exact_complete_rows() {
        assert!(profile_complete(Some(18_000), 18_000, Some(false)));
        assert!(!profile_complete(Some(17_999), 18_000, Some(false)));
        assert!(!profile_complete(Some(18_000), 18_000, Some(true)));
        assert!(!profile_complete(None, 18_000, Some(false)));
    }

    #[test]
    fn profile_station_count_ignores_header_and_blank_lines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stations.csv");
        std::fs::write(&path, "id,lat,lon\nS0,1,2\n\nS1,3,4\n").unwrap();
        let request = serde_json::json!({
            "stations_ref": path.to_string_lossy().to_string()
        });
        assert_eq!(super::profile_station_count(&request).unwrap(), 2);
    }

    #[test]
    fn profile_download_bytes_uses_the_worker_total() {
        let metrics = serde_json::json!({
            "bytes_read": 214_407,
            "index_bytes": 1_156,
            "payload_bytes": 213_251,
            "extra_bytes": 0
        });
        assert_eq!(profile_download_bytes(&metrics), Some(214_407));
        assert_eq!(
            profile_download_bytes(&serde_json::json!({"index_bytes": 1_156})),
            None
        );
    }
    #[test]
    fn profile_download_limits_match_sc002_scenarios_and_successful_tasks() {
        assert_eq!(super::profile_download_limit_bytes(1, 1, 48), 300_000);
        assert_eq!(super::profile_download_limit_bytes(1, 1, 360), 2_000_000);
        assert_eq!(super::profile_download_limit_bytes(50, 1, 360), 8_000_000);
        assert_eq!(
            profile_downloads_within_limit(&[Some(300_000)], 300_000),
            (true, 1)
        );
        assert_eq!(
            profile_downloads_within_limit(&[Some(300_001)], 300_000),
            (false, 1)
        );
        assert_eq!(
            profile_downloads_within_limit(&[Some(211_044), None], 300_000),
            (true, 1)
        );
        assert_eq!(profile_downloads_within_limit(&[None], 300_000), (false, 0));
        assert_eq!(profile_downloads_within_limit(&[], 300_000), (false, 0));
    }

    #[test]
    fn profile_nearest_rank_places_failures_last_and_none_on_failure_slot() {
        let mut samples: Vec<Option<u64>> = (1..=19).map(|i| Some(i * 100)).collect();
        samples.push(None);
        assert_eq!(super::nearest_rank_ms(&samples, 50), Some(1_000));
        assert_eq!(super::nearest_rank_ms(&samples, 95), Some(1_900));
        samples.push(None);
        // 19 successes and 2 failures (21 attempts): ceil(21 * 0.95) = rank 20 lands on None.
        assert_eq!(super::nearest_rank_ms(&samples, 95), None);
        assert_eq!(super::nearest_rank_ms(&[None, Some(50)], 50), Some(50));
    }

    #[test]
    fn map_profile_time_oracle_index_and_tiles_match_fixed_sample() {
        assert_eq!(
            super::map_profile_valid_time("2026-12-22T00:00:00Z", 24).unwrap(),
            "2026-12-23T00:00:00Z"
        );
        assert_eq!(
            super::map_profile_valid_time("2026-12-22T00:00:00Z", 49).unwrap(),
            "2026-12-24T01:00:00Z"
        );
        let point: Vec<Option<f64>> = (1..=360).map(|lead| Some(f64::from(lead))).collect();
        assert_eq!(super::map_profile_oracle_lead(&point, 24), Some(24.0));
        assert_eq!(super::map_profile_oracle_lead(&point, 49), Some(49.0));
        assert_eq!(super::map_profile_oracle_lead(&point, 0), None);
        assert_eq!(super::map_profile_oracle_lead(&point, 361), None);

        let tiles = super::map_profile_tiles(5);
        assert!(!tiles.is_empty() && tiles.len() <= 16);
        assert!(tiles.iter().all(omo_protocol::map::TileCoord::is_valid));
        let (cx, cy) = super::map_profile_web_mercator_xy(108.9, 34.3, 5);
        assert!(tiles.iter().any(|tile| tile.x == cx && tile.y == cy));
    }

    #[test]
    fn map_profile_reuse_and_ratio_helpers_are_exact() {
        assert!(super::map_profile_ratio_at_least(46, 48, 95));
        assert!(!super::map_profile_ratio_at_least(45, 48, 95));
        assert!(!super::map_profile_ratio_at_least(0, 0, 95));
        assert!(super::map_profile_cache_reused(&serde_json::json!({
            "bytes_read": 0, "range_requests": 0, "reused_blocks": 12
        })));
        assert!(!super::map_profile_cache_reused(&serde_json::json!({
            "bytes_read": 120, "range_requests": 0, "reused_blocks": 12
        })));
        assert_eq!(
            super::map_profile_latency(
                &serde_json::json!({"status": "incomplete", "load_ms": 30}),
                "load_ms"
            ),
            None
        );
        assert_eq!(
            super::map_profile_latency(
                &serde_json::json!({"status": "ok", "load_ms": 30}),
                "load_ms"
            ),
            Some(30)
        );
    }

    #[test]
    fn failed_profile_samples_keep_download_metrics_but_not_latencies() {
        let mut end_to_end = Vec::new();
        let mut series = Vec::new();
        let mut discovery = Vec::new();
        let mut download_bytes = Vec::new();
        let mut total_retries = 0u64;
        let mut successes = 0;
        let mut group_cache_hit_samples = 0u64;
        let mut uncached_target_samples = 0u64;
        super::record_zarr_profile_sample(
            serde_json::json!({
                "status": "failed",
                "download_bytes": 214_407,
                "end_to_end_ms": 100,
                "series_roundtrip_ms": 90,
                "discovery_ms": 10,
                "scan_metrics": {"scheduler_retries": 2, "group_cache_hit": true}
            }),
            &mut end_to_end,
            &mut series,
            &mut discovery,
            &mut download_bytes,
            &mut total_retries,
            &mut successes,
            &mut group_cache_hit_samples,
            &mut uncached_target_samples,
        )
        .unwrap();

        assert_eq!(end_to_end, vec![None]);
        assert_eq!(series, vec![None]);
        assert_eq!(discovery, vec![None]);
        assert_eq!(download_bytes, vec![Some(214_407)]);
        assert_eq!(total_retries, 2);
        assert_eq!(successes, 0);
        assert_eq!(group_cache_hit_samples, 0);
        assert_eq!(uncached_target_samples, 0);
    }
}
