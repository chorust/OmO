//! Worker-local source registry and decoded block payload interfaces.
//!
//! The engine stores declarative source metadata and payloads handed to it by the worker. Network
//! access and credentials remain outside this crate.

pub mod arrow_export;
pub mod decoder;

use std::collections::HashMap;

use omo_protocol::{
    data_source::{
        DataSourceSpec, NumericBlockRef, SourceDescriptor, ValueDecoderSpec, validate_source_id,
    },
    map::{TileCoord, ValueProvenance},
};
use thiserror::Error;

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum SourceRegistryError {
    #[error("invalid source registration: {0}")]
    InvalidArgument(String),
    #[error("source `{0}` is not registered")]
    NotFound(String),
    #[error("source `{0}` does not accept worker tile payloads")]
    UnsupportedPayload(String),
}

/// A registered source and its worker-supplied numeric block payloads.
pub trait BlockSource: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;
    fn spec(&self) -> &DataSourceSpec;
    fn revision(&self) -> u64;

    /// Raw tile bytes are present only for WebTile sources fetched by the worker.
    fn tile_payload(&self, coord: TileCoord) -> Option<&[u8]>;

    /// Block metadata published by the worker for this source.
    fn blocks(&self) -> &[NumericBlockRef];
}

#[derive(Clone, Debug)]
struct RegisteredSource {
    spec: DataSourceSpec,
    descriptor: SourceDescriptor,
    revision: u64,
    tile_payloads: HashMap<TileCoord, Vec<u8>>,
    blocks: Vec<NumericBlockRef>,
    block_generation: Option<u64>,
}

impl BlockSource for RegisteredSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    fn spec(&self) -> &DataSourceSpec {
        &self.spec
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn tile_payload(&self, coord: TileCoord) -> Option<&[u8]> {
        self.tile_payloads.get(&coord).map(Vec::as_slice)
    }

    fn blocks(&self) -> &[NumericBlockRef] {
        &self.blocks
    }
}

/// Read one verified grid slice from a materialized archive snapshot.
///
/// `slice_selector` accepts a string or an object containing `valid_time`, `valid_time_utc`, or
/// `time_bucket`, depending on the snapshot's grid kind. Rows are returned as `(lon, lat, value)`.
pub fn read_snapshot_grid(
    conn: &crate::conn::BootstrappedConn,
    data_dir: &std::path::Path,
    snapshot_id: &str,
    variable: &str,
    slice_selector: &serde_json::Value,
    max_rows: u64,
) -> Result<Vec<(f64, f64, f32)>, String> {
    let connection = conn.connection().map_err(|error| error.to_string())?;
    read_snapshot_grid_with_connection(
        connection,
        data_dir,
        snapshot_id,
        variable,
        slice_selector,
        max_rows,
    )
}

fn read_snapshot_grid_with_connection(
    connection: &duckdb::Connection,
    data_dir: &std::path::Path,
    snapshot_id: &str,
    variable: &str,
    slice_selector: &serde_json::Value,
    max_rows: u64,
) -> Result<Vec<(f64, f64, f32)>, String> {
    use omo_protocol::snapshot::SnapshotKind;
    if max_rows == 0 {
        return Err("snapshot grid row limit must be greater than zero".into());
    }
    let _store_lock =
        crate::snapshot::SnapshotStoreLock::acquire(data_dir).map_err(|error| error.to_string())?;
    let sidecar = crate::snapshot::inspect_snapshot(data_dir, snapshot_id)
        .map_err(|error| error.to_string())?;
    let _request_lock =
        crate::snapshot::SnapshotRequestLock::acquire(data_dir, &sidecar.canonical_request_hash)
            .map_err(|error| error.to_string())?;
    if !matches!(
        sidecar.snapshot_kind,
        SnapshotKind::ArchiveGridHourly | SnapshotKind::ArchiveGridRollup
    ) {
        return Err("snapshot is not a gridded archive snapshot".into());
    }
    for required in ["lat", "lon", "variable", "value"] {
        if !sidecar
            .data
            .columns
            .iter()
            .any(|column| column.name == required)
        {
            return Err(format!(
                "snapshot grid is missing required column `{required}`"
            ));
        }
    }
    let data_path = crate::snapshot::parquet_path(data_dir, snapshot_id);
    if crate::snapshot::file_sha256(&data_path).map_err(|error| error.to_string())?
        != sidecar.data.sha256
    {
        return Err("snapshot grid data digest does not match its sidecar".into());
    }
    let (time_column, selector) = match sidecar.snapshot_kind {
        SnapshotKind::ArchiveGridHourly => (
            "valid_time",
            selector_value(slice_selector, &["valid_time", "valid_time_utc"])
                .ok_or_else(|| "hourly snapshot requires a valid_time selector".to_owned())?,
        ),
        SnapshotKind::ArchiveGridRollup => (
            "time_bucket",
            selector_value(slice_selector, &["time_bucket"])
                .ok_or_else(|| "rollup snapshot requires a time_bucket selector".to_owned())?,
        ),
        _ => unreachable!(),
    };
    if !sidecar
        .data
        .columns
        .iter()
        .any(|column| column.name == time_column)
    {
        return Err(format!(
            "snapshot grid is missing required column `{time_column}`"
        ));
    }
    let path = crate::series::quote_sql_literal(&data_path.to_string_lossy());
    let variable = crate::series::quote_sql_literal(variable);
    let selector = crate::series::quote_sql_literal(selector);
    let time_predicate = if time_column == "valid_time" {
        format!("{time_column} = CAST({selector} AS TIMESTAMP)")
    } else {
        format!("{time_column} = {selector}")
    };
    let sql = format!(
        "SELECT lon, lat, value FROM read_parquet({path}) WHERE variable = {variable} AND {time_predicate} ORDER BY lat DESC, lon LIMIT {}",
        max_rows.min(1_000_000)
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, f64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, f64>(2)? as f32,
            ))
        })
        .map_err(|error| error.to_string())?;
    rows.map(|row| row.map_err(|error| error.to_string()))
        .collect()
}

fn selector_value<'a>(selector: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    selector.as_str().or_else(|| {
        keys.iter()
            .find_map(|key| selector.get(*key).and_then(serde_json::Value::as_str))
    })
}

/// Registry keyed by worker-visible source IDs. Re-registering an ID updates its revision and
/// clears payloads from the previous specification.
#[derive(Clone, Debug, Default)]
pub struct SourceRegistry {
    sources: HashMap<String, RegisteredSource>,
}

impl SourceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    pub fn provenance_map(&self) -> std::collections::BTreeMap<String, ValueProvenance> {
        self.sources
            .iter()
            .map(|(id, source)| (id.clone(), source.descriptor.provenance))
            .collect()
    }

    pub fn register(
        &mut self,
        source_id: impl Into<String>,
        spec: DataSourceSpec,
    ) -> Result<SourceDescriptor, SourceRegistryError> {
        let source_id = source_id.into();
        validate_source_id(&source_id).map_err(SourceRegistryError::InvalidArgument)?;
        spec.validate()
            .map_err(SourceRegistryError::InvalidArgument)?;
        let source_hash = spec
            .source_hash()
            .map_err(SourceRegistryError::InvalidArgument)?;
        let decoder = decoder_for(&spec);
        let provenance = spec.provenance();
        let (min_zoom, max_zoom) = zoom_range(&spec);
        let supports_numeric_compute = provenance != ValueProvenance::DisplayOnly;
        let descriptor = SourceDescriptor {
            source_id: source_id.clone(),
            source_hash,
            provenance,
            decoder,
            min_zoom,
            max_zoom,
            supports_numeric_compute,
        };
        let revision = self
            .sources
            .get(&source_id)
            .map_or(1, |existing| existing.revision.saturating_add(1));
        self.sources.insert(
            source_id,
            RegisteredSource {
                spec,
                descriptor: descriptor.clone(),
                revision,
                tile_payloads: HashMap::new(),
                blocks: Vec::new(),
                block_generation: None,
            },
        );
        Ok(descriptor)
    }

    pub fn get(&self, source_id: &str) -> Result<&dyn BlockSource, SourceRegistryError> {
        self.sources
            .get(source_id)
            .map(|source| source as &dyn BlockSource)
            .ok_or_else(|| SourceRegistryError::NotFound(source_id.to_owned()))
    }

    /// Save bytes fetched by the worker for a registered WebTile source.
    pub fn store_tile_payload(
        &mut self,
        source_id: &str,
        coord: TileCoord,
        bytes: Vec<u8>,
    ) -> Result<(), SourceRegistryError> {
        let source = self
            .sources
            .get_mut(source_id)
            .ok_or_else(|| SourceRegistryError::NotFound(source_id.to_owned()))?;
        if !matches!(source.spec, DataSourceSpec::WebTile { .. }) {
            return Err(SourceRegistryError::UnsupportedPayload(
                source_id.to_owned(),
            ));
        }
        source.tile_payloads.insert(coord, bytes);
        Ok(())
    }

    /// Replace the visible immutable frame for an inference source.
    pub fn replace_frame(
        &mut self,
        source_id: &str,
        block: NumericBlockRef,
    ) -> Result<(), SourceRegistryError> {
        let source = self
            .sources
            .get_mut(source_id)
            .ok_or_else(|| SourceRegistryError::NotFound(source_id.to_owned()))?;
        if !matches!(source.spec, DataSourceSpec::InferenceTensor { .. }) {
            return Err(SourceRegistryError::UnsupportedPayload(
                source_id.to_owned(),
            ));
        }
        validate_numeric_block(source, &block)?;
        if source
            .block_generation
            .is_some_and(|generation| block.generation < generation)
        {
            return Err(SourceRegistryError::InvalidArgument(
                "block generation is older than the registered source payload".into(),
            ));
        }
        source.blocks.clear();
        source.block_generation = Some(block.generation);
        source.blocks.push(block);
        Ok(())
    }

    pub fn store_block(
        &mut self,
        source_id: &str,
        block: NumericBlockRef,
    ) -> Result<(), SourceRegistryError> {
        let source = self
            .sources
            .get_mut(source_id)
            .ok_or_else(|| SourceRegistryError::NotFound(source_id.to_owned()))?;
        validate_numeric_block(source, &block)?;
        if source
            .block_generation
            .is_some_and(|generation| block.generation < generation)
        {
            return Err(SourceRegistryError::InvalidArgument(
                "block generation is older than the registered source payload".into(),
            ));
        }
        if source
            .block_generation
            .is_some_and(|generation| block.generation > generation)
        {
            source.blocks.clear();
        }
        source.block_generation = Some(block.generation);
        if let Some(existing) = source
            .blocks
            .iter_mut()
            .find(|existing| existing.block_id == block.block_id)
        {
            *existing = block;
        } else {
            source.blocks.push(block);
        }
        Ok(())
    }
}

fn validate_numeric_block(
    source: &RegisteredSource,
    block: &NumericBlockRef,
) -> Result<(), SourceRegistryError> {
    if block.source_id != source.descriptor.source_id {
        return Err(SourceRegistryError::InvalidArgument(
            "block source_id does not match registered source".into(),
        ));
    }
    if block.provenance != source.descriptor.provenance {
        return Err(SourceRegistryError::InvalidArgument(
            "block provenance does not match registered source".into(),
        ));
    }
    if block.decoder != source.descriptor.decoder {
        return Err(SourceRegistryError::InvalidArgument(
            "block decoder does not match registered source".into(),
        ));
    }
    if block.block_id.trim().is_empty()
        || block.content_sha256.len() != 64
        || !block
            .content_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(SourceRegistryError::InvalidArgument(
            "block identity or content digest is invalid".into(),
        ));
    }
    let valid_format = if block.provenance == ValueProvenance::DisplayOnly
        || matches!(
            block.decoder,
            ValueDecoderSpec::LinearRgb { .. } | ValueDecoderSpec::PaletteLut { .. }
        ) {
        block.pixel_format == omo_protocol::data_source::BlockPixelFormat::Rgba8Unorm
    } else {
        matches!(
            block.pixel_format,
            omo_protocol::data_source::BlockPixelFormat::R32Float
                | omo_protocol::data_source::BlockPixelFormat::R16Float
        )
    };
    if !valid_format {
        return Err(SourceRegistryError::InvalidArgument(
            "numeric block must use a floating-point pixel format".into(),
        ));
    }
    let valid_transport = match &block.transport {
        omo_protocol::data_source::BlockTransport::ArenaSlice {
            arena_path,
            offset,
            byte_len,
        } => {
            !arena_path.trim().is_empty()
                && *byte_len > 0
                && offset.checked_add(*byte_len).is_some()
        }
        omo_protocol::data_source::BlockTransport::LocalHttp { path, byte_len } => {
            !path.trim().is_empty() && *byte_len > 0
        }
    };
    if !valid_transport {
        return Err(SourceRegistryError::InvalidArgument(
            "numeric block transport range is invalid".into(),
        ));
    }
    let valid = match &block.geometry {
        omo_protocol::data_source::GridGeometry::O1280Band { row_start, row_end } => {
            row_start < row_end && *row_end <= 1280
        }
        omo_protocol::data_source::GridGeometry::RegularLonLat {
            bbox,
            width,
            height,
            ..
        } => {
            let finite_bounds = bbox.lat_min.is_finite()
                && bbox.lat_max.is_finite()
                && bbox.lat_min >= -90.0
                && bbox.lat_max <= 90.0
                && bbox.lat_min < bbox.lat_max
                && !bbox.lon_spans.is_empty()
                && bbox.lon_spans.iter().all(|span| {
                    span[0].is_finite()
                        && span[1].is_finite()
                        && span[0] >= -180.0
                        && span[1] <= 180.0
                        && span[0] < span[1]
                });
            finite_bounds && *width > 0 && *height > 0
        }
        omo_protocol::data_source::GridGeometry::WebMercatorTile {
            coord,
            width,
            height,
        } => coord.is_valid() && *width > 0 && *height > 0,
    };
    if !valid {
        return Err(SourceRegistryError::InvalidArgument(
            "block geometry is outside supported coordinate ranges".into(),
        ));
    }
    Ok(())
}

fn decoder_for(spec: &DataSourceSpec) -> ValueDecoderSpec {
    match spec {
        DataSourceSpec::WebTile { decoder, .. } | DataSourceSpec::LocalPmtiles { decoder, .. } => {
            decoder.clone()
        }
        _ => ValueDecoderSpec::IdentityFloat {
            dtype: omo_protocol::data_source::ScalarDtype::F32,
            scale: 1.0,
            offset: 0.0,
            no_data: None,
        },
    }
}

fn zoom_range(spec: &DataSourceSpec) -> (u8, u8) {
    match spec {
        DataSourceSpec::WebTile {
            min_zoom, max_zoom, ..
        } => (*min_zoom, *max_zoom),
        DataSourceSpec::LocalPmtiles { .. } => (0, 22),
        _ => (0, 22),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::{data_source::ScalarDtype, map::MapRunSelector};

    fn om_field() -> DataSourceSpec {
        DataSourceSpec::OmField {
            entry_id: "entry".into(),
            variable: "t2m".into(),
            run: MapRunSelector::LatestComplete,
            valid_time_utc: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn native_zarr() -> DataSourceSpec {
        DataSourceSpec::ZarrChunk {
            store_url: omo_protocol::zarr::ZARR_STATISTICS_ROOT.into(),
            variable: "temperature_2m_mean".into(),
            selector: serde_json::to_value(omo_protocol::data_source::ZarrStatisticsSelector {
                kind: "wn3_statistics".into(),
                group: omo_protocol::zarr::ZarrGroup::Res0p1,
                reference_time_utc: "2026-01-01T00:00:00Z".into(),
                lead_h: 1,
                run_ref: omo_protocol::zarr::RunRef("run-1".into()),
            })
            .unwrap(),
        }
    }

    fn numeric_block(source_id: &str, generation: u64) -> NumericBlockRef {
        NumericBlockRef {
            block_id: format!("block-{generation}"),
            source_id: source_id.into(),
            generation,
            provenance: ValueProvenance::NativeNumeric,
            geometry: omo_protocol::data_source::GridGeometry::RegularLonLat {
                bbox: omo_protocol::map::MapBbox {
                    lat_min: 30.0,
                    lat_max: 40.0,
                    lon_spans: vec![[100.0, 110.0]],
                },
                width: 2,
                height: 2,
                lat_ascending: false,
            },
            pixel_format: omo_protocol::data_source::BlockPixelFormat::R32Float,
            decoder: ValueDecoderSpec::IdentityFloat {
                dtype: ScalarDtype::F32,
                scale: 1.0,
                offset: 0.0,
                no_data: None,
            },
            transport: omo_protocol::data_source::BlockTransport::ArenaSlice {
                arena_path: "arena".into(),
                offset: 0,
                byte_len: 16,
            },
            content_sha256: "a".repeat(64),
            source_object: None,
            snapshot_id: None,
        }
    }

    #[test]
    fn registers_and_dispatches_native_zarr_numeric_blocks() {
        let mut registry = SourceRegistry::new();
        let descriptor = registry.register("zarr", native_zarr()).unwrap();
        assert_eq!(descriptor.provenance, ValueProvenance::NativeNumeric);
        registry
            .store_block("zarr", numeric_block("zarr", 7))
            .unwrap();
        let source = registry.get("zarr").unwrap();
        assert_eq!(source.blocks().len(), 1);
        assert_eq!(source.blocks()[0].generation, 7);
    }

    #[test]
    fn rejects_stale_or_invalid_native_zarr_blocks_and_clears_on_reregister() {
        let mut registry = SourceRegistry::new();
        registry.register("zarr", native_zarr()).unwrap();
        registry
            .store_block("zarr", numeric_block("zarr", 7))
            .unwrap();
        assert!(
            registry
                .store_block("zarr", numeric_block("zarr", 6))
                .is_err()
        );

        let mut invalid = numeric_block("zarr", 8);
        invalid.provenance = ValueProvenance::DisplayOnly;
        assert!(registry.store_block("zarr", invalid).is_err());

        registry.register("zarr", native_zarr()).unwrap();
        assert!(registry.get("zarr").unwrap().blocks().is_empty());
    }

    #[test]
    fn rejects_out_of_range_native_zarr_block_geometry() {
        let mut registry = SourceRegistry::new();
        registry.register("zarr", native_zarr()).unwrap();
        let mut block = numeric_block("zarr", 1);
        if let omo_protocol::data_source::GridGeometry::RegularLonLat { bbox, .. } =
            &mut block.geometry
        {
            bbox.lat_min = -91.0;
        }
        assert!(registry.store_block("zarr", block).is_err());
    }

    fn web_tile() -> DataSourceSpec {
        DataSourceSpec::WebTile {
            url_template: "https://tiles.example/{z}/{x}/{y}.png".into(),
            scheme: omo_protocol::data_source::TileScheme::Xyz,
            auth_profile: Some("private_profile".into()),
            min_zoom: 1,
            max_zoom: 9,
            decoder: ValueDecoderSpec::IdentityFloat {
                dtype: ScalarDtype::F32,
                scale: 1.0,
                offset: 0.0,
                no_data: None,
            },
        }
    }

    #[test]
    fn reads_a_verified_snapshot_grid_slice_from_parquet() {
        use omo_protocol::snapshot::{
            SnapshotColumn, SnapshotData, SnapshotKind, SnapshotLineage, SnapshotSidecarV1,
        };
        let dir = tempfile::tempdir().unwrap();
        let snapshots = dir.path().join("snapshots");
        std::fs::create_dir_all(&snapshots).unwrap();
        let snapshot_id = "snap-grid-test";
        let data_path = crate::snapshot::parquet_path(dir.path(), snapshot_id);
        let connection = duckdb::Connection::open_in_memory().unwrap();
        let parquet_literal = crate::series::quote_sql_literal(&data_path.to_string_lossy());
        connection
            .execute_batch(&format!(
                "COPY (SELECT 't2m'::VARCHAR AS variable, 40.0::DOUBLE AS lat, 100.0::DOUBLE AS lon, TIMESTAMP '2026-01-01 00:00:00' AS valid_time, 1.5::DOUBLE AS value UNION ALL SELECT 't2m', 39.0, 100.0, TIMESTAMP '2026-01-01 00:00:00', 2.5) TO {parquet_literal} (FORMAT PARQUET)"
            ))
            .unwrap();
        let metadata = std::fs::metadata(&data_path).unwrap();
        let sidecar = SnapshotSidecarV1 {
            schema: omo_protocol::export::SNAPSHOT_SIDECAR_SCHEMA.into(),
            snapshot_id: snapshot_id.into(),
            revision: 1,
            snapshot_kind: SnapshotKind::ArchiveGridHourly,
            canonical_request_hash: "a".repeat(64),
            created_at: "2026-01-01T00:00:00Z".into(),
            data: SnapshotData {
                file: format!("{snapshot_id}.parquet"),
                format: "PARQUET".into(),
                sha256: crate::snapshot::file_sha256(&data_path).unwrap(),
                bytes: metadata.len(),
                rows: 2,
                columns: [
                    ("variable", "VARCHAR"),
                    ("lat", "DOUBLE"),
                    ("lon", "DOUBLE"),
                    ("valid_time", "TIMESTAMP"),
                    ("value", "DOUBLE"),
                ]
                .into_iter()
                .map(|(name, data_type)| SnapshotColumn {
                    name: name.into(),
                    data_type: data_type.into(),
                })
                .collect(),
            },
            time_coverage: None,
            catalog: None,
            spatial_scope: None,
            sources: None,
            scan_metrics: None,
            lineage: SnapshotLineage::default(),
            parameters: Default::default(),
            diagnostics: Vec::new(),
            engine: None,
            attribution: Vec::new(),
        };
        std::fs::write(
            crate::snapshot::snapshot_sidecar_path(dir.path(), snapshot_id),
            serde_json::to_vec(&sidecar).unwrap(),
        )
        .unwrap();
        let rows = read_snapshot_grid_with_connection(
            &connection,
            dir.path(),
            snapshot_id,
            "t2m",
            &serde_json::json!({"valid_time": "2026-01-01T00:00:00Z"}),
            100,
        )
        .unwrap();
        assert_eq!(rows, [(100.0, 40.0, 1.5), (100.0, 39.0, 2.5)]);
    }

    #[test]
    fn registers_sources_and_worker_supplied_web_tile_payloads() {
        let mut registry = SourceRegistry::new();
        let descriptor = registry.register("weather", web_tile()).unwrap();
        assert_eq!(descriptor.source_id, "weather");
        assert_eq!(descriptor.provenance, ValueProvenance::NativeNumeric);
        registry
            .store_tile_payload("weather", TileCoord { z: 1, x: 0, y: 0 }, vec![1, 2, 3])
            .unwrap();
        assert_eq!(
            registry
                .get("weather")
                .unwrap()
                .tile_payload(TileCoord { z: 1, x: 0, y: 0 }),
            Some([1, 2, 3].as_slice())
        );
    }

    #[test]
    fn re_registration_bumps_revision_and_clears_old_payloads() {
        let mut registry = SourceRegistry::new();
        registry.register("field", om_field()).unwrap();
        let rev1 = registry.get("field").unwrap().revision();
        let spec = web_tile();
        registry.register("field", spec).unwrap();
        let source = registry.get("field").unwrap();
        assert_eq!(source.revision(), rev1 + 1);
        assert!(
            source
                .tile_payload(TileCoord { z: 1, x: 0, y: 0 })
                .is_none()
        );
    }

    #[test]
    fn rejects_invalid_ids_and_does_not_echo_auth_secret_material() {
        let mut registry = SourceRegistry::new();
        assert!(registry.register("bad id", om_field()).is_err());
        let mut spec = web_tile();
        if let DataSourceSpec::WebTile { url_template, .. } = &mut spec {
            *url_template = "https://tiles.example/{z}/{x}/{y}.png?token=secret".into();
        }
        let error = registry.register("safe", spec).unwrap_err();
        assert!(!error.to_string().contains("secret"));
        assert!(!error.to_string().contains("private_profile"));
    }

    #[test]
    fn unsupported_payload_kind_is_rejected() {
        let mut registry = SourceRegistry::new();
        registry.register("field", om_field()).unwrap();
        let err = registry
            .store_tile_payload("field", TileCoord { z: 1, x: 0, y: 0 }, vec![])
            .unwrap_err();
        assert!(matches!(err, SourceRegistryError::UnsupportedPayload(_)));
    }
}
