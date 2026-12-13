use std::{fs, path::Path, time::Instant};

use duckdb::OptionalExt;
use omo_protocol::{
    snapshot::{
        CanonicalSnapshotKey, MaterializedSnapshotSummary, SnapshotColumn, SnapshotData,
        SnapshotKind, SnapshotLineage, SnapshotParent, SnapshotSidecarV1,
    },
    spatial::{InvalidGeometryPolicy, PolygonBoundarySpec, SmallPolygonPolicy},
    utc::now_utc_rfc3339,
};
use serde_json::json;

use super::SpatialError;
use crate::{
    conn::BootstrappedConn,
    series::quote_sql_literal,
    snapshot::{
        SnapshotError, SnapshotRequestLock, SnapshotStoreLock, canonical_request_hash,
        find_verified_snapshot, inspect_snapshot, parquet_path,
    },
};

#[derive(Clone, Debug)]
pub struct AggregateResult {
    pub snapshot: MaterializedSnapshotSummary,
    pub cache_hit: bool,
}

pub fn aggregate_polygons(
    conn: &mut BootstrappedConn,
    data_dir: &Path,
    source_id: &str,
    boundary: &PolygonBoundarySpec,
    policy: SmallPolygonPolicy,
    force_refresh: bool,
) -> Result<AggregateResult, SpatialError> {
    let _store_lock = SnapshotStoreLock::acquire(data_dir)?;
    let source = inspect_snapshot(data_dir, source_id)?;
    let _source_lock = SnapshotRequestLock::acquire(data_dir, &source.canonical_request_hash)?;
    let source = inspect_snapshot(data_dir, source_id)?;
    if !matches!(
        source.snapshot_kind,
        SnapshotKind::ArchiveGridHourly | SnapshotKind::ArchiveGridRollup
    ) {
        return Err(SpatialError::Invalid(
            "polygon aggregation requires a gridded archive snapshot".into(),
        ));
    }
    let source_path = parquet_path(data_dir, source_id);
    if crate::snapshot::file_sha256(&source_path)? != source.data.sha256 {
        return Err(SnapshotError::Corrupt {
            snapshot_id: source_id.into(),
            detail: "Parquet digest mismatch".into(),
        }
        .into());
    }
    let boundary_path = Path::new(&boundary.path);
    let staged = crate::snapshot::inputs::stage_boundary(data_dir, boundary_path)
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    validate_boundary_crs(conn, boundary_path, &staged.path)?;
    let mut values = std::collections::BTreeMap::new();
    values.insert("source_snapshot_id".into(), json!(source_id));
    values.insert("source_sha256".into(), json!(source.data.sha256));
    values.insert("boundary_sha256".into(), json!(staged.sha256));
    values.insert("id_column".into(), json!(boundary.id_column));
    values.insert("name_column".into(), json!(boundary.name_column));
    values.insert(
        "invalid_geometry_policy".into(),
        json!(boundary.invalid_geometry_policy),
    );
    values.insert("small_polygon_policy".into(), json!(policy));
    let key = CanonicalSnapshotKey {
        key_version: 1,
        kind: SnapshotKind::PolygonAggregate,
        values,
    };
    let hash = canonical_request_hash(&key)?;
    if !force_refresh {
        if let Some(sidecar) = find_verified_snapshot(data_dir, &hash)? {
            return Ok(AggregateResult {
                snapshot: summary(sidecar),
                cache_hit: true,
            });
        }
    }
    conn.ensure_spatial()
        .map_err(|e| SpatialError::Capability(e.to_string()))?;
    let connection = conn
        .connection()
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    let boundary_sql = quote_sql_literal(&staged.path.to_string_lossy());
    let source_sql = quote_sql_literal(&source_path.to_string_lossy());
    let raw = if boundary_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("parquet"))
    {
        format!("read_parquet({boundary_sql})")
    } else {
        format!("ST_Read({boundary_sql})")
    };
    let desc = format!("DESCRIBE SELECT * FROM {raw}");
    let mut stmt = connection
        .prepare(&desc)
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| SpatialError::Invalid(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    if !cols.iter().any(|c| c == &boundary.id_column) {
        return Err(SpatialError::Invalid(format!(
            "boundary ID column `{}` is absent",
            boundary.id_column
        )));
    }
    let geom = cols
        .iter()
        .find(|c| c.eq_ignore_ascii_case("geom") || c.eq_ignore_ascii_case("geometry"))
        .ok_or_else(|| SpatialError::Invalid("boundary has no geometry column".into()))?;
    let id = quote_ident(&boundary.id_column);
    let geom = quote_ident(geom);
    if let Some(name_column) = &boundary.name_column {
        if !cols.contains(name_column) {
            return Err(SpatialError::Invalid(format!(
                "boundary name column `{name_column}` is absent"
            )));
        }
    }
    let name = boundary
        .name_column
        .as_ref()
        .map(|c| format!(", {}::VARCHAR AS feature_name", quote_ident(c)))
        .unwrap_or_else(|| format!(", {id}::VARCHAR AS feature_name"));
    let invalid_sql = format!(
        "SELECT coalesce({id}::VARCHAR,'<null>') FROM {raw} WHERE {id} IS NULL OR {geom} IS NULL OR ST_IsEmpty({geom}) OR ST_GeometryType({geom}) NOT IN ('POLYGON','MULTIPOLYGON') OR ST_XMin({geom}) < -180.001 OR ST_XMax({geom}) > 180.001 OR ST_YMin({geom}) < -90.001 OR ST_YMax({geom}) > 90.001 ORDER BY 1"
    );
    let invalid = connection
        .prepare(&invalid_sql)
        .map_err(|e| SpatialError::Invalid(format!("geometry validation failed: {e}")))?
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| SpatialError::Invalid(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    if !invalid.is_empty() {
        return Err(SpatialError::Invalid(format!(
            "features have invalid IDs, geometry types, or WGS84 bounds: {}",
            invalid.join(",")
        )));
    }
    let duplicates = connection
        .query_row(
            &format!(
                "SELECT count(*) FROM (SELECT {id} FROM {raw} GROUP BY {id} HAVING count(*)>1)"
            ),
            [],
            |r| r.get::<_, u64>(0),
        )
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    if duplicates > 0 {
        let mut q = connection
            .prepare(&format!(
                "SELECT {id}::VARCHAR FROM {raw} GROUP BY {id} HAVING count(*)>1 ORDER BY 1"
            ))
            .map_err(|e| SpatialError::Invalid(e.to_string()))?;
        let ids = q
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| SpatialError::Invalid(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SpatialError::Invalid(e.to_string()))?;
        return Err(SpatialError::Invalid(format!(
            "boundary feature IDs must be unique: {}",
            ids.join(",")
        )));
    }
    let repaired = if boundary.invalid_geometry_policy == InvalidGeometryPolicy::MakeValid {
        let mut q = connection
            .prepare(&format!(
                "SELECT {id}::VARCHAR FROM {raw} WHERE NOT ST_IsValid({geom}) ORDER BY 1"
            ))
            .map_err(|e| SpatialError::Invalid(e.to_string()))?;
        q.query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| SpatialError::Invalid(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SpatialError::Invalid(e.to_string()))?
    } else {
        let count = connection
            .query_row(
                &format!("SELECT count(*) FROM {raw} WHERE NOT ST_IsValid({geom})"),
                [],
                |r| r.get::<_, u64>(0),
            )
            .map_err(|e| SpatialError::Invalid(e.to_string()))?;
        if count > 0 {
            let mut q = connection
                .prepare(&format!(
                    "SELECT {id}::VARCHAR FROM {raw} WHERE NOT ST_IsValid({geom}) ORDER BY 1"
                ))
                .map_err(|e| SpatialError::Invalid(e.to_string()))?;
            let ids = q
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| SpatialError::Invalid(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| SpatialError::Invalid(e.to_string()))?;
            return Err(SpatialError::Invalid(format!(
                "invalid polygon geometries rejected: {}",
                ids.join(",")
            )));
        }
        Vec::new()
    };
    let geom_expr = if boundary.invalid_geometry_policy == InvalidGeometryPolicy::MakeValid {
        format!(
            "CASE WHEN ST_IsValid({geom}) THEN {geom} ELSE ST_CollectionExtract(ST_MakeValid({geom}),3) END"
        )
    } else {
        geom.clone()
    };
    let time_cols = match source.snapshot_kind {
        SnapshotKind::ArchiveGridHourly => {
            "strftime(valid_time, '%Y-%m-%d %H:%M:%S') AS time_bucket, year(valid_time)::INTEGER AS year, CASE WHEN month(valid_time) IN (12,1,2) THEN 'DJF' WHEN month(valid_time) BETWEEN 3 AND 5 THEN 'MAM' WHEN month(valid_time) BETWEEN 6 AND 8 THEN 'JJA' ELSE 'SON' END AS season"
        }
        _ => "",
    };
    let now = Instant::now();
    let temp = tempfile::Builder::new()
        .prefix("omo-polygon-")
        .tempdir_in(data_dir)
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    let out = temp.path().join("aggregate.parquet");
    let out_sql = quote_sql_literal(&out.to_string_lossy());
    let nearest = policy == SmallPolygonPolicy::NearestCentroid;
    if boundary.invalid_geometry_policy == InvalidGeometryPolicy::MakeValid {
        let invalid_after=connection.query_row(&format!("SELECT count(*) FROM {raw} WHERE {geom_expr} IS NULL OR NOT ST_IsValid({geom_expr}) OR ST_IsEmpty({geom_expr}) OR ST_GeometryType({geom_expr}) NOT IN ('POLYGON','MULTIPOLYGON')"),[],|r|r.get::<_,u64>(0)).map_err(|e|SpatialError::Invalid(e.to_string()))?;
        if invalid_after > 0 {
            return Err(SpatialError::Invalid(format!(
                "geometry repair left {invalid_after} non-polygon or invalid features"
            )));
        }
    }
    let source_projection = if matches!(source.snapshot_kind, SnapshotKind::ArchiveGridHourly) {
        format!(", {time_cols}")
    } else {
        String::new()
    };
    let prefix = format!("omo_polygon_{}", &hash[..12]);
    let p0 = format!("{prefix}_p0");
    let cells = format!("{prefix}_cells");
    let coverage_candidates = format!("{prefix}_coverage_candidates");
    let covered = format!("{prefix}_covered");
    let assigned = format!("{prefix}_assigned");
    connection
        .execute_batch(&format!(
            "DROP TABLE IF EXISTS {assigned}; DROP TABLE IF EXISTS {covered}; DROP TABLE IF EXISTS {coverage_candidates}; DROP TABLE IF EXISTS {cells}; DROP TABLE IF EXISTS {p0}; CREATE TEMP TABLE {p0} AS SELECT feature_id,feature_name,geom,ST_XMin(geom) min_lon,ST_XMax(geom) max_lon,ST_YMin(geom) min_lat,ST_YMax(geom) max_lat FROM (SELECT {id}::VARCHAR AS feature_id{name},{geom_expr} AS geom FROM {raw}) boundary; CREATE TEMP TABLE {cells} AS SELECT DISTINCT lat::DOUBLE lat,lon::DOUBLE lon FROM read_parquet({source_sql});"
        ))
        .map_err(|e| SpatialError::Invalid(format!("polygon input setup failed: {e}")))?;
    // DuckDB 1.2.0's debug C API asserts for ST_Covers in a join/filter predicate.
    // Bound candidates numerically, project the exact predicate, then filter its stored flag.
    let candidates_result = connection.execute_batch(&format!(
        "CREATE TEMP TABLE {coverage_candidates} AS SELECT p.feature_id,p.feature_name,c.lat,c.lon,ST_Covers(p.geom,ST_Point(c.lon,c.lat)) AS is_covered FROM {p0} p JOIN {cells} c ON c.lon BETWEEN p.min_lon AND p.max_lon AND c.lat BETWEEN p.min_lat AND p.max_lat;"
    ));
    if let Err(error) = candidates_result {
        let _ = connection.execute_batch(&format!("DROP TABLE IF EXISTS {coverage_candidates};"));
        return Err(SpatialError::Invalid(format!(
            "polygon coverage evaluation failed: {error}"
        )));
    }
    let covered_result = connection
        .execute_batch(&format!(
            "CREATE TEMP TABLE {covered} AS SELECT feature_id,feature_name,lat,lon,'covers'::VARCHAR match_method,0.0::DOUBLE distance_m FROM {coverage_candidates} WHERE is_covered;"
        ))
        .map_err(|e| SpatialError::Invalid(format!("polygon coverage filtering failed: {e}")));
    let candidate_cleanup_result = connection
        .execute_batch(&format!("DROP TABLE IF EXISTS {coverage_candidates};"))
        .map_err(|e| SpatialError::Invalid(format!("polygon candidate cleanup failed: {e}")));
    covered_result?;
    candidate_cleanup_result?;
    let nearest_sql = if nearest {
        format!(
            "CREATE TEMP TABLE {assigned} AS SELECT * FROM {covered} UNION ALL SELECT p.feature_id,p.feature_name,c.lat,c.lon,'nearest_centroid'::VARCHAR match_method,2*6371229.0*asin(sqrt(power(sin(radians(ST_Y(ST_Centroid(p.geom))-c.lat)/2),2)+cos(radians(c.lat))*cos(radians(ST_Y(ST_Centroid(p.geom))))*power(sin(radians(ST_X(ST_Centroid(p.geom))-c.lon)/2),2))) distance_m FROM {p0} p CROSS JOIN {cells} c WHERE NOT EXISTS(SELECT 1 FROM {covered} x WHERE x.feature_id=p.feature_id) QUALIFY row_number() OVER(PARTITION BY p.feature_id ORDER BY distance_m,c.lat,c.lon)=1;"
        )
    } else {
        format!(
            "CREATE TEMP TABLE {assigned} AS SELECT * FROM {covered} UNION ALL SELECT p.feature_id,p.feature_name,NULL::DOUBLE lat,NULL::DOUBLE lon,'strict_empty'::VARCHAR match_method,NULL::DOUBLE distance_m FROM {p0} p WHERE NOT EXISTS(SELECT 1 FROM {covered} x WHERE x.feature_id=p.feature_id);"
        )
    };
    connection
        .execute_batch(&nearest_sql)
        .map_err(|e| SpatialError::Invalid(format!("nearest centroid assignment failed: {e}")))?;
    let final_sql = format!(
        "WITH src AS (SELECT *{source_projection} FROM read_parquet({source_sql})), slices AS (SELECT DISTINCT variable,time_bucket,year,season FROM src), full_data AS (SELECT p.feature_id,p.feature_name,s.variable,s.time_bucket,s.year,s.season,a.lat,a.lon,a.match_method,a.distance_m,v.value FROM {p0} p CROSS JOIN slices s LEFT JOIN {assigned} a ON a.feature_id=p.feature_id LEFT JOIN src v ON v.lat=a.lat AND v.lon=a.lon AND v.time_bucket=s.time_bucket AND v.year=s.year AND v.season IS NOT DISTINCT FROM s.season AND v.variable=s.variable) SELECT feature_id,feature_name,variable,time_bucket,year,season,SUM(value*greatest(cos(radians(lat)),0.0)) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value))/NULLIF(SUM(greatest(cos(radians(lat)),0.0)) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value)),0.0) area_weighted_mean,AVG(value) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value)) unweighted_mean,SUM(value) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value)) AS \"sum\",MIN(value) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value)) AS \"min\",MAX(value) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value)) AS \"max\",COUNT(value) FILTER(WHERE value IS NOT NULL AND NOT isnan(value) AND isfinite(value))::BIGINT cell_count,max(match_method) match_method,max(distance_m) distance_m FROM full_data GROUP BY feature_id,feature_name,variable,time_bucket,year,season ORDER BY feature_id,time_bucket"
    );
    let rows = connection
        .query_row(&format!("SELECT count(*) FROM ({final_sql}) q"), [], |r| {
            r.get::<_, u64>(0)
        })
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    let columns = describe_query(connection, &final_sql)?;
    connection
        .execute_batch(&format!("COPY ({final_sql}) TO {out_sql} (FORMAT PARQUET)"))
        .map_err(|e| SpatialError::Invalid(format!("polygon aggregation failed: {e}")))?;
    connection.execute_batch(&format!("DROP TABLE IF EXISTS {assigned}; DROP TABLE IF EXISTS {covered}; DROP TABLE IF EXISTS {cells}; DROP TABLE IF EXISTS {p0};")).map_err(|e|SpatialError::Query(e.to_string()))?;

    let parent = SnapshotParent {
        snapshot_id: source.snapshot_id.clone(),
        parquet_sha256: source.data.sha256.clone(),
        canonical_request_hash: source.canonical_request_hash.clone(),
    };
    let sidecar = SnapshotSidecarV1 {
        schema: omo_protocol::export::SNAPSHOT_SIDECAR_SCHEMA.into(),
        snapshot_id: String::new(),
        revision: 0,
        snapshot_kind: SnapshotKind::PolygonAggregate,
        canonical_request_hash: hash,
        created_at: now_utc_rfc3339(),
        data: SnapshotData {
            file: String::new(),
            format: "PARQUET".into(),
            sha256: String::new(),
            bytes: fs::metadata(&out)
                .map_err(|e| SpatialError::Invalid(e.to_string()))?
                .len(),
            rows,
            columns,
        },
        time_coverage: source.time_coverage.clone(),
        catalog: source.catalog.clone(),
        spatial_scope: None,
        sources: None,
        scan_metrics: Some(
            json!({"remote_requests":0,"remote_bytes":0,"elapsed_ms":now.elapsed().as_millis()}),
        ),
        lineage: SnapshotLineage {
            parent_snapshots: vec![parent],
            boundary: Some(
                json!({"sha256":staged.sha256,"path":staged.path,"repaired_features":repaired}),
            ),
            ..Default::default()
        },
        parameters: std::collections::BTreeMap::new(),
        diagnostics: repaired
            .iter()
            .map(|id| format!("repaired invalid polygon geometry for feature_id={id}"))
            .collect(),
        engine: None,
        attribution: source.attribution.clone(),
    };
    let snapshot = crate::snapshot::publish_snapshot_locked(conn, data_dir, &key, sidecar, &out)?;
    Ok(AggregateResult {
        snapshot,
        cache_hit: false,
    })
}

fn validate_boundary_crs(
    conn: &BootstrappedConn,
    source: &Path,
    staged: &Path,
) -> Result<(), SpatialError> {
    if source
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("geojson") || e.eq_ignore_ascii_case("json"))
    {
        return validate_geojson_crs(source);
    }
    let path = quote_sql_literal(&staged.to_string_lossy());
    let db = conn
        .connection()
        .map_err(|e| SpatialError::Invalid(e.to_string()))?;
    let metadata = db
        .query_row(
            &format!(
                "SELECT decode(value) FROM parquet_kv_metadata({path}) WHERE key='geo' LIMIT 1"
            ),
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| {
            SpatialError::Invalid(format!("cannot inspect GeoParquet CRS metadata: {e}"))
        })?;
    if let Some(metadata) = metadata {
        let value: serde_json::Value = serde_json::from_str(&metadata)
            .map_err(|e| SpatialError::Invalid(format!("malformed GeoParquet metadata: {e}")))?;
        let mut crs = Vec::new();
        collect_crs(&value, &mut crs);
        if crs.iter().any(|crs| !is_wgs84_crs(crs)) {
            return Err(SpatialError::Invalid(
                "GeoParquet CRS must be WGS 84".into(),
            ));
        }
    }
    Ok(())
}
fn collect_crs(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if key == "crs" && !value.is_null() {
                    out.push(value.to_string().to_ascii_lowercase());
                } else {
                    collect_crs(value, out);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_crs(value, out)
            }
        }
        _ => {}
    }
}
fn is_wgs84_crs(text: &str) -> bool {
    text.contains("4326")
        || text.contains("crs84")
        || text.contains("crs:84")
        || text.contains("wgs 84")
}

pub fn validate_geojson_crs(path: &Path) -> Result<(), SpatialError> {
    if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("geojson") || e.eq_ignore_ascii_case("json"))
    {
        let bytes = fs::read(path).map_err(|e| SpatialError::Invalid(e.to_string()))?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| SpatialError::Invalid(e.to_string()))?;
        if let Some(crs) = value.get("crs") {
            let text = crs.to_string().to_ascii_lowercase();
            if !is_wgs84_crs(&text) {
                return Err(SpatialError::Invalid("GeoJSON CRS must be WGS 84".into()));
            }
        }
    }
    Ok(())
}
fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
fn describe_query(
    conn: &duckdb::Connection,
    query: &str,
) -> Result<Vec<SnapshotColumn>, SpatialError> {
    let mut q = conn
        .prepare(&format!("DESCRIBE ({query})"))
        .map_err(|e| SpatialError::Query(e.to_string()))?;
    q.query_map([], |r| {
        Ok(SnapshotColumn {
            name: r.get(0)?,
            data_type: r.get(1)?,
        })
    })
    .map_err(|e| SpatialError::Query(e.to_string()))?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| SpatialError::Query(e.to_string()))
}

fn summary(s: SnapshotSidecarV1) -> MaterializedSnapshotSummary {
    MaterializedSnapshotSummary {
        snapshot_id: s.snapshot_id,
        revision: s.revision,
        snapshot_kind: s.snapshot_kind,
        canonical_request_hash: s.canonical_request_hash,
        created_at: s.created_at,
        rows: s.data.rows,
        bytes: s.data.bytes,
        parquet_sha256: s.data.sha256,
    }
}
