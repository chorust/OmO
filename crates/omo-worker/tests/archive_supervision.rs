#[path = "../src/bin/archive/client.rs"]
mod archive_client;

use std::{
    io::{Cursor, Write},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use omo_protocol::{
    frame::{decode_frame, encode_frame},
    messages::Envelope,
};
use omo_worker::server::{BackendError, WorkerBackend, WorkerExit, serve};
use serde_json::{Value, json};

struct TestBackend;

impl WorkerBackend for TestBackend {
    fn bootstrap(
        &mut self,
        _config: &Value,
        _diagnostics: &mut dyn Write,
    ) -> Result<Value, String> {
        Ok(json!({"ready": true}))
    }

    fn probe_task(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn query(&mut self, _body: &Value) -> Result<Value, BackendError> {
        Ok(json!({"ok": true}))
    }

    fn interrupt(&mut self, _request_id: u64) -> Result<(), String> {
        Ok(())
    }

    fn ensure_spatial(&mut self) -> Result<Value, String> {
        Ok(json!({"available": true}))
    }
}

fn encode<T: serde::Serialize>(message: Envelope<T>) -> Vec<u8> {
    encode_frame(&serde_json::to_vec(&message).unwrap()).unwrap()
}

fn decode_all(bytes: &[u8]) -> Vec<Envelope<Value>> {
    let mut cursor = Cursor::new(bytes);
    let mut events = Vec::new();
    while (cursor.position() as usize) < bytes.len() {
        let frame = decode_frame(&mut cursor).unwrap();
        let event = serde_json::from_slice::<Envelope<Value>>(&frame).unwrap();
        if event.kind != "heartbeat" && event.kind != "progress" {
            events.push(event);
        }
    }
    events
}

#[test]
fn stale_generation_event_is_rejected_without_running_the_query() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
    let shared = Arc::clone(&stdout);
    let handle = thread::spawn(move || {
        let mut diagnostics = Vec::new();
        serve(reader, shared, &mut diagnostics, TestBackend).unwrap()
    });
    writer
        .write_all(&encode(Envelope::new(1, 0, 1, "hello", json!({}))))
        .unwrap();
    writer
        .write_all(&encode(Envelope::new(
            2,
            7,
            42,
            "query",
            json!({"progress_hz":0}),
        )))
        .unwrap();
    writer
        .write_all(&encode(Envelope::new(1, 0, 43, "shutdown", json!({}))))
        .unwrap();
    assert_eq!(handle.join().unwrap(), WorkerExit::Shutdown);
    let failure = decode_all(&stdout.lock().unwrap())
        .into_iter()
        .find(|event| event.request_id == 42)
        .unwrap();
    assert_eq!(failure.kind, "failed");
    assert!(
        failure.body["message"]
            .as_str()
            .unwrap()
            .contains("worker generation mismatch")
    );
}

#[cfg(unix)]
#[test]
fn timeout_escalates_interrupt_to_kill_and_keeps_committed_artifact() {
    use archive_client::{ArchiveWorkerClient, ClientError};
    use std::{fs, os::unix::fs::PermissionsExt, time::Instant};
    use tempfile::tempdir;

    let temp = tempdir().unwrap();
    let worker = temp.path().join("unresponsive-worker.py");
    let sentinel = temp.path().join("data/snapshots/committed.parquet");
    let script = r##"#!/usr/bin/env python3
import json, os, pathlib, struct, sys

def read_frame():
    header=sys.stdin.buffer.read(4)
    if not header: return None
    size=struct.unpack('<I',header)[0]
    return json.loads(sys.stdin.buffer.read(size))

def write_frame(event):
    raw=json.dumps(event).encode()
    sys.stdout.buffer.write(struct.pack('<I',len(raw))+raw)
    sys.stdout.buffer.flush()

hello=read_frame()
config=hello['body']['bootstrap_config']
artifact=pathlib.Path(config['sentinel'])
artifact.parent.mkdir(parents=True,exist_ok=True)
artifact.write_bytes(b'committed')
pathlib.Path(config['pid_file']).write_text(str(os.getpid()))
write_frame({'v':1,'worker_generation':1,'job_id':0,'request_id':0,'kind':'ready','body':{}})
while read_frame() is not None:
    pass
"##;
    fs::write(&worker, script).unwrap();
    let mut permissions = fs::metadata(&worker).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&worker, permissions).unwrap();
    let pid_file = temp.path().join("worker.pid");
    let mut client = ArchiveWorkerClient::spawn(
        worker.to_str().unwrap(),
        json!({"sentinel":sentinel,"pid_file":pid_file}),
        None,
    )
    .unwrap();
    let started = Instant::now();
    let error = client
        .request("archive_materialize", json!({}), Duration::from_millis(50))
        .unwrap_err();
    assert!(matches!(error, ClientError::Timeout));
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert_eq!(fs::read(&sentinel).unwrap(), b"committed");
    let pid = fs::read_to_string(pid_file).unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(
        !alive.success(),
        "unresponsive worker process {pid} was not killed"
    );
}

#[cfg(unix)]
#[test]
fn archive_cli_exits_78_on_bootstrap_failure_and_forwards_contract_commands() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};
    use tempfile::tempdir;

    let temp = tempdir().unwrap();
    let bootstrap_path = temp.path().join("bootstrap.json");
    fs::write(&bootstrap_path, "{}").unwrap();
    let cli_bin = env!("CARGO_BIN_EXE_omo-archive");

    let fail_worker = temp.path().join("fail-bootstrap-worker.py");
    fs::write(
        &fail_worker,
        r##"#!/usr/bin/env python3
import json, struct, sys
header = sys.stdin.buffer.read(4)
size = struct.unpack('<I', header)[0]
_hello = json.loads(sys.stdin.buffer.read(size))
raw = json.dumps({
    'v': 1, 'worker_generation': 1, 'job_id': 0, 'request_id': 0,
    'kind': 'bootstrap_failed',
    'body': {'error': {'kind': 'bootstrap', 'message': 'simulated bootstrap failure'}, 'report': None}
}).encode()
sys.stdout.buffer.write(struct.pack('<I', len(raw)) + raw)
sys.stdout.buffer.flush()
"##,
    )
    .unwrap();
    let mut perms = fs::metadata(&fail_worker).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&fail_worker, perms).unwrap();

    let status = Command::new(cli_bin)
        .args([
            "--bootstrap",
            bootstrap_path.to_str().unwrap(),
            "--worker-bin",
            fail_worker.to_str().unwrap(),
            "snapshot",
            "list",
        ])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(78));

    let echo_worker = temp.path().join("echo-worker.py");
    fs::write(
        &echo_worker,
        r##"#!/usr/bin/env python3
import json, os, struct, sys

def read_frame():
    header = sys.stdin.buffer.read(4)
    if not header:
        return None
    size = struct.unpack('<I', header)[0]
    return json.loads(sys.stdin.buffer.read(size))

def write_frame(event):
    raw = json.dumps(event).encode()
    sys.stdout.buffer.write(struct.pack('<I', len(raw)) + raw)
    sys.stdout.buffer.flush()

_hello = read_frame()
write_frame({'v': 1, 'worker_generation': 1, 'job_id': 0, 'request_id': 0, 'kind': 'ready', 'body': {}})
req = read_frame()
write_frame({
    'v': 1, 'worker_generation': 1, 'job_id': req['job_id'], 'request_id': req['request_id'],
    'kind': 'result',
    'body': {'echo_kind': req['kind'], 'echo_body': req['body'], 'catalog_env': os.environ.get('OMOBENCH_CATALOG_PATH')}
})
"##,
    )
    .unwrap();
    let mut echo_perms = fs::metadata(&echo_worker).unwrap().permissions();
    echo_perms.set_mode(0o700);
    fs::set_permissions(&echo_worker, echo_perms).unwrap();

    let catalog_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../catalog/products.json")
        .canonicalize()
        .unwrap();

    let mat_out = Command::new(cli_bin)
        .args([
            "--bootstrap",
            bootstrap_path.to_str().unwrap(),
            "--catalog",
            catalog_path.to_str().unwrap(),
            "--worker-bin",
            echo_worker.to_str().unwrap(),
            "--json",
            "true",
            "materialize",
            "--entry",
            "copernicus_era5.temperature_2m",
            "--bbox",
            "30.0,30.5,120.0,120.5",
            "--start",
            "2022-01-01T00:00:00Z",
            "--end",
            "2022-01-01T01:00:00Z",
            "--force-refresh",
        ])
        .output()
        .unwrap();
    assert!(mat_out.status.success(), "{mat_out:?}");
    let mat_json: Value = serde_json::from_slice(&mat_out.stdout).unwrap();
    assert_eq!(mat_json["echo_kind"], "archive_materialize");
    assert_eq!(mat_json["echo_body"]["force_refresh"], true);
    assert_eq!(
        mat_json["catalog_env"].as_str(),
        Some(catalog_path.to_str().unwrap())
    );

    let events_csv = temp.path().join("events.csv");
    fs::write(&events_csv, "year,season\n2020,DJF\n").unwrap();
    let aux_out = Command::new(cli_bin)
        .args([
            "--bootstrap",
            bootstrap_path.to_str().unwrap(),
            "--worker-bin",
            echo_worker.to_str().unwrap(),
            "aux",
            "register",
            "--path",
            events_csv.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(aux_out.status.success(), "{aux_out:?}");
    let aux_json: Value = serde_json::from_slice(&aux_out.stdout).unwrap();
    assert_eq!(aux_json["echo_kind"], "aux_register");

    let comp_out = Command::new(cli_bin)
        .args([
            "--bootstrap",
            bootstrap_path.to_str().unwrap(),
            "--worker-bin",
            echo_worker.to_str().unwrap(),
            "stats",
            "composite",
            "--snapshot",
            "snap-1",
            "--events",
            events_csv.to_str().unwrap(),
            "--year-col",
            "year",
            "--slice-col",
            "season",
            "--baseline-fixed",
            "2018:2019",
            "--force-refresh",
        ])
        .output()
        .unwrap();
    assert!(comp_out.status.success(), "{comp_out:?}");
    let comp_json: Value = serde_json::from_slice(&comp_out.stdout).unwrap();
    assert_eq!(comp_json["echo_kind"], "event_composite");
    assert_eq!(
        comp_json["echo_body"]["spec"]["source_snapshot_id"],
        "snap-1"
    );
    assert_eq!(comp_json["echo_body"]["spec"]["force_refresh"], true);

    let boundary = temp.path().join("area.geojson");
    fs::write(&boundary, "{}").unwrap();
    let agg_out = Command::new(cli_bin)
        .args([
            "--bootstrap",
            bootstrap_path.to_str().unwrap(),
            "--worker-bin",
            echo_worker.to_str().unwrap(),
            "spatial",
            "aggregate",
            "--snapshot",
            "snap-1",
            "--boundary",
            boundary.to_str().unwrap(),
            "--id-col",
            "feature_id",
            "--invalid-geom",
            "reject",
        ])
        .output()
        .unwrap();
    assert!(agg_out.status.success(), "{agg_out:?}");
    let agg_json: Value = serde_json::from_slice(&agg_out.stdout).unwrap();
    assert_eq!(agg_json["echo_kind"], "spatial_aggregate");
    assert_eq!(
        agg_json["echo_body"]["boundary"]["invalid_geometry_policy"],
        "reject"
    );
}
