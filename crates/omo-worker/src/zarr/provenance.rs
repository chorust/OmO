//! Worker-trusted Zarr export provenance sidecar construction.

use omo_protocol::attribution::{ZARR_ATTRIBUTION, zarr_summary_terms, zarr_terms_segments};

pub struct ZarrProvenanceInput {
    pub manifest_id: String,
    pub objects: Vec<omo_protocol::zarr::ObjectVersion>,
    pub group: omo_protocol::zarr::ZarrGroup,
    pub reference_time_utc: String,
    pub window: omo_protocol::zarr::ZarrLeadWindow,
    pub metrics: Vec<omo_protocol::zarr::ZarrMetric>,
    pub metric_units: Vec<omo_protocol::series::ZarrMetricUnit>,
    pub valid_times_utc: Vec<String>,
    pub requested_run: String,
    pub checked_at_utc: String,
    pub sampling: serde_json::Value,
    pub transformations: Vec<String>,
}

/// Build trusted Zarr provenance for export sidecars from worker-verified bindings only.
/// License segments and top-level applicable terms are computed from the single export
/// evaluation instant (`evaluated_at_utc`), while `checked_at_utc` preserves the manifest
/// verification timestamp.
pub fn build_zarr_sidecar_json(input: ZarrProvenanceInput) -> Result<serde_json::Value, String> {
    let evaluated_at_utc = omo_protocol::utc::now_utc_rfc3339();
    build_zarr_sidecar_json_at(input, &evaluated_at_utc)
}

pub fn build_zarr_sidecar_json_at(
    input: ZarrProvenanceInput,
    evaluated_at_utc: &str,
) -> Result<serde_json::Value, String> {
    let terms_segments = zarr_terms_segments(&input.valid_times_utc, evaluated_at_utc)
        .map_err(|error| format!("cannot classify Zarr export license terms: {error}"))?;
    let terms = zarr_summary_terms(&terms_segments);
    let mut metrics_json = Vec::with_capacity(input.metrics.len());
    for metric in &input.metrics {
        let mut value = serde_json::to_value(metric).map_err(|error| error.to_string())?;
        if let (Some(obj), Some(unit)) = (
            value.as_object_mut(),
            input
                .metric_units
                .iter()
                .find(|unit| unit.array_name == metric.array_name),
        ) {
            obj.insert("source_unit".to_owned(), serde_json::json!(unit.source_unit));
            obj.insert(
                "display_unit".to_owned(),
                serde_json::json!(unit.display_unit),
            );
            if let Some(conversion) = &unit.conversion {
                obj.insert("conversion".to_owned(), serde_json::json!(conversion));
            }
        }
        metrics_json.push(value);
    }
    let attr = omo_protocol::export::ExportZarrAttribution {
        provider: "Google DeepMind".to_owned(),
        dataset: omo_protocol::zarr::ZARR_STATISTICS_ROOT.to_owned(),
        group: input.group.as_str().to_owned(),
        attribution: ZARR_ATTRIBUTION.to_owned(),
        terms,
        evaluated_at_utc: evaluated_at_utc.to_owned(),
        requested_run: input.requested_run,
        reference_time_utc: input.reference_time_utc,
        window: input.window,
        valid_times_utc: input.valid_times_utc,
        metrics: metrics_json,
        manifest_id: input.manifest_id,
        objects: input.objects,
        checked_at_utc: input.checked_at_utc,
        sampling: input.sampling,
        transformations: input.transformations,
        terms_segments,
    };
    let value = serde_json::to_value(&attr).map_err(|error| error.to_string())?;
    // Pre-validate so a provenance defect aborts before any file staging begins.
    omo_engine::export::parse_zarr_attribution(&value).map_err(|error| error.to_string())?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::{
        attribution::{ZARR_HISTORICAL_TERMS, ZARR_REALTIME_TERMS},
        series::ZarrMetricUnit,
        zarr::{ObjectVersion, ZarrGroup, ZarrLeadWindow, ZarrMetric, ZarrStatistic},
    };

    fn sample_input(valid_times: &[&str]) -> ZarrProvenanceInput {
        ZarrProvenanceInput {
            manifest_id: "a".repeat(64),
            objects: vec![ObjectVersion {
                bucket: "weathernext_3_0_0_statistics".into(),
                key: "zarr/predictions.zarr/res_0p1/zarr.json".into(),
                generation: "1".into(),
                size: 128,
            }],
            group: ZarrGroup::Res0p1,
            reference_time_utc: "2026-12-22T00:00:00Z".into(),
            window: ZarrLeadWindow {
                start_h: 1,
                end_h: 48,
            },
            metrics: vec![ZarrMetric {
                group: ZarrGroup::Res0p1,
                array_name: "temperature_2m_mean".into(),
                variable: "temperature_2m".into(),
                statistic: ZarrStatistic::Mean,
            }],
            metric_units: vec![ZarrMetricUnit {
                array_name: "temperature_2m_mean".into(),
                source_unit: "K".into(),
                display_unit: "K".into(),
                conversion: None,
            }],
            valid_times_utc: valid_times.iter().map(|s| (*s).to_owned()).collect(),
            requested_run: "explicit".into(),
            checked_at_utc: "2026-12-22T01:00:00Z".into(),
            sampling: serde_json::json!({"kind": "station_series"}),
            transformations: vec!["sql_derived".into()],
        }
    }

    #[test]
    fn zarr_provenance_sets_terms_from_segments_and_preserves_checked_at_utc() {
        let hist = build_zarr_sidecar_json_at(
            sample_input(&["2026-12-22T01:00:00Z"]),
            "2026-12-22T12:00:00Z",
        )
        .unwrap();
        assert_eq!(hist["terms"], ZARR_HISTORICAL_TERMS);
        assert_eq!(hist["checked_at_utc"], "2026-12-22T01:00:00Z");
        assert_eq!(hist["evaluated_at_utc"], "2026-12-22T12:00:00Z");
        assert_eq!(hist["transformations"], serde_json::json!(["sql_derived"]));

        let rt = build_zarr_sidecar_json_at(
            sample_input(&["2026-12-22T12:00:00Z"]),
            "2026-12-22T12:00:00Z",
        )
        .unwrap();
        assert!(rt["terms"].as_str().unwrap().contains(ZARR_REALTIME_TERMS));
        assert!(!rt["terms"].as_str().unwrap().contains(ZARR_HISTORICAL_TERMS));

        let mixed = build_zarr_sidecar_json_at(
            sample_input(&["2026-12-22T01:00:00Z", "2026-12-22T12:00:00Z"]),
            "2026-12-22T12:00:00Z",
        )
        .unwrap();
        let mixed_terms = mixed["terms"].as_str().unwrap();
        assert!(mixed_terms.contains(ZARR_HISTORICAL_TERMS));
        assert!(mixed_terms.contains(ZARR_REALTIME_TERMS));
        assert!(mixed_terms.contains("redistribution"));
    }
}
