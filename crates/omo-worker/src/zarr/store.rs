//! Read-only, generation-pinned access to the native predictions Zarr object tree.
use super::{
    auth::AccessContext,
    scheduler::{CancellationToken, RequestFailure, ScheduleError, Scheduler},
};
use omo_protocol::zarr::ObjectVersion;
use serde::Deserialize;
use std::{
    io::Read,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use ureq::Agent;

const ROOT: &str = "zarr/predictions.zarr/";
const BUCKET: &str = "weathernext_3_0_0_statistics";
const MAX_RANGE: u64 = 4 * 1024 * 1024;
const API_ROOT: &str = "https://storage.googleapis.com/storage/v1/b/";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
static SCHEDULER: LazyLock<Scheduler> = LazyLock::new(Scheduler::default);
static SHARED_AGENT: LazyLock<Agent> = LazyLock::new(|| {
    Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .into()
});
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()
        .expect("failed to create GCS scheduler runtime")
});

pub fn shared_scheduler() -> Scheduler {
    SCHEDULER.clone()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ByteRange {
    pub start: u64,
    pub end_exclusive: u64,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectMetadata {
    pub version: ObjectVersion,
    pub crc32c: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RangeResponse {
    pub range: ByteRange,
    pub bytes: Vec<u8>,
    pub crc32c: String,
}
pub trait RangeStore: Send + Sync {
    fn object_metadata(&self, object_key: &str) -> Result<ObjectMetadata, StoreError>;
    fn read_range(
        &self,
        object: &ObjectMetadata,
        range: ByteRange,
    ) -> Result<RangeResponse, StoreError>;
    /// Fetch a small whole object (catalog or coordinate metadata only, never forecast shards)
    /// while validating size cap, identity encoding, generation, and CRC32C.
    fn read_small_object(
        &self,
        object_key: &str,
        max_bytes: usize,
    ) -> Result<(ObjectMetadata, Vec<u8>), StoreError> {
        let object = self.object_metadata(object_key)?;
        let size = usize::try_from(object.version.size).map_err(|_| StoreError::InvalidRange)?;
        if size == 0 || size > max_bytes {
            return Err(StoreError::InvalidRange);
        }
        let mut bytes = Vec::with_capacity(size);
        let mut start = 0u64;
        while start < object.version.size {
            let end = (start + MAX_RANGE).min(object.version.size);
            let range = ByteRange {
                start,
                end_exclusive: end,
            };
            let response = self.read_range(&object, range)?;
            if response.range != range
                || response.bytes.len() as u64 != end - start
                || response.crc32c != object.crc32c
            {
                return Err(StoreError::InvalidResponse);
            }
            bytes.extend_from_slice(&response.bytes);
            start = end;
        }
        Ok((object, bytes))
    }
}
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StoreError {
    #[error("unverified identity")]
    UnverifiedIdentity,
    #[error("unsafe object key")]
    UnsafeKey,
    #[error("invalid object version")]
    InvalidVersion,
    #[error("object not found")]
    NotFound,
    #[error("object generation changed")]
    PreconditionFailed,
    #[error("invalid range")]
    InvalidRange,
    #[error("storage authentication expired")]
    Unauthorized,
    #[error("storage access denied")]
    AccessDenied,
    #[error("unexpected response")]
    InvalidResponse,
    #[error("checksum mismatch")]
    ChecksumMismatch,
    #[error("storage request failed")]
    RequestFailed,
    #[error("storage request deadline exceeded")]
    Timeout,
    #[error("storage request retries exhausted")]
    RetryExhausted,
    #[error("storage request cancelled")]
    Cancelled,
    #[error("offline and no valid local Zarr data")]
    OfflineUnavailable,
    #[error("network unreachable")]
    NetworkUnreachable,
    #[error("range transfer failed after receiving {received_bytes} bytes: {source}")]
    RangeTransferFailed {
        source: Box<StoreError>,
        received_bytes: u64,
    },
}

impl StoreError {
    pub fn failed_transfer_bytes(&self) -> u64 {
        match self {
            Self::RangeTransferFailed { received_bytes, .. } => *received_bytes,
            _ => 0,
        }
    }
}

struct HttpResponse {
    status: u16,
    content_range: Option<String>,
    crc32c: Option<String>,
    generation: Option<String>,
    content_encoding: Option<String>,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}
trait Transport: Send + Sync {
    fn get(&self, url: &str, token: &str, range: Option<&str>) -> Result<HttpResponse, StoreError>;
}
struct UreqTransport {
    agent: Agent,
}
impl Transport for UreqTransport {
    fn get(&self, url: &str, token: &str, range: Option<&str>) -> Result<HttpResponse, StoreError> {
        let mut req = self
            .agent
            .get(url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Accept-Encoding", "identity");
        if let Some(range) = range {
            req = req.header("Range", range);
        }
        let response = req.call().map_err(|_| StoreError::RequestFailed)?;
        let status = response.status().as_u16();
        let content_range = response
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let crc32c = response
            .headers()
            .get("x-goog-hash")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| {
                v.split(',')
                    .find_map(|part| part.trim().strip_prefix("crc32c="))
            })
            .map(str::to_owned);
        let generation = response
            .headers()
            .get("x-goog-generation")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_encoding = response
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs);
        let mut body = Vec::new();
        if response
            .into_body()
            .into_reader()
            .take(MAX_RANGE + 1)
            .read_to_end(&mut body)
            .is_err()
        {
            let error = StoreError::RequestFailed;
            return Err(match range {
                Some(_) => StoreError::RangeTransferFailed {
                    source: Box::new(error),
                    received_bytes: body.len() as u64,
                },
                None => error,
            });
        }
        Ok(HttpResponse {
            status,
            content_range,
            crc32c,
            generation,
            content_encoding,
            retry_after,
            body,
        })
    }
}
#[derive(Clone)]
pub struct GcsStore {
    transport: Arc<dyn Transport>,
    token: String,
    scheduler: Scheduler,
    cancel: Option<Arc<omo_engine::series::SeriesCancel>>,
    metadata_bytes: Arc<AtomicU64>,
    discarded_retry_bytes: Arc<AtomicU64>,
}
impl GcsStore {
    pub fn new(context: &AccessContext) -> Result<Self, StoreError> {
        let token = context
            .access_token()
            .ok_or(StoreError::UnverifiedIdentity)?
            .to_owned();
        Ok(Self {
            transport: Arc::new(UreqTransport {
                agent: SHARED_AGENT.clone(),
            }),
            token,
            scheduler: shared_scheduler(),
            cancel: None,
            metadata_bytes: Arc::new(AtomicU64::new(0)),
            discarded_retry_bytes: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn with_cancellation(mut self, cancel: Arc<omo_engine::series::SeriesCancel>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn schedule_stats(&self) -> super::scheduler::ScheduleStats {
        self.scheduler.stats()
    }

    /// Effective scheduler concurrency limit shared by in-flight requests.
    pub fn concurrency_limit(&self) -> usize {
        self.scheduler.concurrency_limit()
    }

    /// HTTP 200 object-metadata response bodies received (catalog and version checks).
    pub fn metadata_traffic_bytes(&self) -> u64 {
        self.metadata_bytes.load(Ordering::Relaxed)
    }

    /// Response bodies discarded by retried HTTP 429/5xx attempts or failed range streams.
    pub fn discarded_retry_bytes(&self) -> u64 {
        self.discarded_retry_bytes.load(Ordering::Relaxed)
    }
}
impl GcsStore {
    fn scheduled_get(&self, url: &str, range: Option<&str>) -> Result<HttpResponse, StoreError> {
        let transport = self.transport.clone();
        let token = self.token.clone();
        let url = url.to_owned();
        let range = range.map(str::to_owned);
        let scheduler = self.scheduler.clone();
        let cancel = self.cancel.clone();
        if cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
            return Err(StoreError::Cancelled);
        }
        let metadata_bytes = Arc::clone(&self.metadata_bytes);
        let discarded_retry_bytes = Arc::clone(&self.discarded_retry_bytes);
        let is_metadata = range.is_none();
        let transport_only = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let transport_only_in_task = Arc::clone(&transport_only);
        let task = move || {
            let transport = transport.clone();
            let token = token.clone();
            let url = url.clone();
            let range = range.clone();
            let metadata_bytes = Arc::clone(&metadata_bytes);
            let discarded_retry_bytes = Arc::clone(&discarded_retry_bytes);
            let transport_only = Arc::clone(&transport_only_in_task);
            async move {
                let response = tokio::task::spawn_blocking(move || {
                    transport.get(&url, &token, range.as_deref())
                })
                .await
                .unwrap_or(Err(StoreError::RequestFailed));
                match response {
                    Err(error) => {
                        discarded_retry_bytes
                            .fetch_add(error.failed_transfer_bytes(), Ordering::Relaxed);
                        Err(RequestFailure::Temporary)
                    }
                    Ok(response) => {
                        transport_only.store(false, Ordering::Relaxed);
                        if response.status == 429 {
                            discarded_retry_bytes
                                .fetch_add(response.body.len() as u64, Ordering::Relaxed);
                            Err(RequestFailure::RateLimited {
                                retry_after: response.retry_after,
                            })
                        } else if matches!(response.status, 500 | 502 | 503 | 504) {
                            discarded_retry_bytes
                                .fetch_add(response.body.len() as u64, Ordering::Relaxed);
                            Err(RequestFailure::Temporary)
                        } else {
                            if is_metadata && response.status == 200 {
                                metadata_bytes
                                    .fetch_add(response.body.len() as u64, Ordering::Relaxed);
                            }
                            Ok(response)
                        }
                    }
                }
            }
        };
        let cancellation = CancellationToken::default();
        let cancellation_ref = &cancellation;
        // RangeStore is synchronous and may be called from a Tokio worker; perform
        // the async scheduling wait on a separate OS thread to avoid nested block_on.
        let result = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    RUNTIME.block_on(async move {
                        match cancel {
                            Some(cancel) => tokio::select! {
                                biased;
                                result = scheduler.run(cancellation_ref, task) => result,
                                _ = async {
                                    while !cancel.is_cancelled() {
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                } => {
                                    cancellation_ref.cancel();
                                    Err(ScheduleError::Cancelled)
                                }
                            },
                            None => scheduler.run(cancellation_ref, task).await,
                        }
                    })
                })
                .join()
                .unwrap_or(Err(ScheduleError::Cancelled))
        });
        result.map_err(|error| match error {
            ScheduleError::Cancelled => StoreError::Cancelled,
            ScheduleError::Deadline => StoreError::Timeout,
            ScheduleError::RetryExhausted
                if transport_only.load(Ordering::Relaxed) =>
            {
                StoreError::NetworkUnreachable
            }
            ScheduleError::RetryExhausted => StoreError::RetryExhausted,
            ScheduleError::Permanent(_) => StoreError::RequestFailed,
        })
    }
}
fn encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
fn safe_key(key: &str) -> Result<String, StoreError> {
    if key.is_empty()
        || key.starts_with('/')
        || key.bytes().any(|b| b == 0 || b == b'\\')
        || key
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(StoreError::UnsafeKey);
    }
    Ok(format!("{ROOT}{key}"))
}
fn valid_crc(s: &str) -> bool {
    s.len() == 8
        && s.ends_with("==")
        && s.as_bytes()[..6]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
}
#[derive(Deserialize)]
struct MetadataReply {
    bucket: String,
    name: String,
    generation: String,
    size: String,
    crc32c: String,
}
impl RangeStore for GcsStore {
    fn object_metadata(&self, object_key: &str) -> Result<ObjectMetadata, StoreError> {
        let name = safe_key(object_key)?;
        let url = format!("{API_ROOT}{BUCKET}/o/{}", encode_component(&name));
        let response = self.scheduled_get(&url, None)?;
        match response.status {
            200 => (),
            401 => return Err(StoreError::Unauthorized),
            403 => return Err(StoreError::AccessDenied),
            404 => return Err(StoreError::NotFound),
            412 => return Err(StoreError::PreconditionFailed),
            _ => return Err(StoreError::InvalidResponse),
        }
        let meta: MetadataReply =
            serde_json::from_slice(&response.body).map_err(|_| StoreError::InvalidResponse)?;
        let size = meta.size.parse().map_err(|_| StoreError::InvalidResponse)?;
        if !valid_crc(&meta.crc32c) {
            return Err(StoreError::InvalidResponse);
        }
        let version = ObjectVersion {
            bucket: meta.bucket,
            key: meta.name,
            generation: meta.generation,
            size,
        };
        validate_version(&version, &name)?;
        Ok(ObjectMetadata {
            version,
            crc32c: meta.crc32c,
        })
    }
    fn read_range(
        &self,
        object: &ObjectMetadata,
        range: ByteRange,
    ) -> Result<RangeResponse, StoreError> {
        let relative = object
            .version
            .key
            .strip_prefix(ROOT)
            .filter(|s| !s.is_empty())
            .ok_or(StoreError::InvalidVersion)?;
        validate_version(&object.version, &format!("{ROOT}{relative}"))?;
        if !valid_crc(&object.crc32c) {
            return Err(StoreError::InvalidVersion);
        }
        if range.start >= range.end_exclusive
            || range.end_exclusive > object.version.size
            || range.end_exclusive - range.start > MAX_RANGE
        {
            return Err(StoreError::InvalidRange);
        }
        let url = format!(
            "{API_ROOT}{BUCKET}/o/{}?alt=media&ifGenerationMatch={}",
            encode_component(&object.version.key),
            encode_component(&object.version.generation)
        );
        let response = self.scheduled_get(
            &url,
            Some(&format!(
                "bytes={}-{}",
                range.start,
                range.end_exclusive - 1
            )),
        )?;
        let received_bytes = response.body.len() as u64;
        let result = (|| {
            match response.status {
                206 => (),
                401 => return Err(StoreError::Unauthorized),
                403 => return Err(StoreError::AccessDenied),
                404 => return Err(StoreError::NotFound),
                412 => return Err(StoreError::PreconditionFailed),
                _ => return Err(StoreError::InvalidResponse),
            }
            if response.content_range.as_deref()
                != Some(&format!(
                    "bytes {}-{}/{}",
                    range.start,
                    range.end_exclusive - 1,
                    object.version.size
                ))
            {
                return Err(StoreError::InvalidResponse);
            }
            if response
                .generation
                .as_deref()
                .is_some_and(|generation| generation != object.version.generation)
                || response
                    .content_encoding
                    .as_deref()
                    .is_some_and(|encoding| !encoding.eq_ignore_ascii_case("identity"))
            {
                return Err(StoreError::InvalidResponse);
            }
            // GCS omits x-goog-hash on partial media responses. The pinned object
            // metadata remains authoritative; validate the response checksum when present.
            let crc32c = if let Some(crc32c) = response.crc32c {
                if !valid_crc(&crc32c) {
                    return Err(StoreError::InvalidResponse);
                }
                if crc32c != object.crc32c {
                    return Err(StoreError::ChecksumMismatch);
                }
                crc32c
            } else {
                object.crc32c.clone()
            };
            if received_bytes != range.end_exclusive - range.start {
                return Err(StoreError::InvalidResponse);
            }
            Ok(RangeResponse {
                range,
                bytes: response.body,
                crc32c,
            })
        })();
        result.map_err(|source| StoreError::RangeTransferFailed {
            source: Box::new(source),
            received_bytes,
        })
    }

    fn read_small_object(
        &self,
        object_key: &str,
        max_bytes: usize,
    ) -> Result<(ObjectMetadata, Vec<u8>), StoreError> {
        let name = safe_key(object_key)?;
        let capped = (max_bytes as u64).min(MAX_RANGE);
        let url = format!("{API_ROOT}{BUCKET}/o/{}?alt=media", encode_component(&name));
        let response = self.scheduled_get(&url, None)?;
        match response.status {
            200 => (),
            401 => return Err(StoreError::Unauthorized),
            403 => return Err(StoreError::AccessDenied),
            404 => return Err(StoreError::NotFound),
            412 => return Err(StoreError::PreconditionFailed),
            _ => return Err(StoreError::InvalidResponse),
        }
        if response
            .content_encoding
            .as_deref()
            .is_some_and(|encoding| !encoding.eq_ignore_ascii_case("identity"))
        {
            return Err(StoreError::InvalidResponse);
        }
        let generation = response.generation.ok_or(StoreError::InvalidResponse)?;
        let crc32c = response.crc32c.ok_or(StoreError::InvalidResponse)?;
        if !valid_crc(&crc32c) {
            return Err(StoreError::InvalidResponse);
        }
        let size = response.body.len() as u64;
        if size == 0 || size > capped {
            return Err(StoreError::InvalidRange);
        }
        let version = ObjectVersion {
            bucket: BUCKET.to_owned(),
            key: name.clone(),
            generation,
            size,
        };
        validate_version(&version, &name)?;
        Ok((ObjectMetadata { version, crc32c }, response.body))
    }
}
fn validate_version(v: &ObjectVersion, expected_key: &str) -> Result<(), StoreError> {
    if v.bucket != BUCKET
        || v.key != expected_key
        || v.generation.is_empty()
        || !v.generation.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(StoreError::InvalidVersion);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake {
        responses: Vec<HttpResponse>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Transport for Fake {
        fn get(&self, _: &str, _: &str, _: Option<&str>) -> Result<HttpResponse, StoreError> {
            let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let response = &self.responses[index.min(self.responses.len() - 1)];
            Ok(HttpResponse {
                status: response.status,
                content_range: response.content_range.clone(),
                crc32c: response.crc32c.clone(),
                generation: response.generation.clone(),
                content_encoding: response.content_encoding.clone(),
                retry_after: response.retry_after,
                body: response.body.clone(),
            })
        }
    }
    fn fake(response: HttpResponse) -> Fake {
        fake_many(vec![response])
    }
    fn fake_many(responses: Vec<HttpResponse>) -> Fake {
        Fake {
            responses,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
    fn object() -> ObjectMetadata {
        ObjectMetadata {
            version: ObjectVersion {
                bucket: BUCKET.into(),
                key: format!("{ROOT}data.bin"),
                generation: "9".into(),
                size: 8,
            },
            crc32c: "AAAAAA==".into(),
        }
    }
    struct FixedJitter;
    impl super::super::scheduler::Jitter for FixedJitter {
        fn sample(&self) -> f64 {
            0.0
        }
    }
    fn test_scheduler() -> Scheduler {
        Scheduler::with_deadline(Arc::new(FixedJitter), Duration::from_secs(2))
    }
    fn store(status: u16, cr: Option<&str>, crc: Option<&str>, body: &[u8]) -> GcsStore {
        GcsStore {
            token: "test-token".into(),
            transport: Arc::new(fake(HttpResponse {
                status,
                content_range: cr.map(str::to_owned),
                crc32c: crc.map(str::to_owned),
                generation: Some("9".into()),
                content_encoding: None,
                retry_after: None,
                body: body.to_vec(),
            })),
            scheduler: test_scheduler(),
            cancel: None,
            metadata_bytes: Arc::new(AtomicU64::new(0)),
            discarded_retry_bytes: Arc::new(AtomicU64::new(0)),
        }
    }
    fn response(status: u16, body: &[u8], retry_after: Option<Duration>) -> HttpResponse {
        HttpResponse {
            status,
            content_range: (status == 206).then(|| "bytes 0-0/8".into()),
            crc32c: Some("AAAAAA==".into()),
            generation: Some("9".into()),
            content_encoding: None,
            retry_after,
            body: body.to_vec(),
        }
    }
    fn response_store(
        responses: Vec<HttpResponse>,
        scheduler: Scheduler,
    ) -> (GcsStore, Arc<std::sync::atomic::AtomicUsize>) {
        let fake = fake_many(responses);
        let calls = fake.calls.clone();
        (
            GcsStore {
                token: "test-token".into(),
                transport: Arc::new(fake),
                scheduler,
                cancel: None,
                metadata_bytes: Arc::new(AtomicU64::new(0)),
                discarded_retry_bytes: Arc::new(AtomicU64::new(0)),
            },
            calls,
        )
    }
    fn assert_transfer_error(
        result: Result<RangeResponse, StoreError>,
        expected: StoreError,
        received_bytes: u64,
    ) {
        let error = result.unwrap_err();
        assert_eq!(error.failed_transfer_bytes(), received_bytes);
        let source = match error {
            StoreError::RangeTransferFailed { source, .. } => *source,
            error => error,
        };
        assert_eq!(source, expected);
    }
    #[test]
    fn metadata_and_range_requests_share_scheduled_retry_policy() {
        let metadata = br#"{"bucket":"weathernext_3_0_0_statistics","name":"zarr/predictions.zarr/data.bin","generation":"9","size":"8","crc32c":"AAAAAA=="}"#;
        let (store, calls) = response_store(
            vec![
                response(429, b"", Some(Duration::ZERO)),
                response(200, metadata, None),
                response(503, b"", None),
                response(206, b"a", None),
            ],
            test_scheduler(),
        );
        let object = store.object_metadata("data.bin").unwrap();
        let range = store
            .read_range(
                &object,
                ByteRange {
                    start: 0,
                    end_exclusive: 1,
                },
            )
            .unwrap();
        assert_eq!(range.bytes, b"a");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[test]
    fn retry_and_failed_transfer_counters_are_reported_separately() {
        let (store, _) = response_store(
            vec![
                response(503, b"", None),
                HttpResponse {
                    status: 206,
                    content_range: Some("bytes 2-4/8".into()),
                    crc32c: Some("AAAAAA==".into()),
                    generation: Some("9".into()),
                    content_encoding: None,
                    retry_after: None,
                    body: b"ab".to_vec(),
                },
            ],
            test_scheduler(),
        );
        let error = store
            .read_range(
                &object(),
                ByteRange {
                    start: 2,
                    end_exclusive: 5,
                },
            )
            .unwrap_err();
        assert_eq!(error.failed_transfer_bytes(), 2);
        assert_eq!(store.scheduler.stats(), super::super::scheduler::ScheduleStats { attempts: 2, retries: 1 });
    }

    #[test]
    fn exhausted_rate_limits_report_retry_exhausted_and_count_discarded_bodies() {
        let (store, calls) = response_store(
            vec![response(429, b"busy", Some(Duration::ZERO))],
            test_scheduler(),
        );
        assert_eq!(
            store.object_metadata("data.bin"),
            Err(StoreError::RetryExhausted)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(store.discarded_retry_bytes(), 16);
    }

    #[test]
    fn transport_failures_without_http_response_report_network_unreachable() {
        struct OfflineTransport;
        impl Transport for OfflineTransport {
            fn get(&self, _: &str, _: &str, _: Option<&str>) -> Result<HttpResponse, StoreError> {
                Err(StoreError::RequestFailed)
            }
        }
        let store = GcsStore {
            token: "test-token".into(),
            transport: Arc::new(OfflineTransport),
            scheduler: Scheduler::with_deadline(
                Arc::new(FixedJitter),
                Duration::from_secs(15),
            ),
            cancel: None,
            metadata_bytes: Arc::new(AtomicU64::new(0)),
            discarded_retry_bytes: Arc::new(AtomicU64::new(0)),
        };
        assert_eq!(
            store.object_metadata("data.bin"),
            Err(StoreError::NetworkUnreachable)
        );
    }

    #[test]
    fn cancellation_interrupts_retry_after_wait_within_one_second() {
        let (mut store, _) = response_store(
            vec![response(429, b"", Some(Duration::from_secs(60)))],
            Scheduler::with_deadline(
                Arc::new(FixedJitter),
                Duration::from_secs(120),
            ),
        );
        let cancel = Arc::new(omo_engine::series::SeriesCancel::default());
        store.cancel = Some(Arc::clone(&cancel));
        let started = std::time::Instant::now();
        let handle = std::thread::spawn(move || store.object_metadata("data.bin"));
        std::thread::sleep(Duration::from_millis(80));
        cancel.cancel();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error, StoreError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn does_not_retry_authentication_responses() {
        let (store, calls) = response_store(vec![response(401, b"", None)], test_scheduler());
        assert_eq!(
            store.object_metadata("data.bin"),
            Err(StoreError::Unauthorized)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn does_not_retry_invalid_metadata_responses() {
        let (store, calls) =
            response_store(vec![response(200, b"not-json", None)], test_scheduler());
        assert_eq!(
            store.object_metadata("data.bin"),
            Err(StoreError::InvalidResponse)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[test]
    fn accepts_valid_206() {
        let r = store(206, Some("bytes 2-4/8"), Some("AAAAAA=="), b"abc")
            .read_range(
                &object(),
                ByteRange {
                    start: 2,
                    end_exclusive: 5,
                },
            )
            .unwrap();
        assert_eq!(r.bytes, b"abc");
    }
    #[test]
    fn accepts_partial_range_when_gcs_omits_checksum_header() {
        let object = object();
        let response = store(206, Some("bytes 2-4/8"), None, b"abc")
            .read_range(
                &object,
                ByteRange {
                    start: 2,
                    end_exclusive: 5,
                },
            )
            .unwrap();
        assert_eq!(response.bytes, b"abc");
        assert_eq!(response.crc32c, object.crc32c);
    }

    #[test]
    fn rejects_full_object_200() {
        assert_transfer_error(
            store(200, None, None, b"abcdefgh").read_range(
                &object(),
                ByteRange {
                    start: 0,
                    end_exclusive: 8,
                },
            ),
            StoreError::InvalidResponse,
            8,
        );
    }
    #[test]
    fn rejects_missing_and_stale_objects() {
        assert_transfer_error(
            store(404, None, None, &[]).read_range(
                &object(),
                ByteRange {
                    start: 0,
                    end_exclusive: 1,
                },
            ),
            StoreError::NotFound,
            0,
        );
        assert_transfer_error(
            store(412, None, None, &[]).read_range(
                &object(),
                ByteRange {
                    start: 0,
                    end_exclusive: 1,
                },
            ),
            StoreError::PreconditionFailed,
            0,
        );
    }
    #[test]
    fn rejects_bad_range_size_checksum_and_version() {
        let obj = object();
        assert_transfer_error(
            store(206, Some("bytes 1-2/8"), Some("AAAAAA=="), b"ab").read_range(
                &obj,
                ByteRange {
                    start: 2,
                    end_exclusive: 4,
                },
            ),
            StoreError::InvalidResponse,
            2,
        );
        assert_transfer_error(
            store(206, Some("bytes 2-4/8"), Some("AAAAAA=="), b"ab").read_range(
                &obj,
                ByteRange {
                    start: 2,
                    end_exclusive: 5,
                },
            ),
            StoreError::InvalidResponse,
            2,
        );
        assert_transfer_error(
            store(206, Some("bytes 2-4/8"), Some("AQAAAA=="), b"abc").read_range(
                &obj,
                ByteRange {
                    start: 2,
                    end_exclusive: 5,
                },
            ),
            StoreError::ChecksumMismatch,
            3,
        );
        let mut foreign = obj.clone();
        foreign.version.bucket = "other".into();
        assert_eq!(
            store(206, Some("bytes 0-0/8"), Some("AAAAAA=="), b"a")
                .read_range(
                    &foreign,
                    ByteRange {
                        start: 0,
                        end_exclusive: 1
                    }
                )
                .unwrap_err(),
            StoreError::InvalidVersion
        );
        let wrong_generation = GcsStore {
            token: "test-token".into(),
            scheduler: test_scheduler(),
            cancel: None,
            metadata_bytes: Arc::new(AtomicU64::new(0)),
            discarded_retry_bytes: Arc::new(AtomicU64::new(0)),
            transport: Arc::new(fake(HttpResponse {
                status: 206,
                content_range: Some("bytes 2-4/8".into()),
                crc32c: Some("AAAAAA==".into()),
                generation: Some("10".into()),
                content_encoding: None,
                retry_after: None,
                body: b"abc".to_vec(),
            })),
        };
        assert_transfer_error(
            wrong_generation.read_range(
                &obj,
                ByteRange {
                    start: 2,
                    end_exclusive: 5,
                },
            ),
            StoreError::InvalidResponse,
            3,
        );
    }
    #[test]
    fn rejects_transparent_content_encoding_and_auth_statuses() {
        let encoded = GcsStore {
            token: "test-token".into(),
            scheduler: test_scheduler(),
            cancel: None,
            metadata_bytes: Arc::new(AtomicU64::new(0)),
            discarded_retry_bytes: Arc::new(AtomicU64::new(0)),
            transport: Arc::new(fake(HttpResponse {
                status: 206,
                content_range: Some("bytes 0-0/8".into()),
                crc32c: Some("AAAAAA==".into()),
                generation: Some("9".into()),
                content_encoding: Some("gzip".into()),
                retry_after: None,
                body: b"a".to_vec(),
            })),
        };
        assert_transfer_error(
            encoded.read_range(
                &object(),
                ByteRange {
                    start: 0,
                    end_exclusive: 1,
                },
            ),
            StoreError::InvalidResponse,
            1,
        );
        assert_transfer_error(
            store(401, None, None, &[]).read_range(
                &object(),
                ByteRange {
                    start: 0,
                    end_exclusive: 1,
                },
            ),
            StoreError::Unauthorized,
            0,
        );
        assert_transfer_error(
            store(403, None, None, &[]).read_range(
                &object(),
                ByteRange {
                    start: 0,
                    end_exclusive: 1,
                },
            ),
            StoreError::AccessDenied,
            0,
        );
    }

    #[test]
    fn rejects_unsafe_and_oversized_ranges() {
        assert_eq!(safe_key("../x").unwrap_err(), StoreError::UnsafeKey);
        assert_eq!(
            store(206, None, None, &[])
                .read_range(
                    &object(),
                    ByteRange {
                        start: 0,
                        end_exclusive: 8 + 1
                    }
                )
                .unwrap_err(),
            StoreError::InvalidRange
        );
        assert_eq!(
            store(206, None, None, &[])
                .read_range(
                    &object(),
                    ByteRange {
                        start: 0,
                        end_exclusive: MAX_RANGE + 1
                    }
                )
                .unwrap_err(),
            StoreError::InvalidRange
        );
    }
}
