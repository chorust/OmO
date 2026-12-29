//! The M0 NSH workbench and its bounded shell panels.

#[cfg(feature = "map-cef")]
pub mod map_cef;

mod dialogs;
mod map_controls;
mod map_view;
mod plot_view;
mod project_ctl;
mod series_panel;
mod sql_view;
mod stations_view;
mod table_view;
mod tasks_view;
mod window_control;
mod workspace;

pub use workspace::root;

/// True when a failed reply carries a typed `FailKind::Capability` authorization-loss code
/// (never string-matching arbitrary query or message text).
pub(crate) fn zarr_auth_revoked(body: &serde_json::Value) -> bool {
    let Some(kind) = body
        .get("kind")
        .and_then(|value| serde_json::from_value::<omo_protocol::state::FailKind>(value.clone()).ok())
    else {
        return false;
    };
    matches!(
        kind,
        omo_protocol::state::FailKind::Capability(detail)
            if matches!(
                detail.trim().to_ascii_lowercase().as_str(),
                "login_required" | "identity_unverified" | "access_denied" | "reauth_required"
            )
    )
}

/// Returns a distribution-restriction warning when any exported Zarr valid time falls under
/// Google WeatherNext real-time terms (pure real-time or mixed historical+real-time coverage).
pub(crate) fn zarr_export_distribution_warning(valid_times_utc: &[String]) -> Option<String> {
    let now = omo_protocol::utc::now_utc_rfc3339();
    zarr_export_distribution_warning_at(valid_times_utc, &now)
}

pub(crate) fn zarr_export_distribution_warning_at(
    valid_times_utc: &[String],
    evaluated_at_utc: &str,
) -> Option<String> {
    if valid_times_utc.is_empty() {
        return None;
    }
    let segments =
        omo_protocol::attribution::zarr_terms_segments(valid_times_utc, evaluated_at_utc).ok()?;
    if !omo_protocol::attribution::zarr_has_realtime(&segments) {
        return None;
    }
    let mixed = segments
        .iter()
        .any(|segment| segment.kind == omo_protocol::attribution::ZarrLicenseKind::Historical);
    let scope = if mixed { "mixed historical/real-time" } else { "real-time" };
    Some(format!(
        "Local save only ({scope} WeatherNext 3 terms): {}.",
        omo_protocol::attribution::ZARR_REALTIME_DISTRIBUTION_NOTICE
    ))
}

/// Visible waiting/retry status for Zarr requests when progress carries `zarr_state`.
pub(crate) fn zarr_progress_status(body: &serde_json::Value) -> Option<String> {
    match body
        .pointer("/details/zarr_state")
        .and_then(|value| value.as_str())
    {
        Some("rate_limited") => {
            let retry_after_ms = body
                .pointer("/details/retry_after_ms")
                .and_then(|value| value.as_u64());
            Some(match retry_after_ms {
                Some(ms) => format!("Zarr rate limited; waiting to retry in {ms} ms…"),
                None => "Zarr rate limited; waiting to retry…".into(),
            })
        }
        Some("retrying") => Some("Zarr temporary failure; retrying request…".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn zarr_progress_status_shows_rate_limit_and_retry_waits_only() {
        assert_eq!(
            super::zarr_progress_status(&json!({
                "stage": "reading",
                "details": {"zarr_state": "rate_limited", "retry_after_ms": 1500}
            })),
            Some("Zarr rate limited; waiting to retry in 1500 ms…".into())
        );
        assert_eq!(
            super::zarr_progress_status(&json!({
                "stage": "reading",
                "details": {"zarr_state": "rate_limited"}
            })),
            Some("Zarr rate limited; waiting to retry…".into())
        );
        assert_eq!(
            super::zarr_progress_status(&json!({
                "stage": "reading",
                "details": {"zarr_state": "retrying"}
            })),
            Some("Zarr temporary failure; retrying request…".into())
        );
        assert_eq!(
            super::zarr_progress_status(&json!({"stage": "reading"})),
            None
        );
        assert_eq!(
            super::zarr_progress_status(&json!({
                "stage": "reading",
                "details": null
            })),
            None
        );
    }

    #[test]
    fn zarr_auth_revoked_matches_only_authorization_loss_codes() {
        for code in [
            "login_required",
            "reauth_required",
            "access_denied",
            "identity_unverified",
        ] {
            assert!(super::zarr_auth_revoked(&json!({
                "kind": {"kind": "capability", "detail": code},
                "message": code
            })));
        }
        for code in ["remote_unavailable", "retry_exhausted", "corrupt_range"] {
            assert!(!super::zarr_auth_revoked(&json!({
                "kind": {"kind": "query", "detail": code},
                "message": code
            })));
        }
        // Arbitrary query/error text mentioning an auth code must not trigger revocation.
        assert!(!super::zarr_auth_revoked(&json!({
            "kind": {"kind": "query", "detail": "syntax_error"},
            "message": "column access_denied not found"
        })));
    }

    #[test]
    fn zarr_export_distribution_warning_flags_realtime_and_mixed_only() {
        let eval = "2026-12-22T12:00:00Z";
        assert_eq!(
            super::zarr_export_distribution_warning_at(&["2026-12-22T10:00:00Z".into()], eval),
            None
        );
        let realtime = super::zarr_export_distribution_warning_at(
            &["2026-12-22T12:00:00Z".into()],
            eval,
        )
        .expect("real-time export must warn");
        assert!(realtime.contains("real-time"));
        assert!(realtime.contains("redistribution"));
        let mixed = super::zarr_export_distribution_warning_at(
            &[
                "2026-12-22T10:00:00Z".into(),
                "2026-12-22T12:00:00Z".into(),
            ],
            eval,
        )
        .expect("mixed export must warn");
        assert!(mixed.contains("mixed"));
        assert!(mixed.contains("redistribution"));
    }
}
