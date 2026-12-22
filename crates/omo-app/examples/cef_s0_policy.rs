use cef::args::Args;
use cef::*;
use omo_app::ui::map_cef::{
    CefMapHost, CspResponseInterceptor, LoopbackSession, apply_csp_response_header,
    cef_permission_handler, cef_request_handler,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static BLOCKED_REQUESTS: AtomicUsize = AtomicUsize::new(0);
static BLOCKED_WEBSOCKETS: AtomicUsize = AtomicUsize::new(0);
static BLOCKED_XHR: AtomicUsize = AtomicUsize::new(0);
static BLOCKED_IMAGES: AtomicUsize = AtomicUsize::new(0);
static WEBSOCKET_BLOCKED_BY_CSP: AtomicBool = AtomicBool::new(false);
static WEBSOCKET_OPENED: AtomicBool = AtomicBool::new(false);
static S0_BENCHMARK_OK: AtomicBool = AtomicBool::new(false);
static LOGGER: SmokeLogger = SmokeLogger;
const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct SmokeLogger;

impl log::Log for SmokeLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        if message.contains("CEF blocked a non-allowlisted resource request") {
            BLOCKED_REQUESTS.fetch_add(1, Ordering::SeqCst);
            if message.contains("websocket_upgrade=true") {
                BLOCKED_WEBSOCKETS.fetch_add(1, Ordering::SeqCst);
            }
            if message.contains("type=ResourceType(RT_XHR)") {
                BLOCKED_XHR.fetch_add(1, Ordering::SeqCst);
            }
            if message.contains("type=ResourceType(RT_IMAGE)") {
                BLOCKED_IMAGES.fetch_add(1, Ordering::SeqCst);
            }
        }
        eprintln!("{}: {message}", record.level());
    }

    fn flush(&self) {}
}

wrap_load_handler! {
    struct S0LoadHandler {
        benchmark: bool,
    }

    impl LoadHandler {
        fn on_load_end(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _http_status_code: i32,
        ) {
            let _ = browser;
        }
    }
}

wrap_life_span_handler! {
    struct S0LifeSpanHandler;

    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            quit_message_loop();
        }
    }
}

wrap_display_handler! {
    struct S0DisplayHandler {
        benchmark: bool,
    }

    impl DisplayHandler {
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            level: LogSeverity,
            message: Option<&CefString>,
            source: Option<&CefString>,
            line: i32,
        ) -> i32 {
            let message = message.map(CefString::to_string).unwrap_or_default();
            let source = source.map(CefString::to_string).unwrap_or_default();
            eprintln!("S0_CONSOLE level={level:?} source={source} line={line} message={message}");
            0
        }

        fn on_title_change(
            &self,
            browser: Option<&mut Browser>,
            title: Option<&CefString>,
        ) {
            let title = title.map(CefString::to_string).unwrap_or_default();
            if let Some(result) = title.strip_prefix("S0_RESULT ") {
                S0_BENCHMARK_OK.store(result.contains("\"ok\":true"), Ordering::SeqCst);
                eprintln!("S0_WEBGPU_RESULT {result}");
                if let Some(host) = browser.and_then(|browser| browser.host()) {
                    host.close_browser(1);
                }
            } else if title == "S0_WS_BLOCKED" || title == "S0_WS_OPEN" || title == "S0_WS_TIMEOUT" {
                WEBSOCKET_BLOCKED_BY_CSP.store(title == "S0_WS_BLOCKED", Ordering::SeqCst);
                WEBSOCKET_OPENED.store(title == "S0_WS_OPEN", Ordering::SeqCst);
                eprintln!("S0_WEBSOCKET_RESULT state={title}");
                if !self.benchmark {
                    if let Some(host) = browser.and_then(|browser| browser.host()) {
                        host.close_browser(1);
                    }
                }
            }
        }
    }
}

wrap_client! {
    struct S0Client {
        request_handler: RequestHandler,
        permission_handler: PermissionHandler,
        load_handler: LoadHandler,
        life_span_handler: LifeSpanHandler,
        display_handler: DisplayHandler,
    }

    impl Client {
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.request_handler.clone())
        }

        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(self.permission_handler.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.load_handler.clone())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.life_span_handler.clone())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.display_handler.clone())
        }
    }
}

wrap_resource_handler! {
    struct S0BundleResourceHandler {
        body: Vec<u8>,
        mime_type: String,
        position: Arc<Mutex<usize>>,
        request_url: String,
        csp: CspResponseInterceptor,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut Request>,
            handle_request: Option<&mut i32>,
            _callback: Option<&mut Callback>,
        ) -> i32 {
            if let Some(handle_request) = handle_request {
                *handle_request = 1;
            }
            1
        }

        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            if let Some(response) = response {
                response.set_status(200);
                response.set_status_text(Some(&CefString::from("OK")));
                response.set_mime_type(Some(&CefString::from(self.mime_type.as_str())));
                response.set_charset(Some(&CefString::from("utf-8")));
                let _ = apply_csp_response_header(response, &self.csp, &self.request_url);
            }
            if let Some(response_length) = response_length {
                *response_length = self.body.len() as i64;
            }
        }

        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: i32,
            bytes_read: Option<&mut i32>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> i32 {
            let Some(bytes_read) = bytes_read else {
                return 0;
            };
            if bytes_to_read <= 0 {
                *bytes_read = 0;
                return 0;
            }
            let Ok(mut position) = self.position.lock() else {
                *bytes_read = 0;
                return 0;
            };
            let remaining = self.body.len().saturating_sub(*position);
            let count = remaining.min(bytes_to_read as usize);
            if count == 0 {
                *bytes_read = 0;
                return 0;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.body.as_ptr().add(*position),
                    data_out,
                    count,
                );
            }
            *position += count;
            *bytes_read = count as i32;
            1
        }
    }
}

struct MapLibreAssets {
    main: String,
    shared: String,
    worker: String,
    css: String,
}

impl MapLibreAssets {
    fn load(directory: &std::path::Path) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            main: std::fs::read_to_string(directory.join("maplibre-gl-dev.mjs"))?,
            shared: std::fs::read_to_string(directory.join("maplibre-gl-shared-dev.mjs"))?,
            worker: std::fs::read_to_string(directory.join("maplibre-gl-worker-dev.mjs"))?,
            css: std::fs::read_to_string(directory.join("maplibre-gl.css"))?,
        })
    }
}

struct HybridBundleAssets {
    root: std::path::PathBuf,
}

impl HybridBundleAssets {
    fn open(directory: &std::path::Path) -> Result<Self, Box<dyn std::error::Error>> {
        if !directory.join("index.html").is_file() {
            return Err("hybrid bundle dist/index.html is missing".into());
        }
        Ok(Self {
            root: directory.to_path_buf(),
        })
    }

    fn read_asset(&self, relative_path: &str) -> Option<(&'static str, Vec<u8>)> {
        if relative_path.is_empty()
            || relative_path.contains(['?', '#', '\\', '%'])
            || relative_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return None;
        }
        let path = self.root.join(relative_path);
        let bytes = std::fs::read(&path).ok()?;
        let mime = match path.extension().and_then(|ext| ext.to_str()) {
            Some("html") => "text/html",
            Some("js" | "mjs") => "text/javascript",
            Some("css") => "text/css",
            Some("svg") => "image/svg+xml",
            Some("png") => "image/png",
            _ => return None,
        };
        Some((mime, bytes))
    }
}

wrap_scheme_handler_factory! {
    struct S0SchemeHandlerFactory {
        html: String,
        policy_script: String,
        benchmark_script: String,
        benchmark_css: String,
        maplibre_script: String,
        maplibre_css: String,
        maplibre_assets: Option<Arc<MapLibreAssets>>,
        hybrid_assets: Option<Arc<HybridBundleAssets>>,
        wgsl_parity_script: String,
        wgsl_decoders: String,
        wgsl_sampling: String,
        wgsl_compute: String,
        csp: CspResponseInterceptor,
    }

    impl SchemeHandlerFactory {
        fn create(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _scheme_name: Option<&CefString>,
            request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            let request = request?;
            let request_url = CefString::from(&request.url()).to_string();
            let maplibre_assets = self.maplibre_assets.as_ref();
            let (mime_type, body) = match request_url.as_str() {
                "omo-app://bundle/index.html" => ("text/html", &self.html),
                "omo-app://bundle/s0-policy.js" => ("text/javascript", &self.policy_script),
                "omo-app://bundle/s0-webgpu-bench.js" => ("text/javascript", &self.benchmark_script),
                "omo-app://bundle/s0-webgpu-bench.css" => ("text/css", &self.benchmark_css),
                "omo-app://bundle/s0-maplibre-webgpu-bench.js" => {
                    ("text/javascript", &self.maplibre_script)
                }
                "omo-app://bundle/s0-maplibre-webgpu.css" => {
                    ("text/css", &self.maplibre_css)
                }
                "omo-app://bundle/maplibre-gl-dev.mjs" => {
                    ("text/javascript", &maplibre_assets?.main)
                }
                "omo-app://bundle/maplibre-gl-shared-dev.mjs" => {
                    ("text/javascript", &maplibre_assets?.shared)
                }
                "omo-app://bundle/maplibre-gl-worker-dev.mjs" => {
                    ("text/javascript", &maplibre_assets?.worker)
                }
                "omo-app://bundle/maplibre-gl.css" => ("text/css", &maplibre_assets?.css),
                "omo-app://bundle/s0-wgsl-parity.js" => {
                    ("text/javascript", &self.wgsl_parity_script)
                }
                "omo-app://bundle/wgsl/decoders.wgsl" => ("text/plain", &self.wgsl_decoders),
                "omo-app://bundle/wgsl/sampling.wgsl" => ("text/plain", &self.wgsl_sampling),
                "omo-app://bundle/wgsl/compute_graph.wgsl" => ("text/plain", &self.wgsl_compute),
                other => {
                    if let (Some(hybrid), Some(rel)) = (
                        self.hybrid_assets.as_ref(),
                        other.strip_prefix("omo-app://bundle/"),
                    ) {
                        let (mime, bytes) = hybrid.read_asset(rel)?;
                        return Some(S0BundleResourceHandler::new(
                            bytes,
                            mime.into(),
                            Arc::new(Mutex::new(0)),
                            request_url,
                            self.csp.clone(),
                        ));
                    }
                    return None;
                }
            };
            Some(S0BundleResourceHandler::new(
                body.as_bytes().to_vec(),
                mime_type.into(),
                Arc::new(Mutex::new(0)),
                request_url,
                self.csp.clone(),
            ))
        }
    }
}

wrap_browser_process_handler! {
    struct S0BrowserProcessHandler {
        url: String,
        client: Client,
        scheme_factory: SchemeHandlerFactory,
    }

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            let scheme = CefString::from("omo-app");
            let domain = CefString::from("bundle");
            let mut scheme_factory = self.scheme_factory.clone();
            let registered = register_scheme_handler_factory(
                Some(&scheme),
                Some(&domain),
                Some(&mut scheme_factory),
            );
            if registered == 0
            {
                log::error!("failed to register the S0 bundle scheme factory");
                quit_message_loop();
                return;
            }
            let window_info = WindowInfo {
                bounds: Rect { x: 0, y: 0, width: 1100, height: 1100 },
                ..Default::default()
            };
            let settings = BrowserSettings::default();
            let url = CefString::from(self.url.as_str());
            let mut client = self.client.clone();
            let _ = browser_host_create_browser(
                Some(&window_info),
                Some(&mut client),
                Some(&url),
                Some(&settings),
                None,
                None,
            );
        }
    }
}

fn register_bundle_scheme(registrar: Option<&mut SchemeRegistrar>) {
    let Some(registrar) = registrar else {
        return;
    };
    let scheme = CefString::from("omo-app");
    let options = SchemeOptions::STANDARD.get_raw()
        | SchemeOptions::SECURE.get_raw()
        | SchemeOptions::FETCH_ENABLED.get_raw()
        | SchemeOptions::CORS_ENABLED.get_raw();
    let _ = registrar.add_custom_scheme(Some(&scheme), options as i32);
}

wrap_app! {
    struct S0ProcessApp;

    impl App {
        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            register_bundle_scheme(registrar);
        }
    }
}

wrap_app! {
    struct S0App {
        url: String,
        client: Client,
        scheme_factory: SchemeHandlerFactory,
    }

    impl App {
        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            register_bundle_scheme(registrar);
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(S0BrowserProcessHandler::new(
                self.url.clone(),
                self.client.clone(),
                self.scheme_factory.clone(),
            ))
        }
    }
}

fn serve_loopback_block(mut stream: TcpStream, authorized: &AtomicBool) -> bool {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut request = Vec::new();
    let mut chunk = [0u8; 2048];
    while request.len() < 16 * 1024 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(length) => request.extend_from_slice(&chunk[..length]),
        }
    }
    if !request.windows(4).any(|window| window == b"\r\n\r\n") {
        return false;
    }
    let request = String::from_utf8_lossy(&request);
    let method = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_default();
    if method.eq_ignore_ascii_case("OPTIONS") {
        let response = b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: omo-app://bundle\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization\r\nAccess-Control-Allow-Private-Network: true\r\nVary: Origin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(response);
        return false;
    }
    let authorization = request.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then_some(value.trim())
    });
    let auth_matches = authorization == Some(format!("Bearer {TOKEN}").as_str());
    authorized.store(auth_matches, Ordering::SeqCst);
    let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nAccess-Control-Allow-Origin: omo-app://bundle\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";
    let _ = stream.write_all(response);
    true
}

fn serve_blocked_port(listener: TcpListener, requests: Arc<AtomicUsize>) {
    let _ = listener.set_nonblocking(true);
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                requests.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

fn externalize_benchmark_assets(html: &str) -> Result<(String, String, String), &'static str> {
    let style_open = "<style>";
    let style_start = html
        .find(style_open)
        .ok_or("benchmark style block missing")?
        + style_open.len();
    let style_end = style_start
        + html[style_start..]
            .find("</style>")
            .ok_or("benchmark style block is unterminated")?;
    let css = html[style_start..style_end].to_owned();
    let stylesheet = "<link rel=\"stylesheet\" href=\"omo-app://bundle/s0-webgpu-bench.css\">";
    let mut document = format!(
        "{}{}{}",
        &html[..style_start - style_open.len()],
        stylesheet,
        &html[style_end + "</style>".len()..]
    );

    let script_open = "<script type=\"module\">";
    let script_start = document
        .find(script_open)
        .ok_or("benchmark module script missing")?
        + script_open.len();
    let script_end = script_start
        + document[script_start..]
            .find("</script>")
            .ok_or("benchmark module script is unterminated")?;
    let script = document[script_start..script_end].to_owned();
    let module = "<script type=\"module\" src=\"omo-app://bundle/s0-webgpu-bench.js\"></script>";
    document = format!(
        "{}{}{}",
        &document[..script_start - script_open.len()],
        module,
        &document[script_end + "</script>".len()..]
    );
    Ok((document, script, css))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let command_line = args
        .as_cmd_line()
        .ok_or("failed to parse CEF command line")?;
    let mut process_app = S0ProcessApp::new();
    let process_result = execute_process(
        Some(args.as_main_args()),
        Some(&mut process_app),
        std::ptr::null_mut(),
    );
    if process_result >= 0 {
        std::process::exit(process_result);
    }

    log::set_logger(&LOGGER).map_err(|error| {
        std::io::Error::other(format!("logger initialization failed: {error:?}"))
    })?;
    log::set_max_level(log::LevelFilter::Warn);

    let allowed_listener = TcpListener::bind("127.0.0.1:0")?;
    let allowed_port = allowed_listener.local_addr()?.port();
    let blocked_listener = TcpListener::bind("127.0.0.1:0")?;
    let blocked_port = blocked_listener.local_addr()?.port();
    let authorized = Arc::new(AtomicBool::new(false));
    let blocked_port_requests = Arc::new(AtomicUsize::new(0));
    let host = CefMapHost::new(LoopbackSession::new(allowed_port, TOKEN)?);
    let maplibre_mode = command_line.has_switch(Some(&CefString::from("s0-maplibre"))) != 0;
    let hybrid_mode = command_line.has_switch(Some(&CefString::from("s0-hybrid"))) != 0;
    let wgsl_parity_mode = command_line.has_switch(Some(&CefString::from("s0-wgsl-parity"))) != 0;
    let benchmark = maplibre_mode
        || hybrid_mode
        || wgsl_parity_mode
        || command_line.has_switch(Some(&CefString::from("s0-benchmark"))) != 0;
    let csp_only = command_line.has_switch(Some(&CefString::from("s0-bundle-csp-only"))) != 0;
    let maplibre_assets = if maplibre_mode {
        let directory = std::env::var_os("OMO_S0_MAPLIBRE_DIST")
            .ok_or("--s0-maplibre requires OMO_S0_MAPLIBRE_DIST")?;
        Some(Arc::new(MapLibreAssets::load(std::path::Path::new(
            &directory,
        ))?))
    } else {
        None
    };
    let hybrid_assets = if hybrid_mode {
        let directory = std::env::var_os("OMO_S0_HYBRID_DIST")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../web/omo-map-web/dist")
            });
        Some(Arc::new(HybridBundleAssets::open(&directory)?))
    } else {
        None
    };
    let allowed_block_probe = if csp_only {
        String::new()
    } else {
        format!("<img src='http://127.0.0.1:{allowed_port}/v1/blocks/s0-smoke'>")
    };
    let (html, benchmark_script, benchmark_css) = if hybrid_mode {
        let raw_html = String::from_utf8(
            hybrid_assets
                .as_ref()
                .expect("hybrid assets opened")
                .read_asset("index.html")
                .ok_or("hybrid bundle index.html missing")?
                .1,
        )?;
        let injected = raw_html.replace(
            "</head>",
            "  <meta name=\"omo-s0-hybrid\" content=\"1\" />\n  </head>",
        );
        (injected, String::new(), String::new())
    } else if wgsl_parity_mode {
        (
            include_str!("../../../docs/009/evidence/s0-wgsl-parity.html").to_owned(),
            String::new(),
            String::new(),
        )
    } else if maplibre_mode {
        (
            include_str!("../../../docs/009/evidence/s0-maplibre-webgpu.html").to_owned(),
            String::new(),
            String::new(),
        )
    } else if benchmark {
        externalize_benchmark_assets(include_str!(
            "../../../docs/009/evidence/s0-webgpu-bench.html"
        ))?
    } else {
        (
            format!(
                "<!doctype html><meta charset=utf-8><title>S0 policy smoke</title>\
                 {allowed_block_probe}\
                 <img src='http://127.0.0.1:{allowed_port}/v1/tiles/s0/99/0/0'>\
                 <img src='https://s0-blocked.invalid/pixel.png'>\
                 <script src='omo-app://bundle/s0-policy.js'></script>"
            ),
            String::new(),
            String::new(),
        )
    };
    let html = if benchmark {
        format!(
            "{html}{allowed_block_probe}\
             <img src='http://127.0.0.1:{allowed_port}/v1/tiles/s0/99/0/0'>\
             <img src='https://s0-blocked.invalid/pixel.png'>\
             <script src='omo-app://bundle/s0-policy.js'></script>"
        )
    } else {
        html
    };
    let policy_script = format!(
        "fetch('http://127.0.0.1:{allowed_port}/v1/not-allowed/probe').catch(()=>{{}});\
         fetch('https://s0-blocked.invalid/probe').catch(()=>{{}});\
         try {{ let socket=new WebSocket('ws://127.0.0.1:{blocked_port}/socket'); socket.onerror=()=>{{ setTimeout(()=>{{ document.title='S0_WS_BLOCKED'; }},750); }}; socket.onopen=()=>{{ document.title='S0_WS_OPEN'; }}; }} catch (_) {{ document.title='S0_WS_BLOCKED'; }}\
         setTimeout(()=>{{ if (!document.title.startsWith('S0_WS_')) document.title='S0_WS_TIMEOUT'; }},3000);"
    );
    let scheme_factory = S0SchemeHandlerFactory::new(
        html.clone(),
        policy_script,
        benchmark_script,
        benchmark_css,
        include_str!("../../../docs/009/evidence/s0-maplibre-webgpu-bench.js").to_owned(),
        include_str!("../../../docs/009/evidence/s0-maplibre-webgpu.css").to_owned(),
        maplibre_assets,
        hybrid_assets,
        include_str!("../../../docs/009/evidence/s0-wgsl-parity.js").to_owned(),
        include_str!("../../../web/omo-map-web/src/wgsl/decoders.wgsl").to_owned(),
        include_str!("../../../web/omo-map-web/src/wgsl/sampling.wgsl").to_owned(),
        include_str!("../../../web/omo-map-web/src/wgsl/compute_graph.wgsl").to_owned(),
        host.csp_interceptor().clone(),
    );
    let url = "omo-app://bundle/index.html".to_owned();
    let request_handler = cef_request_handler(host.request_handler().clone());
    let client = S0Client::new(
        request_handler,
        cef_permission_handler(),
        S0LoadHandler::new(benchmark),
        S0LifeSpanHandler::new(),
        S0DisplayHandler::new(benchmark),
    );
    let mut app = S0App::new(url.clone(), client, scheme_factory);

    let _ = allowed_listener.set_nonblocking(true);
    let allowed_authorized = authorized.clone();
    let allowed_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match allowed_listener.accept() {
                Ok((stream, _)) => {
                    if serve_loopback_block(stream, &allowed_authorized) {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });
    let blocked_count = blocked_port_requests.clone();
    let blocked_thread = std::thread::spawn(move || {
        serve_blocked_port(blocked_listener, blocked_count);
    });
    let cache_dir = tempfile::tempdir()?;
    let root_cache_path = CefString::from(cache_dir.path().to_string_lossy().as_ref());
    let settings = Settings {
        no_sandbox: 1,
        root_cache_path,
        ..Default::default()
    };
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) == 0
    {
        return Err("CEF initialization failed".into());
    }

    run_message_loop();
    shutdown();
    let _ = allowed_thread.join();
    let _ = blocked_thread.join();

    let auth_seen = authorized.load(Ordering::SeqCst);
    let blocked_hits = blocked_port_requests.load(Ordering::SeqCst);
    let denied_callbacks = BLOCKED_REQUESTS.load(Ordering::SeqCst);
    let denied_websockets = BLOCKED_WEBSOCKETS.load(Ordering::SeqCst);
    let denied_xhr = BLOCKED_XHR.load(Ordering::SeqCst);
    let denied_images = BLOCKED_IMAGES.load(Ordering::SeqCst);
    eprintln!(
        "S0_POLICY_RESULT mode={} url={url} allowed_authorization_seen={auth_seen} blocked_listener_hits={blocked_hits} denied_callbacks={denied_callbacks} denied_xhr={denied_xhr} denied_images={denied_images} denied_websockets={denied_websockets}",
        if csp_only {
            "bundle-csp-only"
        } else if hybrid_mode {
            "hybrid-webgl2-webgpu"
        } else if wgsl_parity_mode {
            "wgsl-parity"
        } else if maplibre_mode {
            "maplibre-webgpu"
        } else if benchmark {
            "benchmark"
        } else {
            "policy"
        }
    );
    let websocket_blocked = WEBSOCKET_BLOCKED_BY_CSP.load(Ordering::SeqCst);
    let websocket_opened = WEBSOCKET_OPENED.load(Ordering::SeqCst);
    let callback_checks_pass = benchmark || (denied_xhr > 0 && denied_images > 0);
    if (!csp_only && !auth_seen)
        || blocked_hits != 0
        || !callback_checks_pass
        || (benchmark && !S0_BENCHMARK_OK.load(Ordering::SeqCst))
        || !websocket_blocked
        || websocket_opened
    {
        return Err("live CEF request-policy smoke check failed".into());
    }
    let _ = command_line;
    Ok(())
}
