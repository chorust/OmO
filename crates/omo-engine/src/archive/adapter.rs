//! Isolated Duckomo v0.4.0 archive SQL routing. URIs originate only from catalog plans.

use std::path::Path;

use omo_protocol::{
    archive::{AdapterRoute, ArchiveSpatialScope, PlannedObjectSegment},
    series::CatalogEntry,
    utc::parse_utc_rfc3339,
};
use thiserror::Error;

use crate::{
    catalog::open_meteo_https,
    conn::BootstrappedConn,
    series::{Station, normalize_longitude, quote_sql_literal, read_canonical_stations},
};

const STATION_BUFFER_DEGREES: f64 = 0.0001;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AdapterError {
    #[error("archive entry has no archive layout")]
    MissingLayout,
    #[error("unsupported archive route for this request")]
    UnsupportedRoute,
    #[error("invalid catalog dimension or object URL")]
    InvalidCatalogValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticArchiveMeta {
    pub data_end_time: String,
    pub content_bytes: usize,
}

/// Fetch only the catalog-declared small metadata object; never probes an OM payload.
pub fn probe_static_meta(
    conn: &BootstrappedConn,
    entry: &CatalogEntry,
) -> Result<StaticArchiveMeta, AdapterError> {
    let layout = entry
        .archive_layout
        .as_ref()
        .ok_or(AdapterError::MissingLayout)?;
    let uri = format!("{}{}", entry.layout.base, layout.static_meta_path);
    let url = quote_sql_literal(&open_meteo_https(&uri));
    let connection = conn
        .connection()
        .map_err(|_| AdapterError::InvalidCatalogValue)?;
    let content = connection
        .query_row(
            &format!("SELECT content FROM read_text({url}) LIMIT 1"),
            [],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| AdapterError::InvalidCatalogValue)?;
    if content.len() > 65_536 {
        return Err(AdapterError::InvalidCatalogValue);
    }
    let metadata: serde_json::Value =
        serde_json::from_str(&content).map_err(|_| AdapterError::InvalidCatalogValue)?;
    let data_end_time = metadata
        .get("data_end_time")
        .and_then(serde_json::Value::as_str)
        .ok_or(AdapterError::InvalidCatalogValue)?
        .to_owned();
    if parse_utc_rfc3339(&data_end_time).is_none() {
        return Err(AdapterError::InvalidCatalogValue);
    }
    Ok(StaticArchiveMeta {
        data_end_time,
        content_bytes: content.len(),
    })
}

pub trait ArchiveSqlAdapter {
    fn select_sql(
        &self,
        entry: &CatalogEntry,
        segment: &PlannedObjectSegment,
        scope: &ArchiveSpatialScope,
    ) -> Result<String, AdapterError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DuckomoV04Adapter;

impl ArchiveSqlAdapter for DuckomoV04Adapter {
    fn select_sql(
        &self,
        entry: &CatalogEntry,
        segment: &PlannedObjectSegment,
        scope: &ArchiveSpatialScope,
    ) -> Result<String, AdapterError> {
        let layout = entry
            .archive_layout
            .as_ref()
            .ok_or(AdapterError::MissingLayout)?;
        if !segment.object_url.starts_with(&entry.layout.base)
            || layout
                .dimensions
                .iter()
                .any(|d| !matches!(d.as_str(), "lat" | "lon" | "time"))
        {
            return Err(AdapterError::InvalidCatalogValue);
        }
        let object_uri = if segment.adapter_route == AdapterRoute::ReadOmSeries {
            format!("{}{}/", entry.layout.base, segment.variable_name)
        } else {
            segment.object_url.clone()
        };
        let url = quote_sql_literal(&open_meteo_https(&object_uri));
        let domain = quote_sql_literal(&entry.product.open_meteo_domain);
        let dimensions = layout
            .dimensions
            .iter()
            .map(|d| format!("'{}'", d))
            .collect::<Vec<_>>()
            .join(", ");
        let dimensions = format!("map(['/'], [[{dimensions}]])");
        let start = quote_sql_literal(&segment.clamped_start_utc);
        let end = quote_sql_literal(&segment.clamped_end_utc);
        let time_filter = format!("valid_time BETWEEN TIMESTAMP {start} AND TIMESTAMP {end}");
        let spatial_filter = match scope {
            ArchiveSpatialScope::RegionalBbox {
                lat_min,
                lat_max,
                lon_min,
                lon_max,
            } => {
                if !lat_min.is_finite()
                    || !lat_max.is_finite()
                    || !lon_min.is_finite()
                    || !lon_max.is_finite()
                {
                    return Err(AdapterError::InvalidCatalogValue);
                }
                if (lon_max - lon_min).abs() >= 360.0 {
                    format!("lat BETWEEN {lat_min} AND {lat_max}")
                } else {
                    let normalize = |lon: f64| (lon + 180.0).rem_euclid(360.0) - 180.0;
                    let west = normalize(*lon_min);
                    let east = normalize(*lon_max);
                    let longitude = if west <= east {
                        format!("lon BETWEEN {west} AND {east}")
                    } else {
                        format!("(lon >= {west} OR lon <= {east})")
                    };
                    format!("lat BETWEEN {lat_min} AND {lat_max} AND {longitude}")
                }
            }
            ArchiveSpatialScope::Stations { .. } => "TRUE".to_owned(),
        };
        match (segment.adapter_route, scope) {
            (AdapterRoute::ReadOm, ArchiveSpatialScope::RegionalBbox { .. }) => Ok(format!(
                "SELECT * FROM read_om({url}, domain := {domain}, dimensions := {dimensions}, axes := {{'time': {{'axis': 'time', 'start': TIMESTAMP {}, 'step': INTERVAL '{} seconds'}}}}) WHERE {time_filter} AND {spatial_filter}",
                quote_sql_literal(
                    &segment.object_origin_utc[..19]
                        .replace('T', " ")
                        .replace('Z', "")
                ),
                layout.temporal_resolution_seconds
            )),
            (
                AdapterRoute::ReadOmRegions,
                ArchiveSpatialScope::Stations {
                    stations_ref,
                    max_distance_m,
                    ..
                },
            ) => {
                if !stations_ref.starts_with('/') {
                    return Err(AdapterError::InvalidCatalogValue);
                }
                let regions = archive_regions_sql(Path::new(stations_ref))?;
                Ok(format!(
                    "SELECT region_id AS station_id, valid_time, value, sampling.source_lat AS grid_lat, sampling.source_lon AS grid_lon, sampling.distance_m AS distance_m, om_source.object_version::VARCHAR AS object_version FROM read_om_regions({url}, regions := [{regions}], region_crs := 'grid_lonlat', method := 'nearest', domain := {domain}, dimensions := {dimensions}, axes := {{'time': {{'axis': 'time', 'start': TIMESTAMP {}, 'step': INTERVAL '{} seconds'}}}}, include_source := true) WHERE valid_time BETWEEN TIMESTAMP {start} AND TIMESTAMP {end} AND sampling.distance_m <= {max_distance_m}",
                    quote_sql_literal(
                        &segment.object_origin_utc[..19]
                            .replace('T', " ")
                            .replace('Z', "")
                    ),
                    layout.temporal_resolution_seconds
                ))
            }
            (AdapterRoute::ReadOmSeries, ArchiveSpatialScope::RegionalBbox { .. }) => Ok(format!(
                "SELECT * FROM read_om_series({}, domain := {domain}, dimensions := {dimensions}, chunk_time_length := {}, time_step := INTERVAL '{} seconds', start := TIMESTAMP {start}, \"end\" := TIMESTAMP {end}, strict := true, include_source := true) WHERE {time_filter} AND {spatial_filter}",
                url, layout.chunk_time_length, layout.temporal_resolution_seconds
            )),
            _ => Err(AdapterError::UnsupportedRoute),
        }
    }
}

fn archive_regions_sql(path: &Path) -> Result<String, AdapterError> {
    let stations = read_canonical_stations(path).map_err(|_| AdapterError::InvalidCatalogValue)?;
    if stations.is_empty() {
        return Err(AdapterError::InvalidCatalogValue);
    }
    Ok(stations
        .iter()
        .map(station_region_wkb_sql)
        .collect::<Vec<_>>()
        .join(", "))
}

fn station_region_wkb_sql(station: &Station) -> String {
    let normalized_longitude = normalize_longitude(station.longitude);
    let min_lon = normalized_longitude - STATION_BUFFER_DEGREES;
    let max_lon = normalized_longitude + STATION_BUFFER_DEGREES;
    let min_lat = station.latitude - STATION_BUFFER_DEGREES;
    let max_lat = station.latitude + STATION_BUFFER_DEGREES;
    let mut wkb = Vec::with_capacity(93);
    wkb.extend_from_slice(&[1, 3, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]);
    for (lon, lat) in [
        (min_lon, min_lat),
        (max_lon, min_lat),
        (max_lon, max_lat),
        (min_lon, max_lat),
        (min_lon, min_lat),
    ] {
        wkb.extend_from_slice(&lon.to_le_bytes());
        wkb.extend_from_slice(&lat.to_le_bytes());
    }
    format!(
        "{{'id':{},'wkb':from_hex('{}')}}",
        quote_sql_literal(&station.station_id),
        hex::encode(wkb)
    )
}
