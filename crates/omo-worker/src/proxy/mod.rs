pub mod cache;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use omo_protocol::{
    data_source::{DataSourceSpec, TileScheme},
    state::FailKind,
};
use serde::Deserialize;
use thiserror::Error;

pub use cache::{CachedTile, TileCache};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileKey {
    pub source_hash: String,
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct ProxyError {
    pub kind: FailKind,
    message: String,
}

impl ProxyError {
    fn capability(message: &'static str) -> Self {
        Self {
            kind: FailKind::Capability(message.into()),
            message: message.into(),
        }
    }
    fn cache() -> Self {
        Self::capability("tile cache unavailable")
    }
}

pub struct TileProxy {
    data_dir: PathBuf,
    offline: bool,
    cache: Mutex<TileCache>,
    requests: tokio::sync::Semaphore,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct AuthFile {
    profiles: std::collections::HashMap<String, AuthProfile>,
}
#[derive(Deserialize)]
struct AuthProfile {
    header: String,
    value: String,
}

impl TileProxy {
    pub fn open(
        data_dir: impl AsRef<Path>,
        offline: bool,
        max_cache_bytes: u64,
    ) -> Result<Self, ProxyError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let cache = TileCache::open_with_max_bytes(&data_dir, max_cache_bytes)
            .map_err(|_| ProxyError::cache())?;
        Ok(Self {
            data_dir,
            offline,
            cache: Mutex::new(cache),
            requests: tokio::sync::Semaphore::new(8),
            agent: ureq::Agent::new_with_defaults(),
        })
    }

    pub fn fetch(
        &self,
        spec: &DataSourceSpec,
        source_hash: &str,
        z: u8,
        x: u32,
        y: u32,
    ) -> Result<CachedTile, ProxyError> {
        let DataSourceSpec::WebTile {
            url_template,
            scheme,
            auth_profile,
            min_zoom,
            max_zoom,
            ..
        } = spec
        else {
            return Err(ProxyError::capability(
                "tile proxy requires a WebTile source",
            ));
        };
        if z < *min_zoom || z > *max_zoom {
            return Err(ProxyError::capability("tile zoom is outside source limits"));
        }
        let key = TileKey {
            source_hash: source_hash.into(),
            z,
            x,
            y,
        };
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map_err(|_| ProxyError::cache())?;
        let now = now_ms();
        if let Some(tile) = cached.as_ref() {
            if tile.expires_at.is_none_or(|expiry| expiry > now) || self.offline {
                return Ok(tile.clone());
            }
        } else if self.offline {
            return Err(ProxyError::capability("remote data unavailable"));
        }

        let url = tile_url(url_template, *scheme, z, x, y);
        let auth = auth_profile
            .as_deref()
            .map(|name| self.load_auth(name))
            .transpose()?;
        let _permit = loop {
            match self.requests.try_acquire() {
                Ok(permit) => break permit,
                Err(tokio::sync::TryAcquireError::NoPermits) => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(tokio::sync::TryAcquireError::Closed) => {
                    return Err(ProxyError::capability("remote data unavailable"));
                }
            }
        };
        for attempt in 0..=3 {
            let mut request = self.agent.get(&url);
            if let Some((header, value)) = &auth {
                request = request.header(header, value);
            }
            if let Some(etag) = cached.as_ref().and_then(|tile| tile.etag.as_deref()) {
                request = request.header("If-None-Match", etag);
            }
            match request.call() {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    if status == 304 {
                        let expiry = expiry_ms(response.headers());
                        self.cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .refresh_not_modified(&key, expiry)
                            .map_err(|_| ProxyError::cache())?;
                        let mut tile = cached
                            .ok_or_else(|| ProxyError::capability("remote data unavailable"))?;
                        tile.expires_at = expiry;
                        return Ok(tile);
                    }
                    let headers = response.headers().clone();
                    let body = response
                        .body_mut()
                        .read_to_vec()
                        .map_err(|_| ProxyError::capability("remote tile request failed"))?;
                    let content_type = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    let etag = headers
                        .get("etag")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let expiry = expiry_ms(&headers);
                    self.cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .put(&key, &content_type, &body, etag.as_deref(), expiry)
                        .map_err(|_| ProxyError::cache())?;
                    return Ok(CachedTile {
                        content_type,
                        bytes: body,
                        etag,
                        expires_at: expiry,
                    });
                }
                Err(ureq::Error::StatusCode(code))
                    if (code == 429 || (500..=599).contains(&code)) && attempt < 3 =>
                {
                    backoff(attempt)
                }
                Err(ureq::Error::StatusCode(code)) => {
                    return Err(ProxyError::capability(if code == 304 {
                        "remote data unavailable"
                    } else {
                        "remote tile request failed"
                    }));
                }
                Err(_) if attempt < 3 => backoff(attempt),
                Err(_) => return Err(ProxyError::capability("remote tile request failed")),
            }
        }
        Err(ProxyError::capability("remote tile request failed"))
    }

    pub fn validate_auth_profile(&self, name: &str) -> Result<(), ProxyError> {
        self.load_auth(name).map(|_| ())
    }

    fn load_auth(&self, name: &str) -> Result<(String, String), ProxyError> {
        let bytes = fs::read(self.data_dir.join("auth.json"))
            .map_err(|_| ProxyError::capability("tile authentication profile unavailable"))?;
        let parsed: AuthFile = serde_json::from_slice(&bytes)
            .map_err(|_| ProxyError::capability("tile authentication profile unavailable"))?;
        let profile = parsed
            .profiles
            .get(name)
            .ok_or_else(|| ProxyError::capability("tile authentication profile unavailable"))?;
        Ok((profile.header.clone(), profile.value.clone()))
    }
}

fn tile_url(template: &str, scheme: TileScheme, z: u8, x: u32, y: u32) -> String {
    let y = if scheme == TileScheme::Tms {
        ((1u64 << z) - 1).saturating_sub(y as u64)
    } else {
        y as u64
    };
    template
        .replace("{z}", &z.to_string())
        .replace("{x}", &x.to_string())
        .replace("{y}", &y.to_string())
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn expiry_ms(headers: &ureq::http::HeaderMap) -> Option<i64> {
    let seconds = headers
        .get("cache-control")?
        .to_str()
        .ok()?
        .split(',')
        .find_map(|v| v.trim().strip_prefix("max-age="))?
        .parse::<i64>()
        .ok()?;
    Some(now_ms().saturating_add(seconds.saturating_mul(1000)))
}
fn backoff(attempt: u32) {
    thread::sleep(Duration::from_millis(100u64.saturating_mul(1 << attempt)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::data_source::{TileScheme, ValueDecoderSpec};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    fn mock(
        status: &'static str,
        headers: &'static str,
        body: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        thread::spawn(move || {
            for _ in 0..4 {
                if let Ok((mut stream, _)) = listener.accept() {
                    c.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0; 4096];
                    let _ = stream.read(&mut buf);
                    let body = if status.starts_with("200") { body } else { "" };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            }
        });
        (format!("http://{addr}/{{z}}/{{x}}/{{y}}"), count)
    }
    fn spec(url: String) -> DataSourceSpec {
        DataSourceSpec::WebTile {
            url_template: url,
            scheme: TileScheme::Xyz,
            auth_profile: None,
            min_zoom: 0,
            max_zoom: 22,
            decoder: ValueDecoderSpec::DisplayOnly,
        }
    }

    #[test]
    fn cache_hit_avoids_extra_call() {
        let dir = tempfile::tempdir().unwrap();
        let (url, n) = mock(
            "200 OK",
            "Content-Type: image/png\r\nCache-Control: max-age=3600\r\n",
            "tile",
        );
        let proxy = TileProxy::open(dir.path(), false, 1000).unwrap();
        let s = spec(url);
        proxy.fetch(&s, "h", 1, 2, 0).unwrap();
        proxy.fetch(&s, "h", 1, 2, 0).unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn auth_header_not_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("auth.json"),
            r#"{"profiles":{"p":{"header":"Authorization","value":"secret"}}}"#,
        )
        .unwrap();
        let proxy = TileProxy::open(dir.path(), false, 1000).unwrap();
        let mut s = spec("http://127.0.0.1:1/{z}/{x}/{y}".into());
        if let DataSourceSpec::WebTile { auth_profile, .. } = &mut s {
            *auth_profile = Some("p".into());
        }
        let e = proxy.fetch(&s, "h", 1, 2, 0).unwrap_err();
        assert!(!e.to_string().contains("secret"));
    }
    #[test]
    fn offline_miss_is_capability() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = TileProxy::open(dir.path(), true, 1000).unwrap();
        let e = proxy
            .fetch(&spec("http://localhost/{z}/{x}/{y}".into()), "h", 1, 2, 0)
            .unwrap_err();
        assert_eq!(
            e.kind,
            FailKind::Capability("remote data unavailable".into())
        );
    }
    #[test]
    fn not_modified_refreshes_cached_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (url, n) = mock("304 Not Modified", "Cache-Control: max-age=3600\r\n", "");
        let proxy = TileProxy::open(dir.path(), false, 1000).unwrap();
        let key = TileKey {
            source_hash: "h".into(),
            z: 1,
            x: 2,
            y: 0,
        };
        proxy
            .cache
            .lock()
            .unwrap()
            .put(&key, "image/png", b"old", Some("tag"), Some(0))
            .unwrap();
        let tile = proxy.fetch(&spec(url), "h", 1, 2, 0).unwrap();
        assert_eq!(tile.bytes, b"old");
        assert!(tile.expires_at.unwrap() > 0);
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
}
