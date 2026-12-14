use omo_engine::{
    snapshot::inputs::{BoundaryFormat, stage_auxiliary, stage_boundary},
    test_support::new_unbootstrapped_conn,
};
use omo_protocol::spatial::AuxTableFormat;
use std::{fs, path::Path};
use tempfile::tempdir;

#[test]
fn auxiliary_csv_is_content_addressed_and_described_locally() {
    let temp = tempdir().unwrap();
    let data = temp.path().join("store");
    let path = temp.path().join("events.csv");
    fs::write(
        &path,
        "year,season,class\n2020,DJF,El Nino\n2022,JJA,La Nina\n",
    )
    .unwrap();
    let conn = new_unbootstrapped_conn().unwrap();
    let first = stage_auxiliary(&conn, &data, &path).unwrap();
    let second = stage_auxiliary(&conn, &data, &path).unwrap();
    assert_eq!(first.sha256, second.sha256);
    assert_eq!(first.table_id, first.sha256);
    assert_eq!(first.row_count, 2);
    assert_eq!(first.format, AuxTableFormat::Csv);
    assert_eq!(first.columns.len(), 3);
    assert_eq!(first.staged_path, second.staged_path);
    assert!(Path::new(&first.staged_path).is_file());
}
#[test]
fn staged_boundary_rejects_content_addressed_target_tampering() {
    let temp = tempdir().unwrap();
    let data = temp.path().join("store");
    let path = temp.path().join("area.geojson");
    fs::write(&path, b"{}\n").unwrap();
    let staged = stage_boundary(&data, &path).unwrap();
    assert_eq!(staged.format, BoundaryFormat::GeoJson);
    fs::write(&staged.path, b"tampered").unwrap();
    assert!(stage_boundary(&data, &path).is_err());
}
