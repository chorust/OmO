//! Opt-in, UI-only seam for the governed CEF map viewport.
//!
//! The module stays behind the `map-cef` Cargo feature. The request policy and CSP are kept
//! independent of CEF FFI so they can be validated before the platform embedding adapter is added.

use std::fmt;

use omo_protocol::compute::ComputeGraph;
use serde_json::{Value, json};

mod runtime;
pub use runtime::{apply_csp_response_header, cef_permission_handler, cef_request_handler};

#[cfg(all(feature = "nsh-ui", target_os = "linux"))]
mod embed;
#[cfg(all(feature = "nsh-ui", target_os = "linux"))]
pub use embed::{init_cef_subprocess, register_components, shutdown_cef};

pub const CEF_MAP_COMPONENT: &str = "omo-cef-map";
pub const BUNDLE_ORIGIN: &str = "omo-app://bundle/";
pub const BUNDLE_ENTRYPOINT: &str = "omo-app://bundle/index.html";

#[derive(Clone)]
pub struct LoopbackSession {
    port: u16,
    token: String,
}

impl LoopbackSession {
    pub fn new(port: u16, token: impl Into<String>) -> Result<Self, &'static str> {
        let token = token.into();
        if port == 0 {
            return Err("loopback session port must be non-zero");
        }
        if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("loopback session token must be 256-bit hexadecimal");
        }
        Ok(Self { port, token })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Debug for LoopbackSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoopbackSession")
            .field("port", &self.port)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Eq, PartialEq)]
pub enum RequestDecision {
    AllowBundled,
    AllowLoopback { authorization: String },
    Cancel,
}

impl fmt::Debug for RequestDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllowBundled => formatter.write_str("AllowBundled"),
            Self::AllowLoopback { .. } => {
                formatter.write_str("AllowLoopback { authorization: [REDACTED] }")
            }
            Self::Cancel => formatter.write_str("Cancel"),
        }
    }
}

/// Policy object intended to be called by CEF's `OnBeforeResourceLoad` adapter.
#[derive(Clone, Debug)]
pub struct CefRequestHandler {
    session: LoopbackSession,
}

impl CefRequestHandler {
    pub fn new(session: LoopbackSession) -> Self {
        Self { session }
    }

    pub fn on_before_resource_load(&self, url: &str) -> RequestDecision {
        if safe_path_after_prefix(url, BUNDLE_ORIGIN).is_some() {
            return RequestDecision::AllowBundled;
        }

        let loopback_origin = format!("http://127.0.0.1:{}/v1/", self.session.port);
        if let Some(path) = safe_path_after_prefix(url, &loopback_origin) {
            let segments = path.split('/').collect::<Vec<_>>();
            let valid_route = match segments.as_slice() {
                ["blocks", block_id] => valid_block_id(block_id),
                ["tiles", source_id, z, x, y] => valid_tile(source_id, z, x, y),
                _ => false,
            };
            if valid_route {
                return RequestDecision::AllowLoopback {
                    authorization: format!("Bearer {}", self.session.token),
                };
            }
        }

        RequestDecision::Cancel
    }

    pub fn content_security_policy(&self) -> String {
        let origin = format!("http://127.0.0.1:{}", self.session.port);
        format!(
            "default-src 'self'; connect-src 'self' {origin}; img-src 'self' blob: data: {origin}; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self' blob:; object-src 'none'; base-uri 'self'"
        )
    }
}

#[derive(Clone, Debug)]
pub struct CspResponseInterceptor {
    content_security_policy: String,
}

impl CspResponseInterceptor {
    pub fn new(content_security_policy: String) -> Self {
        Self {
            content_security_policy,
        }
    }

    pub fn intercept(&self, url: &str) -> Option<(&'static str, &str)> {
        safe_path_after_prefix(url, BUNDLE_ORIGIN).map(|_| {
            (
                "Content-Security-Policy",
                self.content_security_policy.as_str(),
            )
        })
    }
}

/// Initial host state passed to the later CEF surface adapter in `T030`.
#[derive(Clone, Debug)]
pub struct CefMapHost {
    request_handler: CefRequestHandler,
    csp_interceptor: CspResponseInterceptor,
}

impl CefMapHost {
    pub fn new(session: LoopbackSession) -> Self {
        let request_handler = CefRequestHandler::new(session);
        let csp_interceptor =
            CspResponseInterceptor::new(request_handler.content_security_policy());
        Self {
            request_handler,
            csp_interceptor,
        }
    }

    pub fn request_handler(&self) -> &CefRequestHandler {
        &self.request_handler
    }

    pub fn csp_interceptor(&self) -> &CspResponseInterceptor {
        &self.csp_interceptor
    }

    pub fn content_security_policy(&self) -> &str {
        &self.csp_interceptor.content_security_policy
    }

    /// Controlled payload sent to the first-party viewport after the CEF child surface loads.
    /// The token is intentionally kept only in this in-memory message and never placed in a URL.
    pub fn viewport_bootstrap(&self) -> Value {
        json!({
            "type": "omo.map.session",
            "protocol": 1,
            "bundle": BUNDLE_ENTRYPOINT,
            "csp": self.content_security_policy(),
            "session": {
                "base_url": format!("http://127.0.0.1:{}", self.request_handler.session.port),
                "token": self.request_handler.session.token.clone(),
            }
        })
    }

    pub fn compute_message(graph: &ComputeGraph) -> Result<Value, String> {
        serde_json::to_value(json!({
            "type": "omo.map.compute",
            "protocol": 1,
            "graph": graph,
        }))
        .map_err(|error| error.to_string())
    }

    pub fn snapshot_message(
        revision: u64,
        blocks: &[Value],
        compute_graph: Option<&ComputeGraph>,
        provenance: Option<&str>,
    ) -> Value {
        json!({
            "type": "omo.map.snapshot",
            "protocol": 1,
            "revision": revision,
            "blocks": blocks,
            "compute_graph": compute_graph,
            "provenance": provenance,
        })
    }
}

/// Parse the worker `ready` event's `local_http` object strictly for IPv4 loopback sessions.
pub fn parse_local_http_session(local_http: &Value) -> Result<LoopbackSession, &'static str> {
    let base_url = local_http
        .get("base_url")
        .and_then(Value::as_str)
        .ok_or("local_http.base_url is missing")?;
    let token = local_http
        .get("token")
        .and_then(Value::as_str)
        .ok_or("local_http.token is missing")?;
    let port_str = base_url
        .strip_prefix("http://127.0.0.1:")
        .ok_or("local_http.base_url must be http://127.0.0.1:<port>")?;
    let port = port_str
        .parse::<u16>()
        .map_err(|_| "local_http.base_url has an invalid port")?;
    LoopbackSession::new(port, token)
}

/// Serialize a controlled host->viewport `postMessage` call targeting only `window.location.origin`.
pub fn post_message_js(payload: &Value) -> Result<String, String> {
    let encoded = serde_json::to_string(payload).map_err(|error| error.to_string())?;
    Ok(format!(
        "window.postMessage({encoded}, window.location.origin);"
    ))
}

fn safe_path_after_prefix<'a>(url: &'a str, prefix: &str) -> Option<&'a str> {
    if !url.is_ascii()
        || !url.starts_with(prefix)
        || url.bytes().any(|byte| !byte.is_ascii_graphic())
        || url.contains(['@', '%', '\\', '?', '#'])
    {
        return None;
    }
    let path = &url[prefix.len()..];
    if path.is_empty()
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(path)
}

fn valid_block_id(block_id: &str) -> bool {
    (1..=96).contains(&block_id.len())
        && block_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_tile(source_id: &str, z: &str, x: &str, y: &str) -> bool {
    if omo_protocol::data_source::validate_source_id(source_id).is_err() {
        return false;
    }
    let (Ok(z), Ok(x), Ok(y)) = (z.parse::<u8>(), x.parse::<u32>(), y.parse::<u32>()) else {
        return false;
    };
    z <= 22 && x < (1u32 << z) && y < (1u32 << z)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> LoopbackSession {
        LoopbackSession::new(43127, "a".repeat(64)).unwrap()
    }

    #[test]
    fn allows_bundled_assets_and_authenticated_loopback_v1_only() {
        let handler = CefRequestHandler::new(session());
        assert_eq!(
            handler.on_before_resource_load("omo-app://bundle/index.html"),
            RequestDecision::AllowBundled
        );
        assert_eq!(
            handler.on_before_resource_load("http://127.0.0.1:43127/v1/blocks/block-a"),
            RequestDecision::AllowLoopback {
                authorization: format!("Bearer {}", "a".repeat(64)),
            }
        );
        for url in [
            "https://example.com/tile.png",
            "ws://127.0.0.1:43127/v1/blocks/block-a",
            "wss://example.com/socket",
            "http://localhost:43127/v1/blocks/block-a",
            "http://127.0.0.1:43128/v1/blocks/block-a",
            "http://127.0.0.1:43127/other/path",
            "http://127.0.0.1:43127/v1/blocks/block-a/extra",
            "http://127.0.0.1:43127/v1/tiles/source/23/0/0",
            "http://127.0.0.1:43127/v1/tiles/source/1/2/0",
            "http://127.0.0.1:43127/v1/blocks/блок",
            "http://user@127.0.0.1:43127/v1/blocks/block-a",
            "http://127.0.0.1:43127/v1/blocks/%2e%2e/secret",
            "omo-app://bundle.attacker/index.html",
            "omo-app://bundle/../secret",
        ] {
            assert_eq!(
                handler.on_before_resource_load(url),
                RequestDecision::Cancel,
                "{url}"
            );
        }
    }

    #[test]
    fn csp_only_connects_to_the_session_loopback_port() {
        let host = CefMapHost::new(session());
        assert_eq!(host.request_handler().session.port(), 43127);
        assert!(
            host.content_security_policy()
                .contains("connect-src 'self' http://127.0.0.1:43127")
        );
        assert!(host.content_security_policy().contains("object-src 'none'"));
        assert!(!host.content_security_policy().contains("https://"));
        assert_eq!(
            host.csp_interceptor()
                .intercept("omo-app://bundle/index.html"),
            Some(("Content-Security-Policy", host.content_security_policy()))
        );
        assert_eq!(
            host.csp_interceptor().intercept("https://example.com/"),
            None
        );
        for url in [
            "omo-app://bundle/",
            "omo-app://bundle/index.html?v=1",
            "omo-app://bundle/index.html#fragment",
            "omo-app://bundle/../index.html",
        ] {
            assert_eq!(
                host.request_handler().on_before_resource_load(url),
                RequestDecision::Cancel,
                "request handler: {url}"
            );
            assert_eq!(
                host.csp_interceptor().intercept(url),
                None,
                "response interceptor: {url}"
            );
        }
    }

    #[test]
    fn viewport_bootstrap_contains_only_the_controlled_bundle_and_loopback_session() {
        let host = CefMapHost::new(session());
        let message = host.viewport_bootstrap();
        assert_eq!(message["type"], "omo.map.session");
        assert_eq!(message["bundle"], BUNDLE_ENTRYPOINT);
        assert_eq!(message["session"]["base_url"], "http://127.0.0.1:43127");
        assert_eq!(message["session"]["token"], "a".repeat(64));
        assert!(!message.to_string().contains("https://"));
    }

    #[test]
    fn session_tokens_must_be_256_bit_hex_and_are_redacted_in_debug() {
        assert!(LoopbackSession::new(43127, "not-a-token").is_err());
        assert!(LoopbackSession::new(0, "a".repeat(64)).is_err());
        assert!(!format!("{:?}", session()).contains(&"a".repeat(64)));
        let decision = CefRequestHandler::new(session())
            .on_before_resource_load("http://127.0.0.1:43127/v1/blocks/block-a");
        assert!(!format!("{decision:?}").contains(&"a".repeat(64)));
    }

    #[test]
    fn parses_only_strict_loopback_ready_sessions() {
        let token = "b".repeat(64);
        let parsed = parse_local_http_session(&json!({
            "base_url": "http://127.0.0.1:43127",
            "token": token,
        }))
        .unwrap();
        assert_eq!(parsed.port(), 43127);
        for bad in [
            json!({"base_url": "http://0.0.0.0:43127", "token": token}),
            json!({"base_url": "http://localhost:43127", "token": token}),
            json!({"base_url": "https://127.0.0.1:43127", "token": token}),
            json!({"base_url": "http://127.0.0.1:0", "token": token}),
            json!({"base_url": "http://127.0.0.1:43127/extra", "token": token}),
            json!({"base_url": "http://127.0.0.1:43127", "token": "short"}),
        ] {
            assert!(parse_local_http_session(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn snapshot_and_post_message_bridge_use_controlled_origin() {
        let message = CefMapHost::snapshot_message(3, &[], None, Some("native_numeric"));
        assert_eq!(message["type"], "omo.map.snapshot");
        assert_eq!(message["revision"], 3);
        let js = post_message_js(&message).unwrap();
        assert!(js.starts_with("window.postMessage("));
        assert!(js.ends_with(", window.location.origin);"));
    }
}
