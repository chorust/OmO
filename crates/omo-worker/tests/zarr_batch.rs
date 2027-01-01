#[allow(dead_code)]
#[path = "support/zarr.rs"]
mod zarr;

use omo_protocol::zarr::ObjectVersion;
use omo_worker::zarr::{
    planner::{ArrayLayout, MetricArray, plan_station_read_batches, plan_station_reads},
    reader::{Reader, Sample, Selection},
    stations::{Station, StationMatch, StationMatchResult, match_stations},
    store::{ByteRange, ObjectMetadata, RangeResponse, RangeStore, StoreError},
};
use std::sync::{Arc, Mutex};
use zarrs::{
    array::{ArrayBuilder, data_type},
    storage::{ReadableStorageTraits, store::MemoryStore},
};

fn matched(id: &str, latitude_index: usize, longitude_index: usize) -> StationMatch {
    StationMatch {
        station_id: id.to_owned(),
        latitude: latitude_index as f64,
        longitude: longitude_index as f64,
        result: StationMatchResult::Matched {
            latitude_index,
            longitude_index,
            grid_latitude: latitude_index as f64,
            grid_longitude: longitude_index as f64,
            distance_m: 0.0,
        },
    }
}

fn layout() -> MetricArray {
    MetricArray(ArrayLayout {
        array_name: "temperature".into(),
        shape: vec![2, 6, 8, 8],
        shard_shape: vec![1, 8, 8, 8],
        inner_shape: vec![1, 4, 2, 2],
        init_axis: 0,
        lead_axis: 1,
        latitude_axis: 2,
        longitude_axis: 3,
        init_index: 1,
        element_bytes: 4,
    })
}

#[derive(Clone)]
struct BatchRanges {
    object: ObjectMetadata,
    bytes: Vec<u8>,
    ranges: Arc<Mutex<Vec<ByteRange>>>,
}

impl RangeStore for BatchRanges {
    fn object_metadata(&self, _: &str) -> Result<ObjectMetadata, StoreError> {
        Ok(self.object.clone())
    }

    fn read_range(
        &self,
        _: &ObjectMetadata,
        range: ByteRange,
    ) -> Result<RangeResponse, StoreError> {
        self.ranges.lock().unwrap().push(range);
        let start = usize::try_from(range.start).map_err(|_| StoreError::InvalidRange)?;
        let end = usize::try_from(range.end_exclusive).map_err(|_| StoreError::InvalidRange)?;
        Ok(RangeResponse {
            range,
            bytes: self
                .bytes
                .get(start..end)
                .ok_or(StoreError::InvalidRange)?
                .to_vec(),
            crc32c: self.object.crc32c.clone(),
        })
    }
}

#[test]
fn station_matching_preserves_shared_cells_and_rejects_invalid_and_distant_stations() {
    use omo_worker::zarr::stations::UnmatchedReason;
    let stations = vec![
        Station {
            id: "a".into(),
            latitude: 10.0,
            longitude: 20.0,
        },
        Station {
            id: "b".into(),
            latitude: 10.0,
            longitude: 20.0,
        },
        Station {
            id: "bad-lat".into(),
            latitude: 91.0,
            longitude: 20.0,
        },
        Station {
            id: "far".into(),
            latitude: 50.0,
            longitude: 50.0,
        },
    ];
    let result = match_stations(&stations, &[10.0, 30.0], &[20.0, 40.0], 1_000.0).unwrap();
    assert_eq!(result[0].station_id, "a");
    assert_eq!(result[1].station_id, "b");
    assert_eq!(result[0].result, result[1].result);
    assert_eq!(
        result[2].result,
        StationMatchResult::Unmatched {
            reason: UnmatchedReason::InvalidLatitude
        }
    );
    assert_eq!(
        result[3].result,
        StationMatchResult::Unmatched {
            reason: UnmatchedReason::BeyondMaximumDistance
        }
    );
}

#[test]
fn three_spatially_separated_stations_batch_with_stable_order_and_narrow_window() {
    let stations = vec![
        matched("northwest", 0, 0),
        matched("center", 3, 3),
        matched("southeast", 7, 7),
    ];
    let metric = layout();
    // Select the contiguous sub-window [2, 3], not all six lead coordinates.
    let single = plan_station_reads(
        &stations,
        std::slice::from_ref(&metric),
        &[2, 3],
        usize::MAX,
    )
    .unwrap();
    let batches =
        plan_station_read_batches(&stations, std::slice::from_ref(&metric), &[2, 3], 300).unwrap();
    assert_eq!(batches.rows, single.rows);
    assert_eq!(batches.batches.iter().map(|p| p.rows).sum::<usize>(), 6);
    let emitted: Vec<_> = batches
        .batches
        .iter()
        .flat_map(|p| &p.scatter)
        .map(|s| (s.station_index, s.metric_index, s.lead_index))
        .collect();
    let expected: Vec<_> = single
        .scatter
        .iter()
        .map(|s| (s.station_index, s.metric_index, s.lead_index))
        .collect();
    assert_eq!(emitted, expected);
    assert_eq!(batches.output_bytes, single.output_bytes);
    assert!(batches.max_working_set_bytes <= 300);
}

#[test]
fn batch_planning_handles_final_partial_inner_block_and_deduplicates_shared_point() {
    let shared = vec![matched("station-1", 0, 0), matched("station-2", 0, 0)];
    let metric = layout();
    let leads = [4, 5]; // final 2-element tail of a 4-element inner chunk
    let individual =
        plan_station_reads(&shared, std::slice::from_ref(&metric), &leads, usize::MAX).unwrap();
    let batches =
        plan_station_read_batches(&shared, std::slice::from_ref(&metric), &leads, 300).unwrap();
    assert_eq!(batches.rows, individual.rows);
    let got: Vec<_> = batches
        .batches
        .iter()
        .flat_map(|p| &p.scatter)
        .map(|s| (s.station_index, s.lead_index, s.element_index))
        .collect();
    let expected: Vec<_> = individual
        .scatter
        .iter()
        .map(|s| (s.station_index, s.lead_index, s.element_index))
        .collect();
    assert_eq!(got, expected);
    assert_eq!(
        individual.chunks.len(),
        1,
        "shared grid point should decode each unique inner chunk once"
    );
    assert_eq!(batches.output_bytes, individual.output_bytes);
}

#[test]
fn batch_decodes_values_equal_to_single_station_reads() {
    const PATH: &str = "/res_0p1/temperature";
    const ROOT: &str = "zarr/predictions.zarr/";
    const BUCKET: &str = "weathernext_3_0_0_statistics";

    let memory = Arc::new(MemoryStore::new());
    let mut builder = ArrayBuilder::new(
        vec![2, 6, 8, 8],
        vec![1, 8, 8, 8],
        data_type::float32(),
        -999.0f32,
    );
    builder
        .subchunk_shape(vec![1, 4, 2, 2])
        .dimension_names(["init", "lead", "latitude", "longitude"].into());
    let array = builder.build(memory.clone(), PATH).unwrap();
    let mut shard = vec![-999.0f32; 8 * 8 * 8];
    let stations = vec![
        matched("shared-a", 0, 0),
        matched("shared-b", 0, 0),
        matched("apart", 7, 7),
    ];
    let leads = [2, 3, 4, 5];
    let mut expected = vec![vec![Sample::Missing; leads.len()]; stations.len()];
    for (station_index, station) in stations.iter().enumerate() {
        let (lat, lon) = match station.result {
            StationMatchResult::Matched {
                latitude_index,
                longitude_index,
                ..
            } => (latitude_index, longitude_index),
            _ => unreachable!(),
        };
        for (lead_index, &lead) in leads.iter().enumerate() {
            let offset = lead as usize * 64 + lat * 8 + lon;
            if station_index == 2 && lead == 3 {
                expected[station_index][lead_index] = Sample::Missing;
            } else {
                let value = (lead * 100 + lat as u64 * 10 + lon as u64) as f32;
                shard[offset] = value;
                expected[station_index][lead_index] = Sample::Value(value as f64);
            }
        }
    }
    array.store_chunk(&[1, 0, 0, 0], &shard).unwrap();
    let key = array.chunk_key(&[1, 0, 0, 0]);
    let bytes = memory.get(&key).unwrap().unwrap().to_vec();
    let object = ObjectMetadata {
        version: ObjectVersion {
            bucket: BUCKET.into(),
            key: format!("{ROOT}{}", key.as_str()),
            generation: "1".into(),
            size: bytes.len() as u64,
        },
        crc32c: "batch-fixture".into(),
    };
    let metadata = array.metadata().clone();
    let selection = Selection {
        dimensions: vec![
            "init".into(),
            "lead".into(),
            "latitude".into(),
            "longitude".into(),
        ],
        shape: vec![2, 6, 8, 8],
        indices: vec![
            ("init".into(), 1),
            ("lead".into(), 0),
            ("latitude".into(), 0),
            ("longitude".into(), 0),
        ],
        inner_shape: vec![1, 4, 2, 2],
    };
    let counters = Arc::new(Mutex::new(Vec::new()));
    let store = BatchRanges {
        object: object.clone(),
        bytes,
        ranges: counters.clone(),
    };
    let reader = Reader::new(Arc::new(store));
    let metrics = [layout()];
    let batches = plan_station_read_batches(&stations, &metrics, &leads, usize::MAX).unwrap();
    let mut batch_values = vec![vec![Sample::Missing; leads.len()]; stations.len()];
    let mut decoded = std::collections::HashMap::new();
    for batch in &batches.batches {
        for chunk in &batch.chunks {
            if !decoded.contains_key(&chunk.key) {
                let (values, _) = reader
                    .read_inner_chunk(
                        metadata.clone(),
                        &selection,
                        PATH,
                        object.clone(),
                        &object.version,
                        &chunk.key.shard,
                        &chunk.key.inner,
                    )
                    .unwrap();
                decoded.insert(chunk.key.clone(), values);
            }
        }
        for scatter in &batch.scatter {
            batch_values[scatter.station_index][scatter.lead_index] =
                decoded[&batch.chunks[scatter.chunk_index].key][scatter.element_index].clone();
        }
    }
    assert_eq!(batch_values, expected);
    let batch_range_count = counters.lock().unwrap().len();

    let mut single_values = vec![vec![Sample::Missing; leads.len()]; stations.len()];
    for (station_index, station) in stations.iter().enumerate() {
        let single =
            plan_station_reads(std::slice::from_ref(station), &metrics, &leads, usize::MAX)
                .unwrap();
        let mut chunks = std::collections::HashMap::new();
        for chunk in &single.chunks {
            let (values, _) = reader
                .read_inner_chunk(
                    metadata.clone(),
                    &selection,
                    PATH,
                    object.clone(),
                    &object.version,
                    &chunk.key.shard,
                    &chunk.key.inner,
                )
                .unwrap();
            chunks.insert(chunk.key.clone(), values);
        }
        for scatter in &single.scatter {
            single_values[station_index][scatter.lead_index] =
                chunks[&single.chunks[scatter.chunk_index].key][scatter.element_index].clone();
        }
    }
    assert_eq!(single_values, expected);
    assert_eq!(batch_values, single_values);
    let total_range_count = counters.lock().unwrap().len();
    assert!(total_range_count - batch_range_count >= batch_range_count);
}
#[test]
fn fixture_transport_records_retry_ranges_and_preserves_request_order() {
    use zarr::{ControlledTransport, Fixture, Response};
    let fixture = Fixture::small();
    let transport = ControlledTransport::from_fixture(&fixture);
    transport.queue("res_0p1/chunk", vec![Response::Status(503)]);
    assert_eq!(
        transport.get("res_0p1/chunk", Some(7)),
        Response::Status(503)
    );
    assert_eq!(
        transport.get("res_0p1/chunk", Some(7)),
        Response::Ok {
            generation: 7,
            bytes: b"chunk-0p1".to_vec()
        }
    );
    assert_eq!(
        transport.get("res_0p1/index", Some(3)),
        Response::Ok {
            generation: 3,
            bytes: b"index-0p1".to_vec()
        }
    );
    assert_eq!(
        transport.requests(),
        vec![
            ("res_0p1/chunk".into(), Some(7)),
            ("res_0p1/chunk".into(), Some(7)),
            ("res_0p1/index".into(), Some(3)),
        ]
    );
}
