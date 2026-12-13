use omo_engine::spatial::aggregate::validate_geojson_crs;
use std::{fs, path::Path};

#[test]
fn geojson_crs_accepts_rfc7946_and_rejects_projected_crs() {
    let dir = tempfile::tempdir().unwrap();
    let rfc = dir.path().join("rfc.geojson");
    fs::write(&rfc, r#"{"type":"FeatureCollection","features":[]}"#).unwrap();
    assert!(validate_geojson_crs(Path::new(&rfc)).is_ok());
    let wgs = dir.path().join("wgs.geojson");
    fs::write(&wgs,r#"{"type":"FeatureCollection","crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:OGC:1.3:CRS84"}},"features":[]}"#).unwrap();
    assert!(validate_geojson_crs(Path::new(&wgs)).is_ok());
    let projected = dir.path().join("projected.geojson");
    fs::write(&projected,r#"{"type":"FeatureCollection","crs":{"type":"name","properties":{"name":"EPSG:3857"}},"features":[]}"#).unwrap();
    assert!(validate_geojson_crs(Path::new(&projected)).is_err());
}
