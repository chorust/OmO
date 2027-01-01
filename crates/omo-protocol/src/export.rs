//! Shared export transaction constants, recovery, and path helpers.

pub mod recovery;

use std::path::{Path, PathBuf};

/// Marker written to `.omo-owner` inside every export staging directory.
pub const STAGING_OWNER_MARKER: &[u8] = b"omo-export-staging/1\n";

/// Schema identifier stored in `<target>.omo.json` export provenance sidecars (M0).
pub const SIDECAR_SCHEMA: &str = "omo-export-sidecar/1";
/// M1 export provenance sidecar schema.
pub const SIDECAR_SCHEMA_V2: &str = "omo-export-sidecar/2";

/// M2 composite map PNG export provenance sidecar schema.
pub const SIDECAR_SCHEMA_V3: &str = "omo-export-sidecar/3";
/// Composite map export provenance sidecar schema with source and compute provenance.
pub const SIDECAR_SCHEMA_V4: &str = "omo-export-sidecar/4";
/// Materialized snapshot sidecar schema (feature 004).
pub const SNAPSHOT_SIDECAR_SCHEMA: &str = "omo-snapshot-sidecar/1";

/// Data identity and dimensions stored at the stable `/data` sidecar path.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportDataV4 {
    pub file: String,
    pub sha256: String,
    pub format: String,
    pub width: u32,
    pub height: u32,
}

/// Provenance recorded for one source contributing to an exported view.
///
/// Decoder and decode statistics remain JSON values until their shared protocol types are
/// available. Source order is preserved by the containing sidecar's `Vec`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportSourceV4 {
    pub source_id: String,
    pub source_hash: String,
    pub kind: String,
    pub provenance: crate::map::ValueProvenance,
    pub decoder: serde_json::Value,
    pub content_sha256s: Vec<String>,
    pub decode_stats: serde_json::Value,
}

/// Optional WeatherNext Zarr source and license metadata attached to export sidecars.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportZarrAttribution {
    pub provider: String,
    pub dataset: String,
    pub group: String,
    pub attribution: String,
    pub terms: String,
    pub evaluated_at_utc: String,
    pub requested_run: String,
    pub reference_time_utc: String,
    pub window: crate::zarr::ZarrLeadWindow,
    pub valid_times_utc: Vec<String>,
    pub metrics: Vec<serde_json::Value>,
    pub manifest_id: String,
    pub objects: Vec<crate::zarr::ObjectVersion>,
    pub checked_at_utc: String,
    pub sampling: serde_json::Value,
    pub transformations: Vec<String>,
    pub terms_segments: Vec<crate::attribution::ZarrTermsSegment>,
}

/// Composite export sidecar metadata for `omo-export-sidecar/4`.
///
/// The top-level `schema` and `data.sha256` fields retain the paths consumed by export recovery.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportSidecarV4 {
    pub schema: String,
    pub data: ExportDataV4,
    pub sources: Vec<ExportSourceV4>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_graph: Option<serde_json::Value>,
    pub propagated_provenance: crate::map::ValueProvenance,
    /// Present only when the export includes a native Zarr source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zarr: Option<ExportZarrAttribution>,
}

/// Return true if `schema` is a supported export or snapshot sidecar schema.
pub fn is_supported_sidecar_schema(schema: &str) -> bool {
    schema == SIDECAR_SCHEMA
        || schema == SIDECAR_SCHEMA_V2
        || schema == SIDECAR_SCHEMA_V3
        || schema == SIDECAR_SCHEMA_V4
        || schema == SNAPSHOT_SIDECAR_SCHEMA
}

/// Filename suffix appended to an export target to name its provenance sidecar.
pub const SIDECAR_SUFFIX: &str = ".omo.json";

/// Return the provenance sidecar path `<target>.omo.json` beside `target`.
pub fn sidecar_path(target: &Path) -> PathBuf {
    let mut path = target.as_os_str().to_os_string();
    path.push(SIDECAR_SUFFIX);
    path.into()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use crate::map::ValueProvenance;

    use super::{
        ExportDataV4, ExportSidecarV4, ExportSourceV4, ExportZarrAttribution, SIDECAR_SCHEMA,
        SIDECAR_SCHEMA_V2, SIDECAR_SCHEMA_V3, SIDECAR_SCHEMA_V4, SNAPSHOT_SIDECAR_SCHEMA,
        is_supported_sidecar_schema, sidecar_path,
    };

    #[test]
    fn sidecar_path_appends_suffix_to_target() {
        assert_eq!(
            sidecar_path(Path::new("/tmp/report.csv")),
            Path::new("/tmp/report.csv.omo.json")
        );
    }

    #[test]
    fn supported_sidecar_schemas_accept_export_v1_through_v4_and_snapshot_v1() {
        for schema in [
            SIDECAR_SCHEMA,
            SIDECAR_SCHEMA_V2,
            SIDECAR_SCHEMA_V3,
            SIDECAR_SCHEMA_V4,
            SNAPSHOT_SIDECAR_SCHEMA,
        ] {
            assert!(
                is_supported_sidecar_schema(schema),
                "unexpected rejection: {schema}"
            );
        }

        for schema in [
            "omo-export-sidecar/0",
            "omo-export-sidecar/5",
            "omo-export-sidecar/4/",
            "omo-snapshot-sidecar/2",
            "unrecognized-sidecar/1",
        ] {
            assert!(
                !is_supported_sidecar_schema(schema),
                "unexpected acceptance: {schema}"
            );
        }
    }

    #[test]
    fn sidecar_v4_zarr_metadata_is_optional_without_changing_recovery_digest() {
        let mut sidecar: ExportSidecarV4 = serde_json::from_value(json!({
            "schema": SIDECAR_SCHEMA_V4,
            "data": {"file":"map.png","sha256":"fixed-digest","format":"png","width":2,"height":3},
            "sources": [],
            "propagated_provenance":"encoded_numeric"
        }))
        .expect("decode older sidecar without zarr metadata");
        assert!(sidecar.zarr.is_none());
        let value = serde_json::to_value(&sidecar).expect("serialize old sidecar");
        assert!(value.get("zarr").is_none());
        assert_eq!(
            value
                .pointer("/data/sha256")
                .and_then(serde_json::Value::as_str),
            Some("fixed-digest")
        );

        sidecar.zarr = Some(ExportZarrAttribution {
            provider: "Google DeepMind".to_owned(),
            dataset: crate::zarr::ZARR_STATISTICS_ROOT.to_owned(),
            group: "res_0p1".to_owned(),
            attribution: crate::attribution::ZARR_ATTRIBUTION.to_owned(),
            terms: "mixed".to_owned(),
            evaluated_at_utc: "2026-01-01T12:00:00Z".to_owned(),
            requested_run: "latest".to_owned(),
            reference_time_utc: "2026-01-01T00:00:00Z".to_owned(),
            window: crate::zarr::ZarrLeadWindow {
                start_h: 1,
                end_h: 2,
            },
            valid_times_utc: vec![
                "2026-01-01T11:30:00Z".to_owned(),
                "2026-01-01T12:00:00Z".to_owned(),
            ],
            metrics: vec![json!({"array_name":"temperature_2m_mean","unit":"K"})],
            manifest_id: "manifest-hash".to_owned(),
            objects: vec![],
            checked_at_utc: "2026-01-01T11:00:00Z".to_owned(),
            sampling: json!({"kind":"stations"}),
            transformations: vec![],
            terms_segments: vec![],
        });
        let value = serde_json::to_value(&sidecar).expect("serialize Zarr sidecar");
        assert_eq!(value["zarr"]["provider"], "Google DeepMind");
        assert_eq!(
            value["zarr"]["valid_times_utc"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(
            value
                .pointer("/data/sha256")
                .and_then(serde_json::Value::as_str),
            Some("fixed-digest")
        );
    }

    #[test]
    fn sidecar_v4_serializes_provenance_and_preserves_recovery_fields() {
        let sidecar = ExportSidecarV4 {
            schema: SIDECAR_SCHEMA_V4.to_owned(),
            data: ExportDataV4 {
                file: "map.png".to_owned(),
                sha256: "0123456789abcdef".to_owned(),
                format: "png".to_owned(),
                width: 640,
                height: 480,
            },
            sources: vec![ExportSourceV4 {
                source_id: "terrain".to_owned(),
                source_hash: "source-hash".to_owned(),
                kind: "web_tile".to_owned(),
                provenance: ValueProvenance::EncodedNumeric,
                decoder: json!({"kind":"linear_rgb", "weights":[0.1,0.2,0.3], "offset":-1000.0}),
                content_sha256s: vec!["tile-hash".to_owned()],
                decode_stats: json!({"total_px":256, "valid_px":250}),
            }],
            compute_graph: Some(json!({"output_node":"difference", "nodes":[]})),
            propagated_provenance: ValueProvenance::PaletteDecoded,
            zarr: None,
        };

        let value = serde_json::to_value(&sidecar).expect("serialize sidecar v4");
        assert_eq!(value["schema"], SIDECAR_SCHEMA_V4);
        assert_eq!(
            value["data"],
            json!({
                "file":"map.png",
                "sha256":"0123456789abcdef",
                "format":"png",
                "width":640,
                "height":480
            })
        );
        assert_eq!(
            value
                .pointer("/data/sha256")
                .and_then(serde_json::Value::as_str),
            Some("0123456789abcdef"),
            "export recovery reads the digest from the stable /data/sha256 path"
        );
        assert_eq!(
            value["sources"][0],
            json!({
                "source_id":"terrain",
                "source_hash":"source-hash",
                "kind":"web_tile",
                "provenance":"encoded_numeric",
                "decoder":{"kind":"linear_rgb", "weights":[0.1,0.2,0.3], "offset":-1000.0},
                "content_sha256s":["tile-hash"],
                "decode_stats":{"total_px":256, "valid_px":250}
            })
        );
        assert_eq!(
            value["compute_graph"],
            json!({"output_node":"difference", "nodes":[]})
        );
        assert_eq!(value["propagated_provenance"], "palette_decoded");
        assert!(is_supported_sidecar_schema(
            value["schema"].as_str().expect("serialized schema")
        ));
        assert_eq!(
            serde_json::from_value::<ExportSidecarV4>(value).expect("deserialize sidecar v4"),
            sidecar
        );

        let mut sidecar_without_graph = sidecar;
        sidecar_without_graph.compute_graph = None;
        let value =
            serde_json::to_value(sidecar_without_graph).expect("serialize sidecar without graph");
        assert!(value.get("compute_graph").is_none());
    }
}
