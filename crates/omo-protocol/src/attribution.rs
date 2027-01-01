//! Required map attributions (`FR-018`), shared by the Map view footer and the composite export
//! so both show the same text (`contracts/export-sidecar-v3.md`, `contracts/catalog-m2.md`).

use crate::utc::{now_utc_rfc3339, parse_utc_rfc3339, unix_to_civil};
pub const ZARR_ATTRIBUTION: &str = "WeatherNext 3 by Google DeepMind";
pub const ZARR_HISTORICAL_TERMS: &str = "CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/)";
pub const ZARR_REALTIME_TERMS: &str = "WeatherNext real-time terms (https://storage.googleapis.com/weathernext-public/terms-of-use.pdf), §§2–5";
pub const ZARR_REALTIME_DISTRIBUTION_NOTICE: &str =
    "Experimental real-time forecast for internal use only; external redistribution is restricted and local saving does not authorize redistribution";
pub const ZARR_REALTIME_MODIFICATION: &str =
    "Modified: WeatherNext 3 data transformed for local analysis by omobench";

pub const OPEN_METEO: &str =
    "Weather data by Open-Meteo.com (CC BY 4.0, https://open-meteo.com/en/licence)";
pub const ECMWF_TEMPLATE: &str = "Copyright © <run year> European Centre for Medium-Range Weather Forecasts (ECMWF). Source: www.ecmwf.int. Licence: CC BY 4.0. ECMWF does not accept any liability whatsoever for any error or omission in the data, their availability, or for any loss or damage arising from their use.";
pub const NATURAL_EARTH: &str = "Basemap boundaries: Natural Earth 1:50m (Public Domain)";
pub const MODIFIED: &str = "Modified: regional tile rasterisation and station overlay by omobench";

/// Extract the UTC calendar year from an RFC 3339 forecast reference time.
pub fn run_year_from_utc(reference_time_utc: &str) -> Option<i32> {
    let secs = parse_utc_rfc3339(reference_time_utc)?;
    Some(unix_to_civil(secs).0)
}

/// Substitute `<run year>` using `reference_time_utc` (or the current UTC year before a run is
/// resolved).
pub fn substitute_run_year(template: &str, reference_time_utc: Option<&str>) -> String {
    if !template.contains("<run year>") {
        return template.to_owned();
    }
    let year = reference_time_utc
        .and_then(run_year_from_utc)
        .or_else(|| run_year_from_utc(&now_utc_rfc3339()))
        .unwrap_or(1970);
    template.replace("<run year>", &year.to_string())
}

/// Whether one Zarr valid time falls under the historical or real-time terms.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZarrLicenseKind {
    Historical,
    Realtime,
}

/// A group of valid times with the same applicable Zarr terms.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ZarrTermsSegment {
    pub kind: ZarrLicenseKind,
    pub valid_times_utc: Vec<String>,
    pub terms: String,
    pub attribution: String,
    pub modifications: Vec<String>,
}

/// Classify valid times against the single export evaluation instant.
///
/// A time at least one hour old is historical; future times and times less than an hour old are
/// real-time. Invalid timestamps fail the whole classification rather than silently omitting
/// coverage from the license record.
pub fn zarr_terms_segments(
    valid_times_utc: &[String],
    evaluated_at_utc: &str,
) -> Result<Vec<ZarrTermsSegment>, &'static str> {
    let evaluated_at = parse_utc_rfc3339(evaluated_at_utc).ok_or("invalid evaluation time")?;
    let mut segments: Vec<ZarrTermsSegment> = Vec::new();
    for valid_time in valid_times_utc {
        let valid_at = parse_utc_rfc3339(valid_time).ok_or("invalid valid time")?;
        let kind = if evaluated_at.saturating_sub(valid_at) >= 3600 {
            ZarrLicenseKind::Historical
        } else {
            ZarrLicenseKind::Realtime
        };
        if segments.last().is_none_or(|segment| segment.kind != kind) {
            let (terms, modifications) = match kind {
                ZarrLicenseKind::Historical => (ZARR_HISTORICAL_TERMS, Vec::new()),
                ZarrLicenseKind::Realtime => (
                    ZARR_REALTIME_TERMS,
                    vec![ZARR_REALTIME_MODIFICATION.to_owned()],
                ),
            };
            segments.push(ZarrTermsSegment {
                kind,
                valid_times_utc: Vec::new(),
                terms: terms.to_owned(),
                attribution: ZARR_ATTRIBUTION.to_owned(),
                modifications,
            });
        }
        segments
            .last_mut()
            .expect("segment was just inserted")
            .valid_times_utc
            .push(valid_time.clone());
    }
    Ok(segments)
}

/// True when any valid-time segment falls under the real-time WeatherNext terms.
pub fn zarr_has_realtime(segments: &[ZarrTermsSegment]) -> bool {
    segments
        .iter()
        .any(|segment| segment.kind == ZarrLicenseKind::Realtime)
}

/// Top-level applicable terms string derived from the classified valid-time segments.
pub fn zarr_summary_terms(segments: &[ZarrTermsSegment]) -> String {
    let has_historical = segments
        .iter()
        .any(|segment| segment.kind == ZarrLicenseKind::Historical);
    let has_realtime = zarr_has_realtime(segments);
    match (has_historical, has_realtime) {
        (true, false) | (false, false) => ZARR_HISTORICAL_TERMS.to_owned(),
        (false, true) => {
            format!("{ZARR_REALTIME_TERMS}. {ZARR_REALTIME_DISTRIBUTION_NOTICE}.")
        }
        (true, true) => format!(
            "Mixed coverage — historical: {ZARR_HISTORICAL_TERMS}; real-time: {ZARR_REALTIME_TERMS}. {ZARR_REALTIME_DISTRIBUTION_NOTICE}."
        ),
    }
}

/// What is on the map, as far as attribution is concerned.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AttributionInput<'a> {
    pub forecast_visible: bool,
    /// Resolved forecast `reference_time_utc`, used to fill `<run year>`.
    pub forecast_run_utc: Option<&'a str>,
    /// Catalog entry attribution templates; falls back to Open-Meteo + ECMWF when empty.
    pub forecast_attribution: &'a [String],
    pub coastlines_visible: bool,
    /// Embedded attribution metadata of every visible mounted `.pmtiles` archive, bottom to top.
    pub archives: Vec<ArchiveAttribution<'a>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveAttribution<'a> {
    pub file_name: &'a str,
    pub attribution: Option<&'a str>,
}

/// The attribution lines for what is visible, in a stable order without duplicates.
pub fn attribution_lines(input: &AttributionInput<'_>) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut push = |line: String| {
        if !line.trim().is_empty() && !lines.contains(&line) {
            lines.push(line);
        }
    };
    if input.forecast_visible {
        if input.forecast_attribution.is_empty() {
            push(OPEN_METEO.to_owned());
            push(substitute_run_year(ECMWF_TEMPLATE, input.forecast_run_utc));
        } else {
            for line in input.forecast_attribution {
                if !line.starts_with("Modified:") {
                    push(substitute_run_year(line, input.forecast_run_utc));
                }
            }
        }
    }
    if input.coastlines_visible {
        push(NATURAL_EARTH.to_owned());
    }
    for archive in &input.archives {
        if let Some(text) = archive.attribution.map(str::trim).filter(|a| !a.is_empty()) {
            push(text.to_owned());
        }
    }
    push(MODIFIED.to_owned());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zarr_terms_split_valid_times_at_the_one_hour_boundary_and_group_coverage() {
        let segments = zarr_terms_segments(
            &[
                "2026-01-01T10:59:59Z".to_owned(),
                "2026-01-01T11:00:00Z".to_owned(),
                "2026-01-01T11:00:01Z".to_owned(),
                "2026-01-01T12:00:00Z".to_owned(),
            ],
            "2026-01-01T12:00:00Z",
        )
        .expect("valid times");
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].kind, ZarrLicenseKind::Historical);
        assert_eq!(
            segments[0].valid_times_utc,
            ["2026-01-01T10:59:59Z", "2026-01-01T11:00:00Z"]
        );
        assert_eq!(segments[0].terms, ZARR_HISTORICAL_TERMS);
        assert_eq!(segments[1].kind, ZarrLicenseKind::Realtime);
        assert_eq!(
            segments[1].valid_times_utc,
            ["2026-01-01T11:00:01Z", "2026-01-01T12:00:00Z"]
        );
        assert_eq!(segments[1].terms, ZARR_REALTIME_TERMS);
        assert_eq!(segments[1].attribution, ZARR_ATTRIBUTION);
        assert_eq!(segments[1].modifications, [ZARR_REALTIME_MODIFICATION]);
        assert!(zarr_has_realtime(&segments));
        let mixed = zarr_summary_terms(&segments);
        assert!(mixed.contains(ZARR_HISTORICAL_TERMS));
        assert!(mixed.contains(ZARR_REALTIME_TERMS));
        assert!(mixed.contains("redistribution"));
        assert_eq!(zarr_summary_terms(&segments[..1]), ZARR_HISTORICAL_TERMS);
        let realtime_only = zarr_summary_terms(&segments[1..]);
        assert!(!realtime_only.contains(ZARR_HISTORICAL_TERMS));
        assert!(realtime_only.contains(ZARR_REALTIME_TERMS));
    }

    #[test]
    fn zarr_terms_reject_invalid_times_and_allow_empty_coverage() {
        assert!(zarr_terms_segments(&["not a time".to_owned()], "2026-01-01T12:00:00Z").is_err());
        assert!(
            zarr_terms_segments(&[], "2026-01-01T12:00:00Z")
                .expect("valid evaluation")
                .is_empty()
        );
    }

    #[test]
    fn forecast_and_coastlines_substitute_run_year_in_contracted_order() {
        let lines = attribution_lines(&AttributionInput {
            forecast_visible: true,
            forecast_run_utc: Some("2024-07-15T12:00:00Z"),
            forecast_attribution: &[],
            coastlines_visible: true,
            archives: vec![],
        });
        assert_eq!(
            lines,
            [
                OPEN_METEO.to_owned(),
                ECMWF_TEMPLATE.replace("<run year>", "2024"),
                NATURAL_EARTH.to_owned(),
                MODIFIED.to_owned(),
            ]
        );
    }

    #[test]
    fn catalog_attribution_templates_substitute_run_year_and_keep_map_modified_footer() {
        let catalog_lines = vec![
            OPEN_METEO.to_owned(),
            "Copyright © <run year> Custom Provider".to_owned(),
            "Modified: nearest-point sampling and regional tile rasterisation by omobench"
                .to_owned(),
        ];
        let lines = attribution_lines(&AttributionInput {
            forecast_visible: true,
            forecast_run_utc: Some("2025-01-01T00:00:00Z"),
            forecast_attribution: &catalog_lines,
            coastlines_visible: false,
            archives: vec![],
        });
        assert_eq!(
            lines,
            [
                OPEN_METEO.to_owned(),
                "Copyright © 2025 Custom Provider".to_owned(),
                MODIFIED.to_owned(),
            ]
        );
    }

    #[test]
    fn archive_attribution_is_surfaced_deduplicated_and_absent_metadata_is_omitted() {
        let lines = attribution_lines(&AttributionInput {
            forecast_visible: false,
            forecast_run_utc: None,
            forecast_attribution: &[],
            coastlines_visible: false,
            archives: vec![
                ArchiveAttribution {
                    file_name: "a.pmtiles",
                    attribution: Some("© Somebody"),
                },
                ArchiveAttribution {
                    file_name: "b.pmtiles",
                    attribution: Some("© Somebody"),
                },
                ArchiveAttribution {
                    file_name: "c.pmtiles",
                    attribution: Some("  "),
                },
                ArchiveAttribution {
                    file_name: "d.pmtiles",
                    attribution: None,
                },
            ],
        });
        assert_eq!(lines, ["© Somebody", MODIFIED]);
    }

    #[test]
    fn a_hidden_forecast_drops_the_data_attribution() {
        let lines = attribution_lines(&AttributionInput::default());
        assert_eq!(lines, [MODIFIED]);
    }
}
