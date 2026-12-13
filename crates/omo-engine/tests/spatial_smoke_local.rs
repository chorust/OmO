use omo_engine::test_support::new_unbootstrapped_conn;
#[test]
fn provisioned_spatial_loads() {
    let mut conn = new_unbootstrapped_conn().unwrap();
    conn.ensure_spatial().unwrap();
    let db = omo_engine::test_support::connection(&conn).unwrap();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/era5/polygons/miniatures.geojson");
    let value = db
        .query_row(
            &format!("SELECT count(*) FROM ST_Read('{}')", path.display()),
            [],
            |r| r.get::<_, u64>(0),
        )
        .unwrap();
    assert_eq!(value, 4);
    let boundary = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/era5/polygons/miniatures.geojson");
    let sql = format!(
        "SELECT count(*) FROM ST_Read('{}') WHERE ST_IsEmpty(geom) OR ST_GeometryType(geom) NOT IN ('POLYGON','MULTIPOLYGON') OR ST_XMin(geom) < -180.001 OR ST_XMax(geom) > 180.001 OR ST_YMin(geom) < -90.001 OR ST_YMax(geom) > 90.001",
        boundary.display()
    );
    let _: u64 = db.query_row(&sql, [], |r| r.get(0)).unwrap();
    let grid = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/era5/polygons/miniatures.geojson");
    let _ = grid;
}
