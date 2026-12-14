use std::{
    io::{self, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use omo_protocol::{
    frame::{decode_frame, write_frame},
    messages::{Envelope, MessageBody, PROTOCOL_VERSION},
    state::{CancelLevel, FailKind},
};
use serde_json::{Value, json};
use thiserror::Error;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("could not start omo-worker: {0}")]
    Spawn(#[from] io::Error),
    #[error("worker protocol failed: {0}")]
    Protocol(String),
    #[error("worker bootstrap failed: {0}")]
    Bootstrap(String),
    #[error("worker request failed ({kind:?}): {message}")]
    Request {
        kind: Option<FailKind>,
        message: String,
    },
    #[error("worker request timed out; cancellation cause retained as timeout")]
    Timeout,
    #[error("worker cancellation acknowledged at {0:?}")]
    Cancelled(CancelLevel),
}

enum ReaderEvent {
    Frame(Envelope<MessageBody>),
    Closed(String),
}

/// One-request-at-a-time framed stdio client for a sibling supervised omo-worker process.
pub struct ArchiveWorkerClient {
    child: Child,
    writer: Sender<Envelope<MessageBody>>,
    reader: Receiver<ReaderEvent>,
    generation: u64,
    next_id: u64,
}

impl ArchiveWorkerClient {
    pub fn spawn(
        worker_path: &str,
        bootstrap_config: Value,
        catalog_path: Option<&Path>,
    ) -> Result<Self, ClientError> {
        let mut command = Command::new(worker_path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(path) = catalog_path {
            command.env("OMOBENCH_CATALOG_PATH", path);
        }
        let mut child = command.spawn()?;
        let child_stdin = child
            .stdin
            .take()
            .ok_or_else(|| ClientError::Protocol("worker stdin was not piped".into()))?;
        let child_stdout = child
            .stdout
            .take()
            .ok_or_else(|| ClientError::Protocol("worker stdout was not piped".into()))?;
        let (writer_tx, writer_rx) = mpsc::channel::<Envelope<MessageBody>>();
        thread::Builder::new()
            .name("omo-archive-worker-stdin".into())
            .spawn(move || writer_loop(child_stdin, writer_rx))?;
        let (reader_tx, reader_rx) = mpsc::channel();
        thread::Builder::new()
            .name("omo-archive-worker-stdout".into())
            .spawn(move || reader_loop(child_stdout, reader_tx))?;

        let mut client = Self {
            child,
            writer: writer_tx,
            reader: reader_rx,
            generation: 1,
            next_id: 1,
        };
        client.send(0, 0, "hello", json!({"bootstrap_config": bootstrap_config}))?;
        loop {
            match client.reader.recv_timeout(Duration::from_secs(30)) {
                Ok(ReaderEvent::Frame(event))
                    if event.kind == "ready"
                        && event.worker_generation == client.generation
                        && event.request_id == 0 =>
                {
                    return Ok(client);
                }
                Ok(ReaderEvent::Frame(event))
                    if matches!(event.kind.as_str(), "failed" | "bootstrap_failed") =>
                {
                    return Err(ClientError::Bootstrap(
                        event
                            .body
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .or_else(|| event.body.get("message").and_then(Value::as_str))
                            .unwrap_or("worker bootstrap failed")
                            .to_owned(),
                    ));
                }
                Ok(ReaderEvent::Frame(_)) => {}
                Ok(ReaderEvent::Closed(message)) => return Err(ClientError::Bootstrap(message)),
                Err(RecvTimeoutError::Timeout) => {
                    let _ = client.child.kill();
                    return Err(ClientError::Bootstrap(
                        "timed out waiting for worker bootstrap".into(),
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClientError::Bootstrap(
                        "worker output channel closed during bootstrap".into(),
                    ));
                }
            }
        }
    }

    pub fn request(
        &mut self,
        kind: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<Envelope<MessageBody>, ClientError> {
        let request_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let job_id = request_id;
        self.send(job_id, request_id, kind, body)?;
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return self.cancel_and_drain(job_id, request_id);
            }
            match self
                .reader
                .recv_timeout((deadline - now).min(Duration::from_millis(100)))
            {
                Ok(ReaderEvent::Frame(event)) if event.worker_generation != self.generation => {
                    continue;
                }
                Ok(ReaderEvent::Frame(event))
                    if event.request_id == request_id
                        && event.job_id == job_id
                        && matches!(event.kind.as_str(), "progress" | "heartbeat") =>
                {
                    continue;
                }
                Ok(ReaderEvent::Frame(event))
                    if event.request_id == request_id && event.job_id == job_id =>
                {
                    return self.finish_request(event);
                }
                Ok(ReaderEvent::Frame(_)) => {}
                Ok(ReaderEvent::Closed(message)) => return Err(ClientError::Protocol(message)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClientError::Protocol("worker output channel closed".into()));
                }
            }
        }
    }

    fn finish_request(
        &self,
        event: Envelope<MessageBody>,
    ) -> Result<Envelope<MessageBody>, ClientError> {
        if event.v != PROTOCOL_VERSION {
            return Err(ClientError::Protocol(format!(
                "unsupported worker protocol version {}",
                event.v
            )));
        }
        match event.kind.as_str() {
            "result" | "export_committed" => Ok(event),
            "failed" => {
                let fail_kind = event
                    .body
                    .get("kind")
                    .cloned()
                    .and_then(|value| serde_json::from_value(value).ok());
                let message = event
                    .body
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("worker request failed")
                    .to_owned();
                if let Some(FailKind::Cancelled(level)) = fail_kind {
                    Err(ClientError::Cancelled(level))
                } else {
                    Err(ClientError::Request {
                        kind: fail_kind,
                        message,
                    })
                }
            }
            other => Err(ClientError::Protocol(format!(
                "unexpected terminal worker event `{other}`"
            ))),
        }
    }

    fn cancel_and_drain(
        &mut self,
        job_id: u64,
        request_id: u64,
    ) -> Result<Envelope<MessageBody>, ClientError> {
        let interrupt_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.send(
            job_id,
            interrupt_id,
            "interrupt",
            json!({"target_request_id": request_id}),
        )?;
        let drain_deadline = Instant::now() + DRAIN_TIMEOUT;
        while Instant::now() < drain_deadline {
            match self.reader.recv_timeout(Duration::from_millis(100)) {
                Ok(ReaderEvent::Frame(event))
                    if event.worker_generation == self.generation
                        && event.job_id == job_id
                        && (event.request_id == request_id || event.request_id == interrupt_id) =>
                {
                    if event.request_id == request_id
                        && matches!(
                            event.kind.as_str(),
                            "result" | "failed" | "export_committed"
                        )
                    {
                        return Err(ClientError::Timeout);
                    }
                }
                Ok(ReaderEvent::Frame(_)) => {}
                Ok(ReaderEvent::Closed(_)) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        Err(ClientError::Timeout)
    }

    fn send(
        &self,
        job_id: u64,
        request_id: u64,
        kind: &str,
        body: Value,
    ) -> Result<(), ClientError> {
        self.writer
            .send(Envelope::new(
                self.generation,
                job_id,
                request_id,
                kind,
                body,
            ))
            .map_err(|_| ClientError::Protocol("worker stdin channel closed".into()))
    }
}

impl Drop for ArchiveWorkerClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn writer_loop(mut writer: impl Write, messages: Receiver<Envelope<MessageBody>>) {
    for message in messages {
        let Ok(bytes) = serde_json::to_vec(&message) else {
            break;
        };
        if write_frame(&mut writer, &bytes).is_err() {
            break;
        }
    }
}

fn reader_loop(mut reader: impl Read, events: Sender<ReaderEvent>) {
    loop {
        match decode_frame(&mut reader) {
            Ok(bytes) => match serde_json::from_slice::<Envelope<MessageBody>>(&bytes) {
                Ok(message) => {
                    if events.send(ReaderEvent::Frame(message)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = events.send(ReaderEvent::Closed(error.to_string()));
                    break;
                }
            },
            Err(error) => {
                let _ = events.send(ReaderEvent::Closed(error.to_string()));
                break;
            }
        }
    }
}
