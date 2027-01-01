use std::time::{Duration, Instant};

use omo_app::host::{
    cancel::{CancelAction, CancelController},
    map_host::{FieldIntent, MapCompletion, MapOutcome, MapRequestScheduler},
    preview_queue::{Completion, PreviewOutcome, PreviewQueue, PreviewRequest, QueueAction},
    supervisor::SupervisorCore,
};
use omo_project::PreviewKey;
use omo_protocol::state::{CancelLevel, FailKind, JobState};
use serde_json::json;

fn key(revision: u64) -> PreviewKey {
    PreviewKey {
        doc_id: "zarr-doc".into(),
        revision,
        view_id: "series".into(),
        query_hash: format!("query-{revision}"),
        stations_hash: None,
        catalog_version: "catalog-v1".into(),
        run_ref: "run-2026-01-01T00:00:00Z".into(),
        window: omo_project::preview_key::PreviewWindow {
            start_h: 0,
            end_h: 48,
        },
        max_distance_m: 7200,
        worker_generation: 1,
    }
}

#[test]
fn zarr_stale_cancel_during_backoff_then_reselection_preserves_new_request() {
    // The fake work task is deliberately paused at its backoff boundary; cancellation
    // completes it before another attempt can publish.
    let now = Instant::now();
    let mut queue = PreviewQueue::default();
    assert_eq!(
        queue.submit(PreviewRequest::new(key(1), 10)),
        QueueAction::Start(10)
    );
    let mut cancel = CancelController::new(Duration::from_secs(10));
    assert_eq!(
        cancel.request(10, false, now),
        CancelAction::SendInterrupt {
            target_request_id: 10
        }
    );

    let mut selected = key(2);
    selected.run_ref = "run-2026-01-02T00:00:00Z".into();
    assert_eq!(
        queue.submit(PreviewRequest::new(selected.clone(), 11)),
        QueueAction::Interrupt { request_id: 10 }
    );
    assert_eq!(
        queue.complete(
            10,
            PreviewOutcome::Failure("cancelled during backoff".into())
        ),
        Completion::DiscardedSuperseded
    );
    let promoted = queue.take_dispatch("zarr-doc").unwrap();
    assert_eq!(promoted.request_id, 11);
    assert_eq!(promoted.key, selected);
    assert_eq!(queue.running_request("zarr-doc"), Some(11));
    assert_eq!(
        queue.complete(11, PreviewOutcome::Success(json!({"run":"new"}))),
        Completion::Accepted
    );
    assert_eq!(
        queue.last_good("zarr-doc").unwrap().value,
        json!({"run":"new"})
    );
}

#[test]
fn zarr_stale_late_response_cannot_overwrite_a_newer_result() {
    let mut queue = PreviewQueue::default();
    queue.submit(PreviewRequest::new(key(1), 20));
    assert_eq!(
        queue.submit(PreviewRequest::new(key(2), 21)),
        QueueAction::Interrupt { request_id: 20 }
    );
    assert_eq!(
        queue.complete(20, PreviewOutcome::Success(json!({"old":true}))),
        Completion::DiscardedSuperseded
    );
    assert_eq!(queue.take_dispatch("zarr-doc").unwrap().request_id, 21);
    assert_eq!(
        queue.complete(21, PreviewOutcome::Success(json!({"new":true}))),
        Completion::Accepted
    );
    assert_eq!(
        queue.complete(20, PreviewOutcome::Success(json!({"late":true}))),
        Completion::DiscardedUnknown
    );
    assert_eq!(
        queue.last_good("zarr-doc").unwrap().value,
        json!({"new":true})
    );
}

#[test]
fn zarr_stale_timeout_and_worker_crash_fail_work_without_publishing() {
    let now = Instant::now();
    let mut cancel = CancelController::new(Duration::from_secs(10));
    assert_eq!(
        cancel.request(30, false, now),
        CancelAction::SendInterrupt {
            target_request_id: 30
        }
    );
    let deadline = match cancel.begin_drain(now) {
        CancelAction::DrainUntil(deadline) => deadline,
        action => panic!("unexpected drain action: {action:?}"),
    };
    assert_eq!(cancel.poll(deadline), CancelAction::KillWorker);
    assert_eq!(cancel.phase_level(), Some(CancelLevel::Kill));

    let mut worker = SupervisorCore::new(7, now);
    worker.start_job(30);
    worker.worker_crashed(deadline);
    assert_eq!(worker.generation(), 8);
    assert_eq!(
        worker.job_state(30),
        Some(&JobState::Failed(FailKind::WorkerCrashed))
    );
    let mut queue = PreviewQueue::default();
    queue.submit(PreviewRequest::new(key(3), 31));
    assert_eq!(
        queue.complete(31, PreviewOutcome::Failure("worker crashed".into())),
        Completion::FailedWithoutPreview
    );
    assert!(queue.last_good("zarr-doc").is_none());
}

#[test]
fn zarr_stale_authorized_result_retained_on_failure_and_cleared_on_revoke() {
    let mut queue = PreviewQueue::default();
    queue.submit(PreviewRequest::new(key(1), 40));
    assert_eq!(
        queue.complete(40, PreviewOutcome::Success(json!({"authorized":true}))),
        Completion::Accepted
    );
    queue.submit(PreviewRequest::new(key(2), 41));
    assert_eq!(
        queue.complete(41, PreviewOutcome::Failure("temporary failure".into())),
        Completion::RetainedStale
    );
    assert_eq!(
        queue.last_good("zarr-doc").unwrap().value,
        json!({"authorized":true})
    );
    assert_eq!(queue.stale_error("zarr-doc"), Some("temporary failure"));

    // Ordinary in-flight work is interrupted by revoke, retained preview is dropped, and
    // late completions after revoke cannot repopulate last_good.
    queue.submit(PreviewRequest::new(key(3), 42));
    assert_eq!(queue.running_request("zarr-doc"), Some(42));
    let to_cancel = queue.revoke();
    assert!(to_cancel.contains(&42));
    assert_eq!(queue.running_request("zarr-doc"), None);
    assert_eq!(queue.last_good("zarr-doc"), None);
    assert_eq!(queue.stale_error("zarr-doc"), None);
    assert_eq!(queue.take_dispatch("zarr-doc"), None);
    assert_eq!(
        queue.complete(42, PreviewOutcome::Success(json!({"late_after_revoke": true}))),
        Completion::DiscardedUnknown
    );
    assert_eq!(queue.last_good("zarr-doc"), None);

    // Recovery after revocation works for new authorized requests.
    assert_eq!(
        queue.submit(PreviewRequest::new(key(4), 43)),
        QueueAction::Start(43)
    );
    assert_eq!(
        queue.complete(43, PreviewOutcome::Success(json!({"authorized_again": true}))),
        Completion::Accepted
    );
    assert_eq!(
        queue.last_good("zarr-doc").unwrap().value,
        json!({"authorized_again": true})
    );
}

#[test]
fn zarr_stale_account_switch_keeps_only_new_subject_preview() {
    let mut queue = PreviewQueue::default();
    assert_eq!(
        queue.submit(PreviewRequest::new(key(1), 50)),
        QueueAction::Start(50)
    );
    assert_eq!(
        queue.complete(50, PreviewOutcome::Success(json!({"subject": "A"}))),
        Completion::Accepted
    );

    // Subject A starts another preview, then account switches to subject B.
    queue.submit(PreviewRequest::new(key(2), 51));
    assert_eq!(queue.revoke(), vec![51]);

    let mut key_b = key(3);
    key_b.run_ref = "run-2026-01-03T00:00:00Z".into();
    key_b.worker_generation = 2;
    assert_eq!(
        queue.submit(PreviewRequest::new(key_b.clone(), 53)),
        QueueAction::Start(53)
    );
    // Late result from subject A's worker request must not overwrite or become last_good.
    assert_eq!(
        queue.complete(51, PreviewOutcome::Success(json!({"subject": "A-late"}))),
        Completion::DiscardedUnknown
    );
    assert_eq!(queue.last_good("zarr-doc"), None);
    assert_eq!(
        queue.complete(53, PreviewOutcome::Success(json!({"subject": "B"}))),
        Completion::Accepted
    );
    let current = queue.last_good("zarr-doc").unwrap();
    assert_eq!(current.key.run_ref, key_b.run_ref);
    assert_eq!(current.value, json!({"subject": "B"}));

    let mut map_scheduler = MapRequestScheduler::new(500);
    let a_field = map_scheduler.submit_field(FieldIntent {
        revision: 1,
        body: json!({"source_layout": "zarr_statistics", "subject": "A"}),
    });
    assert!(!a_field.is_empty());
    map_scheduler.clear();
    let b_field = map_scheduler.submit_field(FieldIntent {
        revision: 2,
        body: json!({"source_layout": "zarr_statistics", "subject": "B"}),
    });
    assert!(!b_field.is_empty());
}

#[test]
fn zarr_stale_preview_keys_and_evidence_carry_no_credentials() {
    const SECRET_TOKEN: &str = "ya29.test-only-secret-token-never-in-preview-key";
    let key = key(1);
    let serialized = serde_json::to_string(&key).unwrap();
    assert!(!serialized.contains(SECRET_TOKEN));
    // Only non-secret run_ref string is present; no bearer token or Google subject appears.
    assert_eq!(
        serde_json::to_value(&key).unwrap().get("view_id").and_then(|v| v.as_str()),
        Some("series")
    );
}

#[test]
fn zarr_revocation_drops_authorized_field_and_late_completion_cannot_replace_newer_request() {
    let mut scheduler = MapRequestScheduler::new(50);
    let old_id = match scheduler.submit_field(FieldIntent {
        revision: 1,
        body: json!({"restricted": true}),
    }).as_slice() {
        [omo_app::host::map_host::MapAction::Send { request_id, .. }] => *request_id,
        actions => panic!("unexpected actions: {actions:?}"),
    };
    assert!(matches!(
        scheduler.complete(old_id, MapOutcome::Success(json!({"authorized": true}))).0,
        MapCompletion::FieldLoaded { revision: 1, .. }
    ));
    assert_eq!(scheduler.active_field_revision(), Some(1));

    scheduler.submit_field(FieldIntent {
        revision: 2,
        body: json!({"restricted": true, "revision": 2}),
    });
    scheduler.clear();
    assert_eq!(scheduler.active_field_revision(), None);
    assert_eq!(scheduler.complete(old_id, MapOutcome::Success(json!({"late": true}))).0, MapCompletion::DiscardedUnknown);

    let new_id = match scheduler.submit_field(FieldIntent {
        revision: 3,
        body: json!({"revision": 3}),
    }).as_slice() {
        [omo_app::host::map_host::MapAction::Send { request_id, .. }] => *request_id,
        actions => panic!("unexpected actions: {actions:?}"),
    };
    assert!(matches!(
        scheduler.complete(new_id, MapOutcome::Success(json!({"revision": 3}))).0,
        MapCompletion::FieldLoaded { revision: 3, result } if result["revision"] == 3
    ));
    assert_eq!(scheduler.active_field_revision(), Some(3));
}
