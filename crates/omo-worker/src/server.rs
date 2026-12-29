use std::{
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use omo_protocol::{
    frame::{FrameError, decode_frame, write_frame},
    messages::{Envelope, MessageBody, PROTOCOL_VERSION, failed_body},
    state::{CancelLevel, FailKind},
};
use serde_json::{Value, json};
use thiserror::Error;

use crate::heartbeat;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendError {
    pub kind: Option<FailKind>,
    pub message: String,
}

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            kind: None,
            message: message.into(),
        }
    }

    pub fn typed(kind: FailKind, message: impl Into<String>) -> Self {
        Self {
            kind: Some(kind),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackendError {}

impl From<String> for BackendError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for BackendError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// Handle passed to a running backend task so it can report stage transitions
/// (`planning`, `reading`, `writing`, `committing`) immediately on the protocol stream.
#[derive(Clone)]
pub struct StageReporter {
    stage: Arc<Mutex<&'static str>>,
    details: Arc<Mutex<Option<Value>>>,
    emit: Arc<dyn Fn(&'static str, Value) + Send + Sync>,
}

impl StageReporter {
    pub fn set_stage(&self, stage: &'static str) {
        if let Ok(mut guard) = self.stage.lock() {
            *guard = stage;
        }
        if let Ok(mut guard) = self.details.lock() {
            *guard = None;
        }
        (self.emit)(stage, Value::Null);
    }
    pub fn set_details(&self, stage: &'static str, details: Value) {
        if let Ok(mut guard) = self.stage.lock() {
            *guard = stage;
        }
        if let Ok(mut guard) = self.details.lock() {
            *guard = Some(details.clone());
        }
        (self.emit)(stage, details);
    }
    pub fn current_stage(&self) -> &'static str {
        self.stage
            .lock()
            .map(|guard| *guard)
            .unwrap_or("reading")
    }
}

pub trait WorkerBackend: Send + 'static {
    fn set_generation(&mut self, _generation: u64) {}
    fn ready_metadata(&self) -> Value {
        Value::Null
    }
    fn ready_capabilities(&self) -> Value {
        Value::Null
    }
    fn set_stage_reporter(&mut self, _reporter: Option<StageReporter>) {}
    fn cancellation(&self) -> Option<Box<dyn Fn() + Send + Sync>> {
        None
    }
    fn bootstrap(&mut self, config: &Value, diagnostics: &mut dyn Write) -> Result<Value, String>;
    fn probe_task(&mut self) -> Result<(), String>;
    fn query(&mut self, body: &Value) -> Result<Value, BackendError>;
    fn series_plan(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("series_plan is unavailable".into())
    }
    fn zarr_discover(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("zarr_discover is unavailable".into())
    }
    fn catalog_check(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("catalog_check is unavailable".into())
    }
    fn resolve_run(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("resolve_run is unavailable".into())
    }
    fn series(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("series is unavailable".into())
    }
    fn sql_session(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("sql_session is unavailable".into())
    }
    fn icechunk_catalog_list(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("icechunk_catalog_list is unavailable".into())
    }
    fn icechunk_variables_list(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("icechunk_variables_list is unavailable".into())
    }
    fn export(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("export is unavailable".into())
    }
    fn map_load_field(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("map_load_field is unavailable".into())
    }
    fn map_load_zarr_field(
        &mut self,
        _request: &omo_protocol::map::LoadFieldRequest,
    ) -> Result<Value, BackendError> {
        Err("native Zarr map loading is unavailable".into())
    }
    fn map_render_tiles(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("map_render_tiles is unavailable".into())
    }
    fn map_inspect(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("map_inspect is unavailable".into())
    }
    fn map_layer_probe(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("map_layer_probe is unavailable".into())
    }
    fn zarr_cache(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("zarr_cache is unavailable".into())
    }
    /// 009 `source_register`: validate and register a declarative `DataSourceSpec`.
    fn source_register(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("source_register is unavailable".into())
    }
    /// 009 `block_acquire`: publish scalar or raw tile blocks into the generation arena.
    fn block_acquire(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("block_acquire is unavailable".into())
    }
    /// 009 `source_export_arrow`: decode a source ROI into an Arrow IPC `ResultRef`.
    fn source_export_arrow(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("source_export_arrow is unavailable".into())
    }
    /// 009 `compute_validate`: statically validate a `ComputeGraph` against registered sources.
    fn compute_validate(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("compute_validate is unavailable".into())
    }
    /// 009 `inference_tensor_publish`: atomically publish one local model frame.
    fn publish_inference_frame(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("inference_tensor_publish is unavailable".into())
    }
    fn archive_plan(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("archive_plan is unavailable".into())
    }
    fn archive_materialize(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Err("archive_materialize is unavailable".into())
    }
    fn snapshot_operation(&mut self, _kind: &str, _body: &Value) -> Result<Value, BackendError> {
        Err("snapshot operation is unavailable".into())
    }
    fn spatial_operation(&mut self, _kind: &str, _body: &Value) -> Result<Value, BackendError> {
        Err("spatial operation is unavailable".into())
    }
    fn interrupt(&mut self, request_id: u64) -> Result<(), String>;
    fn ensure_spatial(&mut self) -> Result<Value, String>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerExit {
    InputClosed,
    Shutdown,
    BootstrapFailed,
}

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("worker frame failed: {0}")]
    Frame(#[from] FrameError),
    #[error("worker message JSON failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("worker stdout lock is poisoned")]
    OutputPoisoned,
    #[error("worker diagnostics failed: {0}")]
    Diagnostics(#[from] io::Error),
}

pub fn run_stdio<B: WorkerBackend>(backend: B) -> Result<WorkerExit, ServerError> {
    serve(
        io::stdin(),
        heartbeat::stdout_writer(),
        &mut io::stderr(),
        backend,
    )
}

pub fn serve<R, W, L, B>(
    reader: R,
    stdout: Arc<Mutex<W>>,
    diagnostics: &mut L,
    backend: B,
) -> Result<WorkerExit, ServerError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    L: Write,
    B: WorkerBackend,
{
    let current_generation = Arc::new(AtomicU64::new(0));
    let heartbeat = heartbeat::start(Arc::clone(&stdout), Arc::clone(&current_generation));
    let result = serve_loop(reader, &stdout, diagnostics, backend, &current_generation);
    heartbeat.stop();
    result
}

struct ActiveRequest {
    request: Envelope<MessageBody>,
    cancel: Option<Box<dyn Fn() + Send + Sync>>,
    interrupted: bool,
}

enum LoopEvent<B> {
    Input(Result<Vec<u8>, FrameError>),
    Done(Box<(B, Result<Value, BackendError>)>),
}

fn serve_loop<R, W, L, B>(
    mut reader: R,
    stdout: &Arc<Mutex<W>>,
    diagnostics: &mut L,
    backend: B,
    current_generation: &AtomicU64,
) -> Result<WorkerExit, ServerError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    L: Write,
    B: WorkerBackend,
{
    use std::sync::mpsc;
    let (loop_tx, input_rx) = mpsc::channel::<LoopEvent<B>>();
    {
        let input_tx = loop_tx.clone();
        std::thread::spawn(move || {
            loop {
                let frame = decode_frame(&mut reader);
                let finished = frame.is_err();
                if input_tx.send(LoopEvent::Input(frame)).is_err() || finished {
                    break;
                }
            }
        });
    }
    let mut backend = Some(backend);
    let mut active: Option<ActiveRequest> = None;
    let mut ready = false;
    loop {
        let frame = match input_rx.recv() {
            Ok(LoopEvent::Done(done)) => {
                let (returned_backend, outcome) = *done;
                backend = Some(returned_backend);
                if let Some(active_request) = active.take() {
                    let request = active_request.request;
                    match outcome {
                        Err(error) if active_request.interrupted => send_failed(
                            stdout,
                            &request,
                            FailKind::Cancelled(CancelLevel::Interrupt),
                            &error.message,
                        )?,
                        Ok(_) if active_request.interrupted && request.kind != "export" => send_failed(
                            stdout,
                            &request,
                            FailKind::Cancelled(CancelLevel::Interrupt),
                            "request was cancelled before result publication",
                        )?,
                        Ok(result_ref) if request.kind == "export" => {
                            send_event(stdout, &request, "export_committed", result_ref)?
                        }
                        Ok(payload) if is_plain_result_request(&request.kind) => {
                            let mut body = match payload {
                                Value::Object(map) => Value::Object(map),
                                other => json!({ "payload": other }),
                            };
                            if let Some(obj) = body.as_object_mut() {
                                obj.insert("request_id".into(), json!(request.request_id));
                            }
                            send_event(stdout, &request, "result", body)?
                        }
                        Ok(query_result) => send_event(
                            stdout,
                            &request,
                            "result",
                            query_result_event_body(request.request_id, query_result),
                        )?,
                        Err(error) => {
                            let fail_kind = classify_task_failure(&request.kind, &error);
                            send_failed(stdout, &request, fail_kind, &error.message)?;
                        }
                    }
                }
                continue;
            }
            Ok(LoopEvent::Input(Ok(frame))) => frame,
            Ok(LoopEvent::Input(Err(FrameError::TruncatedLength { actual: 0 })))
            | Err(mpsc::RecvError) => {
                if let Some(ActiveRequest {
                    cancel: Some(cancel),
                    ..
                }) = &active
                {
                    cancel();
                }
                return Ok(WorkerExit::InputClosed);
            }
            Ok(LoopEvent::Input(Err(error))) => return Err(error.into()),
        };
        let request: Envelope<MessageBody> = serde_json::from_slice(&frame)?;
        if request.v != PROTOCOL_VERSION {
            send_failed(
                stdout,
                &request,
                FailKind::Query("protocol: unsupported protocol version".into()),
                "unsupported protocol version",
            )?;
            continue;
        }
        if ready && request.worker_generation != current_generation.load(Ordering::Acquire) {
            send_failed(
                stdout,
                &request,
                FailKind::Query("protocol: worker generation mismatch".into()),
                "worker generation mismatch",
            )?;
            continue;
        }
        match request.kind.as_str() {
            "hello" if !ready && active.is_none() => {
                current_generation.store(request.worker_generation, Ordering::Release);
                let engine = backend.as_mut().expect("idle backend");
                engine.set_generation(request.worker_generation);
                let config = request.body.get("bootstrap_config").unwrap_or(&Value::Null);
                writeln!(
                    diagnostics,
                    "received hello for generation {}",
                    request.worker_generation
                )?;
                match engine.bootstrap(config, diagnostics) {
                    Ok(report) => {
                        ready = true;
                        let mut ready_body = json!({"bootstrap_report": report});
                        let capabilities = engine.ready_capabilities();
                        if !capabilities.is_null() {
                            ready_body["capabilities"] = capabilities;
                        }
                        let metadata = engine.ready_metadata();
                        if !metadata.is_null() {
                            ready_body["local_http"] = metadata;
                        }
                        send_event(stdout, &request, "ready", ready_body)?;
                    }
                    Err(message) => {
                        send_event(
                            stdout,
                            &request,
                            "bootstrap_failed",
                            json!({"error": {"kind":"bootstrap", "message":message}, "report": Value::Null}),
                        )?;
                        return Ok(WorkerExit::BootstrapFailed);
                    }
                }
            }
            kind if is_task_request(kind) && ready && active.is_none() => {
                let mut engine = backend.take().expect("idle backend");
                if let Err(message) = engine.probe_task() {
                    send_failed(
                        stdout,
                        &request,
                        FailKind::Bootstrap(message.clone()),
                        &message,
                    )?;
                    return Ok(WorkerExit::BootstrapFailed);
                }
                let cancellation = engine.cancellation();
                let mut body = request.body.clone();
                if let Some(object) = body.as_object_mut() {
                    if matches!(request.kind.as_str(), "query" | "series_plan" | "series")
                        && !object.contains_key("result_id")
                    {
                        object.insert(
                            "result_id".into(),
                            json!(format!("{}-{}", request.job_id, request.request_id)),
                        );
                    }
                    if request.kind == "export" || is_feature_004_request(&request.kind) {
                        object.insert("request_id".into(), json!(request.request_id));
                    }
                    if is_feature_009_request(&request.kind) {
                        // 009 result bodies echo the envelope `request_id` (contract §1).
                        object.insert("request_id".into(), json!(request.request_id));
                    }
                }
                let tx = loop_tx.clone();
                let task_kind = request.kind.clone();
                let initial_stage = match task_kind.as_str() {
                    "series" | "map_load_field" | "zarr_discover" | "catalog_check"
                    | "resolve_run" => "planning",
                    "map_render_tiles" | "map_inspect" | "map_layer_probe" => "reading",
                    "export" => "writing",
                    _ => "reading",
                };
                let (progress, reporter) = ProgressEmitter::start(
                    Arc::clone(stdout),
                    request.clone(),
                    initial_stage,
                    request
                        .body
                        .get("progress_hz")
                        .and_then(Value::as_u64)
                        .map_or(DEFAULT_PROGRESS_HZ, |hz| hz.min(MAX_PROGRESS_HZ)),
                );
                engine.set_stage_reporter(Some(reporter));
                std::thread::spawn(move || {
                    let result = match task_kind.as_str() {
                        "export" => engine.export(&body),
                        "series_plan" => engine.series_plan(&body),
                        "zarr_discover" => engine.zarr_discover(&body),
                        "catalog_check" => engine.catalog_check(&body),
                        "resolve_run" => engine.resolve_run(&body),
                        "series" => engine.series(&body),
                        "sql_session" => engine.sql_session(&body),
                        "icechunk_catalog_list" => engine.icechunk_catalog_list(&body),
                        "icechunk_variables_list" => engine.icechunk_variables_list(&body),
                        "map_load_field" => engine.map_load_field(&body),
                        "map_render_tiles" => engine.map_render_tiles(&body),
                        "map_inspect" => engine.map_inspect(&body),
                        "map_layer_probe" => engine.map_layer_probe(&body),
                        "zarr_cache" => engine.zarr_cache(&body),
                        "source_register" => engine.source_register(&body),
                        "block_acquire" => engine.block_acquire(&body),
                        "source_export_arrow" => engine.source_export_arrow(&body),
                        "compute_validate" => engine.compute_validate(&body),
                        "inference_tensor_publish" => engine.publish_inference_frame(&body),
                        "archive_plan" => engine.archive_plan(&body),
                        "archive_materialize" => engine.archive_materialize(&body),
                        k if is_snapshot_request(k) => engine.snapshot_operation(&task_kind, &body),
                        k if is_spatial_request(k) => engine.spatial_operation(&task_kind, &body),
                        _ => engine.query(&body),
                    };
                    engine.set_stage_reporter(None);
                    progress.stop();
                    let _ = tx.send(LoopEvent::Done(Box::new((engine, result))));
                });
                active = Some(ActiveRequest {
                    request,
                    cancel: cancellation,
                    interrupted: false,
                });
            }
            "interrupt" => {
                let target = request
                    .body
                    .get("target_request_id")
                    .and_then(Value::as_u64);
                match active.as_mut() {
                    Some(ActiveRequest {
                        request: running,
                        cancel: Some(cancel),
                        interrupted,
                    }) if Some(running.request_id) == target => {
                        cancel();
                        *interrupted = true;
                    }
                    _ => send_failed(
                        stdout,
                        &request,
                        FailKind::Query("cancel: no matching interruptible request".into()),
                        "no matching interruptible request",
                    )?,
                }
            }
            "ensure_spatial" if ready && active.is_none() => {
                match backend.as_mut().expect("idle backend").ensure_spatial() {
                    Ok(report) => send_event(stdout, &request, "result", report)?,
                    Err(message) => send_failed(
                        stdout,
                        &request,
                        FailKind::Capability(message.clone()),
                        &message,
                    )?,
                }
            }
            "shutdown" => {
                if let Some(ActiveRequest {
                    cancel: Some(cancel),
                    ..
                }) = &active
                {
                    cancel();
                }
                return Ok(WorkerExit::Shutdown);
            }
            kind if is_task_request(kind) && !ready => send_failed(
                stdout,
                &request,
                FailKind::Bootstrap("worker is not bootstrapped".into()),
                "worker is not bootstrapped",
            )?,
            kind if is_task_request(kind) || kind == "ensure_spatial" => send_failed(
                stdout,
                &request,
                FailKind::Query("busy: worker already has an active request".into()),
                "worker already has an active request",
            )?,
            other => {
                let message = format!("unsupported request kind `{other}`");
                send_failed(
                    stdout,
                    &request,
                    FailKind::Query(format!("protocol: {message}")),
                    &message,
                )?;
            }
        }
    }
}

/// M2 map requests; their results are plain `result` bodies like the M1 request kinds.
fn is_map_request(kind: &str) -> bool {
    matches!(
        kind,
        "map_load_field" | "map_render_tiles" | "map_inspect" | "map_layer_probe"
    )
}

fn is_snapshot_request(kind: &str) -> bool {
    matches!(
        kind,
        "snapshot_list"
            | "snapshot_inspect"
            | "snapshot_verify"
            | "snapshot_export"
            | "snapshot_gc"
            | "snapshot_query"
    )
}

fn is_spatial_request(kind: &str) -> bool {
    matches!(
        kind,
        "spatial_aggregate" | "aux_register" | "event_composite"
    )
}

/// Feature 004 archive, snapshot, and spatial requests.
fn is_feature_004_request(kind: &str) -> bool {
    matches!(kind, "archive_plan" | "archive_materialize")
        || is_snapshot_request(kind)
        || is_spatial_request(kind)
}

/// Feature 009 unified data-source requests (`specs/009-unified-tile-source-wgsl-map/contracts/worker-protocol-009.md`).
fn is_feature_009_request(kind: &str) -> bool {
    matches!(
        kind,
        "source_register"
            | "block_acquire"
            | "source_export_arrow"
            | "compute_validate"
            | "inference_tensor_publish"
            | "zarr_cache"
    )
}

/// Requests whose backend payloads are sent directly as `result` bodies with `request_id`.
fn is_plain_result_request(kind: &str) -> bool {
    matches!(
        kind,
        "zarr_discover"
            | "catalog_check"
            | "resolve_run"
            | "series"
            | "sql_session"
            | "icechunk_catalog_list"
            | "icechunk_variables_list"
    ) || is_map_request(kind)
        || is_feature_004_request(kind)
        || is_feature_009_request(kind)
}

/// Requests that occupy the single worker task slot.
fn is_task_request(kind: &str) -> bool {
    matches!(kind, "query" | "export" | "series_plan") || is_plain_result_request(kind)
}

fn query_result_event_body(request_id: u64, payload: Value) -> Value {
    let result_ref = payload
        .get("result_ref")
        .cloned()
        .unwrap_or_else(|| payload.clone());
    let mut body = json!({"request_id": request_id, "result_ref": result_ref});
    if let Some(plot_ref) = payload.get("plot_ref") {
        body["plot_ref"] = plot_ref.clone();
    }
    if let Some(source_rows) = payload.get("plot_source_rows").and_then(Value::as_u64) {
        body["plot_source_rows"] = json!(source_rows);
    }
    if let Some(scan_metrics) = payload.get("scan_metrics") {
        body["scan_metrics"] = scan_metrics.clone();
    }
    if let Some(plan_details) = payload.get("plan_details") {
        body["plan_details"] = plan_details.clone();
    }
    body
}

fn classify_task_failure(request_kind: &str, error: &BackendError) -> FailKind {
    if let Some(kind) = &error.kind {
        return kind.clone();
    }
    let message = error.message.as_str();
    if (message.starts_with("capability `") && message.contains("is unavailable"))
        || message.contains("during ensure_spatial")
    {
        FailKind::Capability(message.to_owned())
    } else if request_kind == "export" {
        FailKind::Export(message.to_owned())
    } else {
        FailKind::Query(message.to_owned())
    }
}

fn send_failed<W: Write>(
    stdout: &Arc<Mutex<W>>,
    request: &Envelope<MessageBody>,
    kind: FailKind,
    message: &str,
) -> Result<(), ServerError> {
    send_event(
        stdout,
        request,
        "failed",
        failed_body(request.request_id, &kind, message),
    )
}

fn send_event<W: Write>(
    stdout: &Arc<Mutex<W>>,
    request: &Envelope<MessageBody>,
    kind: &str,
    body: Value,
) -> Result<(), ServerError> {
    let event = Envelope::new(
        request.worker_generation,
        request.job_id,
        request.request_id,
        kind,
        body,
    );
    let bytes = serde_json::to_vec(&event)?;
    let mut writer = stdout.lock().map_err(|_| ServerError::OutputPoisoned)?;
    write_frame(&mut *writer, &bytes)?;
    Ok(())
}

/// Progress events per second the worker emits while a task runs when the request does not
/// ask for another rate, and the highest rate it honours.
const DEFAULT_PROGRESS_HZ: u64 = 2;
const MAX_PROGRESS_HZ: u64 = 200;

/// Emits `progress` frames for one running request until it finishes. The task thread owns
/// the emitter, so a panic in the task still stops the frames when it unwinds.
struct ProgressEmitter {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ProgressEmitter {
    fn start<W>(
        stdout: Arc<Mutex<W>>,
        request: Envelope<MessageBody>,
        initial_stage: &'static str,
        hz: u64,
    ) -> (Self, StageReporter)
    where
        W: Write + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stage = Arc::new(Mutex::new(initial_stage));
        let details = Arc::new(Mutex::new(None::<Value>));
        let sequence = Arc::new(AtomicU64::new(0));
        let started = Instant::now();

        let emit_stdout = Arc::clone(&stdout);
        let emit_request = request.clone();
        let emit_seq = Arc::clone(&sequence);
        let emit_fn: Arc<dyn Fn(&'static str, Value) + Send + Sync> =
            Arc::new(move |stage_name, details| {
                let seq = emit_seq.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                let event = Envelope::new(
                    emit_request.worker_generation,
                    emit_request.job_id,
                    emit_request.request_id,
                    "progress",
                    json!({
                        "request_id": emit_request.request_id,
                        "stage": stage_name,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "sequence": seq,
                        "details": details,
                    }),
                );
                if let Ok(bytes) = serde_json::to_vec(&event)
                    && let Ok(mut writer) = emit_stdout.lock()
                {
                    let _ = write_frame(&mut *writer, &bytes);
                }
            });
        let reporter = StageReporter {
            stage: Arc::clone(&stage),
            details: Arc::clone(&details),
            emit: Arc::clone(&emit_fn),
        };

        if hz == 0 {
            return (Self { stop, thread: None }, reporter);
        }
        let thread_stop = Arc::clone(&stop);
        let thread_stage = Arc::clone(&stage);
        let thread_details = Arc::clone(&details);
        let thread = thread::spawn(move || {
            let period = Duration::from_nanos(1_000_000_000 / hz);
            loop {
                thread::park_timeout(period);
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                let current_stage = thread_stage
                    .lock()
                    .map(|guard| *guard)
                    .unwrap_or(initial_stage);
                let current_details = thread_details
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone());
                let seq = sequence.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                let mut payload = json!({
                    "request_id": request.request_id,
                    "stage": current_stage,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "sequence": seq,
                });
                if let Some(current_details) = current_details {
                    payload["details"] = current_details;
                }
                let event = Envelope::new(
                    request.worker_generation,
                    request.job_id,
                    request.request_id,
                    "progress",
                    payload,
                );
                let Ok(bytes) = serde_json::to_vec(&event) else {
                    continue;
                };
                let Ok(mut writer) = stdout.lock() else {
                    break;
                };
                if write_frame(&mut *writer, &bytes).is_err() {
                    break;
                }
            }
        });
        (
            Self {
                stop,
                thread: Some(thread),
            },
            reporter,
        )
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Cursor, Write},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Duration,
    };

    use omo_protocol::{
        frame::{decode_frame, encode_frame},
        messages::{Envelope, parse_fail_kind},
        state::{CancelLevel, FailKind},
    };
    use serde_json::{Value, json};

    use super::{BackendError, WorkerBackend, WorkerExit, query_result_event_body, serve};

    struct TestBackend {
        cancelled: Arc<AtomicBool>,
        spatial_available: bool,
        ready_metadata: Value,
    }

    impl Default for TestBackend {
        fn default() -> Self {
            Self {
                cancelled: Arc::new(AtomicBool::new(false)),
                spatial_available: false,
                ready_metadata: Value::Null,
            }
        }
    }

    impl WorkerBackend for TestBackend {
        fn ready_metadata(&self) -> Value {
            self.ready_metadata.clone()
        }

        fn cancellation(&self) -> Option<Box<dyn Fn() + Send + Sync>> {
            self.cancelled.store(false, Ordering::Release);
            let cancelled = Arc::clone(&self.cancelled);
            Some(Box::new(move || cancelled.store(true, Ordering::Release)))
        }

        fn bootstrap(
            &mut self,
            _config: &Value,
            _diagnostics: &mut dyn Write,
        ) -> Result<Value, String> {
            Ok(json!({"channel": "test"}))
        }

        fn probe_task(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn query(&mut self, body: &Value) -> Result<Value, BackendError> {
            if body.get("capability_error").and_then(Value::as_bool) == Some(true) {
                return Err("capability `httpfs` is unavailable: offline".into());
            }
            if body.get("wait_for_cancel").and_then(Value::as_bool) == Some(true) {
                for _ in 0..50 {
                    if self.cancelled.load(Ordering::Acquire) {
                        if body
                            .get("return_success_after_cancel")
                            .and_then(Value::as_bool)
                            == Some(true)
                        {
                            return Ok(json!({"result_ref": {"id": body["result_id"], "rows": 1}}));
                        }
                        return Err("interrupted".into());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                return Err("timed out waiting for cancel".into());
            }
            Ok(json!({"result_ref": {"id": body["result_id"], "rows": 1}}))
        }

        fn series_plan(&mut self, body: &Value) -> Result<Value, BackendError> {
            match body.get("plan").and_then(Value::as_str) {
                Some(plan @ ("A" | "B")) => Ok(json!({
                    "result_ref": {"id": body["result_id"], "rows": 27},
                    "scan_metrics": {"plan": plan, "scan_complete": true},
                })),
                _ => Err("series_plan plan must be \"A\" or \"B\"".into()),
            }
        }

        fn archive_plan(&mut self, body: &Value) -> Result<Value, BackendError> {
            Ok(json!({"request_id":body["request_id"],"plan":{"budget_check":{"kind":"pass"}}}))
        }

        fn archive_materialize(&mut self, body: &Value) -> Result<Value, BackendError> {
            if body.get("reject").and_then(Value::as_bool) == Some(true) {
                return Err(BackendError::typed(
                    FailKind::BudgetExceeded("test budget".into()),
                    "test budget",
                ));
            }
            Ok(
                json!({"request_id":body["request_id"].to_string(),"catalog_entry_id":body["catalog_entry_id"],"cache_hit":false,"snapshot":{"snapshot_id":"snap-test"}}),
            )
        }

        fn export(&mut self, _body: &Value) -> Result<Value, BackendError> {
            Err("overwrite confirmation is required".into())
        }

        fn spatial_operation(&mut self, kind: &str, body: &Value) -> Result<Value, BackendError> {
            if body.get("geometry_invalid").and_then(Value::as_bool) == Some(true) {
                return Err("invalid polygon geometry".into());
            }
            Ok(json!({"operation":kind,"input":body}))
        }

        fn interrupt(&mut self, _request_id: u64) -> Result<(), String> {
            Ok(())
        }

        fn ensure_spatial(&mut self) -> Result<Value, String> {
            if self.spatial_available {
                Ok(json!({"available":true}))
            } else {
                Err("spatial extension missing".into())
            }
        }
    }

    #[test]
    fn feature_009_requests_are_plain_results_and_task_requests() {
        for kind in [
            "source_register",
            "block_acquire",
            "source_export_arrow",
            "compute_validate",
            "inference_tensor_publish",
            "zarr_cache",
        ] {
            assert!(super::is_feature_009_request(kind), "{kind}");
            assert!(super::is_plain_result_request(kind), "{kind}");
            assert!(super::is_task_request(kind), "{kind}");
        }
        assert!(!super::is_feature_009_request("not_a_request"));
    }

    #[test]
    fn feature_009_invalid_arguments_are_structured_failures() {
        let fail = FailKind::InvalidArgument("invalid source".into());
        let body = omo_protocol::messages::failed_body(9, &fail, "invalid source");
        assert_eq!(parse_fail_kind(&body), Some(fail));
    }

    fn encode(env: Envelope<Value>) -> Vec<u8> {
        encode_frame(&serde_json::to_vec(&env).unwrap()).unwrap()
    }

    fn decode_all(bytes: &[u8]) -> Vec<Envelope<Value>> {
        let mut cursor = Cursor::new(bytes);
        let mut out = Vec::new();
        while (cursor.position() as usize) < bytes.len() {
            let frame = decode_frame(&mut cursor).unwrap();
            let env: Envelope<Value> = serde_json::from_slice(&frame).unwrap();
            if env.kind != "heartbeat" && env.kind != "progress" {
                out.push(env);
            }
        }
        out
    }

    #[test]
    fn ready_event_advertises_local_http_outside_the_bootstrap_report() {
        let mut input = Vec::new();
        input.extend(encode(Envelope::new(1, 0, 1, "hello", json!({}))));
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(&input).unwrap();
        drop(writer);
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let shared = Arc::clone(&stdout);
        let backend = TestBackend {
            ready_metadata: json!({"base_url":"http://127.0.0.1:45678","token":"a".repeat(64)}),
            ..TestBackend::default()
        };
        let handle = thread::spawn(move || {
            let mut diagnostics = Vec::new();
            serve(reader, shared, &mut diagnostics, backend).unwrap()
        });
        assert_eq!(handle.join().unwrap(), WorkerExit::InputClosed);
        let events = decode_all(&stdout.lock().unwrap());
        let ready = events.iter().find(|event| event.kind == "ready").unwrap();
        assert_eq!(
            ready.body["local_http"]["base_url"],
            "http://127.0.0.1:45678"
        );
        assert_eq!(ready.body["local_http"]["token"], "a".repeat(64));
        assert_eq!(ready.body["bootstrap_report"]["channel"], "test");
        assert!(ready.body["bootstrap_report"].get("local_http").is_none());
    }

    #[test]
    fn feature_004_worker_dispatch_injects_envelope_request_id_into_typed_result() {
        let mut input = Vec::new();
        input.extend(encode(Envelope::new(1, 0, 1, "hello", json!({}))));
        input.extend(encode(Envelope::new(
            1,
            7,
            42,
            "archive_plan",
            json!({"progress_hz":0}),
        )));
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(&input).unwrap();
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let shared = Arc::clone(&stdout);
        let handle = thread::spawn(move || {
            let mut stderr = Vec::new();
            serve(reader, shared, &mut stderr, TestBackend::default()).unwrap()
        });
        for _ in 0..100 {
            if decode_all(&stdout.lock().unwrap())
                .iter()
                .any(|e| e.request_id == 42)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        writer
            .write_all(&encode(Envelope::new(1, 0, 43, "shutdown", json!({}))))
            .unwrap();
        assert_eq!(handle.join().unwrap(), WorkerExit::Shutdown);
        let event = decode_all(&stdout.lock().unwrap())
            .into_iter()
            .find(|e| e.request_id == 42)
            .unwrap();
        assert_eq!(event.body["request_id"], 42);
        assert_eq!(event.body["plan"]["budget_check"]["kind"], "pass");
    }

    #[test]
    fn rejects_stale_generation_requests_with_a_typed_protocol_failure() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let shared = Arc::clone(&stdout);
        let handle = thread::spawn(move || {
            let mut stderr = Vec::new();
            serve(reader, shared, &mut stderr, TestBackend::default()).unwrap()
        });
        let wait_for = |request_id: u64| {
            for _ in 0..200 {
                if decode_all(&stdout.lock().unwrap())
                    .iter()
                    .any(|event| event.request_id == request_id)
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("timed out waiting for request {request_id}");
        };
        writer
            .write_all(&encode(Envelope::new(1, 0, 1, "hello", json!({}))))
            .unwrap();
        wait_for(1);
        writer
            .write_all(&encode(Envelope::new(
                2,
                7,
                42,
                "query",
                json!({"progress_hz":0}),
            )))
            .unwrap();
        wait_for(42);
        writer
            .write_all(&encode(Envelope::new(1, 0, 43, "shutdown", json!({}))))
            .unwrap();
        assert_eq!(handle.join().unwrap(), WorkerExit::Shutdown);
        let failure = decode_all(&stdout.lock().unwrap())
            .into_iter()
            .find(|event| event.request_id == 42)
            .unwrap();
        assert_eq!(failure.kind, "failed");
        assert!(
            failure.body["message"]
                .as_str()
                .unwrap()
                .contains("worker generation mismatch")
        );
    }

    #[test]
    fn feature_004_archive_plan_and_materialize_keep_framing_typed_results_and_failures() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let shared = Arc::clone(&stdout);
        let handle = thread::spawn(move || {
            let mut stderr = Vec::new();
            serve(reader, shared, &mut stderr, TestBackend::default()).unwrap()
        });
        let wait_for = |request_id: u64| {
            for _ in 0..200 {
                if decode_all(&stdout.lock().unwrap())
                    .iter()
                    .any(|e| e.request_id == request_id)
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("timed out waiting for request {request_id}");
        };
        writer
            .write_all(&encode(Envelope::new(1, 0, 1, "hello", json!({}))))
            .unwrap();
        wait_for(1);
        writer
            .write_all(&encode(Envelope::new(
                1,
                7,
                42,
                "archive_plan",
                json!({"progress_hz":0}),
            )))
            .unwrap();
        wait_for(42);
        writer
            .write_all(&encode(Envelope::new(
                1,
                7,
                43,
                "archive_materialize",
                json!({"catalog_entry_id":"copernicus_era5.temperature_2m","progress_hz":0}),
            )))
            .unwrap();
        wait_for(43);
        writer
            .write_all(&encode(Envelope::new(
                1,
                7,
                44,
                "archive_materialize",
                json!({"reject":true,"progress_hz":0}),
            )))
            .unwrap();
        wait_for(44);
        writer
            .write_all(&encode(Envelope::new(1, 0, 45, "shutdown", json!({}))))
            .unwrap();
        assert_eq!(handle.join().unwrap(), WorkerExit::Shutdown);
        let events = decode_all(&stdout.lock().unwrap());
        let plan = events.iter().find(|e| e.request_id == 42).unwrap();
        assert_eq!(plan.kind, "result");
        assert_eq!(plan.body["request_id"], 42);
        assert_eq!(plan.body["plan"]["budget_check"]["kind"], "pass");
        let materialized = events.iter().find(|e| e.request_id == 43).unwrap();
        assert_eq!(materialized.kind, "result");
        assert_eq!(materialized.body["request_id"], 43);
        assert_eq!(
            materialized.body["catalog_entry_id"],
            "copernicus_era5.temperature_2m"
        );
        assert_eq!(materialized.body["snapshot"]["snapshot_id"], "snap-test");
        let failed = events.iter().find(|e| e.request_id == 44).unwrap();
        assert_eq!(failed.kind, "failed");
        assert!(matches!(
            parse_fail_kind(&failed.body),
            Some(FailKind::BudgetExceeded(_))
        ));
    }

    #[test]
    fn feature_004_spatial_endpoints_keep_framing_request_ids_and_failures() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let shared = Arc::clone(&stdout);
        let handle = thread::spawn(move || {
            let mut stderr = Vec::new();
            serve(
                reader,
                shared,
                &mut stderr,
                TestBackend {
                    cancelled: Arc::new(AtomicBool::new(false)),
                    spatial_available: true,
                    ready_metadata: Value::Null,
                },
            )
            .unwrap()
        });
        let wait_for = |request_id: u64| {
            for _ in 0..200 {
                if decode_all(&stdout.lock().unwrap())
                    .iter()
                    .any(|e| e.request_id == request_id)
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("timed out waiting for request {request_id}");
        };
        writer
            .write_all(&encode(Envelope::new(1, 0, 1, "hello", json!({}))))
            .unwrap();
        wait_for(1);
        for (request_id, kind) in [
            (42, "spatial_aggregate"),
            (43, "aux_register"),
            (44, "event_composite"),
        ] {
            writer
                .write_all(&encode(Envelope::new(
                    1,
                    7,
                    request_id,
                    kind,
                    json!({"progress_hz":0}),
                )))
                .unwrap();
            wait_for(request_id);
        }
        writer
            .write_all(&encode(Envelope::new(
                1,
                7,
                45,
                "spatial_aggregate",
                json!({"progress_hz":0,"geometry_invalid":true}),
            )))
            .unwrap();
        wait_for(45);
        writer
            .write_all(&encode(Envelope::new(1, 0, 46, "shutdown", json!({}))))
            .unwrap();
        assert_eq!(handle.join().unwrap(), WorkerExit::Shutdown);
        let events = decode_all(&stdout.lock().unwrap());
        for (request_id, kind) in [
            (42, "spatial_aggregate"),
            (43, "aux_register"),
            (44, "event_composite"),
        ] {
            let event = events.iter().find(|e| e.request_id == request_id).unwrap();
            assert_eq!(event.kind, "result", "{event:?}");
            assert_eq!(event.body["request_id"], request_id);
            assert_eq!(event.body["operation"], kind);
        }
        let failed = events.iter().find(|e| e.request_id == 45).unwrap();
        assert_eq!(failed.kind, "failed");
        assert!(matches!(
            parse_fail_kind(&failed.body),
            Some(FailKind::Query(_))
        ));
    }

    #[test]
    fn result_event_keeps_full_result_and_publishes_plot_artifact() {
        let body = query_result_event_body(
            17,
            json!({
                "result_ref": {"id": "query", "rows": 20_000},
                "plot_ref": {"id": "query-plot", "rows": 10_000},
                "plot_source_rows": 20_000,
                "scan_metrics": {"scan_complete": true}
            }),
        );

        assert_eq!(body["request_id"], 17);
        assert_eq!(body["result_ref"]["id"], "query");
        assert_eq!(body["plot_ref"]["id"], "query-plot");
        assert_eq!(body["plot_source_rows"], 20_000);
        assert_eq!(body["scan_metrics"]["scan_complete"], true);
    }

    #[test]
    fn legacy_backend_result_remains_a_result_ref() {
        let body = query_result_event_body(18, json!({"id": "legacy", "rows": 1}));
        assert_eq!(body["result_ref"]["id"], "legacy");
        assert!(body.get("plot_ref").is_none());
    }

    #[test]
    fn series_plan_and_structured_fail_kinds_follow_worker_contract() {
        let mut input = Vec::new();
        input.extend(encode(Envelope::new(1, 0, 1, "hello", json!({}))));
        input.extend(encode(Envelope::new(
            1,
            2,
            2,
            "series_plan",
            json!({"plan": "A", "progress_hz": 0}),
        )));
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(&input).unwrap();
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stdout_clone = Arc::clone(&stdout);
        let handle = thread::spawn(move || {
            let mut stderr = Vec::new();
            serve(reader, stdout_clone, &mut stderr, TestBackend::default()).unwrap()
        });

        // Wait for series_plan A to finish, then send B, malformed series_plan, export fail, capability fail, unmatched interrupt, and cancelable query.
        let wait_for_request = |req_id: u64| {
            for _ in 0..100 {
                let events = decode_all(&stdout.lock().unwrap());
                if events.iter().any(|e| e.request_id == req_id) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for request {req_id}");
        };

        wait_for_request(2);
        writer
            .write_all(&encode(Envelope::new(
                1,
                2,
                3,
                "series_plan",
                json!({"plan": "B", "progress_hz": 0}),
            )))
            .unwrap();
        wait_for_request(3);

        writer
            .write_all(&encode(Envelope::new(
                1,
                2,
                4,
                "series_plan",
                json!({"plan": "Z", "progress_hz": 0}),
            )))
            .unwrap();
        wait_for_request(4);

        writer
            .write_all(&encode(Envelope::new(
                1,
                3,
                5,
                "export",
                json!({"progress_hz": 0}),
            )))
            .unwrap();
        wait_for_request(5);

        writer
            .write_all(&encode(Envelope::new(
                1,
                4,
                6,
                "query",
                json!({"capability_error": true, "progress_hz": 0}),
            )))
            .unwrap();
        wait_for_request(6);

        writer
            .write_all(&encode(Envelope::new(
                1,
                5,
                7,
                "interrupt",
                json!({"target_request_id": 999}),
            )))
            .unwrap();
        wait_for_request(7);

        writer
            .write_all(&encode(Envelope::new(
                1,
                6,
                8,
                "query",
                json!({"wait_for_cancel": true, "progress_hz": 0}),
            )))
            .unwrap();
        thread::sleep(Duration::from_millis(50));
        writer
            .write_all(&encode(Envelope::new(
                1,
                6,
                9,
                "interrupt",
                json!({"target_request_id": 8}),
            )))
            .unwrap();
        wait_for_request(8);

        writer
            .write_all(&encode(Envelope::new(
                1,
                7,
                10,
                "query",
                json!({
                    "wait_for_cancel": true,
                    "return_success_after_cancel": true,
                    "progress_hz": 0
                }),
            )))
            .unwrap();
        thread::sleep(Duration::from_millis(50));
        writer
            .write_all(&encode(Envelope::new(
                1,
                7,
                11,
                "interrupt",
                json!({"target_request_id": 10}),
            )))
            .unwrap();
        wait_for_request(10);

        writer
            .write_all(&encode(Envelope::new(1, 0, 12, "shutdown", json!({}))))
            .unwrap();
        drop(writer);

        assert_eq!(handle.join().unwrap(), WorkerExit::Shutdown);
        let events = decode_all(&stdout.lock().unwrap());
        let by_req = |id: u64| events.iter().find(|e| e.request_id == id).unwrap().clone();

        let plan_a = by_req(2);
        assert_eq!(plan_a.kind, "result");
        assert_eq!(plan_a.body["scan_metrics"]["plan"], "A");

        let plan_b = by_req(3);
        assert_eq!(plan_b.kind, "result");
        assert_eq!(plan_b.body["scan_metrics"]["plan"], "B");

        let bad_plan = by_req(4);
        assert_eq!(bad_plan.kind, "failed");
        assert!(matches!(
            parse_fail_kind(&bad_plan.body),
            Some(FailKind::Query(_))
        ));

        let export_fail = by_req(5);
        assert_eq!(export_fail.kind, "failed");
        assert!(matches!(
            parse_fail_kind(&export_fail.body),
            Some(FailKind::Export(_))
        ));

        let cap_fail = by_req(6);
        assert_eq!(cap_fail.kind, "failed");
        assert!(matches!(
            parse_fail_kind(&cap_fail.body),
            Some(FailKind::Capability(_))
        ));

        let unmatched_int = by_req(7);
        assert_eq!(unmatched_int.kind, "failed");
        assert!(matches!(
            parse_fail_kind(&unmatched_int.body),
            Some(FailKind::Query(_))
        ));

        let cancelled = by_req(8);
        assert_eq!(cancelled.kind, "failed");
        assert_eq!(
            parse_fail_kind(&cancelled.body),
            Some(FailKind::Cancelled(CancelLevel::Interrupt))
        );

        let late_success = by_req(10);
        assert_eq!(late_success.kind, "failed");
        assert_eq!(
            parse_fail_kind(&late_success.body),
            Some(FailKind::Cancelled(CancelLevel::Interrupt))
        );
    }

    #[test]
    fn periodic_progress_frames_keep_zarr_state_until_stage_reset() {
        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let request = Envelope::new(1, 1, 42, "series", json!({}));
        let (progress, reporter) =
            super::ProgressEmitter::start(Arc::clone(&stdout), request, "reading", 200);
        reporter.set_details(
            "reading",
            serde_json::json!({"zarr_state": "rate_limited", "retry_after_ms": 25}),
        );
        thread::sleep(Duration::from_millis(40));
        reporter.set_stage("reading");
        thread::sleep(Duration::from_millis(30));
        progress.stop();

        let bytes = stdout.lock().unwrap();
        let mut cursor = Cursor::new(&bytes[..]);
        let mut saw_periodic_rate_limited = false;
        let mut saw_reset_after_wait = false;
        let mut immediate_seen = false;
        while (cursor.position() as usize) < bytes.len() {
            let frame = decode_frame(&mut cursor).unwrap();
            let env: serde_json::Value = serde_json::from_slice(&frame).unwrap();
            let body = &env["body"];
            if body.get("details").is_some_and(|details| details.is_null()) {
                immediate_seen = true;
            }
            if body.pointer("/details/zarr_state").and_then(|v| v.as_str())
                == Some("rate_limited")
            {
                if body.get("sequence").and_then(|v| v.as_u64()).unwrap_or(0) > 1 {
                    saw_periodic_rate_limited = true;
                }
            } else if saw_periodic_rate_limited
                && body.get("details").is_none_or(|details| details.is_null())
            {
                saw_reset_after_wait = true;
            }
        }
        assert!(immediate_seen);
        assert!(saw_periodic_rate_limited);
        assert!(saw_reset_after_wait);
    }
}
