use std::fs;

use omo_project::{
    doc::{CatalogSelection, ProjectDoc, ZarrBatchChoice, ZarrMetricChoice, ZarrProjectSelection},
    map::{MapLayerConfig, MapLayerKind},
    preview_key::PreviewKey,
};
use omo_protocol::zarr::{ZarrGroup, ZarrStatistic};
use tempfile::tempdir;

fn metric(name: &str, statistic: ZarrStatistic) -> ZarrMetricChoice {
    ZarrMetricChoice {
        variable: name.to_owned(),
        statistic,
    }
}

fn selection() -> ZarrProjectSelection {
    ZarrProjectSelection {
        group: ZarrGroup::Res0p1,
        run: ZarrBatchChoice::Explicit("2026-11-23T00:00:00Z".into()),
        metrics: vec![
            metric("temperature_2m", ZarrStatistic::Mean),
            metric("precipitation", ZarrStatistic::P90),
        ],
        active_array: Some("precipitation_p90".into()),
    }
}

#[test]
fn legacy_project_json_defaults_to_no_zarr_selection() {
    let mut value = serde_json::to_value(ProjectDoc::new("legacy")).unwrap();
    value.as_object_mut().unwrap().remove("zarr_selection");
    let decoded: ProjectDoc = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.zarr_selection, None);
}

#[test]
fn latest_and_explicit_selection_match_workbench_contract_wire_format() {
    let mut doc = ProjectDoc::new("selection");
    let mut latest = selection();
    latest.run = ZarrBatchChoice::LatestComplete;
    doc.set_zarr_selection(Some(latest.clone())).unwrap();
    let latest_json = serde_json::to_value(&doc).unwrap();
    assert_eq!(latest_json["zarr_selection"]["run"], "latest_complete");
    assert_eq!(
        latest_json["zarr_selection"]["active_array"],
        "precipitation_p90"
    );
    assert_eq!(
        latest_json["zarr_selection"]["metrics"][0],
        serde_json::json!({"variable": "temperature_2m", "statistic": "mean"})
    );
    let latest_copy: ProjectDoc = serde_json::from_value(latest_json).unwrap();
    assert_eq!(latest_copy.zarr_selection, Some(latest));

    let expected = selection();
    doc.set_zarr_selection(Some(expected.clone())).unwrap();
    let explicit_json = serde_json::to_value(&doc).unwrap();
    assert_eq!(
        explicit_json["zarr_selection"]["run"],
        serde_json::json!({"reference_time_utc": "2026-11-23T00:00:00Z"})
    );
    let decoded: ProjectDoc = serde_json::from_value(explicit_json).unwrap();
    let actual = decoded.zarr_selection.unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.metrics[0].variable, "temperature_2m");
    assert_eq!(actual.metrics[1].variable, "precipitation");
    assert_eq!(actual.active_array.as_deref(), Some("precipitation_p90"));
}

#[test]
fn invalid_metric_json_does_not_replace_existing_project_state() {
    let mut doc = ProjectDoc::new("stable");
    doc.set_zarr_selection(Some(selection())).unwrap();
    let before = doc.clone();
    let mut json = serde_json::to_value(&doc).unwrap();
    json["zarr_selection"]["active_array"] = serde_json::json!("unknown_mean");
    assert!(serde_json::from_value::<ProjectDoc>(json).is_err());
    assert_eq!(doc, before);
}

#[test]
fn invalid_selection_is_rejected_without_replacing_existing_state() {
    let mut doc = ProjectDoc::new("stable");
    doc.set_zarr_selection(Some(selection())).unwrap();
    let before = doc.zarr_selection.clone();

    let mut invalid = selection();
    invalid.metrics.push(metric("temperature_2m", ZarrStatistic::Mean));
    assert!(doc.set_zarr_selection(Some(invalid)).is_err());
    assert_eq!(doc.zarr_selection, before);

    let mut bad_time = selection();
    bad_time.run = ZarrBatchChoice::Explicit("2026-11-23T00:00:00+00:00".into());
    assert!(doc.set_zarr_selection(Some(bad_time)).is_err());
    assert_eq!(doc.zarr_selection, before);
}

#[test]
fn zarr_choice_changes_preview_identity_while_map_styling_stays_separate() {
    let mut changed = selection();
    changed.active_array = Some("temperature_2m_mean".into());
    let base = PreviewKey::m1_defaults().with_zarr_selection(Some(&selection()));
    let changed_key = PreviewKey::m1_defaults().with_zarr_selection(Some(&changed));
    assert_ne!(base, changed_key);

    let before = MapLayerConfig::new("coastline", MapLayerKind::BuiltinCoastlines, true, 0.35);
    let after = MapLayerConfig::new("coastline", MapLayerKind::BuiltinCoastlines, true, 0.7);
    assert_ne!(
        omo_project::preview_key::MapPreviewKey::layers_digest(&[before]),
        omo_project::preview_key::MapPreviewKey::layers_digest(&[after])
    );
    assert_eq!(
        PreviewKey::m1_defaults().with_zarr_selection(Some(&selection())),
        PreviewKey::m1_defaults().with_zarr_selection(Some(&selection()))
    );
}

#[test]
fn saved_project_and_draft_exclude_auth_values_and_transient_worker_handles() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("project.omoproj");
    let app_data = dir.path().join("app-data");
    let mut doc = ProjectDoc::new("persisted");
    doc.set_catalog_selection(
        CatalogSelection {
            entry_id: "wn3_zarr.res_0p1".into(),
            catalog_version: "v1".into(),
        },
        true,
    );
    doc.set_zarr_selection(Some(selection())).unwrap();
    doc.save_to_path(&target, None).unwrap();
    let saved = fs::read_to_string(&target).unwrap();
    assert!(!saved.contains("authorization"));
    assert!(!saved.contains("bearer"));
    assert!(!saved.contains("worker_generation"));
    assert!(!saved.contains("run_ref"));

    let staged = omo_project::draft::stage(&doc, &app_data, "2026-11-23T08:00:00Z").unwrap();
    let draft = fs::read_to_string(staged).unwrap();
    assert!(!draft.contains("authorization"));
    assert!(!draft.contains("bearer"));
    assert!(!draft.contains("worker_generation"));
    assert!(!draft.contains("run_ref"));
}
