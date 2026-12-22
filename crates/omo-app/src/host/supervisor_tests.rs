use serde_json::json;

use super::WorkerEvent;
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
