//! Offline parsing and pagination of WeatherNext group metadata.

use omo_protocol::{
    series::CatalogEntry,
    utc::{format_utc_rfc3339, parse_utc_rfc3339},
    zarr::{ZarrGroup, ZarrMetric, ZarrSelection, ZarrStatistic},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use thiserror::Error;

pub const MAX_RUNS_PER_PAGE: usize = 64;
const MAX_CURSOR_BYTES: usize = 8192;
const REQUIRED_DIMENSIONS: [&str; 4] = ["init_time", "lead_time", "lat", "lon"];

/// Relevant merged `.zarray`/`.zattrs` facts for one array.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArrayMetadata {
    pub name: String,
    pub dimensions: Vec<String>,
    pub shape: Vec<u64>,
    pub units: Option<String>,
    /// Canonical codec name (for example `zstd` or `blosc`).
    pub codec: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Coordinate<T> {
    pub shape: Vec<u64>,
    pub values: Vec<T>,
}

/// Publication arrays and coordinates merged from the selected resolution group.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupMetadata {
    pub group: ZarrGroup,
    pub arrays: Vec<ArrayMetadata>,
    pub init_time: Coordinate<String>,
    pub lead_hours: Coordinate<f64>,
    pub latitude: Coordinate<f64>,
    pub longitude: Coordinate<f64>,
    pub is_processed: Coordinate<bool>,
    pub max_lead_hours: Coordinate<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CandidateRun {
    pub reference_time_utc: String,
    pub is_processed: bool,
    pub max_lead_hours: u32,
    /// Actual published lead coordinate values, not a synthesized contiguous range.
    pub lead_hours: Vec<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedArray {
    pub array_name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogPage {
    pub metrics: Vec<ZarrMetric>,
    pub runs: Vec<CandidateRun>,
    pub skipped_arrays: Vec<SkippedArray>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum CatalogError {
    #[error("invalid coordinate or publication array shape")]
    InvalidShape,
    #[error("invalid global latitude or longitude coordinates")]
    InvalidSpatialCoordinates,
    #[error("supplied metric selection is invalid or unavailable")]
    InvalidSelection,
    #[error("initialization coordinates must be canonical UTC and strictly increasing")]
    InvalidInitTimes,
    #[error("lead coordinates must be finite, positive, integral, and strictly increasing")]
    InvalidLeadCoordinates,
    #[error("invalid or mismatched catalog cursor")]
    InvalidCursor,
    #[error("catalog page limit must be between 1 and 64")]
    InvalidPageLimit,
}

/// Parse metrics and candidate runs. Arrays are included only when all physical metadata agrees.
pub fn parse_group(
    metadata: &GroupMetadata,
) -> Result<(Vec<ZarrMetric>, Vec<CandidateRun>, Vec<SkippedArray>), CatalogError> {
    validate_coordinate(&metadata.init_time, metadata.init_time.values.len())?;
    validate_coordinate(&metadata.lead_hours, metadata.lead_hours.values.len())?;
    validate_global_grid(metadata.group, &metadata.latitude, &metadata.longitude)?;
    let run_count = metadata.init_time.values.len();
    if metadata.is_processed.shape != [run_count as u64]
        || metadata.is_processed.values.len() != run_count
        || metadata.max_lead_hours.shape != [run_count as u64]
        || metadata.max_lead_hours.values.len() != run_count
    {
        return Err(CatalogError::InvalidShape);
    }

    let mut prior = None;
    let mut init_seconds = Vec::with_capacity(run_count);
    for value in &metadata.init_time.values {
        let Some(seconds) = parse_utc_rfc3339(value) else {
            return Err(CatalogError::InvalidInitTimes);
        };
        if format_utc_rfc3339(seconds) != *value || prior.is_some_and(|p| seconds <= p) {
            return Err(CatalogError::InvalidInitTimes);
        }
        prior = Some(seconds);
        init_seconds.push(seconds);
    }
    let mut leads = Vec::with_capacity(metadata.lead_hours.values.len());
    let mut previous = 0u32;
    for value in &metadata.lead_hours.values {
        if !value.is_finite() || *value <= 0.0 || value.fract() != 0.0 || *value > u32::MAX as f64 {
            return Err(CatalogError::InvalidLeadCoordinates);
        }
        let lead = *value as u32;
        if lead <= previous {
            return Err(CatalogError::InvalidLeadCoordinates);
        }
        previous = lead;
        leads.push(lead);
    }

    let mut metrics = Vec::new();
    let mut skipped_arrays = Vec::new();
    for array in &metadata.arrays {
        match parse_metric_array(
            array,
            metadata.group,
            [
                run_count as u64,
                metadata.lead_hours.values.len() as u64,
                metadata.latitude.values.len() as u64,
                metadata.longitude.values.len() as u64,
            ],
        ) {
            Ok(metric) => metrics.push(metric),
            Err(reason) => skipped_arrays.push(SkippedArray {
                array_name: array.name.clone(),
                reason,
            }),
        }
    }
    metrics.sort_by(|a, b| {
        (&a.variable, a.statistic, &a.array_name).cmp(&(&b.variable, b.statistic, &b.array_name))
    });

    let runs = init_seconds
        .into_iter()
        .enumerate()
        .map(|(index, seconds)| {
            let max = metadata.max_lead_hours.values[index];
            CandidateRun {
                reference_time_utc: format_utc_rfc3339(seconds),
                is_processed: metadata.is_processed.values[index],
                max_lead_hours: max,
                lead_hours: leads.iter().copied().filter(|lead| *lead <= max).collect(),
            }
        })
        .collect();
    Ok((metrics, runs, skipped_arrays))
}

fn validate_coordinate<T>(coordinate: &Coordinate<T>, length: usize) -> Result<(), CatalogError> {
    if coordinate.shape != [length as u64] {
        Err(CatalogError::InvalidShape)
    } else {
        Ok(())
    }
}

fn validate_global_grid(
    group: ZarrGroup,
    latitude: &Coordinate<f64>,
    longitude: &Coordinate<f64>,
) -> Result<(), CatalogError> {
    let (count_lat, count_lon, spacing, lat_start) = match group {
        ZarrGroup::Res0p1 => (1801, 3600, 0.1, -90.0),
        ZarrGroup::Res0p05 => (3601, 7200, 0.05, -90.0),
    };
    validate_coordinate(latitude, count_lat)?;
    validate_coordinate(longitude, count_lon)?;
    if latitude.values.len() != count_lat || longitude.values.len() != count_lon {
        return Err(CatalogError::InvalidSpatialCoordinates);
    }
    let longitude_start = longitude
        .values
        .first()
        .copied()
        .and_then(|first| {
            if first.abs() <= coordinate_tolerance(&[first], 0.0) {
                Some(0.0)
            } else if (first + 180.0).abs() <= coordinate_tolerance(&[first], -180.0) {
                Some(-180.0)
            } else {
                None
            }
        })
        .ok_or(CatalogError::InvalidSpatialCoordinates)?;
    validate_regular_axis(&latitude.values, lat_start, spacing, false)?;
    validate_regular_axis(&longitude.values, longitude_start, spacing, true)
}

fn coordinate_tolerance(values: &[f64], origin: f64) -> f64 {
    let magnitude = values
        .iter()
        .map(|value| value.abs())
        .fold(origin.abs().max(1.0), f64::max);
    f64::from(f32::EPSILON) * magnitude
}

fn validate_regular_axis(
    values: &[f64],
    origin: f64,
    spacing: f64,
    cyclic: bool,
) -> Result<(), CatalogError> {
    if values.is_empty() || values.iter().any(|value| !value.is_finite()) {
        return Err(CatalogError::InvalidSpatialCoordinates);
    }
    let tolerance = (spacing * 1e-6 + 1e-9).max(coordinate_tolerance(values, origin));
    if (values[0] - origin).abs() > tolerance
        || values
            .windows(2)
            .any(|pair| ((pair[1] - pair[0]) - spacing).abs() > tolerance)
    {
        return Err(CatalogError::InvalidSpatialCoordinates);
    }
    let expected_end = origin + spacing * (values.len() - 1) as f64;
    if (values[values.len() - 1] - expected_end).abs() > tolerance {
        return Err(CatalogError::InvalidSpatialCoordinates);
    }
    if cyclic && ((values[0] + 360.0 - values[values.len() - 1]) - spacing).abs() > tolerance {
        return Err(CatalogError::InvalidSpatialCoordinates);
    }
    Ok(())
}

fn parse_metric_array(
    array: &ArrayMetadata,
    group: ZarrGroup,
    expected_shape: [u64; 4],
) -> Result<ZarrMetric, String> {
    let (variable, statistic) =
        metric_name(&array.name).ok_or_else(|| "not a supported metric array".to_owned())?;
    if array
        .dimensions
        .iter()
        .map(String::as_str)
        .ne(REQUIRED_DIMENSIONS)
    {
        return Err("dimensions must be ordered init_time, lead_time, lat, lon".into());
    }
    if array.shape.as_slice() != expected_shape {
        return Err("array shape does not match coordinates".into());
    }
    if array
        .units
        .as_deref()
        .is_none_or(|unit| unit.trim().is_empty())
    {
        return Err("missing or empty units".into());
    }
    if !array.codec.as_deref().is_some_and(|codec| {
        matches!(
            codec,
            "bytes" | "sharding_indexed" | "crc32c" | "blosc" | "zstd"
        )
    }) {
        return Err("missing or unsupported codec".into());
    }
    if array.shape.contains(&0) {
        return Err("array has an empty dimension".into());
    }
    Ok(ZarrMetric {
        group,
        array_name: array.name.clone(),
        variable,
        statistic,
    })
}

fn metric_name(name: &str) -> Option<(String, ZarrStatistic)> {
    for statistic in ZarrStatistic::ALL {
        if let Some(variable) = name.strip_suffix(statistic.suffix()).filter(|v| !v.is_empty()) {
            return Some((variable.to_owned(), statistic));
        }
    }
    None
}

#[derive(Serialize, Deserialize)]
struct CursorPayload {
    group: ZarrGroup,
    selection: Option<ZarrSelection>,
    catalog_version: String,
    offset: usize,
}

/// Return a deterministic page; cursor integrity and all query inputs are checked before use.
pub fn paginate(
    group: ZarrGroup,
    selection: Option<&ZarrSelection>,
    catalog_version: &str,
    available_metrics: &[ZarrMetric],
    skipped_arrays: &[SkippedArray],
    runs: &[CandidateRun],
    cursor: Option<&str>,
    limit: usize,
) -> Result<CatalogPage, CatalogError> {
    if limit == 0 || limit > MAX_RUNS_PER_PAGE {
        return Err(CatalogError::InvalidPageLimit);
    }
    let selection = match selection {
        Some(selection) => {
            if selection.group != group
                || selection.validate(u32::MAX).is_err()
                || selection
                    .metrics
                    .iter()
                    .any(|metric| !available_metrics.contains(metric))
            {
                return Err(CatalogError::InvalidSelection);
            }
            Some(selection.clone())
        }
        None => None,
    };
    let mut ordered: Vec<&CandidateRun> = runs.iter().collect();
    // Pre-allocated init_time coordinates extend into future unprocessed slots (horizon 0);
    // place usable processed runs first so the default run-selection page offers real batches.
    ordered.sort_by(|a, b| {
        let a_usable = a.is_processed && !a.lead_hours.is_empty();
        let b_usable = b.is_processed && !b.lead_hours.is_empty();
        b_usable
            .cmp(&a_usable)
            .then_with(|| b.reference_time_utc.cmp(&a.reference_time_utc))
    });
    let offset = if let Some(token) = cursor {
        let payload = decode_cursor(token)?;
        if payload.group != group
            || payload.selection != selection
            || payload.catalog_version != catalog_version
            || payload.offset > ordered.len()
        {
            return Err(CatalogError::InvalidCursor);
        }
        payload.offset
    } else {
        0
    };
    let end = offset.saturating_add(limit).min(ordered.len());
    let page_runs = ordered[offset..end]
        .iter()
        .map(|run| (*run).clone())
        .collect();
    let next_cursor = if end < ordered.len() {
        Some(encode_cursor(&CursorPayload {
            group,
            selection: selection.clone(),
            catalog_version: catalog_version.to_owned(),
            offset: end,
        }))
    } else {
        None
    };
    // Discovery order is the parser's canonical metric order; a selected page preserves caller order.
    let metrics = selection.as_ref().map_or_else(
        || available_metrics.to_vec(),
        |selected| selected.metrics.clone(),
    );
    Ok(CatalogPage {
        metrics,
        runs: page_runs,
        skipped_arrays: skipped_arrays.to_vec(),
        next_cursor,
    })
}

fn encode_cursor(payload: &CursorPayload) -> String {
    let bytes = serde_json::to_vec(payload).expect("cursor payload serialization is infallible");
    let data = hex(&bytes);
    let digest = Sha256::digest(data.as_bytes());
    format!("zc1.{data}.{}", hex(&digest))
}

fn decode_cursor(token: &str) -> Result<CursorPayload, CatalogError> {
    if token.len() > MAX_CURSOR_BYTES {
        return Err(CatalogError::InvalidCursor);
    }
    let mut parts = token.split('.');
    if parts.next() != Some("zc1") {
        return Err(CatalogError::InvalidCursor);
    }
    let data = parts.next().ok_or(CatalogError::InvalidCursor)?;
    let signature = parts.next().ok_or(CatalogError::InvalidCursor)?;
    if parts.next().is_some() || data.is_empty() || signature.len() != 64 {
        return Err(CatalogError::InvalidCursor);
    }
    let expected = hex(&Sha256::digest(data.as_bytes()));
    if !constant_time_eq(signature.as_bytes(), expected.as_bytes()) {
        return Err(CatalogError::InvalidCursor);
    }
    let bytes = unhex(data).ok_or(CatalogError::InvalidCursor)?;
    serde_json::from_slice(&bytes).map_err(|_| CatalogError::InvalidCursor)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}
fn unhex(value: &str) -> Option<Vec<u8>> {
    if value.len() % 2 != 0 {
        return None;
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| Some((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect()
}
fn digit(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        _ => None,
    }
}
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

/// Resolve the catalog entry's configured resolution group without any source I/O.
pub fn entry_group(entry: &CatalogEntry) -> Option<ZarrGroup> {
    Some(entry.zarr_layout.as_ref()?.group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn array(
        name: &str,
        dimensions: &[&str],
        units: Option<&str>,
        codec: Option<&str>,
    ) -> ArrayMetadata {
        ArrayMetadata {
            name: name.into(),
            dimensions: dimensions.iter().map(|v| (*v).into()).collect(),
            shape: vec![3, 4, 1801, 3600],
            units: units.map(str::to_owned),
            codec: codec.map(str::to_owned),
        }
    }
    fn metadata() -> GroupMetadata {
        GroupMetadata {
            group: ZarrGroup::Res0p1,
            arrays: vec![
                array(
                    "temperature_mean",
                    &REQUIRED_DIMENSIONS,
                    Some("K"),
                    Some("zstd"),
                ),
                array(
                    "station_head_p90",
                    &REQUIRED_DIMENSIONS,
                    Some("m"),
                    Some("blosc"),
                ),
                array("latitude", &["latitude"], Some("degrees"), Some("raw")),
                array(
                    "bad_p50",
                    &["init_time", "lead_time", "latitude"],
                    Some("K"),
                    Some("zstd"),
                ),
                array("missing_p10", &REQUIRED_DIMENSIONS, None, Some("zstd")),
                array("codec_p25", &REQUIRED_DIMENSIONS, Some("K"), Some("lz4")),
                array(
                    "wind_mean",
                    &REQUIRED_DIMENSIONS,
                    Some("m/s"),
                    Some("bytes"),
                ),
            ],
            init_time: Coordinate {
                shape: vec![3],
                values: vec![
                    "2026-01-01T00:00:00Z".into(),
                    "2026-01-02T00:00:00Z".into(),
                    "2026-01-03T00:00:00Z".into(),
                ],
            },
            lead_hours: Coordinate {
                shape: vec![4],
                values: vec![1., 3., 6., 12.],
            },
            latitude: Coordinate {
                shape: vec![1801],
                values: (0..1801).map(|index| -90.0 + index as f64 * 0.1).collect(),
            },
            longitude: Coordinate {
                shape: vec![3600],
                values: (0..3600).map(|index| -180.0 + index as f64 * 0.1).collect(),
            },
            is_processed: Coordinate {
                shape: vec![3],
                values: vec![true, false, true],
            },
            max_lead_hours: Coordinate {
                shape: vec![3],
                values: vec![6, 12, 3],
            },
        }
    }
    fn selection() -> ZarrSelection {
        ZarrSelection {
            group: ZarrGroup::Res0p1,
            metrics: vec![ZarrMetric {
                group: ZarrGroup::Res0p1,
                array_name: "temperature_mean".into(),
                variable: "temperature".into(),
                statistic: ZarrStatistic::Mean,
            }],
            window: omo_protocol::zarr::ZarrLeadWindow {
                start_h: 1,
                end_h: 6,
            },
        }
    }

    #[test]
    fn includes_real_metrics_and_reports_each_excluded_array() {
        let (metrics, _, skipped) = parse_group(&metadata()).unwrap();
        assert_eq!(
            metrics
                .iter()
                .map(|m| m.array_name.as_str())
                .collect::<BTreeSet<_>>(),
            ["station_head_p90", "temperature_mean", "wind_mean"]
                .into_iter()
                .collect()
        );
        assert_eq!(skipped.len(), 4);
        assert!(metrics.iter().any(|m| m.array_name == "wind_mean"));
        assert!(skipped.iter().all(|item| !item.reason.is_empty()));
        assert!(metrics.iter().any(|m| m.variable == "station_head"));
    }

    #[test]
    fn runs_use_publication_and_actual_gapped_leads() {
        let (_, runs, _) = parse_group(&metadata()).unwrap();
        assert_eq!(runs[0].lead_hours, vec![1, 3, 6]);
        assert_eq!(runs[1].is_processed, false);
        assert_eq!(runs[2].lead_hours, vec![1, 3]);
    }

    #[test]
    fn cursor_rejects_oversized_untrusted_tokens() {
        let token = "x".repeat(MAX_CURSOR_BYTES + 1);
        assert!(matches!(
            decode_cursor(&token),
            Err(CatalogError::InvalidCursor)
        ));
    }

    #[test]
    fn pagination_prioritizes_usable_processed_runs_before_unprocessed_placeholders() {
        let (metrics, _, skipped) = parse_group(&metadata()).unwrap();
        let mut runs = Vec::new();
        // 64 unprocessed future pre-allocated placeholders (newest timestamps, zero usable leads),
        // placed first in input to prove ordering comes from usability priority rather than input order.
        for hour in 0..64i64 {
            runs.push(CandidateRun {
                reference_time_utc: format_utc_rfc3339((26_064 + 10_000 + hour) * 3600),
                is_processed: false,
                max_lead_hours: 0,
                lead_hours: vec![],
            });
        }
        for hour in 0..6i64 {
            runs.push(CandidateRun {
                reference_time_utc: format_utc_rfc3339((26_064 + hour) * 3600),
                is_processed: true,
                max_lead_hours: 120,
                lead_hours: vec![1, 2, 3],
            });
        }

        let page = paginate(
            ZarrGroup::Res0p1,
            None,
            "v1",
            &metrics,
            &skipped,
            &runs,
            None,
            64,
        )
        .unwrap();
        assert_eq!(page.runs.len(), 64);
        assert!(
            page.runs[..6]
                .iter()
                .all(|run| run.is_processed && !run.lead_hours.is_empty()),
            "first page must lead with usable processed runs, got: {:?}",
            &page.runs[..8]
        );
        assert!(
            page.runs[6..].iter().all(|run| !run.is_processed),
            "unprocessed placeholders remain available after processed runs"
        );
        assert!(
            page.runs[..6]
                .windows(2)
                .all(|pair| pair[0].reference_time_utc >= pair[1].reference_time_utc)
        );

        let cursor = page.next_cursor.clone().expect("remaining unprocessed runs have next cursor");
        let second = paginate(
            ZarrGroup::Res0p1,
            None,
            "v1",
            &metrics,
            &skipped,
            &runs,
            Some(&cursor),
            64,
        )
        .unwrap();
        assert_eq!(second.runs.len(), 6);
        assert!(second.runs.iter().all(|run| !run.is_processed));
        assert!(second.next_cursor.is_none());
    }

    #[test]
    fn pagination_is_descending_bounded_and_cursor_bound() {
        let (metrics, _, skipped) = parse_group(&metadata()).unwrap();
        let runs: Vec<_> = (0..70)
            .map(|hour| CandidateRun {
                reference_time_utc: format_utc_rfc3339(hour * 3600),
                is_processed: true,
                max_lead_hours: 6,
                lead_hours: vec![1, 6],
            })
            .collect();
        let selected = selection();
        let page = paginate(
            ZarrGroup::Res0p1,
            Some(&selected),
            "v1",
            &metrics,
            &skipped,
            &runs,
            None,
            64,
        )
        .unwrap();
        assert_eq!(page.runs.len(), 64);
        assert_eq!(page.skipped_arrays, skipped);
        assert!(
            page.runs
                .windows(2)
                .all(|pair| pair[0].reference_time_utc >= pair[1].reference_time_utc)
        );
        let cursor = page.next_cursor.unwrap();
        let second = paginate(
            ZarrGroup::Res0p1,
            Some(&selected),
            "v1",
            &metrics,
            &skipped,
            &runs,
            Some(&cursor),
            64,
        )
        .unwrap();
        assert_eq!(second.runs.len(), 6);
        assert!(
            paginate(
                ZarrGroup::Res0p05,
                Some(&selected),
                "v1",
                &metrics,
                &skipped,
                &runs,
                Some(&cursor),
                64
            )
            .is_err()
        );
        assert!(
            paginate(
                ZarrGroup::Res0p1,
                Some(&selected),
                "v2",
                &metrics,
                &skipped,
                &runs,
                Some(&cursor),
                64
            )
            .is_err()
        );
        let mut changed_selection = selected.clone();
        changed_selection.window.end_h = 3;
        assert!(
            paginate(
                ZarrGroup::Res0p1,
                Some(&changed_selection),
                "v1",
                &metrics,
                &skipped,
                &runs,
                Some(&cursor),
                64
            )
            .is_err()
        );
        let tampered = format!("{cursor}x");
        assert!(
            paginate(
                ZarrGroup::Res0p1,
                Some(&selected),
                "v1",
                &metrics,
                &skipped,
                &runs,
                Some(&tampered),
                64
            )
            .is_err()
        );
        let unselected = paginate(
            ZarrGroup::Res0p1,
            None,
            "v1",
            &metrics,
            &skipped,
            &runs,
            None,
            64,
        )
        .unwrap();
        let unselected_cursor = unselected.next_cursor.unwrap();
        assert!(
            paginate(
                ZarrGroup::Res0p1,
                None,
                "v1",
                &metrics,
                &skipped,
                &runs,
                Some(&unselected_cursor),
                64
            )
            .is_ok()
        );
        assert!(
            paginate(
                ZarrGroup::Res0p1,
                Some(&selected),
                "v1",
                &metrics,
                &skipped,
                &runs,
                Some(&unselected_cursor),
                64
            )
            .is_err()
        );
    }

    #[test]
    fn unselected_discovery_returns_all_metrics_and_unprocessed_runs() {
        let (metrics, parsed_runs, skipped) = parse_group(&metadata()).unwrap();
        assert!(!parsed_runs[1].is_processed);
        let page = paginate(
            ZarrGroup::Res0p1,
            None,
            "v1",
            &metrics,
            &skipped,
            &parsed_runs,
            None,
            64,
        )
        .unwrap();
        assert_eq!(page.metrics, metrics);
        // Usable processed runs (index 2 at 2026-01-03, index 0 at 2026-01-01) come first by
        // descending time; the unprocessed run (index 1 at 2026-01-02) is retained after them.
        let expected_runs = vec![parsed_runs[2].clone(), parsed_runs[0].clone(), parsed_runs[1].clone()];
        assert_eq!(page.runs, expected_runs);
        assert_eq!(page.runs.len(), 3);
        assert!(page.runs.iter().any(|run| !run.is_processed));
        assert_eq!(page.skipped_arrays, skipped);
        assert!(page.next_cursor.is_none());
        let selected_page = paginate(
            ZarrGroup::Res0p1,
            Some(&selection()),
            "v1",
            &metrics,
            &skipped,
            &parsed_runs,
            None,
            64,
        )
        .unwrap();
        assert_eq!(selected_page.runs.len(), 3);
    }

    #[test]
    fn valid_selection_is_not_rejected_when_catalog_has_no_runs() {
        let (metrics, _, skipped) = parse_group(&metadata()).unwrap();
        assert_eq!(
            paginate(
                ZarrGroup::Res0p1,
                Some(&selection()),
                "v1",
                &metrics,
                &skipped,
                &[],
                None,
                64
            ),
            Ok(CatalogPage {
                metrics: selection().metrics,
                runs: vec![],
                skipped_arrays: skipped,
                next_cursor: None
            })
        );
    }

    #[test]
    fn malformed_monotonic_global_coordinates_are_rejected() {
        let mut invalid = metadata();
        invalid.latitude.values[100] += 0.01;
        assert_eq!(
            parse_group(&invalid),
            Err(CatalogError::InvalidSpatialCoordinates)
        );
    }

    #[test]
    fn accepts_float32_global_grid_with_signed_or_unsigned_longitudes() {
        for longitude_start in [-180.0, 0.0] {
            let mut observed = metadata();
            observed.latitude.values = (0..1801)
                .map(|index| f64::from((-90.0 + index as f64 * 0.1) as f32))
                .collect();
            observed.longitude.values = (0..3600)
                .map(|index| f64::from((longitude_start + index as f64 * 0.1) as f32))
                .collect();
            assert!(
                parse_group(&observed).is_ok(),
                "longitude origin {longitude_start}"
            );
        }

        let mut invalid = metadata();
        invalid.longitude.values = (0..3600).map(|index| 10.0 + index as f64 * 0.1).collect();
        assert_eq!(
            parse_group(&invalid),
            Err(CatalogError::InvalidSpatialCoordinates)
        );
    }

    #[test]
    fn duplicate_selection_is_rejected_without_rewriting_it() {
        let (metrics, _, skipped) = parse_group(&metadata()).unwrap();
        let mut duplicate = selection();
        duplicate.metrics.push(duplicate.metrics[0].clone());
        let runs = vec![CandidateRun {
            reference_time_utc: "2026-01-01T00:00:00Z".into(),
            is_processed: true,
            max_lead_hours: 6,
            lead_hours: vec![1, 6],
        }];
        assert_eq!(
            paginate(
                ZarrGroup::Res0p1,
                Some(&duplicate),
                "v1",
                &metrics,
                &skipped,
                &runs,
                None,
                64
            ),
            Err(CatalogError::InvalidSelection)
        );
    }
}
