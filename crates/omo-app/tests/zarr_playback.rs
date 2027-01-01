//! Native Zarr map playback stale-result gates.

use omo_app::host::map_host::{
    FieldIntent, MapAction, MapCompletion, MapOutcome, MapRequestKind, MapRequestScheduler,
};
use serde_json::{Value, json};

fn field(revision: u64, valid: &str) -> FieldIntent {
    FieldIntent {
        revision,
        body: json!({"source_layout": "zarr_statistics", "valid_time_utc": valid}),
    }
}

fn result(revision: u64, valid: &str, valid_count: u64) -> Value {
    json!({
        "source_layout": "zarr_statistics",
        "revision": revision,
        "valid_time_utc": valid,
        "stats": {"valid_count": valid_count}
    })
}

fn zarr_field(revision: u64, valid: &str, run_ref: &str) -> FieldIntent {
    FieldIntent {
        revision,
        body: json!({
            "source_layout": "zarr_statistics",
            "valid_time_utc": valid,
            "run": {"reference_time_utc": "2026-12-01T00:00:00Z"},
            "zarr": {"run_ref": run_ref}
        }),
    }
}

fn zarr_result(revision: u64, valid: &str, run_ref: &str) -> Value {
    json!({
        "source_layout": "zarr_statistics",
        "revision": revision,
        "valid_time_utc": valid,
        "run": {"reference_time_utc": "2026-12-01T00:00:00Z"},
        "zarr": {"run_ref": run_ref},
        "stats": {"valid_count": 1}
    })
}

fn sent(actions: &[MapAction]) -> Option<(u64, MapRequestKind, Value)> {
    actions.iter().find_map(|action| match action {
        MapAction::Send {
            request_id,
            kind,
            body,
        } => Some((*request_id, *kind, body.clone())),
        _ => None,
    })
}

fn complete_ok(scheduler: &mut MapRequestScheduler, id: u64, body: Value) -> MapCompletion {
    scheduler.complete(id, MapOutcome::Success(body)).0
}

fn candidate_run(
    reference: &str,
    run_ref: &str,
    times: &[&str],
) -> omo_protocol::series::ZarrCandidateRun {
    use omo_protocol::{series::ForecastRun, zarr::RunRef};

    omo_protocol::series::ZarrCandidateRun {
        run: ForecastRun {
            reference_time_utc: reference.into(),
            cycle: reference[11..13].into(),
            horizon_h: 48,
            valid_times: times.iter().map(|time| (*time).into()).collect(),
            object_url: format!("https://example.invalid/{run_ref}"),
            meta_etag: None,
        },
        run_ref: Some(RunRef(run_ref.into())),
    }
}

#[test]
fn zarr_stale_24_to_25_commits_the_requested_valid_time_only() {
    let mut scheduler = MapRequestScheduler::new(100);
    assert_eq!(
        sent(&scheduler.submit_field(field(24, "t24"))).unwrap().1,
        MapRequestKind::LoadField
    );
    assert!(
        scheduler
            .submit_field(field(25, "t25"))
            .iter()
            .any(|action| matches!(action, MapAction::Interrupt { request_id: 100 }))
    );
    let (completion, next) = scheduler.complete(100, MapOutcome::Success(result(24, "t24", 1)));
    assert_eq!(completion, MapCompletion::DiscardedSuperseded);
    let (next_id, kind, body) = sent(&next).unwrap();
    assert_eq!(kind, MapRequestKind::LoadField);
    assert_eq!(body["valid_time_utc"], "t25");
    let accepted = complete_ok(&mut scheduler, next_id, result(25, "t25", 1));
    assert!(
        matches!(accepted, MapCompletion::FieldLoaded { revision: 25, result } if result["valid_time_utc"] == "t25")
    );
}

#[test]
fn zarr_stale_48_to_49_keeps_the_late_old_frame_out() {
    let mut scheduler = MapRequestScheduler::new(200);
    let first = sent(&scheduler.submit_field(field(48, "t48"))).unwrap().0;
    scheduler.submit_field(field(49, "t49"));
    let (completion, next) = scheduler.complete(first, MapOutcome::Success(result(48, "t48", 1)));
    assert_eq!(completion, MapCompletion::DiscardedSuperseded);
    let (next_id, _, body) = sent(&next).unwrap();
    assert_eq!(body["valid_time_utc"], "t49");
    assert!(
        matches!(complete_ok(&mut scheduler, next_id, result(49, "t49", 1)), MapCompletion::FieldLoaded { revision: 49, result } if result["valid_time_utc"] == "t49")
    );
}

#[test]
fn zarr_stale_pause_and_jump_replace_an_in_flight_playback_frame() {
    let mut scheduler = MapRequestScheduler::new(300);
    let initial = sent(&scheduler.submit_field(field(6, "presented")))
        .unwrap()
        .0;
    assert!(matches!(
        complete_ok(&mut scheduler, initial, result(6, "presented", 1)),
        MapCompletion::FieldLoaded { .. }
    ));
    let playing = sent(&scheduler.submit_field(field(7, "play-next")))
        .unwrap()
        .0;
    assert_eq!(
        scheduler.cancel_running(),
        Some((playing, MapRequestKind::LoadField))
    );
    assert!(matches!(
        scheduler
            .complete(
                playing,
                MapOutcome::Failure {
                    message: "paused".into(),
                    cancelled: true
                }
            )
            .0,
        MapCompletion::FieldFailedStale(_)
    ));
    assert_eq!(scheduler.active_field_revision(), Some(6));

    let old = sent(&scheduler.submit_field(field(8, "play-next")))
        .unwrap()
        .0;
    scheduler.submit_field(field(9, "jump-target"));
    let (completion, next) =
        scheduler.complete(old, MapOutcome::Success(result(8, "play-next", 1)));
    assert_eq!(completion, MapCompletion::DiscardedSuperseded);
    let (id, _, request) = sent(&next).unwrap();
    assert_eq!(request["valid_time_utc"], "jump-target");
    assert!(
        matches!(complete_ok(&mut scheduler, id, result(9, "jump-target", 1)), MapCompletion::FieldLoaded { revision: 9, result } if result["valid_time_utc"] == "jump-target")
    );
}

#[test]
fn zarr_stale_palette_render_remains_bound_to_the_presented_field_revision() {
    let mut scheduler = MapRequestScheduler::new(400);
    let field_id = sent(&scheduler.submit_field(field(12, "valid-12")))
        .unwrap()
        .0;
    assert!(matches!(
        complete_ok(&mut scheduler, field_id, result(12, "valid-12", 1)),
        MapCompletion::FieldLoaded { revision: 12, .. }
    ));
    let actions = scheduler.submit_tiles(omo_app::host::map_host::TilesIntent {
        field_revision: 12,
        body: json!({"palette": "magma", "field_revision": 12}),
    });
    assert_eq!(sent(&actions).unwrap().1, MapRequestKind::RenderTiles);
    let ignored = scheduler.submit_tiles(omo_app::host::map_host::TilesIntent {
        field_revision: 11,
        body: json!({"palette": "viridis", "field_revision": 11}),
    });
    assert!(ignored.is_empty());
}

#[test]
fn zarr_stale_all_missing_frame_does_not_fall_back_or_change_its_time() {
    let mut scheduler = MapRequestScheduler::new(500);
    let id = sent(&scheduler.submit_field(field(30, "empty-hour")))
        .unwrap()
        .0;
    let accepted = complete_ok(&mut scheduler, id, result(30, "empty-hour", 0));
    assert!(
        matches!(accepted, MapCompletion::FieldLoaded { revision: 30, result } if result["stats"]["valid_count"] == 0 && result["valid_time_utc"] == "empty-hour" && result["source_layout"] == "zarr_statistics")
    );
}

#[test]
fn zarr_stale_late_old_frame_cannot_overwrite_the_newer_revision() {
    let mut scheduler = MapRequestScheduler::new(600);
    let old_id = sent(&scheduler.submit_field(field(41, "old"))).unwrap().0;
    scheduler.submit_field(field(42, "new"));
    let (completion, next) = scheduler.complete(old_id, MapOutcome::Success(result(41, "old", 1)));
    assert_eq!(completion, MapCompletion::DiscardedSuperseded);
    let new_id = sent(&next).unwrap().0;
    assert!(
        matches!(complete_ok(&mut scheduler, new_id, result(42, "new", 1)), MapCompletion::FieldLoaded { revision: 42, result } if result["valid_time_utc"] == "new")
    );
    assert_eq!(scheduler.active_field_revision(), Some(42));
}

#[test]
fn zarr_stale_revocation_clears_retained_field_and_queued_outputs() {
    let mut scheduler = MapRequestScheduler::new(700);
    let id = sent(&scheduler.submit_field(field(55, "restricted")))
        .unwrap()
        .0;
    assert!(matches!(
        complete_ok(&mut scheduler, id, result(55, "restricted", 1)),
        MapCompletion::FieldLoaded { .. }
    ));
    scheduler.submit_field(field(56, "queued"));
    scheduler.clear();
    assert_eq!(scheduler.active_field_revision(), None);
    assert_eq!(
        scheduler
            .complete(id, MapOutcome::Success(result(55, "late", 1)))
            .0,
        MapCompletion::DiscardedUnknown
    );
    assert!(
        scheduler
            .submit_tiles(omo_app::host::map_host::TilesIntent {
                field_revision: 55,
                body: json!({"field_revision": 55}),
            })
            .is_empty()
    );
    assert!(!scheduler.has_running());
}

#[test]
fn zarr_stale_incomplete_window_is_rejected_instead_of_using_legacy_source() {
    use omo_protocol::{
        map::ZarrMapRequest,
        zarr::{ZarrGroup, ZarrLeadWindow, ZarrMetric, ZarrStatistic},
    };

    let metric = ZarrMetric {
        group: ZarrGroup::Res0p1,
        array_name: "temperature_2m_mean".into(),
        variable: "temperature_2m".into(),
        statistic: ZarrStatistic::Mean,
    };
    let request = ZarrMapRequest {
        active_array: metric.array_name.clone(),
        metrics: vec![metric],
        run_ref: None,
        window: ZarrLeadWindow {
            start_h: 24,
            end_h: 49,
        },
    };
    assert!(request.validate(ZarrGroup::Res0p1, 48).is_err());
}

#[test]
fn zarr_playback_keeps_the_accepted_run_and_valid_time_until_explicit_refresh() {
    let mut scheduler = MapRequestScheduler::new(800);
    let first =
        sent(&scheduler.submit_field(zarr_field(1, "2026-12-01T03:00:00Z", "accepted-run")))
            .unwrap()
            .0;
    assert!(matches!(
        complete_ok(
            &mut scheduler,
            first,
            zarr_result(1, "2026-12-01T03:00:00Z", "accepted-run")
        ),
        MapCompletion::FieldLoaded { result, .. }
            if result["zarr"]["run_ref"] == "accepted-run"
                && result["valid_time_utc"] == "2026-12-01T03:00:00Z"
    ));

    // A newly published batch must not change the identity attached to playback requests.
    let next = sent(&scheduler.submit_field(zarr_field(2, "2026-12-01T06:00:00Z", "accepted-run")))
        .unwrap();
    assert_eq!(next.2["zarr"]["run_ref"], "accepted-run");
    assert_eq!(next.2["valid_time_utc"], "2026-12-01T06:00:00Z");
    assert!(matches!(
        complete_ok(
            &mut scheduler,
            next.0,
            zarr_result(2, "2026-12-01T06:00:00Z", "accepted-run")
        ),
        MapCompletion::FieldLoaded { result, .. }
            if result["zarr"]["run_ref"] == "accepted-run"
                && result["valid_time_utc"] == "2026-12-01T06:00:00Z"
    ));

    // The new published batch is selected only when the caller explicitly refreshes.
    let refreshed =
        sent(&scheduler.submit_field(zarr_field(3, "2026-12-02T00:00:00Z", "refreshed-run")))
            .unwrap();
    assert_eq!(refreshed.2["zarr"]["run_ref"], "refreshed-run");
    assert_eq!(refreshed.2["valid_time_utc"], "2026-12-02T00:00:00Z");
    assert!(matches!(
        complete_ok(
            &mut scheduler,
            refreshed.0,
            zarr_result(3, "2026-12-02T00:00:00Z", "refreshed-run")
        ),
        MapCompletion::FieldLoaded { result, .. }
            if result["zarr"]["run_ref"] == "refreshed-run"
                && result["valid_time_utc"] == "2026-12-02T00:00:00Z"
    ));
}

#[test]
fn zarr_expanded_window_past_published_coverage_is_rejected() {
    use omo_protocol::{
        map::ZarrMapRequest,
        zarr::{RunRef, ZarrGroup, ZarrLeadWindow, ZarrMetric, ZarrStatistic},
    };

    let metric = ZarrMetric {
        group: ZarrGroup::Res0p1,
        array_name: "temperature_2m_mean".into(),
        variable: "temperature_2m".into(),
        statistic: ZarrStatistic::Mean,
    };
    let request = ZarrMapRequest {
        active_array: metric.array_name.clone(),
        metrics: vec![metric],
        run_ref: Some(RunRef("accepted-run".into())),
        window: ZarrLeadWindow {
            start_h: 24,
            end_h: 49,
        },
    };
    assert!(request.validate(ZarrGroup::Res0p1, 48).is_err());
}

#[test]
fn zarr_shared_run_selector_keeps_the_accepted_candidate_until_explicit_refresh() {
    use omo_app::host::series_host::selected_zarr_run;
    use omo_protocol::zarr::RunRef;

    let accepted = candidate_run(
        "2026-12-01T00:00:00Z",
        "accepted-run",
        &["2026-12-01T03:00:00Z", "2026-12-01T06:00:00Z"],
    );
    assert_eq!(
        selected_zarr_run(std::slice::from_ref(&accepted), None)
            .and_then(|run| run.run_ref.as_ref()),
        Some(&RunRef("accepted-run".into()))
    );

    let newer = candidate_run(
        "2026-12-02T00:00:00Z",
        "newer-run",
        &["2026-12-02T03:00:00Z", "2026-12-02T06:00:00Z"],
    );
    // The retained selection follows its run identity as a newer batch is published first.
    let published = vec![newer, accepted];
    let selected = selected_zarr_run(&published, Some(1)).unwrap();
    assert_eq!(selected.run_ref, Some(RunRef("accepted-run".into())));
    assert_eq!(selected.run.valid_times[1], "2026-12-01T06:00:00Z");

    // A deliberate latest-run refresh clears the retained selection.
    let refreshed = selected_zarr_run(&published, None).unwrap();
    assert_eq!(refreshed.run_ref, Some(RunRef("newer-run".into())));
    assert_eq!(refreshed.run.valid_times[1], "2026-12-02T06:00:00Z");
}
