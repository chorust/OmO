//! Linux GTK4 `NativeComponent` embedding the governed CEF map viewport (`T030`).
//!
//! Renders CEF off-screen (`windowless_rendering_enabled`) into a focusable `gtk4::Picture` so
//! NSH keeps ownership of clipping, overlays, focus traversal, and both X11 and Wayland compositors
//! without adding extra windowing dependencies.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use cef::{args::Args, *};
use nsh_platform_linux::{
    ComponentContext, Components, NativeComponent,
    gtk4::{self as gtk, gdk, glib, prelude::*},
};
use serde_json::{Value, json};

use super::{
    BUNDLE_ENTRYPOINT, CEF_MAP_COMPONENT, CefMapHost, CspResponseInterceptor,
    apply_csp_response_header, cef_permission_handler, cef_request_handler,
    parse_local_http_session, post_message_js,
};

static CEF_INITIALIZED: AtomicBool = AtomicBool::new(false);
static PUMP_STARTED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static CEF_PUMP_SOURCE: RefCell<Option<glib::SourceId>> = const { RefCell::new(None) };
    static CEF_CACHE_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Handle CEF helper subprocesses (`--type=...`). Returns `Some(exit_code)` when the current
/// process is a CEF subprocess and should exit immediately without launching NSH.
pub fn init_cef_subprocess() -> Option<i32> {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let mut app = MapSubprocessApp::new();
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    (code >= 0).then_some(code)
}

/// Stop the GLib CEF pump and shut down CEF cleanly if it was initialized in this process.
pub fn shutdown_cef() {
    CEF_PUMP_SOURCE.with(|slot| {
        if let Some(source) = slot.borrow_mut().take() {
            source.remove();
        }
    });
    if CEF_INITIALIZED.swap(false, Ordering::SeqCst) {
        shutdown();
        CEF_CACHE_DIR.with(|slot| {
            if let Some(dir) = slot.borrow_mut().take() {
                let _ = std::fs::remove_dir_all(dir);
            }
        });
    }
}

/// Register the `omo-cef-map` native component on an NSH Linux view registry.
pub fn register_components(components: &Components) {
    components.register(
        CEF_MAP_COMPONENT,
        Rc::new(|context| Box::new(CefMapComponent::new(context))),
    );
}

fn ensure_cef_initialized() -> Result<(), String> {
    if CEF_INITIALIZED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let cache_dir = std::env::temp_dir().join(format!("omo-cef-map-{}", std::process::id()));
    std::fs::create_dir_all(&cache_dir)
        .map_err(|error| format!("CEF cache dir failed: {error}"))?;
    let root_cache_path = CefString::from(cache_dir.to_string_lossy().as_ref());
    let settings = Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        root_cache_path,
        ..Default::default()
    };
    let mut app = MapSubprocessApp::new();
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) == 0
    {
        return Err("CEF initialization failed".into());
    }
    CEF_CACHE_DIR.with(|slot| *slot.borrow_mut() = Some(cache_dir));
    CEF_INITIALIZED.store(true, Ordering::SeqCst);
    if !PUMP_STARTED.swap(true, Ordering::SeqCst) {
        let source = glib::timeout_add_local(Duration::from_millis(8), || {
            if CEF_INITIALIZED.load(Ordering::SeqCst) {
                do_message_loop_work();
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
        CEF_PUMP_SOURCE.with(|slot| *slot.borrow_mut() = Some(source));
    }
    Ok(())
}

fn bundle_dist_dir() -> PathBuf {
    std::env::var_os("OMO_MAP_WEB_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../web/omo-map-web/dist")
        })
}

fn read_bundle_asset(root: &std::path::Path, url: &str) -> Option<(&'static str, Vec<u8>)> {
    let rel = url.strip_prefix(super::BUNDLE_ORIGIN)?;
    if rel.is_empty()
        || rel.contains(['?', '#', '\\', '%'])
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    let path = root.join(rel);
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
    struct MapSubprocessApp;

    impl App {
        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            register_bundle_scheme(registrar);
        }
    }
}

wrap_resource_handler! {
    struct BundleResourceHandler {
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

wrap_scheme_handler_factory! {
    struct BundleSchemeFactory {
        root: PathBuf,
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
            let url = CefString::from(&request.url()).to_string();
            let (mime, bytes) = read_bundle_asset(&self.root, &url)?;
            Some(BundleResourceHandler::new(
                bytes,
                mime.into(),
                Arc::new(Mutex::new(0)),
                url,
                self.csp.clone(),
            ))
        }
    }
}

wrap_render_handler! {
    struct GtkRenderHandler {
        picture: gtk::Picture,
        width: Rc<Cell<i32>>,
        height: Rc<Cell<i32>>,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                rect.x = 0;
                rect.y = 0;
                rect.width = self.width.get().max(1);
                rect.height = self.height.get().max(1);
            }
        }

        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: i32,
            height: i32,
        ) {
            if type_ != PaintElementType::VIEW || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let byte_len = match (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
            {
                Some(len) => len,
                None => return,
            };
            let pixels = unsafe { std::slice::from_raw_parts(buffer, byte_len) };
            let bytes = glib::Bytes::from(pixels);
            let texture = gdk::MemoryTexture::new(
                width,
                height,
                gdk::MemoryFormat::B8g8r8a8Premultiplied,
                &bytes,
                width as usize * 4,
            );
            self.picture.set_paintable(Some(&texture));
        }
    }
}

wrap_load_handler! {
    struct MapLoadHandler {
        on_ready: Rc<RefCell<Option<Box<dyn Fn()>>>>,
    }

    impl LoadHandler {
        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _http_status_code: i32,
        ) {
            if frame.is_some_and(|frame| frame.is_main() != 0)
                && let Some(callback) = self.on_ready.borrow().as_ref()
            {
                callback();
            }
        }
    }
}

wrap_client! {
    struct MapClient {
        request_handler: RequestHandler,
        permission_handler: PermissionHandler,
        render_handler: RenderHandler,
        load_handler: LoadHandler,
    }

    impl Client {
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.request_handler.clone())
        }

        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(self.permission_handler.clone())
        }

        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render_handler.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.load_handler.clone())
        }
    }
}

struct CefMapComponent {
    context: ComponentContext,
    root: gtk::Box,
    picture: gtk::Picture,
    width: Rc<Cell<i32>>,
    height: Rc<Cell<i32>>,
    host: Option<CefMapHost>,
    browser: Rc<RefCell<Option<Browser>>>,
    pending_compute: Option<Value>,
    loaded: Rc<Cell<bool>>,
}

impl CefMapComponent {
    fn new(context: ComponentContext) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);
        let picture = gtk::Picture::new();
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.set_focusable(true);
        picture.set_can_focus(true);
        root.append(&picture);

        let width = Rc::new(Cell::new(640));
        let height = Rc::new(Cell::new(480));
        let browser: Rc<RefCell<Option<Browser>>> = Rc::new(RefCell::new(None));
        let loaded = Rc::new(Cell::new(false));

        // Focus forwarding so sibling NSH panels retain normal focus traversal.
        let focus_ctrl = gtk::EventControllerFocus::new();
        let focus_browser = Rc::clone(&browser);
        focus_ctrl.connect_enter(move |_| {
            if let Some(host) = focus_browser.borrow().as_ref().and_then(Browser::host) {
                host.set_focus(1);
            }
        });
        let blur_browser = Rc::clone(&browser);
        focus_ctrl.connect_leave(move |_| {
            if let Some(host) = blur_browser.borrow().as_ref().and_then(Browser::host) {
                host.set_focus(0);
            }
        });
        picture.add_controller(focus_ctrl);

        let resize_w = Rc::clone(&width);
        let resize_h = Rc::clone(&height);
        let resize_browser = Rc::clone(&browser);
        let tick_picture = picture.clone();
        picture.add_tick_callback(move |widget, _| {
            let w = widget.width();
            let h = widget.height();
            if w > 0 && h > 0 && (w != resize_w.get() || h != resize_h.get()) {
                resize_w.set(w);
                resize_h.set(h);
                if let Some(host) = resize_browser.borrow().as_ref().and_then(Browser::host) {
                    host.was_resized();
                }
            }
            let _ = &tick_picture;
            glib::ControlFlow::Continue
        });

        // Forward pointer click to take GTK focus cleanly and notify CEF.
        let click = gtk::GestureClick::new();
        let click_picture = picture.clone();
        let click_browser = Rc::clone(&browser);
        click.connect_pressed(move |_, _, x, y| {
            click_picture.grab_focus();
            if let Some(host) = click_browser.borrow().as_ref().and_then(Browser::host) {
                let event = MouseEvent {
                    x: x as i32,
                    y: y as i32,
                    modifiers: 0,
                };
                host.send_mouse_click_event(Some(&event), MouseButtonType::LEFT, 0, 1);
            }
        });
        let release_browser = Rc::clone(&browser);
        click.connect_released(move |_, _, x, y| {
            if let Some(host) = release_browser.borrow().as_ref().and_then(Browser::host) {
                let event = MouseEvent {
                    x: x as i32,
                    y: y as i32,
                    modifiers: 0,
                };
                host.send_mouse_click_event(Some(&event), MouseButtonType::LEFT, 1, 1);
            }
        });
        picture.add_controller(click);

        // Forward wheel events directly to the MapLibre canvas.
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        let scroll_browser = Rc::clone(&browser);
        scroll.connect_scroll(move |_, dx, dy| {
            if let Some(host) = scroll_browser.borrow().as_ref().and_then(Browser::host) {
                let event = MouseEvent {
                    x: 0,
                    y: 0,
                    modifiers: 0,
                };
                host.send_mouse_wheel_event(Some(&event), (-dx * 40.0) as i32, (-dy * 40.0) as i32);
            }
            glib::Propagation::Stop
        });
        picture.add_controller(scroll);

        Self {
            context,
            root,
            picture,
            width,
            height,
            host: None,
            browser,
            pending_compute: None,
            loaded,
        }
    }

    fn mount_browser(&mut self, host: CefMapHost) {
        let dist = bundle_dist_dir();
        if !dist.join("index.html").is_file() {
            log::warn!(
                "CEF map viewport bundle missing at {}; build web/omo-map-web first",
                dist.display()
            );
            self.context.emit(
                "error",
                json!({ "message": "web/omo-map-web/dist is missing" }),
            );
            return;
        }
        if let Err(error) = ensure_cef_initialized() {
            log::warn!("{error}");
            self.context.emit("error", json!({ "message": error }));
            return;
        }
        let scheme = CefString::from("omo-app");
        let domain = CefString::from("bundle");
        let mut factory = BundleSchemeFactory::new(dist, host.csp_interceptor().clone());
        register_scheme_handler_factory(Some(&scheme), Some(&domain), Some(&mut factory));

        let on_ready_slot: Rc<RefCell<Option<Box<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let browser_ref = Rc::clone(&self.browser);
        let loaded_ref = Rc::clone(&self.loaded);
        let bootstrap = host.viewport_bootstrap();
        let initial_compute = self.pending_compute.clone();
        *on_ready_slot.borrow_mut() = Some(Box::new(move || {
            loaded_ref.set(true);
            if let Some(browser) = browser_ref.borrow().as_ref() {
                send_bridge_message(browser, &bootstrap);
                if let Some(compute) = &initial_compute {
                    send_bridge_message(browser, compute);
                }
            }
        }));

        let mut client = MapClient::new(
            cef_request_handler(host.request_handler().clone()),
            cef_permission_handler(),
            GtkRenderHandler::new(
                self.picture.clone(),
                Rc::clone(&self.width),
                Rc::clone(&self.height),
            ),
            MapLoadHandler::new(on_ready_slot),
        );
        let window_info = WindowInfo {
            windowless_rendering_enabled: 1,
            bounds: Rect {
                x: 0,
                y: 0,
                width: self.width.get().max(1),
                height: self.height.get().max(1),
            },
            ..Default::default()
        };
        let settings = BrowserSettings {
            windowless_frame_rate: 60,
            ..Default::default()
        };
        let url = CefString::from(BUNDLE_ENTRYPOINT);
        let created = browser_host_create_browser_sync(
            Some(&window_info),
            Some(&mut client),
            Some(&url),
            Some(&settings),
            None,
            None,
        );
        *self.browser.borrow_mut() = created;
        self.host = Some(host);
    }
}

fn send_bridge_message(browser: &Browser, message: &Value) {
    let Some(frame) = browser.main_frame() else {
        return;
    };
    if let Ok(script) = post_message_js(message) {
        let code = CefString::from(script.as_str());
        let url = CefString::from(BUNDLE_ENTRYPOINT);
        frame.execute_java_script(Some(&code), Some(&url), 0);
    }
}

impl NativeComponent for CefMapComponent {
    fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn set_prop(&mut self, name: &str, value: Option<&Value>) {
        match name {
            "session" => {
                let Some(raw) = value.filter(|v| !v.is_null()) else {
                    if let Some(browser) = self.browser.borrow().as_ref() {
                        send_bridge_message(browser, &json!({ "type": "omo.map.clear" }));
                    }
                    self.host = None;
                    return;
                };
                match parse_local_http_session(raw) {
                    Ok(session) => {
                        let host = CefMapHost::new(session);
                        if self.browser.borrow().is_none() {
                            self.mount_browser(host);
                        } else {
                            if self.loaded.get()
                                && let Some(browser) = self.browser.borrow().as_ref()
                            {
                                send_bridge_message(browser, &host.viewport_bootstrap());
                            }
                            self.host = Some(host);
                        }
                    }
                    Err(error) => {
                        log::warn!("rejected invalid LocalHttp session for CEF map: {error}");
                    }
                }
            }
            "compute_graph" => {
                let message = value.filter(|v| !v.is_null()).map(
                    |graph| json!({ "type": "omo.map.compute", "protocol": 1, "graph": graph }),
                );
                self.pending_compute = message.clone();
                if self.loaded.get()
                    && let (Some(browser), Some(msg)) =
                        (self.browser.borrow().as_ref(), message.as_ref())
                {
                    send_bridge_message(browser, msg);
                }
            }
            _ => {}
        }
    }
}
