use serde_json::json;

use super::{ActiveRequest, WorkerEvent, active_target};
use omo_protocol::messages::Envelope;

#[test]
fn worker_event_debug_redacts_loopback_session_token_without_mutating_payload() {
    let token = "a".repeat(64);
    let event = WorkerEvent(Envelope::new(
        1,
        0,
        0,
        "ready",
        json!({
            "bootstrap_report": {},
            "local_http": {"base_url":"http://127.0.0.1:43127", "token":token},
        }),
    ));
    let debug = format!("{event:?}");
    assert!(!debug.contains(&token));
    assert!(debug.contains("[REDACTED]"));
    assert_eq!(event.0.body["local_http"]["token"], token);
}

#[test]
fn cancellation_only_targets_the_matching_active_request() {
    let active = [ActiveRequest { job_id: 9, request_id: 21 }];
    assert!(active_target(&active, 9, 21));
    assert!(!active_target(&active, 9, 20));
    assert!(!active_target(&active, 8, 21));
}
