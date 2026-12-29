//! Main Omobench workbench composition.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use nsh_base::{
    button,
    dock::{
        DockArea, DockAreaApi, DockAreaLayout, DockLayout, DockPanel, DockPanelOptions,
        DockPlacement, DockRegion, DockTab, dock_area,
    },
    input,
};
use nsh_core::{
    desktop::MenuRole,
    element::{
        Root, Rows,
        desktop::{MenuItem, set_application_menu},
    },
    prelude::*,
};
use omo_project::PreviewKey;
use omo_protocol::{
    messages::parse_fail_kind,
    result_ref::ResultRef,
    state::{CancelLevel, FailKind},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::host::{
    preview_queue::{Completion, PreviewOutcome, PreviewQueue, PreviewRequest, QueueAction},
    runtime::{self, EngineHandle, RuntimeEvent},
};

use super::{
    dialogs, map_view, plot_view, project_ctl, series_panel, sql_view, table_view, tasks_view,
};

const INITIAL_SQL: &str = "-- Edit this query, then run a preview.\nSELECT 1 AS value";
const INITIAL_SQL_ENV: &str = "OMOBENCH_INITIAL_SQL";
const PROGRESS_HZ_ENV: &str = "OMOBENCH_PROGRESS_HZ";
const DOC_ID: &str = "untitled-project";
const JOB_ID: u64 = 1;

fn sorted_query(sql: &str, sort: Option<nsh_base::DataTableSort>) -> String {
    let Some(sort) = sort else {
        return sql.to_owned();
    };
    let query = sql.trim().trim_end_matches(';').trim();
    let column = sort.key.to_string().replace('"', "\"\"");
    let direction = match sort.direction {
        nsh_base::DataTableSortDirection::Ascending => "ASC",
        nsh_base::DataTableSortDirection::Descending => "DESC",
    };
    format!("SELECT * FROM ({query}) AS omo_sorted ORDER BY \"{column}\" {direction}")
}

#[derive(Clone)]
struct PendingPreview {
    request_id: u64,
    key: PreviewKey,
    sql: String,
    submitted_at: Instant,
    is_zarr: bool,
}

pub fn preview_presentation_elapsed_ms(submitted_at: Instant) -> u64 {
    submitted_at.elapsed().as_millis().min(86_400_000) as u64
}

fn presented_timing_event(elapsed_ms: u64, row_count: u64) -> Value {
    json!({
        "event": "user_submit_to_presented",
        "clock": "monotonic_instant",
        "elapsed_ms": elapsed_ms,
        "row_count": row_count,
    })
}

fn append_presented_timing_log(path: std::ffi::OsString, elapsed_ms: u64, row_count: u64) {
    use std::io::Write as _;

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{}", presented_timing_event(elapsed_ms, row_count));
    }
}

/// Offloads sanitized monotonic user-submit-to-presented timing log persistence to a blocking
/// worker thread so the NSH UI main thread never performs synchronous file IO.
fn record_user_submit_to_presented_nonblocking(submitted_at: Instant, row_count: u64) -> u64 {
    let elapsed_ms = preview_presentation_elapsed_ms(submitted_at);
    if let Some(path) = std::env::var_os("OMOBENCH_TIMING_LOG") {
        spawn(async move {
            let _ = blocking(move || append_presented_timing_log(path, elapsed_ms, row_count)).await;
        });
    }
    elapsed_ms
}

fn sql_export_blocker(reference: &ResultRef) -> Option<&'static str> {
    if reference.truncated {
        Some(
            "Cannot export a truncated preview as a complete result; narrow the query or run a full series query first.",
        )
    } else {
        None
    }
}

fn build_sql_preview_key(
    current_revision: u64,
    query: &str,
    generation: u64,
    series: &series_panel::SeriesController,
) -> PreviewKey {
    let (stations_hash, catalog_version, run_ref, window, max_distance_m) =
        series.preview_binding();
    let zarr_selection = series.snapshot_zarr_selection();
    PreviewKey {
        doc_id: DOC_ID.into(),
        revision: current_revision,
        view_id: "sql-main".into(),
        query_hash: format!("{:x}", Sha256::digest(query.as_bytes())),
        stations_hash,
        catalog_version,
        run_ref,
        window: omo_project::preview_key::PreviewWindow {
            start_h: window[0],
            end_h: window[1],
        },
        max_distance_m,
        worker_generation: generation,
    }
    .with_zarr_selection(zarr_selection.as_ref())
}

fn with_removed_pending<T, R>(
    pending: &RefCell<HashMap<u64, T>>,
    request_id: u64,
    after_remove: impl FnOnce(Option<T>) -> R,
) -> R {
    let removed = pending.borrow_mut().remove(&request_id);
    after_remove(removed)
}

fn send_preview(engine: &EngineHandle, preview: &PendingPreview) -> Result<(), String> {
    let mut body = json!({
        "sql": preview.sql,
        "purpose": "preview",
        "limits": {"rows": 100_000, "bytes": 64 * 1024 * 1024}
    });
    if let Some(hz) = std::env::var(PROGRESS_HZ_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        body["progress_hz"] = json!(hz.min(200));
    }
    engine.send_request(JOB_ID, preview.request_id, "query", body)
}

pub fn root() -> Root {
    Root::of::<AppShell>()
}

#[component]
fn AppShell() -> impl IntoElement {
    nsh_core::element::desktop::window()
        .id("main")
        .title("Omobench Studio")
        .default_size(size(px(1440.0), px(960.0)))
        .content(workspace_content)
}

fn workspace_content() -> impl IntoElement {
    let sql = signal(std::env::var(INITIAL_SQL_ENV).unwrap_or_else(|_| String::from(INITIAL_SQL)));
    let revision = signal(0u64);
    let request_count = signal(0u64);
    let latest_preview_request = signal(0u64);
    let sort_state = signal(None::<nsh_base::DataTableSort>);
    let preview_queue = stored(PreviewQueue::default());
    let fixture_path = crate::host::fixture_result::env_path();
    let task_status = signal(if fixture_path.is_some() {
        String::from("Loading fixture result…")
    } else {
        String::from("Starting engine worker…")
    });
    let task_stage = signal(String::from("idle"));
    let last_scan_metrics = signal(None::<Value>);
    let file_status = signal(String::from("No file action yet."));
    let manual_export_path = signal(String::new());
    let result = signal(None::<ResultRef>);
    let plot_input = signal(None::<plot_view::PlotInput>);
    let stale_result = signal(None::<String>);
    let chart_rows = signal(Rows::default());
    let worker_ready = signal(false);
    let worker_generation = signal(0u64);
    let worker_state = signal(String::from("STARTING"));
    let bootstrap_report = signal(None::<Value>);
    let pending_previews = Rc::new(RefCell::new(HashMap::<u64, PendingPreview>::new()));
    let cancelled_previews = Rc::new(RefCell::new(HashSet::<u64>::new()));
    let export_requests =
        Rc::new(RefCell::new(HashMap::<u64, (PathBuf, String, Option<String>)>::new()));
    let (engine, event_receiver) = runtime::start_from_env();
    let layout = signal(default_layout());
    let dock_ref = component_ref::<DockArea>();
    let series = series_panel::SeriesController::new(
        engine.clone(),
        request_count,
        worker_ready,
        worker_generation,
        result,
        plot_input,
        stale_result,
    );
    let series_for_table_metadata = series.clone();
    let zarr_table_metadata = computed(move || {
        let outcome = series_for_table_metadata.outcome.get()?;
        let zarr = outcome.body.zarr?;
        Some((zarr, outcome.body.run.reference_time_utc))
    });
    let map = map_view::MapController::new(
        engine.clone(),
        series.clone(),
        worker_ready,
        worker_generation,
    );

    if let Some(fixture_path) = fixture_path {
        let fixture_result = result;
        let fixture_status = task_status;
        let latest_preview = latest_preview_request;
        spawn(async move {
            let loaded =
                blocking(move || crate::host::fixture_result::load_from_path(&fixture_path)).await;
            if latest_preview.get_untracked() != 0 || fixture_result.get_untracked().is_some() {
                return;
            }
            match loaded {
                Ok(Ok(reference)) => {
                    let row_count = reference.rows;
                    fixture_result.set(Some(reference));
                    fixture_status.set(format!("Loaded fixture result ({row_count} rows)."));
                }
                Ok(Err(error)) => fixture_status.set(error),
                Err(error) => fixture_status.set(format!("Fixture load task failed: {error}")),
            }
        });
    }

    let dispatch_next_preview: Rc<dyn Fn()> = Rc::new({
        let preview_queue = preview_queue;
        let pending_previews = Rc::clone(&pending_previews);
        let worker_generation = worker_generation;
        let engine = engine.clone();
        let task_status = task_status;
        move || {
            let mut next = preview_queue.with(|queue| queue.take_dispatch(DOC_ID));
            while let Some(request) = next {
                let mut pending = pending_previews.borrow_mut().remove(&request.request_id);
                if let Some(pending) = pending.as_mut() {
                    let generation = worker_generation.get_untracked();
                    pending.key.worker_generation = generation;
                    preview_queue.with(|queue| {
                        queue.update_running_generation(DOC_ID, request.request_id, generation)
                    });
                }
                match pending {
                    Some(pending) => match send_preview(&engine, &pending) {
                        Ok(()) => {
                            pending_previews
                                .borrow_mut()
                                .insert(request.request_id, pending);
                            break;
                        }
                        Err(error) => {
                            preview_queue.with(|queue| {
                                queue.complete(
                                    request.request_id,
                                    PreviewOutcome::Failure(error.clone()),
                                )
                            });
                            task_status.set(format!(
                                "Could not dispatch preview {}: {error}",
                                request.request_id
                            ));
                        }
                    },
                    None => {
                        preview_queue.with(|queue| {
                            queue.complete(
                                request.request_id,
                                PreviewOutcome::Failure("preview request was lost".into()),
                            )
                        });
                        task_status.set(format!(
                            "Preview {} had no request data.",
                            request.request_id
                        ));
                    }
                }
                next = preview_queue.with(|queue| queue.take_dispatch(DOC_ID));
            }
        }
    });

    let run_preview: Rc<dyn Fn()> = Rc::new({
        let sql = sql;
        let revision = revision;
        let request_count = request_count;
        let latest_preview_request = latest_preview_request;
        let sort_state = sort_state;
        let preview_queue = preview_queue;
        let worker_ready = worker_ready;
        let worker_generation = worker_generation;
        let pending_previews = Rc::clone(&pending_previews);
        let result = result;
        let stale_result = stale_result;
        let engine = engine.clone();
        let task_status = task_status;
        let series_for_preview = series.clone();
        move || {
            let request_id = request_count.get_untracked().saturating_add(1);
            request_count.set(request_id);
            latest_preview_request.set(request_id);
            let query = sorted_query(&sql.get_untracked(), sort_state.get_untracked());
            stale_result.set(
                result
                    .get_untracked()
                    .map(|_| "Preview running; showing the last successful result.".to_owned()),
            );
            let current_revision = revision.get_untracked();
            let generation = worker_generation.get_untracked();
            let key = build_sql_preview_key(current_revision, &query, generation, &series_for_preview);
            let is_zarr = series_for_preview
                .outcome
                .get_untracked()
                .is_some_and(|outcome| outcome.body.zarr.is_some())
                || series_for_preview
                    .selected_catalog_entry_tracked()
                    .is_some_and(|entry| entry.zarr_layout.is_some());
            let pending = PendingPreview {
                request_id,
                key: key.clone(),
                sql: query,
                submitted_at: Instant::now(),
                is_zarr,
            };
            pending_previews
                .borrow_mut()
                .insert(request_id, pending.clone());
            let action =
                preview_queue.with(|queue| queue.submit(PreviewRequest::new(key, request_id)));
            match action {
                QueueAction::Start(id) => {
                    if let Err(error) = send_preview(&engine, &pending) {
                        pending_previews.borrow_mut().remove(&id);
                        preview_queue.with(|queue| {
                            queue.complete(id, PreviewOutcome::Failure(error.clone()))
                        });
                        task_status.set(format!("Could not dispatch preview {id}: {error}"));
                    } else if worker_ready.get_untracked() {
                        task_status.set(format!("Preview {id} is running."));
                    } else {
                        task_status.set(format!("Preview {id} is waiting for worker bootstrap."));
                    }
                }
                QueueAction::Interrupt { request_id: active } => {
                    match engine.cancel(JOB_ID, active) {
                        Ok(()) => task_status.set(format!(
                            "Preview {request_id} is waiting for request {active} to cancel."
                        )),
                        Err(error) => {
                            task_status.set(format!("Could not cancel preview {active}: {error}"))
                        }
                    }
                }
                QueueAction::Queued => task_status.set(format!(
                    "Preview {request_id} is coalesced behind the active request."
                )),
            }
        }
    });

    let on_edit: Rc<dyn Fn(String)> = Rc::new({
        let sql = sql;
        let revision = revision;
        let result = result;
        let stale_result = stale_result;
        move |next| {
            sql.set(next);
            revision.update(|value| *value = value.saturating_add(1));
            stale_result.set(
                result
                    .get_untracked()
                    .map(|_| "SQL edited; this table shows an earlier revision.".to_owned()),
            );
        }
    });

    {
        let events = event_receiver;
        let preview_queue = preview_queue;
        let pending_previews = Rc::clone(&pending_previews);
        let cancelled_previews = Rc::clone(&cancelled_previews);
        let export_requests = Rc::clone(&export_requests);
        let latest_preview_request = latest_preview_request;
        let current_revision = revision;
        let current_sql = sql;
        let current_sort_state = sort_state;
        let current_result = result;
        let current_plot_input = plot_input;
        let stale_result = stale_result;
        let worker_ready = worker_ready;
        let worker_generation = worker_generation;
        let worker_state = worker_state;
        let bootstrap_report = bootstrap_report;
        let task_status = task_status;
        let file_status = file_status;
        let dispatch_next = dispatch_next_preview.clone();
        let series = series.clone();
        let map = map.clone();
        let event_engine = engine.clone();
        spawn(async move {
            loop {
                loop {
                    match events.try_recv() {
                        Ok(RuntimeEvent::StartupFailed(message)) => {
                            worker_ready.set(false);
                            worker_state.set("FAILED".into());
                            bootstrap_report.set(None);
                            task_status.set(message);
                        }
                        Ok(RuntimeEvent::RecoveryScanFailed(message)) => {
                            file_status.set(format!("Could not scan saved exports: {message}"));
                        }
                        Ok(RuntimeEvent::Recovery(recovery)) => {
                            match recovery.verdict {
                                crate::host::export_scan::ExportVerdict::Finished => file_status
                                    .set(format!(
                                        "Recovered completed export: {}",
                                        recovery.target.display()
                                    )),
                                crate::host::export_scan::ExportVerdict::Incomplete => file_status
                                    .set(format!(
                                        "Incomplete export — re-run: {}",
                                        recovery.target.display()
                                    )),
                            }
                        }
                        Ok(RuntimeEvent::Worker(event)) => {
                            let previous_generation = worker_generation.get_untracked();
                            worker_generation.set(event.0.worker_generation);
                            match event.0.kind.as_str() {
                                "progress" => {
                                    if let Some(stage) =
                                        event.0.body.get("stage").and_then(Value::as_str)
                                    {
                                        task_stage.set(stage.to_owned());
                                    }
                                }
                                "result" => {
                                    task_stage.set("idle".into());
                                    if let Some(metrics) = event.0.body.get("scan_metrics") {
                                        last_scan_metrics.set(Some(metrics.clone()));
                                    }
                                }
                                "export_committed" | "failed" => {
                                    task_stage.set("idle".into());
                                }
                                _ => {}
                            }
                            let revoke_all_zarr = |request_id: u64, message: &str| {
                                pending_previews.borrow_mut().remove(&request_id);
                                let mut ids: Vec<u64> =
                                    pending_previews.borrow().keys().copied().collect();
                                for id in preview_queue.with(|queue| queue.revoke()) {
                                    if !ids.contains(&id) {
                                        ids.push(id);
                                    }
                                }
                                for id in ids {
                                    cancelled_previews.borrow_mut().insert(id);
                                    let _ = event_engine.clone().cancel(JOB_ID, id);
                                }
                                pending_previews.borrow_mut().clear();
                                result.set(None);
                                plot_input.set(None);
                                chart_rows.set(Rows::default());
                                stale_result.set(None);
                                series.revoke_zarr_data(message);
                                map.revoke_zarr_access(message);
                                task_status.set(format!(
                                    "Zarr authorization changed; removed restricted results and SQL preview state ({message})."
                                ));
                            };
                            let is_zarr_revoked = event.0.kind.as_str() == "failed"
                                && super::zarr_auth_revoked(&event.0.body);
                            let had_zarr =
                                is_zarr_revoked && (map.has_zarr_data() || series.has_zarr_data());
                            let revoked_message = is_zarr_revoked.then(|| {
                                event
                                    .0
                                    .body
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("worker request failed")
                                    .to_owned()
                            });
                            if matches!(
                                event.0.kind.as_str(),
                                "result" | "failed" | "progress" | "export_committed"
                            ) && map.handle_event(
                                event.0.kind.as_str(),
                                event.0.request_id,
                                &event.0.body,
                            ) {
                                if let Some(message) = &revoked_message
                                    && had_zarr
                                {
                                    revoke_all_zarr(event.0.request_id, message);
                                }
                                continue;
                            }
                            if matches!(event.0.kind.as_str(), "result" | "failed" | "progress")
                                && series.handle_event(
                                    event.0.kind.as_str(),
                                    event.0.request_id,
                                    event.0.worker_generation,
                                    &event.0.body,
                                )
                            {
                                if let Some(message) = &revoked_message
                                    && had_zarr
                                {
                                    revoke_all_zarr(event.0.request_id, message);
                                }
                                continue;
                            }
                            match event.0.kind.as_str() {
                                "ready" => {
                                    #[cfg(feature = "map-cef")]
                                    map.set_local_http_session(
                                        event.0.body.get("local_http").cloned(),
                                    );
                                    if previous_generation != 0
                                        && previous_generation != event.0.worker_generation
                                    {
                                        map.on_worker_restart();
                                    }
                                    if previous_generation != 0
                                        && previous_generation != event.0.worker_generation
                                        && current_result.get_untracked().is_some_and(|reference| {
                                            reference.generation != event.0.worker_generation
                                        })
                                    {
                                        stale_result.set(Some(
                                            "Worker restarted; displaying the last successful result.".into(),
                                        ));
                                    }
                                    if previous_generation != 0
                                        && previous_generation != event.0.worker_generation
                                    {
                                        // In-flight previews died with the old worker. Drop queue
                                        // state instead of re-keying requests onto a new generation.
                                        let running_ids =
                                            preview_queue.with(|queue| queue.revoke());
                                        for id in running_ids {
                                            cancelled_previews.borrow_mut().insert(id);
                                            pending_previews.borrow_mut().remove(&id);
                                        }
                                    }
                                    worker_ready.set(true);
                                    worker_state.set("READY".into());
                                    series.on_worker_ready();
                                    bootstrap_report
                                        .set(event.0.body.get("bootstrap_report").cloned());
                                    task_status.set(format!(
                                        "Engine ready at generation {}.",
                                        event.0.worker_generation
                                    ));
                                }
                                "bootstrap_failed" => {
                                    worker_ready.set(false);
                                    worker_state.set("FAILED".into());
                                    let message = event
                                        .0
                                        .body
                                        .pointer("/error/message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("worker bootstrap failed");
                                    task_status.set(format!("Bootstrap failed: {message}"));
                                }
                                "result" => {
                                    let request_id = event.0.request_id;
                                    with_removed_pending(
                                        &pending_previews,
                                        request_id,
                                        |pending| {
                                            if let Some(pending) = pending {
                                                let cancelled = cancelled_previews
                                                    .borrow_mut()
                                                    .remove(&request_id);
                                                if cancelled {
                                                    let completion = preview_queue.with(|queue| {
                                                        queue.complete(
                                                            request_id,
                                                            PreviewOutcome::Failure(
                                                                "preview cancelled by user".into(),
                                                            ),
                                                        )
                                                    });
                                                    if completion == Completion::RetainedStale {
                                                        stale_result.set(Some(
                                                    "Preview cancelled; displaying the last successful result.".into(),
                                                ));
                                                    }
                                                    if completion != Completion::DiscardedSuperseded
                                                    {
                                                        task_status.set(format!(
                                                            "Preview {request_id} was cancelled."
                                                        ));
                                                    }
                                                } else if let Some(value) =
                                                    event.0.body.get("result_ref").cloned()
                                                {
                                                    match serde_json::from_value::<ResultRef>(
                                                        value.clone(),
                                                    ) {
                                                        Ok(reference) => {
                                                            let new_plot_input = event
                                                                .0
                                                                .body
                                                                .get("plot_ref")
                                                                .filter(|value| !value.is_null())
                                                                .and_then(|value| {
                                                                    serde_json::from_value::<
                                                                        ResultRef,
                                                                    >(
                                                                        value.clone()
                                                                    )
                                                                    .ok()
                                                                })
                                                                .filter(|plot_ref| {
                                                                    plot_ref.generation
                                                                        == reference.generation
                                                                })
                                                                .map(|plot_ref| {
                                                                    plot_view::PlotInput {
                                                                        source_rows: event
                                                                            .0
                                                                            .body
                                                                            .get("plot_source_rows")
                                                                            .and_then(Value::as_u64)
                                                                            .unwrap_or(
                                                                                plot_ref.rows,
                                                                            ),
                                                                        reference: plot_ref,
                                                                        worker_sampled: true,
                                                                        zarr: event.0.body.get("zarr").and_then(|value| serde_json::from_value(value.clone()).ok()),
                                                                        run_reference_time_utc: event.0.body.get("run").and_then(|run| run.get("reference_time_utc")).and_then(Value::as_str).map(str::to_owned),
                                                                    }
                                                                });
                                                            let completion =
                                                                preview_queue.with(|queue| {
                                                                    queue.complete(
                                                                        request_id,
                                                                        PreviewOutcome::Success(
                                                                            value,
                                                                        ),
                                                                    )
                                                                });
                                                            let current_query = sorted_query(
                                                                &current_sql.get_untracked(),
                                                                current_sort_state.get_untracked(),
                                                            );
                                                            let current_key = build_sql_preview_key(
                                                                current_revision.get_untracked(),
                                                                &current_query,
                                                                event.0.worker_generation,
                                                                &series,
                                                            );
                                                            let current = pending.key
                                                                == current_key
                                                                && request_id
                                                                    == latest_preview_request
                                                                        .get_untracked()
                                                                && reference.generation
                                                                    == event.0.worker_generation;
                                                            if completion == Completion::Accepted
                                                                && current
                                                            {
                                                                stale_result.set(None);
                                                                let row_count = reference.rows;
                                                                let truncated = reference.truncated;
                                                                current_plot_input
                                                                    .set(new_plot_input);
                                                                current_result.set(Some(reference));
                                                                if truncated {
                                                                    task_status.set(format!(
                                                                        "Preview {request_id} completed with {row_count} rows (truncated to interactive limit)."
                                                                    ));
                                                                } else {
                                                                    let elapsed_ms = record_user_submit_to_presented_nonblocking(pending.submitted_at, row_count);
                                                                    task_status.set(format!(
                                                                        "Preview {request_id} presented {row_count} rows (user-submit-to-full-result-presented {elapsed_ms} ms)."
                                                                    ));
                                                                }
                                                            } else if completion
                                                                == Completion::Accepted
                                                            {
                                                                task_status.set(format!(
                                                        "Discarded stale preview {request_id}; the selection, SQL revision, or worker generation changed."
                                                    ));
                                                            }
                                                        }
                                                        Err(error) => {
                                                            let message = format!(
                                                                "invalid result reference: {error}"
                                                            );
                                                            preview_queue.with(|queue| {
                                                                queue.complete(
                                                                    request_id,
                                                                    PreviewOutcome::Failure(
                                                                        message.clone(),
                                                                    ),
                                                                )
                                                            });
                                                            task_status.set(message);
                                                        }
                                                    }
                                                } else {
                                                    preview_queue.with(|queue| {
                                                        queue.complete(
                                                            request_id,
                                                            PreviewOutcome::Failure(
                                                                "worker result omitted result_ref"
                                                                    .into(),
                                                            ),
                                                        )
                                                    });
                                                    task_status.set(
                                                "Worker result omitted its result reference."
                                                    .into(),
                                            );
                                                }
                                                dispatch_next();
                                            }
                                        },
                                    );
                                }
                                "progress" => {
                                    let request_id = event.0.request_id;
                                    let stage = event
                                        .0
                                        .body
                                        .get("stage")
                                        .and_then(Value::as_str)
                                        .unwrap_or("reading");
                                    let sequence = event
                                        .0
                                        .body
                                        .get("sequence")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0);
                                    task_status.set(
                                        super::zarr_progress_status(&event.0.body).unwrap_or_else(
                                            || {
                                                format!(
                                                    "Request {request_id} · {stage} (event {sequence})."
                                                )
                                            },
                                        ),
                                    );
                                }
                                "failed" => {
                                    let request_id = event.0.request_id;
                                    let was_cancelled =
                                        cancelled_previews.borrow_mut().remove(&request_id);
                                    let message = event
                                        .0
                                        .body
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("worker request failed");
                                    let fail_kind = parse_fail_kind(&event.0.body);
                                    let is_cancelled = was_cancelled
                                        || matches!(fail_kind, Some(FailKind::Cancelled(_)));
                                    if matches!(
                                        fail_kind,
                                        Some(
                                            FailKind::Bootstrap(_)
                                                | FailKind::WorkerCrashed
                                                | FailKind::Timeout
                                                | FailKind::Cancelled(CancelLevel::Kill)
                                        )
                                    ) {
                                        worker_ready.set(false);
                                        worker_state.set("RESTARTING".into());
                                    }
                                    if let Some((path, _, _)) =
                                        export_requests.borrow_mut().remove(&request_id)
                                    {
                                        file_status.set(format!(
                                            "Export failed for {}: {message}",
                                            path.display()
                                        ));
                                    }
                                    let pending_is_zarr = pending_previews
                                        .borrow()
                                        .get(&request_id)
                                        .is_some_and(|pending| pending.is_zarr);
                                    if is_zarr_revoked
                                        && (pending_is_zarr
                                            || map.has_zarr_data()
                                            || series.has_zarr_data())
                                    {
                                        revoke_all_zarr(request_id, message);
                                    } else {
                                        with_removed_pending(
                                            &pending_previews,
                                            request_id,
                                            |pending| {
                                                if let Some(pending) = pending {
                                                    let completion =
                                                        preview_queue.with(|queue| {
                                                            queue.complete(
                                                                request_id,
                                                                PreviewOutcome::Failure(
                                                                    message.to_owned(),
                                                                ),
                                                            )
                                                        });
                                                    if completion == Completion::RetainedStale {
                                                        stale_result.set(Some(format!(
                                                            "Preview failed: {message}; displaying the last successful result."
                                                        )));
                                                    }
                                                    if completion
                                                        != Completion::DiscardedSuperseded
                                                        && pending.key.revision
                                                            == current_revision.get_untracked()
                                                        && request_id
                                                            == latest_preview_request
                                                                .get_untracked()
                                                    {
                                                        if is_cancelled {
                                                            task_status.set(format!(
                                                                "Preview {request_id} was cancelled."
                                                            ));
                                                        } else {
                                                            task_status.set(format!(
                                                                "Preview failed: {message}"
                                                            ));
                                                        }
                                                    }
                                                    dispatch_next();
                                                }
                                            },
                                        );
                                    }
                                }
                                "export_committed" => {
                                    let request_id = event.0.request_id;
                                    let removed = export_requests.borrow_mut().remove(&request_id);
                                    let path = removed
                                        .as_ref()
                                        .map(|(path, _, _)| path.clone())
                                        .or_else(|| {
                                            event
                                                .0
                                                .body
                                                .get("target")
                                                .and_then(Value::as_str)
                                                .map(PathBuf::from)
                                        });
                                    let notice = removed
                                        .as_ref()
                                        .and_then(|(_, _, notice)| notice.clone());
                                    if let Some(path) = path {
                                        if let Some((_, result_id, _)) = removed {
                                            series.mark_export_committed(&result_id, path.clone());
                                        }
                                        if let Some(notice) = notice {
                                            file_status.set(format!(
                                                "Export saved locally: {} — {notice}",
                                                path.display()
                                            ));
                                        } else {
                                            file_status
                                                .set(format!("Export saved: {}", path.display()));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            if worker_state.get_untracked() != "FAILED" {
                                worker_ready.set(false);
                                worker_state.set("FAILED".into());
                                task_status.set("Engine event bridge stopped unexpectedly.".into());
                            }
                            return;
                        }
                    }
                }
                // Inner loop drains all ready events per wake; keep wake latency small for interactive views.
                timer(Duration::from_millis(4)).await;
            }
        });
    }

    let cancel_task: Rc<dyn Fn()> = Rc::new({
        let preview_queue = preview_queue;
        let cancelled_previews = Rc::clone(&cancelled_previews);
        let engine = engine.clone();
        let task_status = task_status;
        let map = map.clone();
        let series = series.clone();
        move || {
            if let Some(request_id) = preview_queue.with(|queue| queue.running_request(DOC_ID)) {
                match engine.cancel(JOB_ID, request_id) {
                    Ok(()) => {
                        cancelled_previews.borrow_mut().insert(request_id);
                        task_status.set(format!("Cancellation requested for preview {request_id}."))
                    }
                    Err(error) => {
                        cancelled_previews.borrow_mut().remove(&request_id);
                        task_status.set(format!("Could not cancel preview {request_id}: {error}"))
                    }
                }
                return;
            }
            if map.cancel_active() {
                task_status.set("Cancellation requested for active map task.".into());
                return;
            }
            if series.has_active_series() {
                series.cancel_series();
                task_status.set("Cancellation requested for active series task.".into());
                return;
            }
            task_status.set("No worker query is active.".into());
        }
    });

    let open_station_csv: Rc<dyn Fn()> = Rc::new({
        let series = series.clone();
        move || series.open_csv()
    });

    let submit_export: Rc<dyn Fn(PathBuf, bool)> = Rc::new({
        let file_status = file_status;
        let result = result;
        let worker_ready = worker_ready;
        let worker_generation = worker_generation;
        let revision = revision;
        let sql = sql;
        let sort_state = sort_state;
        let request_count = request_count;
        let export_requests = Rc::clone(&export_requests);
        let engine = engine.clone();
        let series = series.clone();
        move |path, overwrite_confirmed| {
            let Some(reference) = result.get_untracked() else {
                file_status.set("Run a query before exporting a result.".into());
                return;
            };
            if !worker_ready.get_untracked()
                || reference.generation != worker_generation.get_untracked()
            {
                file_status.set(
                    "This result belongs to a stopped worker generation and cannot be exported."
                        .into(),
                );
                return;
            }
            if let Some(blocker) = sql_export_blocker(&reference) {
                file_status.set(blocker.into());
                return;
            }
            if !path.is_absolute() {
                file_status.set("Enter an absolute export path.".into());
                return;
            }
            let format = path
                .extension()
                .and_then(|value| value.to_str())
                .map(str::to_ascii_lowercase);
            let Some(format) = format.filter(|format| format == "csv" || format == "parquet")
            else {
                file_status.set("Choose a destination ending in .csv or .parquet.".into());
                return;
            };
            let request_id = request_count.get_untracked().saturating_add(1);
            request_count.set(request_id);
            let path_text = path.to_string_lossy().into_owned();
            let exported_sql = sorted_query(&sql.get_untracked(), sort_state.get_untracked());
            let m1_sidecar = series.m1_sidecar(Some(&exported_sql), &reference.id);
            let (stations_hash, catalog_version, run_ref, window, max_distance_m) =
                series.preview_binding();
            let mut job_snapshot = json!({
                "job_id": JOB_ID,
                "revision": revision.get_untracked(),
                "sql": exported_sql,
                "stations_hash": stations_hash,
                "catalog_version": catalog_version,
                "run_ref": run_ref,
                "window": window,
                "max_distance_m": max_distance_m
            });
            if let Some(m1) = m1_sidecar {
                job_snapshot["m1_sidecar"] = m1;
            }
            let body = json!({
                "result_id": reference.id,
                "target": path_text,
                "format": format,
                "row_count": reference.rows,
                "overwrite_confirmed": overwrite_confirmed,
                "job_snapshot": job_snapshot
            });
            let distribution_notice =
                super::zarr_export_distribution_warning(&series.active_zarr_valid_times());
            export_requests.borrow_mut().insert(
                request_id,
                (
                    path.clone(),
                    reference.id.clone(),
                    distribution_notice.clone(),
                ),
            );
            match engine.send_request(JOB_ID, request_id, "export", body) {
                Ok(()) => {
                    if let Some(notice) = distribution_notice {
                        file_status
                            .set(format!("Exporting {}… {notice}", path.display()));
                    } else {
                        file_status.set(format!("Exporting {}…", path.display()));
                    }
                }
                Err(error) => {
                    export_requests.borrow_mut().remove(&request_id);
                    file_status.set(format!("Could not send export request: {error}"));
                }
            }
        }
    });

    let choose_export_path: Rc<dyn Fn()> = Rc::new({
        let file_status = file_status;
        let result = result;
        let worker_ready = worker_ready;
        let worker_generation = worker_generation;
        let submit_export = submit_export.clone();
        move || {
            let Some(reference) = result.get_untracked() else {
                file_status.set("Run a query before exporting a result.".into());
                return;
            };
            if !worker_ready.get_untracked()
                || reference.generation != worker_generation.get_untracked()
            {
                file_status.set(
                    "This result belongs to a stopped worker generation and cannot be exported."
                        .into(),
                );
                return;
            }
            if let Some(blocker) = sql_export_blocker(&reference) {
                file_status.set(blocker.into());
                return;
            }
            let submit = submit_export.clone();
            let dialog_status = file_status;
            dialogs::choose_export_path(
                move |path, confirmed| submit(path, confirmed),
                move |error| {
                    dialog_status.set(format!(
                        "Save chooser unavailable ({error}); enter an absolute path in the Tasks panel."
                    ))
                },
            );
        }
    });

    let export_manually: Rc<dyn Fn()> = Rc::new({
        let manual_export_path = manual_export_path;
        let file_status = file_status;
        let submit_export = submit_export.clone();
        move || {
            let path = manual_export_path.get_untracked();
            if path.trim().is_empty() {
                file_status.set("Enter an absolute export path first.".into());
                return;
            }
            let submit = submit_export.clone();
            let error_status = file_status;
            dialogs::confirm_export_path(
                PathBuf::from(path.trim()),
                move |path, confirmed| submit(path, confirmed),
                move |error| error_status.set(format!("Could not prepare manual export: {error}")),
            );
        }
    });

    let sort_notice: Rc<dyn Fn(Option<nsh_base::DataTableSort>)> = Rc::new({
        let sort_state = sort_state;
        let task_status = task_status;
        let run_preview = run_preview.clone();
        move |sort| {
            let description = sort.as_ref().map(|value| value.key.to_string());
            sort_state.set(sort);
            task_status.set(match description {
                Some(column) => format!("Sorting by {column}; fetching a new result."),
                None => "Sort cleared; fetching the unsorted query result.".into(),
            });
            run_preview();
        }
    });

    let show_left = dock_ref;
    let show_bottom = dock_ref;
    let project =
        project_ctl::ProjectController::new(series.clone(), map.clone(), sql, on_edit.clone());
    project.install_window();
    project.start_draft_scheduler();
    project.offer_recovery();
    let project_status = project.status;
    let menu_new = project.clone();
    let menu_open_project = project.clone();
    let menu_save = project.clone();
    let menu_save_as = project.clone();
    // Linux hides the GtkPopoverMenuBar while the title bar is hidden; keep project actions visible in-window.
    let header_new = project.clone();
    let header_open_project = project.clone();
    let header_save = project.clone();
    let header_save_as = project.clone();
    let menu_run = run_preview.clone();
    let menu_cancel = cancel_task.clone();
    let menu_open = open_station_csv.clone();
    let menu_export = choose_export_path.clone();
    let menu_map_export = map.clone();
    set_application_menu(vec![
        MenuItem::submenu(
            "Omobench",
            [
                MenuItem::role(MenuRole::About),
                MenuItem::separator(),
                MenuItem::role(MenuRole::Quit),
            ],
        ),
        MenuItem::submenu(
            "File",
            [
                MenuItem::new("New project")
                    .shortcut("mod+n")
                    .on_select(move || menu_new.new_project()),
                MenuItem::new("Open project…")
                    .shortcut("mod+shift+o")
                    .on_select(move || menu_open_project.open()),
                MenuItem::new("Save project")
                    .shortcut("mod+s")
                    .on_select(move || menu_save.save(None)),
                MenuItem::new("Save project as…")
                    .shortcut("mod+shift+s")
                    .on_select(move || menu_save_as.save_as(None)),
                MenuItem::separator(),
                MenuItem::new("Open station CSV…")
                    .shortcut("mod+o")
                    .on_select(move || menu_open()),
                MenuItem::new("Run preview")
                    .shortcut("mod+enter")
                    .on_select(move || menu_run()),
                MenuItem::new("Cancel task")
                    .shortcut("mod+.")
                    .on_select(move || menu_cancel()),
                MenuItem::separator(),
                MenuItem::new("Choose export destination…").on_select(move || menu_export()),
                MenuItem::new("Export Map PNG…").on_select(move || menu_map_export.choose_export()),
                MenuItem::separator(),
                MenuItem::role(MenuRole::Quit),
            ],
        ),
        MenuItem::submenu(
            "View",
            [
                MenuItem::new("Toggle sources panel").on_select(move || {
                    if let Some(area) = show_left.api::<DockAreaApi>() {
                        area.toggle_dock(DockPlacement::Left);
                    }
                }),
                MenuItem::new("Toggle task panel").on_select(move || {
                    if let Some(area) = show_bottom.api::<DockAreaApi>() {
                        area.toggle_dock(DockPlacement::Bottom);
                    }
                }),
            ],
        ),
    ]);

    let open_for_panel = open_station_csv.clone();
    let apply_sql: Rc<dyn Fn(String)> = Rc::new({
        let on_edit = on_edit.clone();
        let run_preview = run_preview.clone();
        move |next| {
            on_edit(next);
            run_preview();
        }
    });
    let series_for_panel = series.clone();
    let series_for_source = series.clone();
    let run_for_panel = run_preview.clone();
    let retry_for_panel = run_preview.clone();
    let cancel_for_panel = cancel_task.clone();
    let export_manual_for_panel = export_manually.clone();
    let map_for_panel = map.clone();
    let status_for_footer = task_status;
    let worker_state_for_header = worker_state;

    view()
        .app_class("flex-col size-full bg-[#f2f0e8] font-sans text-[#24312c] dark:bg-[#121714] dark:text-[#e6e9e2]")
        .child(
            view()
                .app_class("h-14 shrink-0 flex-row items-center gap-4 border-b border-[#d9d5ca] bg-[#f9f8f3] px-5 dark:border-[#343b36] dark:bg-[#151a17]")
                .child(
                    view()
                        .app_class("size-8 items-center justify-center rounded-md bg-[#24584c] text-sm font-bold text-white")
                        .child(text("O")),
                )
                .child(
                    view()
                        .app_class("flex-col gap-0")
                        .child(text("OMOBENCH STUDIO").app_class("text-xs font-bold tracking-widest"))
                        .child(text("DATA WORKBENCH").app_class("text-[10px] tracking-wide text-[#78837b] dark:text-[#9ba69e]")),
                )
                .child(view().app_class("flex-1"))
                .child(
                    view()
                        .app_class("flex-row items-center gap-2 rounded-full border border-[#e1c8a6] bg-[#f6ecdf] px-3 py-1.5 dark:border-[#5a4631] dark:bg-[#2c251d]")
                        .child(view().app_class("size-1.5 rounded-full bg-[#bf7950]"))
                        .child(text(move || format!("ENGINE {}", worker_state_for_header.get())).app_class("text-[10px] font-semibold tracking-wide text-[#40594d] dark:text-[#bfd0c3]")),
                )
                .child({
                    let on_new = header_new.clone();
                    button()
                        .app_class("h-8 rounded-md border border-[#d6d1c5] px-2.5 text-xs font-semibold hover:bg-[#eeece5] dark:border-[#404740] dark:hover:bg-[#252c27]")
                        .on_press(move || on_new.new_project())
                        .child(text("New project"))
                })
                .child({
                    let on_open_project = header_open_project.clone();
                    button()
                        .app_class("h-8 rounded-md border border-[#d6d1c5] px-2.5 text-xs font-semibold hover:bg-[#eeece5] dark:border-[#404740] dark:hover:bg-[#252c27]")
                        .on_press(move || on_open_project.open())
                        .child(text("Open project…"))
                })
                .child({
                    let on_save = header_save.clone();
                    button()
                        .app_class("h-8 rounded-md border border-[#d6d1c5] px-2.5 text-xs font-semibold hover:bg-[#eeece5] dark:border-[#404740] dark:hover:bg-[#252c27]")
                        .on_press(move || on_save.save(None))
                        .child(text("Save project"))
                })
                .child({
                    let on_save_as = header_save_as.clone();
                    button()
                        .app_class("h-8 rounded-md border border-[#d6d1c5] px-2.5 text-xs font-semibold hover:bg-[#eeece5] dark:border-[#404740] dark:hover:bg-[#252c27]")
                        .on_press(move || on_save_as.save_as(None))
                        .child(text("Save project as…"))
                })
                .child({
                    let open = open_station_csv.clone();
                    button()
                        .app_class("h-8 rounded-md border border-[#d6d1c5] px-3 text-xs font-semibold hover:bg-[#eeece5] dark:border-[#404740] dark:hover:bg-[#252c27]")
                        .on_press(move || open())
                        .child(text("Open CSV"))
                })
                .child({
                    let export = choose_export_path.clone();
                    button()
                        .app_class("h-8 rounded-md bg-[#24584c] px-3 text-xs font-semibold text-white hover:bg-[#1c493e]")
                        .on_press(move || export())
                        .child(text("Export"))
                }),
        )
        .child(
            view()
                .app_class("min-h-0 flex-1 p-3")
                .child(
                    dock_area()
                        .layout(move || layout.get())
                        .panels(panel_options())
                        .render_panel(move |panel: &DockPanel| {
                            let panel_id = panel.id.to_string();
                            match panel_id.as_str() {
                                "sources" => source_panel(
                                    series_for_source.clone(),
                                    open_for_panel.clone(),
                                ).into_element(),
                                "map" => map_view::panel(map_for_panel.clone()).into_element(),
                                "series" => series_panel::panel(
                                    series_for_panel.clone(),
                                    apply_sql.clone(),
                                ).into_element(),
                                "query" => sql_view::panel(
                                    sql,
                                    on_edit.clone(),
                                    run_for_panel.clone(),
                                ).into_element(),
                                "results" => table_view::panel(
                                    result,
                                    stale_result,
                                    zarr_table_metadata,
                                    sort_notice.clone(),
                                ).into_element(),
                                "chart" => plot_view::panel(chart_rows, result, plot_input).into_element(),
                                "tasks" => tasks_view::panel(
                                    task_status,
                                    task_stage,
                                    last_scan_metrics,
                                    request_count,
                                    worker_state,
                                    worker_generation,
                                    bootstrap_report,
                                    manual_export_path,
                                    series_for_panel.clone(),
                                    cancel_for_panel.clone(),
                                    retry_for_panel.clone(),
                                    export_manual_for_panel.clone(),
                                ).into_element(),
                                _ => view()
                                    .app_class("size-full items-center justify-center bg-[#fbfaf6] dark:bg-[#171c19]")
                                    .child(text("Panel unavailable"))
                                    .into_element(),
                            }
                        })
                        .render_tab(|tab: &DockTab| {
                            let label = match tab.panel.as_str() {
                                "sources" => "Sources",
                                "series" => "Series",
                                "map" => "Map",
                                "query" => "SQL editor",
                                "results" => "Results",
                                "chart" => "Plot",
                                "tasks" => "Tasks",
                                _ => tab.panel.as_str(),
                            };
                            let classes = if tab.active {
                                "h-9 flex-row items-center px-3 text-xs font-semibold text-[#24584c] dark:text-[#a6c5b6]"
                            } else {
                                "h-9 flex-row items-center px-3 text-xs font-medium text-[#78837b] hover:text-[#24312c] dark:text-[#9ba69e] dark:hover:text-[#e6e9e2]"
                            };
                            view().app_class(classes).child(text(label.to_owned()))
                        })
                        .group_class("flex-col min-w-0 min-h-0 overflow-hidden rounded-lg border border-[#dedacf] bg-[#fbfaf6] dark:border-[#343b36] dark:bg-[#171c19]")
                        .tab_bar_class("h-10 shrink-0 flex-row items-center gap-1 border-b border-[#e0ddd3] bg-[#f4f2eb] px-2 dark:border-[#343b36] dark:bg-[#1d241f]")
                        .tab_class("outline-none focus-visible:outline focus-visible:outline-2 focus-visible:outline-[#c6824b]")
                        .content_class("min-h-0 flex-1 overflow-hidden")
                        .dock_class("overflow-hidden rounded-lg border border-[#dedacf] bg-[#fbfaf6] dark:border-[#343b36] dark:bg-[#171c19]")
                        .handle_class("bg-[#9eaa9f]/40 group-hover:bg-[#bd7950] group-active:bg-[#bd7950]")
                        .on_layout_change(move |next: &DockAreaLayout| layout.set(next.clone()))
                        .component_ref(&dock_ref)
                        .size_full(),
                ),
        )
        .child(
            view()
                .app_class("h-8 shrink-0 flex-row items-center justify-between border-t border-[#d9d5ca] bg-[#f9f8f3] px-4 dark:border-[#343b36] dark:bg-[#151a17]")
                .child(text(move || status_for_footer.get()).app_class("text-[10px] text-[#77837b] dark:text-[#9ba69e]"))
                .child(text(move || project_status.get()).app_class("max-w-[30%] truncate text-[10px] text-[#77837b] dark:text-[#9ba69e]"))
                .child(text(move || file_status.get()).app_class("max-w-[45%] truncate text-[10px] text-[#77837b] dark:text-[#9ba69e]")),
        )
}

fn default_layout() -> DockAreaLayout {
    let mut sources = DockRegion::new(DockLayout::tabs().panel("sources"));
    sources.size = Some(px(252.0));
    sources.open = Some(true);

    let mut tasks = DockRegion::new(DockLayout::tabs().panel("tasks"));
    tasks.size = Some(px(210.0));
    tasks.open = Some(true);

    DockAreaLayout::new(
        DockLayout::tabs()
            .panel("series")
            .panel("query")
            .panel("results")
            .panel("chart")
            .panel("map"),
    )
    .with_dock(DockPlacement::Left, sources)
    .with_dock(DockPlacement::Bottom, tasks)
}

fn panel_options() -> Vec<DockPanelOptions> {
    [
        "sources", "series", "map", "query", "results", "chart", "tasks",
    ]
    .into_iter()
    .map(|id| {
        let mut options = DockPanelOptions::new(id);
        options.closable = Some(false);
        options.zoomable = Some(true);
        options
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::with_removed_pending;
    use std::{cell::RefCell, collections::HashMap};

    #[test]
    fn removed_pending_callback_can_dispatch_and_reborrow_map() {
        let pending = RefCell::new(HashMap::from([(1, "active")]));

        let dispatched = with_removed_pending(&pending, 1, |removed| {
            assert_eq!(removed, Some("active"));
            pending
                .try_borrow_mut()
                .expect("next dispatch must be able to borrow pending previews")
                .insert(2, "queued");
            true
        });

        assert!(dispatched);
        assert_eq!(pending.borrow().get(&2), Some(&"queued"));
    }
}

fn source_panel(
    series: series_panel::SeriesController,
    open_csv: Rc<dyn Fn()>,
) -> impl IntoElement {
    let open = open_csv.clone();
    let source_path = series.source_path;
    let source_status = series.status;
    view()
        .app_class("flex-col size-full gap-4 bg-[#fbfaf6] p-4 text-[#24312c] dark:bg-[#171c19] dark:text-[#e6e9e2]")
        .child(text("PROJECT").app_class("text-[10px] font-semibold tracking-widest text-[#7d877f] dark:text-[#9ba69e]"))
        .child(text("Untitled workspace").app_class("text-sm font-semibold"))
        .child(text("Project persistence is not connected in this M0 shell.").app_class("text-xs leading-5 text-[#7d877f] dark:text-[#9ba69e]"))
        .child(view().app_class("h-px bg-[#e0ddd3] dark:bg-[#343b36]"))
        .child(text("STATION DATA").app_class("text-[10px] font-semibold tracking-widest text-[#7d877f] dark:text-[#9ba69e]"))
        .child(
            button()
                .app_class("h-9 flex-row items-center justify-center gap-2 rounded-md border border-[#d6d1c5] px-3 text-xs font-semibold hover:bg-[#f0eee7] dark:border-[#404740] dark:hover:bg-[#252c27]")
                .on_press(move || open())
                .child(text("＋"))
                .child(text("Browse for CSV")),
        )
        .child(text("Or enter a local path if the file chooser is unavailable.")
            .app_class("text-xs leading-5 text-[#7d877f] dark:text-[#9ba69e]"))
        .child(
            input()
                .value(move || source_path.get())
                .placeholder("Absolute CSV path")
                .on_change(move |value: &str| source_path.set(value.to_owned()))
                .app_class("h-9 rounded-md border border-[#d6d1c5] bg-white px-2 text-xs dark:border-[#404740] dark:bg-[#202722]"),
        )
        .child({
            let series = series.clone();
            button()
                .app_class("h-8 self-start rounded-md bg-[#e7e9df] px-3 text-xs font-semibold text-[#43584d] hover:bg-[#dde2d6] dark:bg-[#2d3931] dark:text-[#c3d0c5]")
                .on_press(move || series.load_path(source_path.get_untracked()))
                .child(text("Use path"))
        })
        .child(text(move || source_status.get())
            .app_class("text-xs leading-5 text-[#6b786f] dark:text-[#a4ada6]"))
}

#[cfg(test)]
mod timing_tests {
    use super::{presented_timing_event, preview_presentation_elapsed_ms};
    use std::time::{Duration, Instant};

    #[test]
    fn reports_monotonic_submit_to_presentation_duration() {
        let submitted_at = Instant::now() - Duration::from_millis(12);
        let elapsed = preview_presentation_elapsed_ms(submitted_at);
        assert!(elapsed >= 12);
        assert!(elapsed < 1_000);
        let event = presented_timing_event(elapsed, 360);
        assert_eq!(event.get("event").and_then(|v| v.as_str()), Some("user_submit_to_presented"));
        assert_eq!(event.get("clock").and_then(|v| v.as_str()), Some("monotonic_instant"));
        assert_eq!(event.get("row_count").and_then(|v| v.as_u64()), Some(360));
        assert_eq!(
            event.as_object().map(|obj| obj.len()),
            Some(4),
            "timing event must stay sanitized to four scalar fields"
        );
    }

    #[test]
    fn blocks_exporting_truncated_preview_as_complete_result() {
        let mut reference = super::ResultRef {
            id: "r1".into(),
            generation: 1,
            path: std::path::PathBuf::from("/tmp/r1.arrow"),
            rows: 100_000,
            schema_hash: "schema".into(),
            truncated: true,
            limits: omo_protocol::result_ref::ResultLimits {
                rows: 100_000,
                bytes: 64 * 1024 * 1024,
            },
        };
        assert!(super::sql_export_blocker(&reference).is_some());
        reference.truncated = false;
        assert!(super::sql_export_blocker(&reference).is_none());
    }
}
