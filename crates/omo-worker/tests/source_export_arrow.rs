use omo_engine::source::arrow_export::{SourceArrowExportError, write_source_export_arrow};
use omo_protocol::{
    data_source::{DataSourceSpec, TileScheme, ValueDecoderSpec},
    map::MapRunSelector,
    result_ref::ResultLimits,
    state::FailKind,
};

fn numeric_source() -> DataSourceSpec {
    DataSourceSpec::OmField {
        entry_id: "fixture".into(),
        variable: "t2m".into(),
        run: MapRunSelector::LatestComplete,
        valid_time_utc: "2026-01-01T00:00:00Z".into(),
    }
}

fn display_source() -> DataSourceSpec {
    DataSourceSpec::WebTile {
        url_template: "https://tiles.example/{z}/{x}/{y}.png".into(),
        scheme: TileScheme::Xyz,
        auth_profile: None,
        min_zoom: 0,
        max_zoom: 12,
        decoder: ValueDecoderSpec::DisplayOnly,
    }
}

#[test]
fn source_export_arrow_writes_generation_scoped_arrow_and_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let result = write_source_export_arrow(
        &numeric_source(),
        dir.path(),
        "export-1",
        6,
        [(100.0, 30.0, 1.25f32), (101.0, 31.0, f32::NAN)],
        ResultLimits {
            rows: 10,
            bytes: 1024 * 1024,
        },
    )
    .unwrap();
    assert_eq!(result.path, dir.path().join("g6/export-1.arrow"));
    assert_eq!(result.rows, 2);
    assert!(result.path.exists());
}

#[test]
fn display_only_numeric_export_is_rejected_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let error = write_source_export_arrow(
        &display_source(),
        dir.path(),
        "display-1",
        6,
        std::iter::empty(),
        ResultLimits {
            rows: 10,
            bytes: 1024 * 1024,
        },
    )
    .unwrap_err();
    assert!(matches!(
        error,
        SourceArrowExportError::Rejected(FailKind::InvalidArgument(_))
    ));
    assert!(!dir.path().join("g6/display-1.arrow").exists());
}
