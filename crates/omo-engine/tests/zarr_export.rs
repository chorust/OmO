use std::{fs, path::Path};

use omo_engine::{
    conn::BootstrappedConn,
    export::{export_map_png_with_zarr, export_sql_with_rows, sidecar_path},
    test_support::new_unbootstrapped_conn,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const EVALUATED: &str = "2026-01-01T12:00:00Z";

fn snapshot(valid_times: &[&str]) -> Value {
    let times: Vec<String> = valid_times.iter().map(|time| (*time).to_owned()).collect();
    let segments = omo_protocol::attribution::zarr_terms_segments(&times, EVALUATED).unwrap();
    let terms = omo_protocol::attribution::zarr_summary_terms(&segments);
    json!({
        "provider": "WeatherNext 3 by Google DeepMind",
        "dataset": "WeatherNext 3",
        "group": "res_0p1",
        "attribution": "WeatherNext 3 by Google DeepMind",
        "terms": terms,
        "evaluated_at_utc": EVALUATED,
        "requested_run": "latest_complete",
        "reference_time_utc": "2026-01-01T00:00:00Z",
        "window": {"start_h": 1, "end_h": 24},
        "valid_times_utc": times,
        "metrics": [{"group": "res_0p1", "array_name": "t2m_mean", "variable": "t2m", "statistic": "mean"}],
        "manifest_id": "a".repeat(64),
        "objects": [{"bucket": "weather", "key": "manifest.json", "generation": "1", "size": 10}],
        "checked_at_utc": "2026-01-01T11:30:00Z",
        "sampling": {"method": "bilinear"},
        "transformations": ["regional sampling"],
        "terms_segments": segments
    })
}

fn assert_private(value: &Value) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                let lower = key.to_ascii_lowercase();
                assert!(
                    ![
                        "token",
                        "credential",
                        "principal",
                        "user",
                        "identity",
                        "secret",
                        "password"
                    ]
                    .iter()
                    .any(|needle| lower.contains(needle)),
                    "sensitive field: {key}"
                );
                assert_private(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_private(item);
            }
        }
        _ => {}
    }
}

fn assert_sidecar(
    path: &Path,
    format: &str,
    schema: &str,
    bytes: &[u8],
    expected: &[(&str, &[&str])],
) {
    let sidecar: Value = serde_json::from_slice(&fs::read(sidecar_path(path)).unwrap()).unwrap();
    assert_eq!(sidecar["schema"], schema);
    assert_eq!(
        sidecar["data"]["file"],
        path.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(sidecar["data"]["format"], format);
    assert_eq!(
        sidecar["data"]["sha256"],
        format!("{:x}", Sha256::digest(bytes))
    );
    assert_eq!(sidecar["zarr"]["manifest_id"], "a".repeat(64));
    assert_eq!(sidecar["zarr"]["objects"][0]["bucket"], "weather");
    assert_eq!(sidecar["zarr"]["objects"][0]["key"], "manifest.json");
    assert_eq!(
        sidecar["zarr"]["valid_times_utc"].as_array().unwrap().len(),
        expected.iter().map(|(_, times)| times.len()).sum::<usize>()
    );
    let segments = sidecar["zarr"]["terms_segments"].as_array().unwrap();
    assert_eq!(segments.len(), expected.len());
    for (segment, (kind, times)) in segments.iter().zip(expected) {
        assert_eq!(segment["kind"], *kind);
        assert_eq!(segment["valid_times_utc"], json!(times));
    }
    assert_private(&sidecar);
}

#[test]
fn sql_csv_and_parquet_preserve_all_zarr_terms_classes_without_private_fields() {
    let dir = tempdir().unwrap();
    let conn: BootstrappedConn = new_unbootstrapped_conn().unwrap();
    let cases: [(&str, &[&str], &[(&str, &[&str])]); 3] = [
        (
            "historical",
            &["2026-01-01T10:59:59Z", "2026-01-01T11:00:00Z"],
            &[(
                "historical",
                &["2026-01-01T10:59:59Z", "2026-01-01T11:00:00Z"],
            )],
        ),
        (
            "realtime",
            &["2026-01-01T11:00:01Z", "2026-01-01T12:00:00Z"],
            &[(
                "realtime",
                &["2026-01-01T11:00:01Z", "2026-01-01T12:00:00Z"],
            )],
        ),
        (
            "mixed",
            &[
                "2026-01-01T10:00:00Z",
                "2026-01-01T11:00:00Z",
                "2026-01-01T11:00:01Z",
            ],
            &[
                (
                    "historical",
                    &["2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"],
                ),
                ("realtime", &["2026-01-01T11:00:01Z"]),
            ],
        ),
    ];
    for (case, times, expected) in cases {
        for (format, extension) in [("csv", "csv"), ("parquet", "parquet")] {
            let target = dir.path().join(format!("{case}.{extension}"));
            export_sql_with_rows(
                &conn,
                "SELECT 1 AS value",
                &target,
                format,
                json!({"zarr": snapshot(times)}),
                false,
                Some(1),
            )
            .unwrap();
            assert_sidecar(
                &target,
                &format.to_ascii_uppercase(),
                "omo-export-sidecar/1",
                &fs::read(&target).unwrap(),
                expected,
            );
        }
    }
}

#[test]
fn png_attribution_and_rejected_or_failed_exports_have_atomic_publication() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("map.png");
    let png = b"png bytes";
    let times = [
        "2026-01-01T10:00:00Z",
        "2026-01-01T11:00:00Z",
        "2026-01-01T11:00:01Z",
    ];
    let expected = [
        (
            "historical",
            &["2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"] as &[&str],
        ),
        ("realtime", &["2026-01-01T11:00:01Z"] as &[&str]),
    ];
    export_map_png_with_zarr(
        &target,
        png,
        Some(snapshot(&times)),
        |hash| {
            json!({
                "schema": omo_protocol::export::SIDECAR_SCHEMA_V4,
                "data": {"file": "map.png", "format": "PNG", "sha256": hash}
            })
        },
        false,
        |_| {},
        |_| Ok(()),
    )
    .unwrap();
    assert_sidecar(&target, "PNG", "omo-export-sidecar/4", png, &expected);

    for (name, zarr, fail_commit) in [
        ("invalid", Some(json!({"provider":"incomplete"})), false),
        ("failed", Some(snapshot(&times)), true),
    ] {
        let rejected = dir.path().join(format!("{name}.png"));
        let result = export_map_png_with_zarr(
            &rejected,
            png,
            zarr,
            |_| json!({"schema": omo_protocol::export::SIDECAR_SCHEMA_V4}),
            false,
            |_| {},
            |_| {
                if fail_commit {
                    Err(std::io::Error::other("injected commit failure"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_err());
        assert!(!rejected.exists());
        assert!(!sidecar_path(&rejected).exists());
        assert!(!dir.path().join(format!(".{name}.png.omo-tmp")).exists());
    }

    let interrupted = dir.path().join("interrupted.png");
    let result = export_map_png_with_zarr(
        &interrupted,
        png,
        Some(snapshot(&times)),
        |hash| {
            json!({
                "schema": omo_protocol::export::SIDECAR_SCHEMA_V4,
                "data": {"file": "interrupted.png", "format": "PNG", "sha256": hash}
            })
        },
        false,
        |_| {},
        |step| {
            if step == omo_engine::export::ExportStep::DataMoved {
                Err(std::io::Error::other("injected post-data write failure"))
            } else {
                Ok(())
            }
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&interrupted).unwrap(), png);
    assert!(!sidecar_path(&interrupted).exists());
}

#[test]
fn parse_zarr_attribution_rejects_cc_by_terms_for_realtime_or_mixed_windows() {
    let mut mixed = snapshot(&["2026-01-01T10:00:00Z", "2026-01-01T12:00:00Z"]);
    assert!(omo_engine::export::parse_zarr_attribution(&mixed).is_ok());
    mixed["terms"] = json!(omo_protocol::attribution::ZARR_HISTORICAL_TERMS);
    assert!(omo_engine::export::parse_zarr_attribution(&mixed).is_err());
}
