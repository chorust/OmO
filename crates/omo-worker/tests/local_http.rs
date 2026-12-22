use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    sync::Arc,
    time::Duration,
};

use omo_worker::{local_http::LocalHttpServer, proxy::TileProxy};
use tempfile::tempdir;

fn request(server: &LocalHttpServer, path: &str, authorization: Option<&str>) -> String {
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
    if let Some(authorization) = authorization {
        write!(stream, "Authorization: {authorization}\r\n").unwrap();
    }
    stream.write_all(b"Connection: close\r\n\r\n").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn local_http_transport_is_loopback_only_and_requires_the_session_token() {
    let temp = tempdir().unwrap();
    let proxy = Arc::new(TileProxy::open(temp.path(), true, 1024 * 1024).unwrap());
    let (server, _handle) = LocalHttpServer::bind(proxy).unwrap();
    let unauthorized = request(&server, "/v1/blocks/missing", None);
    assert!(unauthorized.starts_with("HTTP/1.1 401"));
    let token = format!("Bearer {}", server.metadata().token);
    let missing = request(&server, "/v1/blocks/missing", Some(&token));
    assert!(missing.starts_with("HTTP/1.1 404"));
    let query_missing = request(
        &server,
        &format!("/v1/blocks/missing?token={}", server.metadata().token),
        None,
    );
    assert!(query_missing.starts_with("HTTP/1.1 404"));
    let bad_query = request(
        &server,
        &format!("/v1/blocks/missing?token={}", "0".repeat(64)),
        None,
    );
    assert!(bad_query.starts_with("HTTP/1.1 401"));
    assert!(server.metadata().base_url.starts_with("http://127.0.0.1:"));
}
