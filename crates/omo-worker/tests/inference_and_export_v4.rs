use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    sync::Arc,
    time::Duration,
};

use omo_engine::{
    block_arena::BlockArenaWriter,
    export::export_map_png,
    map::{
        CachedField, GridValues,
        compose_export::{self, Composed},
        raster::RegularGrid,
    },
    source::SourceRegistry,
};
use omo_protocol::{
    data_source::{
        BlockPixelFormat, BlockTransport, DataSourceSpec, GridGeometry,
        InferenceTensorPublishRequest, InferenceTensorPublishResult, NumericBlockRef, ScalarDtype,
        ValueDecoderSpec,
    },
    export::{SIDECAR_SCHEMA_V4, recovery::is_saved, sidecar_path},
    map::{
        ExportColorScale, ExportForecast, ExportLayer, ExportLayerKind, ExportViewport, FieldStats,
        MapBbox, MapExportRequest, SourceLayout, ValueProvenance,
    },
};
use omo_worker::{local_http::LocalHttpServer, proxy::TileProxy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn http_get(
    server: &LocalHttpServer,
    path: &str,
    authorization: Option<&str>,
) -> (u16, String, Vec<u8>) {
    let port = server
        .metadata()
        .base_url
        .rsplit(':')
        .next()
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let mut stream = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n").unwrap();
    if let Some(auth) = authorization {
        write!(stream, "Authorization: {auth}\r\n").unwrap();
    }
    stream.write_all(b"Connection: close\r\n\r\n").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw[..split].to_vec()).unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let etag = head
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .unwrap_or_default()
        .to_owned();
    (status, etag, raw[split + 4..].to_vec())
}

#[test]
fn inference_tensor_publish_request_is_additive_and_contains_no_raw_tensor_values() {
    let request = InferenceTensorPublishRequest {
        source_id: "forecast-model".into(),
        frame_revision: 10,
        payload_path: "/tmp/frame.f32".into(),
        width: 32,
        height: 16,
        bbox: MapBbox {
            lat_min: 30.0,
            lat_max: 60.0,
            lon_spans: vec![[-10.0, 20.0]],
        },
        little_endian_f32: true,
    };
    let value = serde_json::to_value(request).unwrap();
    assert!(value.get("values").is_none());
    assert_eq!(value["frame_revision"], 10);
    assert_eq!(value["little_endian_f32"], true);
}

#[test]
fn sidecar_v4_is_the_export_commit_schema() {
    let sidecar = json!({
        "schema": SIDECAR_SCHEMA_V4,
        "data": {"sha256": "a".repeat(64)},
        "sources": [{
            "source_id": "forecast-model",
            "source_hash": "b".repeat(64),
            "kind": "inference_tensor",
            "provenance": "native_numeric",
            "decoder": {"kind": "identity_float"},
            "content_sha256s": ["c".repeat(64)],
            "decode_stats": {}
        }],
        "compute_graph": null,
        "propagated_provenance": "native_numeric"
    });
    assert_eq!(sidecar["schema"], SIDECAR_SCHEMA_V4);
    assert_eq!(sidecar["sources"][0]["provenance"], "native_numeric");
    assert!(sidecar["data"]["sha256"].as_str().unwrap().len() == 64);
}

#[test]
fn inference_result_round_trips_block_metadata() {
    let value = json!({
        "request_id": 4,
        "source_id": "model",
        "frame_revision": 2,
        "block": {
            "block_id": "model-frame-2",
            "source_id": "model",
            "generation": 1,
            "provenance": "native_numeric",
            "geometry": {"kind": "regular_lon_lat", "bbox": {"lat_min": 0.0, "lat_max": 1.0, "lon_spans": [[0.0, 1.0]]}, "width": 1, "height": 1, "lat_ascending": true},
            "pixel_format": "r32_float",
            "decoder": {"kind": "identity_float", "dtype": "f32", "scale": 1.0, "offset": 0.0},
            "transport": {"kind": "local_http", "path": "/v1/blocks/model-frame-2", "byte_len": 4},
            "content_sha256": "a".repeat(64)
        }
    });
    let result: InferenceTensorPublishResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.frame_revision, 2);
    assert_eq!(
        result.block.transport,
        BlockTransport::LocalHttp {
            path: "/v1/blocks/model-frame-2".into(),
            byte_len: 4
        }
    );
}

#[test]
fn inference_tensor_streams_ten_frames_without_rgba_and_serves_latest_over_local_http() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = SourceRegistry::new();
    registry
        .register(
            "ai_model",
            DataSourceSpec::InferenceTensor {
                model_id: "wind_net".into(),
                run_id: "run-01".into(),
                output_name: "u10".into(),
            },
        )
        .unwrap();
    let proxy = Arc::new(TileProxy::open(dir.path(), true, 1024 * 1024).unwrap());
    let (server, handle) = LocalHttpServer::bind(proxy).unwrap();
    let mut arena = BlockArenaWriter::new(dir.path(), 1).unwrap();

    let mut last_bytes = Vec::new();
    let mut last_digest = String::new();
    for rev in 1u64..=10 {
        let frame_values = [rev as f32, rev as f32 + 0.5, f32::NAN, rev as f32 * 2.0];
        let payload: Vec<u8> = frame_values
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let block_id = format!("ai_model-frame-{rev}");
        let (transport, content_sha256) = arena.append(&block_id, &payload).unwrap();
        let block = NumericBlockRef {
            block_id: block_id.clone(),
            source_id: "ai_model".into(),
            generation: 1,
            provenance: ValueProvenance::NativeNumeric,
            geometry: GridGeometry::RegularLonLat {
                bbox: MapBbox {
                    lat_min: 20.0,
                    lat_max: 40.0,
                    lon_spans: vec![[100.0, 120.0]],
                },
                width: 2,
                height: 2,
                lat_ascending: true,
            },
            pixel_format: BlockPixelFormat::R32Float,
            decoder: ValueDecoderSpec::IdentityFloat {
                dtype: ScalarDtype::F32,
                scale: 1.0,
                offset: 0.0,
                no_data: None,
            },
            transport,
            content_sha256: content_sha256.clone(),
            source_object: None,
            snapshot_id: None,
        };
        handle.register_block(block.clone()).unwrap();
        registry.replace_frame("ai_model", block).unwrap();
        last_bytes = payload;
        last_digest = content_sha256;
    }

    let entries: Vec<String> = fs::read_dir(dir.path().join("results/g1"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["blocks.arena"]);
    assert!(entries.iter().all(|name| !name.ends_with(".rgba")));

    let active_blocks = registry.get("ai_model").unwrap().blocks();
    assert_eq!(active_blocks.len(), 1);
    assert_eq!(active_blocks[0].block_id, "ai_model-frame-10");

    let path = handle.block_path("ai_model-frame-10");
    let (status, _, _) = http_get(&server, &path, None);
    assert_eq!(status, 401);

    let bearer = format!("Bearer {}", server.metadata().token);
    let (status, etag, body) = http_get(&server, &path, Some(&bearer));
    assert_eq!(status, 200);
    assert_eq!(etag, format!("\"{last_digest}\""));
    assert_eq!(body, last_bytes);
}

#[test]
fn export_sidecar_v4_commits_atomically_with_real_hashes_stats_and_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("composite-v4.png");
    let field = CachedField {
        field_id: "forecast".into(),
        entry_id: "ecmwf_ifs.temperature_2m".into(),
        reference_time_utc: "2026-12-16T00:00:00Z".into(),
        valid_time_utc: "2026-12-16T06:00:00Z".into(),
        variable: "temperature_2m".into(),
        unit: "K".into(),
        source_layout: SourceLayout::DataSpatial,
        source_object: "s3://fixture/forecast.om".into(),
        object_version: None,
        coverage: MapBbox {
            lat_min: 10.0,
            lat_max: 50.0,
            lon_spans: vec![[90.0, 130.0]],
        },
        values: GridValues::Regular(RegularGrid {
            lat_top: 50.0,
            lon_west: 90.0,
            dlat: 40.0,
            dlon: 40.0,
            nx: 2,
            ny: 2,
            values: vec![280.0, 285.0, f32::NAN, 290.0],
        }),
        stats: FieldStats {
            valid_count: 3,
            min: 280.0,
            max: 290.0,
            unit: "K".into(),
        },
    };
    let req = MapExportRequest {
        revision: 1,
        field_id: Some("forecast".into()),
        viewport: ExportViewport {
            center_lat: 30.0,
            center_lon: 110.0,
            zoom: 3,
            width: 320,
            height: 240,
        },
        stations: Vec::new(),
        stations_sha256: None,
        catalog_entry: "ecmwf_ifs.temperature_2m".into(),
        catalog_version: "2026-12-16.1".into(),
        forecast: Some(ExportForecast {
            reference_time_utc: "2026-12-16T00:00:00Z".into(),
            cycle: "00".into(),
            valid_time_utc: "2026-12-16T06:00:00Z".into(),
            source_layout: SourceLayout::DataSpatial,
            source_object: "s3://fixture/forecast.om".into(),
            object_version: None,
        }),
        color_scale: Some(ExportColorScale {
            palette: "viridis".into(),
            min: 275.0,
            max: 295.0,
            unit: "K".into(),
            locked: true,
        }),
        layers: vec![
            ExportLayer {
                id: "coast".into(),
                kind: ExportLayerKind::BuiltinCoastlines,
                path: None,
                opacity: 1.0,
            },
            ExportLayer {
                id: "forecast".into(),
                kind: ExportLayerKind::ForecastField,
                path: None,
                opacity: 0.85,
            },
        ],
        attribution: vec!["Synthetic V8 verification fixture".into()],
        title: "V8 composite export".into(),
        subtitle: "atomic sidecar v4".into(),
    };
    let composed: Composed =
        compose_export::compose(&req, Some(&field), &HashMap::new(), &mut || Ok(())).unwrap();
    let expected_forecast_sha = composed.forecast_content_sha256.clone().unwrap();
    assert_eq!(expected_forecast_sha.len(), 64);

    let graph = json!({
        "output_node": "s",
        "nodes": [{"kind": "sample", "id": "s", "source_id": "forecast", "interp": "bilinear"}]
    });
    let sha = export_map_png(
        &target,
        &composed.png,
        |png_sha| {
            compose_export::build_sidecar_with_sources(
                &req,
                &composed,
                png_sha,
                "composite-v4.png",
                json!({"channel": "community-signed"}),
                "2026-12-16T06:00:00Z",
                Some(graph.clone()),
                Some(ValueProvenance::NativeNumeric),
                None,
            )
        },
        false,
        |_| {},
        |_| Ok(()),
    )
    .unwrap();

    assert!(is_saved(&target).unwrap());
    let actual_sha = format!("{:x}", Sha256::digest(fs::read(&target).unwrap()));
    assert_eq!(sha, actual_sha);

    let sidecar_raw = fs::read_to_string(sidecar_path(&target)).unwrap();
    assert!(!sidecar_raw.contains("auth_profile"));
    assert!(!sidecar_raw.contains("Bearer "));
    let sidecar: Value = serde_json::from_str(&sidecar_raw).unwrap();
    assert_eq!(sidecar["schema"], SIDECAR_SCHEMA_V4);
    assert_eq!(sidecar["data"]["sha256"], actual_sha);
    assert_eq!(sidecar["propagated_provenance"], "native_numeric");
    assert_eq!(sidecar["compute_graph"], graph);

    let forecast_source = sidecar["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_id"] == "forecast")
        .unwrap();
    assert_eq!(
        forecast_source["content_sha256s"],
        json!([expected_forecast_sha])
    );
    assert_eq!(forecast_source["decode_stats"]["total_px"], 4);
    assert_eq!(forecast_source["decode_stats"]["valid_px"], 3);

    let dir_entries: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dir_entries.len(), 2, "{dir_entries:?}");
}
