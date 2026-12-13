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
