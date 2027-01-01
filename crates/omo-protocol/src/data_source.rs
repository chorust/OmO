//! Unified numeric and visual data-source wire types (feature 009).
//!
//! Source specifications are serialized deterministically for hashing. Runtime credentials are
//! represented only by an `auth_profile` name; URL credentials and common secret query parameters
//! are rejected during validation.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    map::{MapBbox, MapRunSelector, TileCoord, ValueProvenance},
    result_ref::ResultRef,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScalarDtype {
    F32,
    F16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorMetric {
    CieLab,
    RgbEuclidean,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaletteStop {
    pub rgb: [u8; 3],
    pub value: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValueDecoderSpec {
    IdentityFloat {
        dtype: ScalarDtype,
        #[serde(default = "default_scale")]
        scale: f32,
        #[serde(default)]
        offset: f32,
        #[serde(default)]
        no_data: Option<f32>,
    },
    LinearRgb {
        weights: [f32; 3],
        offset: f32,
        #[serde(default)]
        no_data_rgb: Option<[u8; 3]>,
    },
    PaletteLut {
        stops: Vec<PaletteStop>,
        metric: ColorMetric,
        max_dist: f32,
        reject_isolated_px: bool,
    },
    DisplayOnly,
}

const fn default_scale() -> f32 {
    1.0
}

impl ValueDecoderSpec {
    /// Check the numerical constraints required by CPU and WGSL decoder implementations.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::IdentityFloat { scale, offset, .. } => {
                if !scale.is_finite() || *scale == 0.0 {
                    return Err("IdentityFloat scale must be finite and non-zero".into());
                }
                if !offset.is_finite() {
                    return Err("IdentityFloat offset must be finite".into());
                }
            }
            Self::LinearRgb {
                weights, offset, ..
            } => {
                if weights.iter().any(|weight| !weight.is_finite()) {
                    return Err("LinearRgb weights must all be finite".into());
                }
                if !offset.is_finite() {
                    return Err("LinearRgb offset must be finite".into());
                }
            }
            Self::PaletteLut {
                stops, max_dist, ..
            } => {
                if stops.len() < 2 {
                    return Err("PaletteLut needs at least two stops".into());
                }
                if stops.iter().any(|stop| !stop.value.is_finite()) {
                    return Err("PaletteLut stop values must all be finite".into());
                }
                if stops.windows(2).any(|pair| pair[0].value >= pair[1].value) {
                    return Err("PaletteLut stop values must be strictly increasing".into());
                }
                if !max_dist.is_finite() || *max_dist <= 0.0 {
                    return Err("PaletteLut max_dist must be finite and greater than zero".into());
                }
            }
            Self::DisplayOnly => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DecodeStats {
    pub total_px: u64,
    pub valid_px: u64,
    pub rejected_dist_px: u64,
    pub rejected_isolated_px: u64,
    pub alpha_zero_px: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileScheme {
    Xyz,
    Tms,
    Wmts,
}

/// Fixed selector for one native WeatherNext Zarr array and forecast lead.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZarrStatisticsSelector {
    pub kind: String,
    pub group: crate::zarr::ZarrGroup,
    pub reference_time_utc: String,
    pub lead_h: u32,
    pub run_ref: crate::zarr::RunRef,
}

impl ZarrStatisticsSelector {
    pub fn validate(&self, array_name: &str) -> Result<(), String> {
        if self.kind != "wn3_statistics" {
            return Err("native Zarr selector kind must be `wn3_statistics`".into());
        }
        if self.run_ref.0.trim().is_empty() {
            return Err("native Zarr selector run_ref must not be empty".into());
        }
        let timestamp =
            crate::utc::parse_utc_rfc3339(&self.reference_time_utc).filter(|timestamp| {
                self.reference_time_utc.ends_with('Z')
                    && crate::utc::format_utc_rfc3339(timestamp.to_owned())
                        == self.reference_time_utc
            });
        if timestamp.is_none() {
            return Err("native Zarr selector reference_time_utc must be canonical UTC".into());
        }
        if array_name.trim() != array_name
            || array_name.contains('/')
            || array_name.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err("native Zarr array name must be a non-empty root array name".into());
        }
        let statistic = [
            ("_mean", crate::zarr::ZarrStatistic::Mean),
            ("_p10", crate::zarr::ZarrStatistic::P10),
            ("_p25", crate::zarr::ZarrStatistic::P25),
            ("_p50", crate::zarr::ZarrStatistic::P50),
            ("_p75", crate::zarr::ZarrStatistic::P75),
            ("_p90", crate::zarr::ZarrStatistic::P90),
        ]
        .iter()
        .find_map(|(suffix, statistic)| {
            array_name
                .strip_suffix(suffix)
                .filter(|variable| !variable.is_empty())
                .map(|_| *statistic)
        })
        .ok_or_else(|| "native Zarr array name must end in a supported statistic".to_owned())?;
        crate::zarr::ZarrSelection {
            group: self.group,
            metrics: vec![crate::zarr::ZarrMetric {
                group: self.group,
                array_name: array_name.to_owned(),
                variable: array_name
                    .rsplit_once('_')
                    .map(|(variable, _)| variable)
                    .unwrap_or_default()
                    .to_owned(),
                statistic,
            }],
            window: crate::zarr::ZarrLeadWindow {
                start_h: self.lead_h,
                end_h: self.lead_h,
            },
        }
        .validate(self.lead_h)
        .map_err(|error| format!("invalid native Zarr selector: {error}"))
    }
}

fn contains_authentication_field(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase();
            key.contains("auth")
                || key.contains("token")
                || key.contains("credential")
                || contains_authentication_field(value)
        }),
        Value::Array(values) => values.iter().any(contains_authentication_field),
        _ => false,
    }
}

fn validate_icechunk_zarr_chunk(store_url: &str, selector: &Value) -> Result<(), String> {
    let object = selector
        .as_object()
        .ok_or_else(|| "Icechunk ZarrChunk selector must be a JSON object".to_owned())?;
    if contains_authentication_field(selector) {
        return Err("ZarrChunk selectors must not contain authentication fields".into());
    }
    if store_url.starts_with("https://") {
        return crate::series::validate_anonymous_https_url(store_url, "ZarrChunk store_url");
    }
    if store_url.contains("://")
        || store_url
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(
            "ZarrChunk store_url must be an HTTPS Icechunk repository or STAC collection id".into(),
        );
    }
    let catalog_url = object
        .get("catalog_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "STAC ZarrChunk selector requires catalog_url".to_owned())?;
    crate::series::validate_anonymous_https_url(catalog_url, "ZarrChunk selector.catalog_url")?;
    let collection_id = object
        .get("collection_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "STAC ZarrChunk selector requires collection_id".to_owned())?;
    if collection_id != store_url
        || collection_id.trim().is_empty()
        || collection_id.contains("://")
        || collection_id
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err("selector.collection_id must match the non-empty safe store_url id".into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DataSourceSpec {
    OmField {
        entry_id: String,
        variable: String,
        run: MapRunSelector,
        valid_time_utc: String,
    },
    SnapshotGrid {
        snapshot_id: String,
        variable: String,
        slice_selector: Value,
    },
    ZarrChunk {
        store_url: String,
        variable: String,
        selector: Value,
    },
    InferenceTensor {
        model_id: String,
        run_id: String,
        output_name: String,
    },
    WebTile {
        url_template: String,
        scheme: TileScheme,
        auth_profile: Option<String>,
        min_zoom: u8,
        max_zoom: u8,
        decoder: ValueDecoderSpec,
    },
    LocalPmtiles {
        path: String,
        decoder: ValueDecoderSpec,
    },
}

impl DataSourceSpec {
    /// Numeric trust level derived from the source's storage or decoder format.
    pub fn provenance(&self) -> ValueProvenance {
        match self {
            Self::OmField { .. }
            | Self::SnapshotGrid { .. }
            | Self::ZarrChunk { .. }
            | Self::InferenceTensor { .. } => ValueProvenance::NativeNumeric,
            Self::WebTile { decoder, .. } | Self::LocalPmtiles { decoder, .. } => {
                decoder.provenance()
            }
        }
    }

    /// Validate source fields that can be checked without accessing worker-local resources.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::OmField {
                entry_id,
                variable,
                valid_time_utc,
                ..
            } => {
                require_nonempty(entry_id, "OmField entry_id")?;
                require_nonempty(variable, "OmField variable")?;
                require_nonempty(valid_time_utc, "OmField valid_time_utc")?;
            }
            Self::SnapshotGrid {
                snapshot_id,
                variable,
                ..
            } => {
                require_nonempty(snapshot_id, "SnapshotGrid snapshot_id")?;
                require_nonempty(variable, "SnapshotGrid variable")?;
            }
            Self::ZarrChunk {
                store_url,
                variable,
                selector,
            } => {
                require_nonempty(store_url, "ZarrChunk store_url")?;
                require_nonempty(variable, "ZarrChunk variable")?;
                if store_url == crate::zarr::ZARR_STATISTICS_ROOT {
                    let native: ZarrStatisticsSelector = serde_json::from_value(selector.clone())
                        .map_err(|_| {
                        "fixed WeatherNext Zarr source requires a valid wn3_statistics selector"
                            .to_owned()
                    })?;
                    native.validate(variable)?;
                } else {
                    validate_icechunk_zarr_chunk(store_url, selector)?;
                }
            }
            Self::InferenceTensor {
                model_id,
                run_id,
                output_name,
            } => {
                require_nonempty(model_id, "InferenceTensor model_id")?;
                require_nonempty(run_id, "InferenceTensor run_id")?;
                require_nonempty(output_name, "InferenceTensor output_name")?;
            }
            Self::WebTile {
                url_template,
                auth_profile,
                min_zoom,
                max_zoom,
                decoder,
                ..
            } => {
                validate_tile_url_template(url_template)?;
                if min_zoom > max_zoom {
                    return Err("WebTile min_zoom must not exceed max_zoom".into());
                }
                if let Some(profile) = auth_profile {
                    require_nonempty(profile, "WebTile auth_profile")?;
                }
                decoder.validate()?;
            }
            Self::LocalPmtiles { path, decoder } => {
                require_nonempty(path, "LocalPmtiles path")?;
                decoder.validate()?;
            }
        }
        Ok(())
    }

    /// Canonical JSON bytes with recursively sorted object keys and normalized negative zero.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut value = serde_json::to_value(self)
            .map_err(|error| format!("cannot serialize data source specification: {error}"))?;
        canonicalize_json(&mut value);
        serde_json::to_vec(&value)
            .map_err(|error| format!("cannot serialize canonical data source: {error}"))
    }

    /// Lowercase SHA-256 of the canonical serialized source specification.
    pub fn source_hash(&self) -> Result<String, String> {
        Ok(format!("{:x}", Sha256::digest(self.canonical_bytes()?)))
    }
}

impl ValueDecoderSpec {
    /// Provenance implied by the decoder's mathematical input representation.
    pub fn provenance(&self) -> ValueProvenance {
        match self {
            Self::IdentityFloat { .. } => ValueProvenance::NativeNumeric,
            Self::LinearRgb { .. } => ValueProvenance::EncodedNumeric,
            Self::PaletteLut { .. } => ValueProvenance::PaletteDecoded,
            Self::DisplayOnly => ValueProvenance::DisplayOnly,
        }
    }
}

/// Validate a worker-visible source identifier (`[A-Za-z0-9_-]{1,64}`).
pub fn validate_source_id(source_id: &str) -> Result<(), String> {
    if (1..=64).contains(&source_id.len())
        && source_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        Ok(())
    } else {
        Err("source_id must match [A-Za-z0-9_-]{1,64}".into())
    }
}

fn require_nonempty(value: &str, field: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("{field} must not be empty"))
    } else {
        Ok(())
    }
}

fn validate_tile_url_template(template: &str) -> Result<(), String> {
    if ["{z}", "{x}", "{y}"]
        .iter()
        .any(|placeholder| !template.contains(placeholder))
    {
        return Err("WebTile url_template must contain {z}, {x}, and {y}".into());
    }
    if template
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(
            "WebTile url_template must not contain whitespace or control characters".into(),
        );
    }
    let (scheme, remainder) = template
        .split_once("://")
        .ok_or_else(|| "WebTile url_template must use http:// or https://".to_owned())?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("WebTile url_template must use http:// or https://".into());
    }
    let authority = remainder.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(
            "WebTile url_template must have a host and must not include credentials".into(),
        );
    }
    if has_secret_query_parameter(template) {
        return Err(
            "WebTile url_template must not contain plaintext credentials in its query".into(),
        );
    }
    Ok(())
}

pub(crate) fn has_secret_query_parameter(template: &str) -> bool {
    let Some((_, query_and_fragment)) = template.split_once('?') else {
        return false;
    };
    let query = query_and_fragment.split('#').next().unwrap_or_default();
    query.split('&').any(|part| {
        let key = part
            .split('=')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            key.as_str(),
            "token"
                | "access_token"
                | "auth"
                | "authorization"
                | "key"
                | "access_key"
                | "api_key"
                | "apikey"
                | "client_secret"
                | "secret"
        )
    })
}

fn canonicalize_json(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if number
                .as_f64()
                .is_some_and(|float| float == 0.0 && float.is_sign_negative())
            {
                *number = serde_json::Number::from_f64(0.0).expect("zero is a finite JSON number");
            }
        }
        Value::Array(values) => {
            for value in values {
                canonicalize_json(value);
            }
        }
        Value::Object(object) => {
            let mut entries: Vec<_> = std::mem::take(object).into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            for (_, value) in &mut entries {
                canonicalize_json(value);
            }
            for (key, value) in entries {
                object.insert(key, value);
            }
        }
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceDescriptor {
    pub source_id: String,
    pub source_hash: String,
    pub provenance: ValueProvenance,
    pub decoder: ValueDecoderSpec,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub supports_numeric_compute: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GridGeometry {
    O1280Band {
        row_start: u16,
        row_end: u16,
    },
    RegularLonLat {
        bbox: MapBbox,
        width: u32,
        height: u32,
        lat_ascending: bool,
    },
    WebMercatorTile {
        coord: TileCoord,
        width: u32,
        height: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockPixelFormat {
    R32Float,
    R16Float,
    Rgba8Unorm,
    PngEncoded,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockTransport {
    ArenaSlice {
        arena_path: String,
        offset: u64,
        byte_len: u64,
    },
    LocalHttp {
        path: String,
        byte_len: u64,
    },
}

/// Transport requested by a `block_acquire` call. A returned block carries its concrete location
/// in `BlockTransport`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockTransportKind {
    ArenaSlice,
    LocalHttp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NumericBlockRef {
    pub block_id: String,
    pub source_id: String,
    pub generation: u64,
    pub provenance: ValueProvenance,
    pub geometry: GridGeometry,
    pub pixel_format: BlockPixelFormat,
    pub decoder: ValueDecoderSpec,
    pub transport: BlockTransport,
    pub content_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_object: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceRegisterRequest {
    pub source_id: String,
    pub spec: DataSourceSpec,
}

impl SourceRegisterRequest {
    pub fn validate(&self) -> Result<(), String> {
        validate_source_id(&self.source_id)?;
        self.spec.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceRegisterResult {
    pub request_id: u64,
    pub descriptor: SourceDescriptor,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlockAcquireRequest {
    pub source_id: String,
    pub transport: BlockTransportKind,
    pub bbox: MapBbox,
    pub zoom: u8,
    pub tiles: Vec<TileCoord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlockAcquireResult {
    pub request_id: u64,
    pub blocks: Vec<NumericBlockRef>,
    pub cache_hits: u64,
    pub cache_misses: u64,
}

/// Publishes one immutable local inference frame. The worker reads the payload from a local
/// path so raw model output never travels inside a JSON envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferenceTensorPublishRequest {
    pub source_id: String,
    pub frame_revision: u64,
    pub payload_path: String,
    pub width: u32,
    pub height: u32,
    pub bbox: MapBbox,
    #[serde(default)]
    pub little_endian_f32: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferenceTensorPublishResult {
    pub request_id: u64,
    pub source_id: String,
    pub frame_revision: u64,
    pub block: NumericBlockRef,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceExportArrowRequest {
    pub source_id: String,
    pub roi_bbox: MapBbox,
    pub zoom: u8,
    pub max_rows: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceExportArrowResult {
    pub request_id: u64,
    pub result_ref: ResultRef,
    pub provenance: ValueProvenance,
    pub decode_stats: DecodeStats,
}

/// Byte length of the OMBA v1 record header and the alignment of every record/payload.
pub const OMBA_HEADER_LEN: u64 = 64;
pub const OMBA_ALIGNMENT: u64 = 64;
pub const OMBA_MAGIC: &[u8; 4] = b"OMBA";
pub const OMBA_VERSION: u16 = 1;

/// Validation error returned when an OMBA v1 record header does not match expectations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OmbaHeaderError {
    #[error("invalid OMBA header: {0}")]
    InvalidHeader(&'static str),
    #[error("block identifier does not match the OMBA header")]
    BlockIdMismatch,
}

/// Truncated little-endian SHA-256 prefix stored in an OMBA v1 header.
pub fn omba_block_id_hash(block_id: &str) -> u64 {
    let digest = Sha256::digest(block_id.as_bytes());
    u64::from_le_bytes(
        digest[..8]
            .try_into()
            .expect("SHA-256 has an 8-byte prefix"),
    )
}

/// Encode a 64-byte OMBA v1 record header.
pub fn encode_omba_header(block_id: &str, payload_len: u64) -> [u8; OMBA_HEADER_LEN as usize] {
    let mut header = [0u8; OMBA_HEADER_LEN as usize];
    header[0..4].copy_from_slice(OMBA_MAGIC);
    header[4..6].copy_from_slice(&OMBA_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&0u16.to_le_bytes());
    header[8..16].copy_from_slice(&omba_block_id_hash(block_id).to_le_bytes());
    header[16..24].copy_from_slice(&payload_len.to_le_bytes());
    // Bytes 24..64 remain zero-filled.
    header
}

/// Validate a 64-byte OMBA v1 header against the expected `block_id` and `payload_len`.
pub fn validate_omba_header(
    header: &[u8],
    block_id: &str,
    payload_len: u64,
) -> Result<(), OmbaHeaderError> {
    if header.len() != OMBA_HEADER_LEN as usize {
        return Err(OmbaHeaderError::InvalidHeader("length"));
    }
    if &header[0..4] != OMBA_MAGIC {
        return Err(OmbaHeaderError::InvalidHeader("magic"));
    }
    if u16::from_le_bytes([header[4], header[5]]) != OMBA_VERSION {
        return Err(OmbaHeaderError::InvalidHeader("version"));
    }
    if u16::from_le_bytes([header[6], header[7]]) != 0 {
        return Err(OmbaHeaderError::InvalidHeader("flags"));
    }
    if header[24..64].iter().any(|byte| *byte != 0) {
        return Err(OmbaHeaderError::InvalidHeader("reserved bytes"));
    }
    let header_block_id_hash = u64::from_le_bytes(
        header[8..16]
            .try_into()
            .expect("OMBA header hash field has a fixed length"),
    );
    if header_block_id_hash != omba_block_id_hash(block_id) {
        return Err(OmbaHeaderError::BlockIdMismatch);
    }
    let header_byte_len = u64::from_le_bytes(
        header[16..24]
            .try_into()
            .expect("OMBA header byte length has a fixed length"),
    );
    if header_byte_len != payload_len {
        return Err(OmbaHeaderError::InvalidHeader("payload length"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(scale: f32, offset: f32) -> ValueDecoderSpec {
        ValueDecoderSpec::IdentityFloat {
            dtype: ScalarDtype::F32,
            scale,
            offset,
            no_data: None,
        }
    }

    fn palette(stops: Vec<PaletteStop>, max_dist: f32) -> ValueDecoderSpec {
        ValueDecoderSpec::PaletteLut {
            stops,
            metric: ColorMetric::RgbEuclidean,
            max_dist,
            reject_isolated_px: false,
        }
    }

    fn web_tile(url_template: &str, decoder: ValueDecoderSpec) -> DataSourceSpec {
        DataSourceSpec::WebTile {
            url_template: url_template.into(),
            scheme: TileScheme::Xyz,
            auth_profile: Some("mapbox_default".into()),
            min_zoom: 0,
            max_zoom: 14,
            decoder,
        }
    }

    #[test]
    fn decoder_invariants_accept_valid_and_reject_invalid_parameters() {
        assert!(identity(1.0, 0.0).validate().is_ok());
        assert!(identity(0.0, 0.0).validate().is_err());
        assert!(identity(f32::INFINITY, 0.0).validate().is_err());
        assert!(identity(1.0, f32::NAN).validate().is_err());

        let valid_linear = ValueDecoderSpec::LinearRgb {
            weights: [6553.6, 25.6, 0.1],
            offset: -10_000.0,
            no_data_rgb: None,
        };
        assert!(valid_linear.validate().is_ok());
        assert!(
            ValueDecoderSpec::LinearRgb {
                weights: [1.0, f32::NAN, 0.0],
                offset: 0.0,
                no_data_rgb: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            ValueDecoderSpec::LinearRgb {
                weights: [1.0, 0.0, 0.0],
                offset: f32::INFINITY,
                no_data_rgb: None,
            }
            .validate()
            .is_err()
        );

        assert!(
            palette(
                vec![
                    PaletteStop {
                        rgb: [0, 0, 0],
                        value: -1.0,
                    },
                    PaletteStop {
                        rgb: [255, 255, 255],
                        value: 1.0,
                    },
                ],
                2.0,
            )
            .validate()
            .is_ok()
        );
        assert!(palette(Vec::new(), 2.0).validate().is_err());
        assert!(
            palette(
                vec![
                    PaletteStop {
                        rgb: [0, 0, 0],
                        value: 1.0,
                    },
                    PaletteStop {
                        rgb: [10, 10, 10],
                        value: 1.0,
                    },
                ],
                2.0,
            )
            .validate()
            .is_err()
        );
        assert!(
            palette(
                vec![
                    PaletteStop {
                        rgb: [0, 0, 0],
                        value: 0.0,
                    },
                    PaletteStop {
                        rgb: [10, 10, 10],
                        value: 1.0,
                    },
                ],
                0.0,
            )
            .validate()
            .is_err()
        );
        assert!(ValueDecoderSpec::DisplayOnly.validate().is_ok());
    }

    #[test]
    fn provenance_is_ordered_and_derived_from_source_decoder() {
        assert!(ValueProvenance::NativeNumeric < ValueProvenance::EncodedNumeric);
        assert!(ValueProvenance::EncodedNumeric < ValueProvenance::PaletteDecoded);
        assert!(ValueProvenance::PaletteDecoded < ValueProvenance::DisplayOnly);
        assert_eq!(
            identity(1.0, 0.0).provenance(),
            ValueProvenance::NativeNumeric
        );
        assert_eq!(
            ValueDecoderSpec::LinearRgb {
                weights: [1.0, 1.0, 1.0],
                offset: 0.0,
                no_data_rgb: None,
            }
            .provenance(),
            ValueProvenance::EncodedNumeric
        );
        assert_eq!(
            palette(
                vec![
                    PaletteStop {
                        rgb: [0, 0, 0],
                        value: 0.0,
                    },
                    PaletteStop {
                        rgb: [255, 255, 255],
                        value: 1.0,
                    },
                ],
                1.0,
            )
            .provenance(),
            ValueProvenance::PaletteDecoded
        );
        assert_eq!(
            web_tile(
                "https://tiles.example/{z}/{x}/{y}.png",
                ValueDecoderSpec::DisplayOnly
            )
            .provenance(),
            ValueProvenance::DisplayOnly
        );
        let native_sources = [
            DataSourceSpec::OmField {
                entry_id: "ecmwf_ifs".into(),
                variable: "t2m".into(),
                run: MapRunSelector::LatestComplete,
                valid_time_utc: "2026-12-16T00:00:00Z".into(),
            },
            DataSourceSpec::SnapshotGrid {
                snapshot_id: "snapshot-1".into(),
                variable: "t2m".into(),
                slice_selector: serde_json::json!({"time": 0}),
            },
            DataSourceSpec::ZarrChunk {
                store_url: "file:///data.zarr".into(),
                variable: "t2m".into(),
                selector: serde_json::json!([0, 1]),
            },
            DataSourceSpec::ZarrChunk {
                store_url: crate::zarr::ZARR_STATISTICS_ROOT.into(),
                variable: "2m_temperature_mean".into(),
                selector: serde_json::json!({
                    "kind": "wn3_statistics",
                    "group": "res_0p1",
                    "reference_time_utc": "2026-12-22T00:00:00Z",
                    "lead_h": 2,
                    "run_ref": "run-1"
                }),
            },
            DataSourceSpec::InferenceTensor {
                model_id: "m".into(),
                run_id: "r".into(),
                output_name: "o".into(),
            },
            DataSourceSpec::LocalPmtiles {
                path: "basemap.pmtiles".into(),
                decoder: identity(1.0, 0.0),
            },
        ];
        assert!(
            native_sources
                .iter()
                .all(|source| source.provenance() == ValueProvenance::NativeNumeric)
        );
    }

    #[test]
    fn source_validation_checks_identifiers_urls_zoom_and_auth_profiles() {
        let zarr = |store_url: &str, group, array: &str| DataSourceSpec::ZarrChunk {
            store_url: store_url.into(),
            variable: array.into(),
            selector: serde_json::json!({
                "kind": "wn3_statistics",
                "group": group,
                "reference_time_utc": "2026-12-22T00:00:00Z",
                "lead_h": 2,
                "run_ref": "run-1"
            }),
        };
        assert!(
            zarr(
                crate::zarr::ZARR_STATISTICS_ROOT,
                crate::zarr::ZarrGroup::Res0p1,
                "2m_temperature_mean"
            )
            .validate()
            .is_ok()
        );
        assert!(
            zarr(
                "gs://other/root.zarr",
                crate::zarr::ZarrGroup::Res0p1,
                "2m_temperature_mean"
            )
            .validate()
            .is_err()
        );
        assert!(
            zarr(
                crate::zarr::ZARR_STATISTICS_ROOT,
                crate::zarr::ZarrGroup::Res0p1,
                "arbitrary"
            )
            .validate()
            .is_err()
        );
        let mut mixed = zarr(
            crate::zarr::ZARR_STATISTICS_ROOT,
            crate::zarr::ZarrGroup::Res0p1,
            "2m_temperature_mean",
        );
        if let DataSourceSpec::ZarrChunk { selector, .. } = &mut mixed {
            selector["group"] = serde_json::json!("res_1p0");
        }
        assert!(mixed.validate().is_err());
        assert!(validate_source_id("forecast_2m-west").is_ok());
        assert!(validate_source_id("").is_err());
        assert!(validate_source_id(&"a".repeat(65)).is_err());
        assert!(validate_source_id("forecast/2m").is_err());

        assert!(
            web_tile(
                "https://tiles.example.com/{z}/{x}/{y}.png",
                identity(1.0, 0.0)
            )
            .validate()
            .is_ok()
        );
        assert!(
            web_tile("ftp://tiles.example/{z}/{x}/{y}.png", identity(1.0, 0.0))
                .validate()
                .is_err()
        );
        assert!(
            web_tile("https://tiles.example/{z}/{x}.png", identity(1.0, 0.0))
                .validate()
                .is_err()
        );
        assert!(
            web_tile(
                "https://user:password@tiles.example/{z}/{x}/{y}.png",
                identity(1.0, 0.0)
            )
            .validate()
            .is_err()
        );
        let secret_url = web_tile(
            "https://tiles.example/{z}/{x}/{y}.png?api_key=plaintext",
            identity(1.0, 0.0),
        );
        assert!(secret_url.validate().is_err());
        assert!(secret_url.source_hash().is_err());
        let mut invalid_zoom =
            web_tile("https://tiles.example/{z}/{x}/{y}.png", identity(1.0, 0.0));
        if let DataSourceSpec::WebTile {
            min_zoom, max_zoom, ..
        } = &mut invalid_zoom
        {
            *min_zoom = 9;
            *max_zoom = 8;
        }
        assert!(invalid_zoom.validate().is_err());
        let mut invalid_profile =
            web_tile("https://tiles.example/{z}/{x}/{y}.png", identity(1.0, 0.0));
        if let DataSourceSpec::WebTile { auth_profile, .. } = &mut invalid_profile {
            *auth_profile = Some(String::new());
        }
        assert!(invalid_profile.validate().is_err());
        assert!(invalid_profile.source_hash().is_err());

        let request = SourceRegisterRequest {
            source_id: "invalid/id".into(),
            spec: web_tile("https://tiles.example/{z}/{x}/{y}.png", identity(1.0, 0.0)),
        };
        assert!(request.validate().is_err());
    }

    #[test]
    fn canonical_source_hash_normalizes_negative_zero() {
        let negative_zero = web_tile(
            "https://tiles.example/{z}/{x}/{y}.png",
            ValueDecoderSpec::LinearRgb {
                weights: [1.0, 2.0, 3.0],
                offset: -0.0,
                no_data_rgb: None,
            },
        );
        let positive_zero = web_tile(
            "https://tiles.example/{z}/{x}/{y}.png",
            ValueDecoderSpec::LinearRgb {
                weights: [1.0, 2.0, 3.0],
                offset: 0.0,
                no_data_rgb: None,
            },
        );
        assert_eq!(
            negative_zero.canonical_bytes().unwrap(),
            positive_zero.canonical_bytes().unwrap()
        );
        assert_eq!(
            negative_zero.source_hash().unwrap(),
            positive_zero.source_hash().unwrap()
        );
    }

    #[test]
    fn source_spec_hash_is_stable_lowercase_sha256() {
        let spec = web_tile("https://tiles.example/{z}/{x}/{y}.png", identity(1.0, 0.0));
        let hash = spec.source_hash().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(
            hash.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_eq!(hash, spec.source_hash().unwrap());
    }
}
