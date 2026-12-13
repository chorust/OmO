use omo_protocol::{
    archive::{ArchiveVariableSpec, ReadBudget, TemporalRollup},
    export::{SNAPSHOT_SIDECAR_SCHEMA, is_supported_sidecar_schema},
    snapshot::{CanonicalSnapshotKey, SnapshotKind},
    state::FailKind,
};
use std::collections::BTreeMap;

#[test]
fn archive_budget_defaults_and_tagged_messages_are_stable() {
    let budget = ReadBudget::default();
    assert_eq!(budget.max_objects, 24);
    assert_eq!(budget.max_remote_bytes, 512 * 1024 * 1024);
    assert_eq!(budget.max_duration_s, 300);
    assert_eq!(budget.max_output_rows, 5_000_000);

    let variable = ArchiveVariableSpec::VectorMagnitude {
        u_entry_id: "u".into(),
        v_entry_id: "v".into(),
        output_name: "wind_speed".into(),
    };
    let json = serde_json::to_value(variable).unwrap();
    assert_eq!(json["kind"], "vector_magnitude");
    assert_eq!(json["u_entry_id"], "u");

    let rollup = TemporalRollup::Seasonal {
        op: None,
        seasons: None,
        djf_year_convention: Default::default(),
    };
    assert_eq!(serde_json::to_value(rollup).unwrap()["kind"], "seasonal");
}

#[test]
fn archive_materialization_rejects_caller_supplied_object_uris() {
    let mut request = serde_json::json!({
        "catalog_entry_id":"copernicus_era5.temperature_2m",
        "catalog_version":"catalog-v1",
        "variable":{"kind":"single","entry_id":"copernicus_era5.temperature_2m"},
        "spatial_scope":{"kind":"regional_bbox","lat_min":30.0,"lat_max":31.0,"lon_min":120.0,"lon_max":121.0},
        "start_utc":"2021-01-01T00:00:00Z","end_utc":"2021-01-01T01:00:00Z",
        "rollup":{"kind":"hourly"}
    });
    assert!(
        serde_json::from_value::<omo_protocol::archive::ArchiveMaterializeRequest>(request.clone())
            .is_ok()
    );
    request["object_uri"] = serde_json::json!("s3://caller-controlled/object.om");
    assert!(
        serde_json::from_value::<omo_protocol::archive::ArchiveMaterializeRequest>(request)
            .is_err()
    );
}

#[test]
fn snapshot_schema_and_new_failures_roundtrip() {
    assert!(is_supported_sidecar_schema(SNAPSHOT_SIDECAR_SCHEMA));
    for failure in [
        FailKind::CoverageUnavailable("coverage".into()),
        FailKind::BudgetExceeded("budget".into()),
        FailKind::InvalidGeometry("geometry".into()),
        FailKind::SnapshotNotFound("missing".into()),
        FailKind::SnapshotCorrupt("corrupt".into()),
    ] {
        let value = serde_json::to_value(&failure).unwrap();
        assert_eq!(serde_json::from_value::<FailKind>(value).unwrap(), failure);
    }
}

#[test]
fn canonical_key_uses_versioned_kind_and_sorted_values() {
    let key = CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::ArchiveGridHourly,
        values: BTreeMap::from([
            (
                "catalog_id".into(),
                serde_json::json!("era5.temperature_2m"),
            ),
            (
                "start_utc".into(),
                serde_json::json!("2021-01-01T00:00:00Z"),
            ),
        ]),
    };
    let value = serde_json::to_value(key).unwrap();
    assert_eq!(value["key_version"], 1);
    assert_eq!(value["kind"], "archive_grid_hourly");
    assert_eq!(value["values"]["catalog_id"], "era5.temperature_2m");
}
