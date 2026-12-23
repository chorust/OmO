//! Per-worker-generation loopback transport for numeric blocks and cached source tiles.
//!
//! The listener binds only to IPv4 loopback. Its bearer token is generated for each enabled
//! session and is never written to the worker bootstrap report or diagnostics.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use omo_engine::block_arena::BlockArenaReader;
use omo_protocol::{
    data_source::{
        BlockTransport, DataSourceSpec, NumericBlockRef, SourceDescriptor, validate_source_id,
    },
    map::ValueProvenance,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::proxy::TileProxy;

const REQUEST_LINE_LIMIT: usize = 8 * 1024;
const HEADER_LINE_LIMIT: usize = 8 * 1024;
const HEADER_TOTAL_LIMIT: usize = 32 * 1024;
const CONNECTION_QUEUE_CAPACITY: usize = 64;
const REQUEST_WORKERS: usize = 4;
const MAX_REGISTERED_BLOCKS: usize = 65_536;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum LocalHttpError {
    #[error("local HTTP listener failed: {0}")]
    Io(#[from] io::Error),
    #[error("operating system random source failed: {0}")]
    Random(String),
    #[error("local HTTP block registration requires an arena slice")]
    WrongBlockTransport,
}

#[derive(Clone, Serialize)]
pub struct LocalHttpMetadata {
    pub base_url: String,
    pub token: String,
}

impl std::fmt::Debug for LocalHttpMetadata {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalHttpMetadata")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone)]
pub struct LocalHttpHandle {
    state: Arc<SharedState>,
    port: u16,
}

impl LocalHttpHandle {
    /// Register the arena-backed copy used by `GET /v1/blocks/{block_id}`.
    pub fn register_block(&self, block: NumericBlockRef) -> Result<(), LocalHttpError> {
        if !matches!(block.transport, BlockTransport::ArenaSlice { .. }) {
            return Err(LocalHttpError::WrongBlockTransport);
        }
        let block_id = block.block_id.clone();
        let mut store = self
            .state
            .blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if store.refs.insert(block_id.clone(), block).is_none() {
            store.order.push_back(block_id);
        }
        while store.order.len() > MAX_REGISTERED_BLOCKS {
            if let Some(expired) = store.order.pop_front() {
                store.refs.remove(&expired);
            }
        }
        Ok(())
    }

    /// Publish the source specification needed for tile-cache misses.
    pub fn register_source(&self, descriptor: SourceDescriptor, spec: DataSourceSpec) {
        let source = TileSource {
            source_hash: descriptor.source_hash,
            spec,
            provenance: descriptor.provenance,
        };
        self.state
            .tile_sources
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(descriptor.source_id, source);
    }

    /// Canonical path advertised in a `NumericBlockRef` using `LocalHttp` transport.
    pub fn block_path(&self, block_id: &str) -> String {
        format!("/v1/blocks/{block_id}")
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

struct TileSource {
    source_hash: String,
    spec: DataSourceSpec,
    provenance: ValueProvenance,
}

#[derive(Default)]
struct BlockStore {
    refs: HashMap<String, NumericBlockRef>,
    order: VecDeque<String>,
}

struct SharedState {
    blocks: Mutex<BlockStore>,
    tile_sources: RwLock<HashMap<String, TileSource>>,
    tile_proxy: Arc<TileProxy>,
    token: Vec<u8>,
    port: u16,
}

/// Owns the listener and request pool. Dropping it stops the listener before joining the pool.
pub struct LocalHttpServer {
    metadata: LocalHttpMetadata,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    request_threads: Vec<JoinHandle<()>>,
    port: u16,
}

impl LocalHttpServer {
    pub fn bind(tile_proxy: Arc<TileProxy>) -> Result<(Self, LocalHttpHandle), LocalHttpError> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let mut token = [0u8; 32];
        getrandom::fill(&mut token).map_err(|error| LocalHttpError::Random(error.to_string()))?;
        let token = encode_hex(&token).into_bytes();
        let state = Arc::new(SharedState {
            blocks: Mutex::new(BlockStore::default()),
            tile_sources: RwLock::new(HashMap::new()),
            tile_proxy,
            token: token.clone(),
            port,
        });
        let metadata = LocalHttpMetadata {
            base_url: format!("http://127.0.0.1:{port}"),
            token: String::from_utf8(token).expect("hex token is UTF-8"),
        };
        let handle = LocalHttpHandle {
            state: Arc::clone(&state),
            port,
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let (connections_tx, connections_rx) = mpsc::sync_channel(CONNECTION_QUEUE_CAPACITY);
        let connections_rx = Arc::new(Mutex::new(connections_rx));
        let mut request_threads = Vec::with_capacity(REQUEST_WORKERS);
        for index in 0..REQUEST_WORKERS {
            let rx = Arc::clone(&connections_rx);
            let state = Arc::clone(&state);
            request_threads.push(
                thread::Builder::new()
                    .name(format!("omo-local-http-{index}"))
                    .spawn(move || request_loop(rx, state))?,
            );
        }
        let accept_shutdown = Arc::clone(&shutdown);
        let accept_state = Arc::clone(&state);
        let accept_thread = thread::Builder::new()
            .name("omo-local-http-listener".into())
            .spawn(move || accept_loop(listener, connections_tx, accept_shutdown, accept_state))?;

        Ok((
            Self {
                metadata,
                shutdown,
                accept_thread: Some(accept_thread),
                request_threads,
                port,
            },
            handle,
        ))
    }

    pub fn metadata(&self) -> &LocalHttpMetadata {
        &self.metadata
    }
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port));
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        for thread in self.request_threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    connections: SyncSender<TcpStream>,
    shutdown: Arc<AtomicBool>,
    state: Arc<SharedState>,
) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => match connections.try_send(stream) {
                Ok(()) => {}
                Err(TrySendError::Full(mut stream)) => {
                    let _ = write_response(&mut stream, 503, &[], b"busy");
                }
                Err(TrySendError::Disconnected(_)) => break,
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(_) if shutdown.load(Ordering::Acquire) => break,
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
    drop(connections);
    drop(state);
}

fn request_loop(receiver: Arc<Mutex<Receiver<TcpStream>>>, state: Arc<SharedState>) {
    loop {
        let connection = receiver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv();
        let Ok(mut stream) = connection else {
            break;
        };
        // BSD/macOS inherits O_NONBLOCK from the listener; switch back to blocking so read/write
        // timeouts govern multi-packet requests instead of failing with WouldBlock -> 400.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let response = read_request(&stream).map(|request| handle_request(request, &state));
        match response {
            Ok(response) => {
                let _ = write_response(
                    &mut stream,
                    response.status,
                    &response.headers,
                    &response.body,
                );
            }
            Err(_) => {
                let _ = write_response(&mut stream, 400, &[], b"bad request");
            }
        }
        let _ = stream.shutdown(Shutdown::Both);
    }
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

fn read_request(stream: &TcpStream) -> io::Result<HttpRequest> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    read_bounded_line(&mut reader, &mut first, REQUEST_LINE_LIMIT)?;
    let mut parts = first.trim_end_matches(['\r', '\n']).split(' ');
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if method.is_empty()
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
        || path.is_empty()
        || version != "HTTP/1.1"
        || parts.next().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid request line",
        ));
    }
    let mut headers = HashMap::new();
    let mut total = first.len();
    loop {
        let mut line = String::new();
        read_bounded_line(&mut reader, &mut line, HEADER_LINE_LIMIT)?;
        total = total.saturating_add(line.len());
        if total > HEADER_TOTAL_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid header"))?;
        if name.is_empty()
            || !name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid header name",
            ));
        }
        let name = name.to_ascii_lowercase();
        if headers.insert(name, value.trim().to_owned()).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate header",
            ));
        }
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
        || headers
            .get("content-length")
            .is_some_and(|value| value != "0")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request bodies are unsupported",
        ));
    }
    Ok(HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        headers,
    })
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    line: &mut String,
    max_len: usize,
) -> io::Result<()> {
    let read = reader.take((max_len + 1) as u64).read_line(line)?;
    if read == 0 || read > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "line too large or incomplete",
        ));
    }
    Ok(())
}

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn handle_request(request: HttpRequest, state: &SharedState) -> HttpResponse {
    if request.headers.get("host").map(String::as_str)
        != Some(format!("127.0.0.1:{}", state.port).as_str())
    {
        return response(400, b"invalid host".to_vec(), None, None);
    }
    let (raw_path, query_token) = match request.path.split_once('?') {
        Some((path, query)) => {
            let Some(token) = query.strip_prefix("token=").filter(|value| {
                !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric())
            }) else {
                return response(404, b"not found".to_vec(), None, None);
            };
            (path, Some(token))
        }
        None => (request.path.as_str(), None),
    };
    let Some(route) = parse_route(raw_path) else {
        return response(404, b"not found".to_vec(), None, None);
    };
    if request.method == "OPTIONS" {
        let method_ok = request
            .headers
            .get("access-control-request-method")
            .is_some_and(|method| method.eq_ignore_ascii_case("GET"));
        let headers_ok = request
            .headers
            .get("access-control-request-headers")
            .is_none_or(|headers| {
                headers.split(',').all(|header| {
                    matches!(
                        header.trim().to_ascii_lowercase().as_str(),
                        "authorization" | "content-type"
                    )
                })
            });
        if method_ok && headers_ok {
            return HttpResponse {
                status: 204,
                headers: cors_headers(),
                body: Vec::new(),
            };
        }
        return response(403, b"preflight denied".to_vec(), None, None);
    }
    if request.method != "GET" {
        return response(405, b"method not allowed".to_vec(), None, None);
    }
    let header_token = request
        .headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "));
    let authorized = match (header_token, query_token) {
        (Some(header), Some(query)) => {
            constant_time_eq(header.as_bytes(), &state.token)
                && constant_time_eq(query.as_bytes(), &state.token)
        }
        (Some(header), None) => constant_time_eq(header.as_bytes(), &state.token),
        (None, Some(query)) => constant_time_eq(query.as_bytes(), &state.token),
        (None, None) => false,
    };
    if !authorized {
        return response(401, b"unauthorized".to_vec(), None, None);
    }

    match route {
        Route::Block(block_id) => {
            serve_block(&block_id, request.headers.get("if-none-match"), state)
        }
        Route::Tile { source_id, z, x, y } => serve_tile(
            &source_id,
            z,
            x,
            y,
            request.headers.get("if-none-match"),
            state,
        ),
    }
}

fn serve_block(
    block_id: &str,
    if_none_match: Option<&String>,
    state: &SharedState,
) -> HttpResponse {
    let block = state
        .blocks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .refs
        .get(block_id)
        .cloned();
    let Some(block) = block else {
        return response(404, b"block not found".to_vec(), None, None);
    };
    let reader = match BlockArenaReader::open(&block) {
        Ok(reader) => reader,
        Err(_) => return response(500, b"block integrity check failed".to_vec(), None, None),
    };
    let etag = block.content_sha256;
    if etag_matches(if_none_match, &etag) {
        return response(
            304,
            Vec::new(),
            Some(&etag),
            Some("application/octet-stream"),
        );
    }
    response(
        200,
        reader.bytes().to_vec(),
        Some(&etag),
        Some("application/octet-stream"),
    )
}

fn serve_tile(
    source_id: &str,
    z: u8,
    x: u32,
    y: u32,
    if_none_match: Option<&String>,
    state: &SharedState,
) -> HttpResponse {
    let source = state
        .tile_sources
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(source_id)
        .map(|source| {
            (
                source.source_hash.clone(),
                source.spec.clone(),
                source.provenance,
            )
        });
    let Some((source_hash, spec, provenance)) = source else {
        return response(404, b"source not found".to_vec(), None, None);
    };
    let tile = match state.tile_proxy.fetch(&spec, &source_hash, z, x, y) {
        Ok(tile) => tile,
        Err(_) => return response(502, b"tile unavailable".to_vec(), None, None),
    };
    let etag = encode_hex(&Sha256::digest(&tile.bytes));
    if etag_matches(if_none_match, &etag) {
        let mut response = response(304, Vec::new(), Some(&etag), Some(&tile.content_type));
        response
            .headers
            .push(("X-Omo-Provenance".into(), provenance.label().into()));
        return response;
    }
    let mut response = response(200, tile.bytes, Some(&etag), Some(&tile.content_type));
    response
        .headers
        .push(("X-Omo-Provenance".into(), provenance.label().into()));
    response
}

enum Route {
    Block(String),
    Tile {
        source_id: String,
        z: u8,
        x: u32,
        y: u32,
    },
}

fn parse_route(path: &str) -> Option<Route> {
    if !path.is_ascii()
        || path
            .bytes()
            .any(|byte| byte == b'%' || byte == b'\\' || byte == b'?')
    {
        return None;
    }
    let segments = path.strip_prefix("/v1/")?.split('/').collect::<Vec<_>>();
    match segments.as_slice() {
        ["blocks", block_id]
            if (1..=96).contains(&block_id.len())
                && block_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) =>
        {
            Some(Route::Block((*block_id).to_owned()))
        }
        ["tiles", source_id, z, x, y] => {
            if validate_source_id(source_id).is_err() {
                return None;
            }
            let (Ok(z), Ok(x), Ok(y)) = (z.parse::<u8>(), x.parse::<u32>(), y.parse::<u32>())
            else {
                return None;
            };
            if z > 22 || x >= (1u32 << z) || y >= (1u32 << z) {
                return None;
            }
            Some(Route::Tile {
                source_id: (*source_id).to_owned(),
                z,
                x,
                y,
            })
        }
        _ => None,
    }
}

fn response(
    status: u16,
    body: Vec<u8>,
    etag: Option<&str>,
    content_type: Option<&str>,
) -> HttpResponse {
    let mut headers = cors_headers();
    headers.push(("Cache-Control".into(), "no-store".into()));
    if let Some(etag) = etag {
        headers.push(("ETag".into(), format!("\"{etag}\"")));
    }
    if let Some(content_type) = content_type.filter(|value| valid_header_value(value)) {
        headers.push(("Content-Type".into(), content_type.to_owned()));
    }
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn cors_headers() -> Vec<(String, String)> {
    vec![
        ("Access-Control-Allow-Origin".into(), "*".into()),
        ("Access-Control-Allow-Methods".into(), "GET, OPTIONS".into()),
        (
            "Access-Control-Allow-Headers".into(),
            "Authorization, Content-Type, If-None-Match".into(),
        ),
        (
            "Access-Control-Expose-Headers".into(),
            "ETag, X-Omo-Provenance".into(),
        ),
    ]
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    write!(stream, "HTTP/1.1 {status} {reason}\r\n")?;
    for (name, value) in headers {
        if valid_header_value(name) && valid_header_value(value) {
            write!(stream, "{name}: {value}\r\n")?;
        }
    }
    write!(
        stream,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn etag_matches(header: Option<&String>, etag: &str) -> bool {
    let expected = format!("\"{etag}\"");
    header.is_some_and(|header| {
        header
            .split(',')
            .map(str::trim)
            .any(|candidate| candidate == expected || candidate == "*")
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn constant_time_eq(candidate: &[u8], expected: &[u8]) -> bool {
    let mut difference = candidate.len() ^ expected.len();
    for index in 0..candidate.len().max(expected.len()) {
        difference |= usize::from(
            candidate.get(index).copied().unwrap_or_default()
                ^ expected.get(index).copied().unwrap_or_default(),
        );
    }
    difference == 0
}

fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (byte >= b' ' && byte != 0x7f))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
        sync::Arc,
        thread,
        time::Duration,
    };

    use omo_engine::block_arena::BlockArenaWriter;
    use omo_protocol::{
        data_source::{
            BlockPixelFormat, DataSourceSpec, GridGeometry, NumericBlockRef, TileScheme,
            ValueDecoderSpec,
        },
        map::{TileCoord, ValueProvenance},
    };
    use tempfile::tempdir;

    use crate::proxy::TileProxy;

    use super::{LocalHttpServer, constant_time_eq};

    fn request(
        server: &LocalHttpServer,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (u16, String, Vec<u8>) {
        let port = server
            .metadata
            .base_url
            .rsplit(':')
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let mut stream = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
        )
        .unwrap();
        for (name, value) in headers {
            write!(stream, "{name}: {value}\r\n").unwrap();
        }
        write!(stream, "Connection: close\r\n\r\n").unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8(response[..split].to_vec()).unwrap();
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
        (status, etag, response[split + 4..].to_vec())
    }

    fn server() -> (tempfile::TempDir, LocalHttpServer, super::LocalHttpHandle) {
        let temp = tempdir().unwrap();
        let proxy = Arc::new(TileProxy::open(temp.path(), true, 1024 * 1024).unwrap());
        let (server, handle) = LocalHttpServer::bind(proxy).unwrap();
        (temp, server, handle)
    }

    fn registered_block(temp: &tempfile::TempDir) -> NumericBlockRef {
        let mut arena = BlockArenaWriter::new(temp.path(), 1).unwrap();
        let bytes = [1u8, 2, 3, 4, 5, 6];
        let (transport, digest) = arena.append("block-1", &bytes).unwrap();
        NumericBlockRef {
            block_id: "block-1".into(),
            source_id: "source-1".into(),
            generation: 1,
            provenance: ValueProvenance::NativeNumeric,
            geometry: GridGeometry::WebMercatorTile {
                coord: TileCoord { z: 1, x: 0, y: 0 },
                width: 1,
                height: 1,
            },
            pixel_format: BlockPixelFormat::Rgba8Unorm,
            decoder: ValueDecoderSpec::DisplayOnly,
            transport,
            content_sha256: digest,
            source_object: None,
            snapshot_id: None,
        }
    }

    fn auth(server: &LocalHttpServer) -> String {
        format!("Bearer {}", server.metadata.token)
    }

    #[test]
    fn listener_is_loopback_ephemeral_and_token_is_redacted() {
        let (_temp, server, _handle) = server();
        assert!(server.metadata.base_url.starts_with("http://127.0.0.1:"));
        assert_eq!(server.metadata.token.len(), 64);
        assert!(!format!("{:?}", server.metadata).contains(&server.metadata.token));
    }

    #[test]
    fn preflight_does_not_require_bearer_token_and_has_required_cors_headers() {
        let (_temp, server, _handle) = server();
        let (status, _, body) = request(
            &server,
            "OPTIONS",
            "/v1/blocks/block-1",
            &[
                ("Origin", "omo-app://bundle/"),
                ("Access-Control-Request-Method", "GET"),
                ("Access-Control-Request-Headers", "authorization"),
            ],
        );
        assert_eq!(status, 204);
        assert!(body.is_empty());
    }

    #[test]
    fn block_get_authenticates_before_serving_and_supports_etag() {
        let (temp, server, handle) = server();
        let block = registered_block(&temp);
        handle.register_block(block).unwrap();
        let path = handle.block_path("block-1");
        let (status, etag, body) = request(&server, "GET", &path, &[]);
        assert_eq!(status, 401);
        assert!(etag.is_empty());
        assert!(body.is_empty() || body == b"unauthorized");

        let auth = auth(&server);
        let (status, etag, body) = request(&server, "GET", &path, &[("Authorization", &auth)]);
        assert_eq!(status, 200);
        assert_eq!(
            etag,
            format!(
                "\"{}\"",
                handle.state.blocks.lock().unwrap().refs["block-1"].content_sha256
            )
        );
        assert_eq!(body, [1u8, 2, 3, 4, 5, 6]);

        let (status, _, body) = request(
            &server,
            "GET",
            &path,
            &[("Authorization", &auth), ("If-None-Match", &etag)],
        );
        assert_eq!(status, 304);
        assert!(body.is_empty());
        let wrong_auth = format!("Bearer {}", "0".repeat(64));
        let (status, _, _) = request(
            &server,
            "GET",
            &path,
            &[("Authorization", &wrong_auth), ("If-None-Match", &etag)],
        );
        assert_eq!(status, 401);
    }

    #[test]
    fn query_token_authentication_matches_worker_protocol_contract() {
        let (temp, server, handle) = server();
        let block = registered_block(&temp);
        handle.register_block(block).unwrap();
        let path = handle.block_path("block-1");

        let valid_query = format!("{path}?token={}", server.metadata.token);
        let (status, _, body) = request(&server, "GET", &valid_query, &[]);
        assert_eq!(status, 200);
        assert_eq!(body, [1u8, 2, 3, 4, 5, 6]);

        let wrong_query = format!("{path}?token={}", "0".repeat(64));
        let (status, _, _) = request(&server, "GET", &wrong_query, &[]);
        assert_eq!(status, 401);

        let auth = auth(&server);
        let (status, _, _) = request(&server, "GET", &wrong_query, &[("Authorization", &auth)]);
        assert_eq!(status, 401);
    }

    #[test]
    fn unknown_and_ambiguous_routes_do_not_resolve() {
        let (_temp, server, _handle) = server();
        let auth = auth(&server);
        for path in [
            "/v1/blocks/../secret",
            "/v1/blocks/block-1?other=secret",
            "/v1/blocks/block-1?token=secret&extra=1",
            "/v1/tiles/source/23/0/0",
            "/v1/tiles/source/1/2/0",
        ] {
            let (status, _, _) = request(&server, "GET", path, &[("Authorization", &auth)]);
            assert_eq!(status, 404, "{path}");
        }
    }

    #[test]
    fn tile_route_fetches_only_registered_sources_and_returns_digest() {
        let temp = tempdir().unwrap();
        let upstream = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let upstream_thread = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 9\r\nConnection: close\r\n\r\ntile-data")
                .unwrap();
        });
        let proxy = Arc::new(TileProxy::open(temp.path(), false, 1024 * 1024).unwrap());
        let (server, handle) = LocalHttpServer::bind(proxy).unwrap();
        let spec = DataSourceSpec::WebTile {
            url_template: format!("http://127.0.0.1:{upstream_port}/{{z}}/{{x}}/{{y}}.png"),
            scheme: TileScheme::Xyz,
            auth_profile: None,
            min_zoom: 1,
            max_zoom: 1,
            decoder: ValueDecoderSpec::DisplayOnly,
        };
        let descriptor = omo_protocol::data_source::SourceDescriptor {
            source_id: "terrain".into(),
            source_hash: spec.source_hash().unwrap(),
            provenance: ValueProvenance::DisplayOnly,
            decoder: ValueDecoderSpec::DisplayOnly,
            min_zoom: 1,
            max_zoom: 1,
            supports_numeric_compute: false,
        };
        handle.register_source(descriptor, spec);
        let auth = auth(&server);
        let (status, etag, body) = request(
            &server,
            "GET",
            "/v1/tiles/terrain/1/0/0",
            &[("Authorization", &auth)],
        );
        assert_eq!(status, 200);
        assert_eq!(body, b"tile-data");
        assert_eq!(etag.len(), 66);
        upstream_thread.join().unwrap();
    }

    #[test]
    fn malformed_preflight_and_non_get_methods_are_rejected() {
        let (_temp, server, _handle) = server();
        let (status, _, _) = request(
            &server,
            "OPTIONS",
            "/v1/blocks/block-1",
            &[("Access-Control-Request-Method", "POST")],
        );
        assert_eq!(status, 403);
        let (status, _, _) = request(&server, "POST", "/v1/blocks/block-1", &[]);
        assert_eq!(status, 405);
    }

    #[test]
    fn token_comparison_checks_all_bytes_and_rejects_different_lengths() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"samf"));
        assert!(!constant_time_eq(b"same", b"same!"));
    }
}
