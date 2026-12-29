//! Deterministic offline fixtures for native-Zarr worker integration tests.
//!
//! This module deliberately exposes no production endpoint configuration: tests use
//! an in-process controlled transport and temporary files only.

use std::{collections::BTreeMap, sync::Mutex};
use tempfile::TempDir;

/// Small, deterministic representation of the two supported resolution groups.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub groups: BTreeMap<&'static str, Group>,
    pub objects: BTreeMap<String, Object>,
}

#[derive(Debug, Clone)]
pub struct Group {
    pub resolution: &'static str,
    /// Initialization timestamps in fixture hours; the first is intentionally reserved.
    pub initializations: Vec<i64>,
    /// Publication cap for each initialization, in lead hours.
    pub max_lead_hours: Vec<u16>,
    pub lead_hours: Vec<u16>,
    /// Flattened [initialization, lead, latitude, longitude] values.
    pub values: Vec<Option<f32>>,
    pub shape: [usize; 4],
    pub chunk_shape: [usize; 4],
    pub fill_value: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct Object {
    pub generation: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Ok { generation: u64, bytes: Vec<u8> },
    Missing,
    PreconditionFailed,
    Status(u16),
}

/// Test-only transport with keyed responses, request recording, and deterministic faults.
#[derive(Debug)]
pub struct ControlledTransport {
    objects: Mutex<BTreeMap<String, Object>>,
    faults: Mutex<BTreeMap<String, Vec<Response>>>,
    requests: Mutex<Vec<(String, Option<u64>)>>,
    pub credential: &'static str,
}

impl Fixture {
    pub fn small() -> Self {
        let group = |resolution, base| Group {
            resolution,
            // The oldest entry is reserved/unprocessed; the later one is published.
            initializations: vec![100, 200],
            max_lead_hours: vec![0, 5],
            lead_hours: (1..=6).collect(), // Includes a short tail block.
            shape: [2, 6, 2, 2],
            chunk_shape: [1, 4, 2, 2],
            fill_value: Some(-9999.0),
            values: (0..48)
                .map(|i| if i == 27 { None } else { Some(base + i as f32) })
                .collect(),
        };
        let mut groups = BTreeMap::new();
        groups.insert("res_0p1", group("res_0p1", 10.0));
        groups.insert("res_0p05", group("res_0p05", 100.0));
        let objects = [
            ("res_0p1/index", 3, b"index-0p1".to_vec()),
            ("res_0p1/chunk", 7, b"chunk-0p1".to_vec()),
            ("res_0p05/index", 4, b"index-0p05".to_vec()),
            ("res_0p05/chunk", 9, b"chunk-0p05".to_vec()),
        ]
        .into_iter()
        .map(|(key, generation, bytes)| (key.to_owned(), Object { generation, bytes }))
        .collect();
        Self { groups, objects }
    }
}

impl ControlledTransport {
    pub fn from_fixture(fixture: &Fixture) -> Self {
        Self {
            objects: Mutex::new(fixture.objects.clone()),
            faults: Mutex::default(),
            requests: Mutex::default(),
            credential: TEST_CREDENTIAL,
        }
    }

    /// Queue responses consumed in order; after the queue is exhausted, serve the object.
    pub fn queue(&self, key: impl Into<String>, responses: Vec<Response>) {
        self.faults.lock().unwrap().insert(key.into(), responses);
    }

    pub fn get(&self, key: &str, expected_generation: Option<u64>) -> Response {
        self.requests
            .lock()
            .unwrap()
            .push((key.to_owned(), expected_generation));
        if let Some(response) = self.faults.lock().unwrap().get_mut(key).and_then(|q| {
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0))
            }
        }) {
            return response;
        }
        match self.objects.lock().unwrap().get(key) {
            None => Response::Missing,
            Some(object) if expected_generation.is_some_and(|g| g != object.generation) => {
                Response::PreconditionFailed
            }
            Some(object) => Response::Ok {
                generation: object.generation,
                bytes: object.bytes.clone(),
            },
        }
    }

    pub fn requests(&self) -> Vec<(String, Option<u64>)> {
        self.requests.lock().unwrap().clone()
    }
}

/// Isolated test-only storage location for optional materialized fixture objects.
#[derive(Debug)]
pub struct TempFixtureDir(TempDir);

impl TempFixtureDir {
    pub fn new() -> Self {
        Self(tempfile::tempdir().expect("temporary fixture directory"))
    }

    pub fn path(&self) -> &std::path::Path {
        self.0.path()
    }
}

/// Test-only credential marker; never accepted by production code.
pub const TEST_CREDENTIAL: &str = "fixture-only-not-a-real-token";
