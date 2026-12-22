use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

use omo_protocol::{
    data_source::{DataSourceSpec, TileScheme, ValueDecoderSpec},
    state::FailKind,
};
use omo_worker::proxy::{TileCache, TileKey, TileProxy};

fn source(url: String, scheme: TileScheme) -> DataSourceSpec {
    DataSourceSpec::WebTile {
        url_template: url,
        scheme,
        auth_profile: None,
        min_zoom: 0,
        max_zoom: 22,
        decoder: ValueDecoderSpec::DisplayOnly,
    }
}

fn mock_server(
    responses: Vec<(&'static str, &'static str, &'static str)>,
) -> (
    String,
    Arc<AtomicUsize>,
    mpsc::Receiver<String>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let count_thread = count.clone();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        for (status, headers, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 2048];
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&request).into_owned());
            count_thread.fetch_add(1, Ordering::SeqCst);
            let body = if status.starts_with("200") { body } else { "" };
            write!(
                stream,
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (
        format!("http://{address}/{{z}}/{{x}}/{{y}}"),
        count,
        rx,
        handle,
    )
}

#[test]
fn caches_responses_and_serves_them_offline_without_another_request() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count, _requests, server) = mock_server(vec![(
        "200 OK",
        "Content-Type: image/png\r\nCache-Control: max-age=3600\r\n",
        "raw-tile",
    )]);
    let online = TileProxy::open(dir.path(), false, 4096).unwrap();
    let spec = source(url, TileScheme::Xyz);
    let tile = online.fetch(&spec, "source-hash", 2, 1, 1).unwrap();
    assert_eq!(tile.bytes, b"raw-tile");
    assert_eq!(online.fetch(&spec, "source-hash", 2, 1, 1).unwrap(), tile);
    server.join().unwrap();

    let offline = TileProxy::open(dir.path(), true, 4096).unwrap();
    assert_eq!(offline.fetch(&spec, "source-hash", 2, 1, 1).unwrap(), tile);
    let error = offline.fetch(&spec, "source-hash", 2, 2, 1).unwrap_err();
    assert_eq!(
        error.kind,
        FailKind::Capability("remote data unavailable".into())
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn retries_server_errors_and_injects_auth_profile_header() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("auth.json"),
        r#"{"profiles":{"private":{"header":"Authorization","value":"Bearer secret-value"}}}"#,
    )
    .unwrap();
    let (url, count, requests, server) = mock_server(vec![
        ("503 Service Unavailable", "", ""),
        ("200 OK", "Cache-Control: max-age=3600\r\n", "tile"),
    ]);
    let proxy = TileProxy::open(dir.path(), false, 4096).unwrap();
    let mut spec = source(url, TileScheme::Xyz);
    if let DataSourceSpec::WebTile { auth_profile, .. } = &mut spec {
        *auth_profile = Some("private".into());
    }
    assert_eq!(
        proxy.fetch(&spec, "source-hash", 1, 0, 0).unwrap().bytes,
        b"tile"
    );
    server.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let _ = requests.recv().unwrap();
    let second = requests.recv().unwrap();
    assert!(
        second
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-value")
    );
}

#[test]
fn tms_y_is_flipped_and_expired_entry_uses_etag_revalidation() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count, requests, server) = mock_server(vec![(
        "304 Not Modified",
        "Cache-Control: max-age=3600\r\n",
        "",
    )]);
    let proxy = TileProxy::open(dir.path(), false, 4096).unwrap();
    let spec = source(url, TileScheme::Tms);
    let key = TileKey {
        source_hash: "source-hash".into(),
        z: 2,
        x: 1,
        y: 1,
    };
    let mut cache = TileCache::open_with_max_bytes(dir.path(), 4096).unwrap();
    cache
        .put(&key, "image/png", b"cached", Some("etag-1"), Some(0))
        .unwrap();
    drop(cache);

    let result = proxy.fetch(&spec, "source-hash", 2, 1, 1).unwrap();
    assert_eq!(result.bytes, b"cached");
    assert!(result.expires_at.unwrap() > 0);
    server.join().unwrap();
    let request = requests.recv().unwrap();
    assert!(request.starts_with("GET /2/1/2 HTTP/1.1"), "{request}");
    assert!(
        request
            .to_ascii_lowercase()
            .contains("if-none-match: etag-1")
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn authentication_secrets_do_not_appear_in_proxy_errors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("auth.json"),
        r#"{"profiles":{"private":{"header":"Authorization","value":"Bearer top-secret"}}}"#,
    )
    .unwrap();
    let proxy = TileProxy::open(dir.path(), false, 4096).unwrap();
    let mut spec = source("http://127.0.0.1:1/{z}/{x}/{y}".into(), TileScheme::Xyz);
    if let DataSourceSpec::WebTile { auth_profile, .. } = &mut spec {
        *auth_profile = Some("private".into());
    }
    let error = proxy.fetch(&spec, "hash", 1, 0, 0).unwrap_err();
    assert!(!error.to_string().contains("top-secret"));
}
