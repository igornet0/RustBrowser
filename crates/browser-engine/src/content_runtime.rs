//! Headless Content Process runtime: Servo + SoftwareRenderingContext + IPC.
//!
//! Runs in a **separate OS process**. Does not load passwords, browser SQLite,
//! or UI. Browser Process is the source of truth for session/tabs.

use crate::events::EngineViewId;
use crate::identity::build_preferences_with_proxy;
use crate::ipc_keymap::{self, parse_ipc_key};
use base64::Engine as _;
use browser_core::{is_private_network_url, BrowserError, BrowserResult, TabId};
use browser_ipc::{
    clamp_frame_size, connect, elapsed_us, pixels_for_slot, unix_now_us,
    validate_browser_to_content, BrowserToContent, ContentToBrowser, CookieInfo, Envelope,
    FrameBuffer, FrameKind, FrameRing, FrameTimings, InputEventMsg, IpcReader, IpcWriter,
    NetworkRequestMsg, NetworkRouteMsg, PublishError, FRAME_HEADER_LEN, MAX_IPC_FRAME_PIXELS,
    MAX_NETWORK_LOG, PROTOCOL_VERSION, RECT_HEADER_LEN,
};
use euclid::Scale;
use servo::{
    CompositionEvent, CompositionState, CookieSource, ImeEvent, InputEvent, JSValue,
    JavaScriptEvaluationError, KeyState, KeyboardEvent, LoadStatus, Modifiers, MouseButton,
    MouseButtonAction, MouseButtonEvent, MouseMoveEvent, RenderingContext, Servo, ServoBuilder,
    SoftwareRenderingContext, UserContentManager, UserScript, WebResourceLoad, WebResourceResponse,
    WebView, WebViewBuilder, WebViewDelegate, WheelDelta, WheelEvent, WheelMode,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use url::Url;
use winit::dpi::PhysicalSize;

/// Content process behaviour switches (from `browser-app` CLI flags).
#[derive(Debug, Clone, Default)]
pub struct ContentOptions {
    /// Headless automation (`--automation-content`): no periodic frames over IPC
    /// and no requests to localhost / private networks.
    pub automation: bool,
    /// Local HTTP proxy for all Servo networking (`http://127.0.0.1:PORT`).
    /// Servo reads this while creating its network client, so it is only
    /// effective when supplied at content-process startup.
    pub proxy_url: Option<String>,
}

/// Minimum spacing between automatically pushed frames on the dirty path.
///
/// The default is 16 ms (a 60 fps ceiling). Readback is typically a few
/// milliseconds up to the 3 MP default, so a 60 fps budget fits common
/// viewports; larger frames simply take longer between captures. See
/// `docs/FRAME_TRANSPORT.md`. The dirty flag plus the single-frame-in-flight
/// gate bound the work either way, so a slower readback delays the next capture instead of
/// queueing stale frames. Set `RUST_BROWSER_FRAME_INTERVAL_MS=33` to restore
/// the previous ~30 fps / lower-CPU behaviour.
const DEFAULT_FRAME_INTERVAL_MS: u64 = 16;
const MIN_FRAME_INTERVAL_MS: u64 = 8;
const MAX_FRAME_INTERVAL_MS: u64 = 500;

/// Clamp a raw millisecond value (or the default) into the supported range.
fn frame_interval_from_ms(raw: Option<u64>) -> Duration {
    Duration::from_millis(
        raw.unwrap_or(DEFAULT_FRAME_INTERVAL_MS)
            .clamp(MIN_FRAME_INTERVAL_MS, MAX_FRAME_INTERVAL_MS),
    )
}

fn frame_interval_from_env() -> Duration {
    let raw = std::env::var("RUST_BROWSER_FRAME_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    frame_interval_from_ms(raw)
}

struct WakeFlag(Arc<AtomicBool>);

impl servo::EventLoopWaker for WakeFlag {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(WakeFlag(self.0.clone()))
    }
    fn wake(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct Shared {
    /// Outgoing messages; `Some(request_id)` marks a reply to a browser request.
    events: Mutex<Vec<(Option<u64>, ContentToBrowser)>>,
    view_ids: RefCell<HashMap<servo::WebViewId, TabId>>,
    dirty: Mutex<bool>,
    /// Tabs awaiting a screenshot: Servo captures during `paint`, so keep painting them.
    screenshot_pending: RefCell<std::collections::HashSet<TabId>>,
    /// Automation: every resource request per tab (bounded), for API discovery.
    network: RefCell<HashMap<TabId, Vec<NetworkRequestMsg>>>,
}

impl Shared {
    fn push(&self, msg: ContentToBrowser) {
        if let Ok(mut q) = self.events.lock() {
            q.push((None, msg));
        }
    }
    fn push_reply(&self, request_id: u64, msg: ContentToBrowser) {
        if let Ok(mut q) = self.events.lock() {
            q.push((Some(request_id), msg));
        }
    }
    fn tab_for(&self, webview: &WebView) -> Option<TabId> {
        self.view_ids.borrow().get(&webview.id()).copied()
    }
}

/// A classified frame update after damage tracking: either a full frame or the
/// changed sub-rect.
enum FrameUpdate {
    Full(FrameBuffer),
    Rect {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

/// Bounding box `(x, y, width, height)` of pixels that differ between two
/// equally-sized RGBA8 row-major buffers. Returns `None` when identical or the
/// input is invalid. Row comparison short-circuits unchanged rows, so the cost
/// is ~O(frame) worst-case but ~O(changed rows) in practice.
fn diff_rects(prev: &[u8], cur: &[u8], width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || prev.len() != w * h * 4 || cur.len() != w * h * 4 {
        return None;
    }
    let row = w * 4;
    let mut min_x = usize::MAX;
    let mut max_x = 0usize;
    let mut min_y = usize::MAX;
    let mut max_y = 0usize;
    for y in 0..h {
        let rp = &prev[y * row..(y + 1) * row];
        let rc = &cur[y * row..(y + 1) * row];
        if rp == rc {
            continue;
        }
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        for (x, (a, b)) in rp.chunks_exact(4).zip(rc.chunks_exact(4)).enumerate() {
            if a != b {
                if first.is_none() {
                    first = Some(x);
                }
                last = x;
            }
        }
        if let Some(f) = first {
            min_x = min_x.min(f);
            max_x = max_x.max(last);
            min_y = min_y.min(y);
            max_y = y;
        }
    }
    if min_x == usize::MAX {
        return None;
    }
    Some((
        min_x as u32,
        min_y as u32,
        (max_x - min_x + 1) as u32,
        (max_y - min_y + 1) as u32,
    ))
}

/// Copy the `(x, y, width, height)` sub-rect out of a full RGBA buffer.
fn extract_rect(full: &[u8], full_w: u32, x: u32, y: u32, w: u32, h: u32) -> Vec<u8> {
    let fw = full_w as usize;
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    let mut out = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let src = (y + row) * fw * 4 + x * 4;
        out.extend_from_slice(&full[src..src + w * 4]);
    }
    out
}

struct Delegate {
    shared: Rc<Shared>,
    block_private_network: bool,
}

impl WebViewDelegate for Delegate {
    fn load_web_resource(&self, webview: WebView, load: WebResourceLoad) {
        if !self.block_private_network {
            return;
        }
        let blocked = is_private_network_url(&load.request().url);
        if let Some(tab_id) = self.shared.tab_for(&webview) {
            let request = load.request();
            let mut network = self.shared.network.borrow_mut();
            let log = network.entry(tab_id).or_default();
            if log.len() < MAX_NETWORK_LOG {
                log.push(NetworkRequestMsg {
                    url: request.url.to_string(),
                    method: request.method.to_string(),
                    destination: format!("{:?}", request.destination).to_ascii_lowercase(),
                    main_frame: request.is_for_main_frame,
                    blocked,
                });
            }
        }
        if !blocked {
            return;
        }
        let url = load.request().url.clone();
        warn!(%url, "blocked private-network request (automation policy)");
        // Dropping the intercepted load finishes it with an empty body.
        let _ = load.intercept(
            WebResourceResponse::new(url)
                .status_code(http::StatusCode::FORBIDDEN)
                .status_message(b"Blocked by automation policy".to_vec()),
        );
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        if let Ok(mut d) = self.shared.dirty.lock() {
            *d = true;
        }
        let _ = webview;
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        if let Some(tab_id) = self.shared.tab_for(&webview) {
            info!(%tab_id, %url, "content navigation");
            self.shared
                .push(ContentToBrowser::UrlChanged { tab_id, url });
        }
    }

    fn notify_page_title_changed(&self, webview: WebView, title: Option<String>) {
        if let Some(tab_id) = self.shared.tab_for(&webview) {
            self.shared.push(ContentToBrowser::TitleChanged {
                tab_id,
                title: title.unwrap_or_default(),
            });
        }
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        if let Some(tab_id) = self.shared.tab_for(&webview) {
            let loading = !matches!(status, LoadStatus::Complete);
            self.shared
                .push(ContentToBrowser::LoadStatusChanged { tab_id, loading });
            if !loading {
                if let Some(url) = webview.url() {
                    self.shared
                        .push(ContentToBrowser::NavigationFinished { tab_id, url });
                }
            }
        }
    }

    fn notify_history_changed(&self, webview: WebView, _entries: Vec<Url>, _current: usize) {
        if let Some(tab_id) = self.shared.tab_for(&webview) {
            self.shared.push(ContentToBrowser::HistoryChanged {
                tab_id,
                can_go_back: webview.can_go_back(),
                can_go_forward: webview.can_go_forward(),
            });
        }
    }

    fn notify_crashed(&self, webview: WebView, reason: String, _backtrace: Option<String>) {
        error!(%reason, "content webview crashed");
        if let Some(tab_id) = self.shared.tab_for(&webview) {
            self.shared
                .push(ContentToBrowser::TabCrashed { tab_id, reason });
        }
    }
}

struct ContentRuntime {
    servo: Servo,
    options: ContentOptions,
    user_content: Option<Rc<UserContentManager>>,
    context: Rc<SoftwareRenderingContext>,
    views: HashMap<TabId, WebView>,
    focused: Option<TabId>,
    shared: Rc<Shared>,
    page_size: PhysicalSize<u32>,
    scale: f64,
    wake: Arc<AtomicBool>,
    last_frame: Instant,
    /// Minimum spacing between dirty-path frames (`RUST_BROWSER_FRAME_INTERVAL_MS`).
    frame_interval: Duration,
    /// At most one unacknowledged frame per tab (single-frame-in-flight backpressure).
    frame_in_flight: Option<(TabId, u64, Instant)>,
    dropped_frames: u64,
    sent_frames: u64,
    /// Last full frame per captured tab, for damage tracking (P1.1). Only one
    /// buffer is retained (for the most recently captured tab) to bound memory.
    prev_frame: Option<(TabId, u32, u32, Vec<u8>)>,
    rect_frames: u64,
    full_frames: u64,
    /// P1.2 frame transport. `None` = binary IPC frames (v8 path).
    frame_ring: Option<FrameRing>,
    /// Reused CPU buffer for the GL→CPU readback (P1.5.1). `read_to_image`
    /// allocates, clones the whole frame, then flips it row by row; reading
    /// into this buffer and flipping in place removes both copies. The buffer
    /// is handed to `FrameBuffer` and reclaimed after the frame is sent, so a
    /// steady stream allocates once instead of once per frame.
    readback_buf: Vec<u8>,
}

impl ContentRuntime {
    fn new(
        storage: Option<PathBuf>,
        host_file: Option<PathBuf>,
        options: ContentOptions,
    ) -> BrowserResult<Self> {
        let page_size = PhysicalSize::new(1280, 720);
        let frame_ring = std::env::var("RUST_BROWSER_FRAME_SHM")
            .ok()
            .and_then(|name| match FrameRing::open(&name) {
                Ok(ring) => {
                    info!(
                        name = %name,
                        slots = ring.slots(),
                        slot_bytes = ring.slot_capacity(),
                        mapped_bytes = ring.byte_len(),
                        "frame shm attached"
                    );
                    Some(ring)
                }
                Err(err) => {
                    warn!(%err, name = %name, "frame shm attach failed — binary IPC frames");
                    None
                }
            });
        let context = Rc::new(
            SoftwareRenderingContext::new(page_size)
                .map_err(|e| BrowserError::engine(format!("SoftwareRenderingContext: {e:?}")))?,
        );
        let _ = context.make_current();

        let mut opts = servo::Opts::default();
        if let Some(dir) = storage {
            let _ = std::fs::create_dir_all(&dir);
            opts.config_dir = Some(dir);
        }
        if let Some(path) = host_file {
            if path.is_file() {
                info!(path = %path.display(), "content process host_file enabled");
                opts.host_file = Some(path);
            } else {
                warn!(
                    path = %path.display(),
                    "content host_file missing — using system DNS"
                );
            }
        }

        let wake = Arc::new(AtomicBool::new(false));
        let preferences = build_preferences_with_proxy(None, options.proxy_url.as_deref());
        info!(
            proxy_arg = ?options.proxy_url,
            http_proxy = %preferences.network_http_proxy_uri,
            https_proxy = %preferences.network_https_proxy_uri,
            no_proxy = %preferences.network_http_no_proxy,
            "content network preferences"
        );
        // Media (GStreamer) must be prepared before the first Servo instance.
        crate::media_support::prepare_media_platform();
        let servo = ServoBuilder::default()
            .opts(opts)
            .preferences(preferences)
            .event_loop_waker(Box::new(WakeFlag(wake.clone())))
            .build();

        let shared = Rc::new(Shared {
            events: Mutex::new(Vec::new()),
            view_ids: RefCell::new(HashMap::new()),
            dirty: Mutex::new(true),
            screenshot_pending: RefCell::new(Default::default()),
            network: RefCell::new(HashMap::new()),
        });
        // Every page gets shims for Web APIs Servo lacks; automation pages also get
        // the fetch/XHR recorder. Both run before the page's own scripts.
        let user_content = {
            let manager = Rc::new(UserContentManager::new(&servo));
            manager.add_script(Rc::new(UserScript::new(
                include_str!("compat_shims.js").to_string(),
                None,
            )));
            manager.add_script(Rc::new(UserScript::new(
                include_str!("youtube_compat.js").to_string(),
                None,
            )));
            manager.add_script(Rc::new(UserScript::new(
                include_str!("media_playback.js").to_string(),
                None,
            )));
            if options.automation {
                manager.add_script(Rc::new(UserScript::new(
                    include_str!("network_hook.js").to_string(),
                    None,
                )));
            }
            Some(manager)
        };

        let frame_interval = frame_interval_from_env();
        info!(
            interval_ms = frame_interval.as_millis(),
            "content dirty-frame push interval"
        );
        Ok(Self {
            servo,
            options,
            user_content,
            context,
            views: HashMap::new(),
            focused: None,
            shared,
            page_size,
            scale: 1.0,
            wake,
            last_frame: Instant::now(),
            frame_interval,
            frame_in_flight: None,
            dropped_frames: 0,
            sent_frames: 0,
            prev_frame: None,
            rect_frames: 0,
            full_frames: 0,
            frame_ring,
            readback_buf: Vec::new(),
        })
    }

    fn create_tab(&mut self, tab_id: TabId, url: Option<Url>) -> BrowserResult<()> {
        if self.views.contains_key(&tab_id) {
            return Ok(());
        }
        let delegate = Rc::new(Delegate {
            shared: self.shared.clone(),
            block_private_network: self.options.automation,
        });
        let mut builder = WebViewBuilder::new(
            &self.servo,
            self.context.clone() as Rc<dyn RenderingContext>,
        )
        .hidpi_scale_factor(Scale::new(self.scale as f32))
        .delegate(delegate);
        if let Some(manager) = &self.user_content {
            builder = builder.user_content_manager(manager.clone());
        }
        if let Some(url) = url {
            builder = builder.url(url);
        }
        let webview = builder.build();
        self.shared
            .view_ids
            .borrow_mut()
            .insert(webview.id(), tab_id);
        webview.resize(self.page_size);
        webview.show();
        webview.focus();
        self.views.insert(tab_id, webview);
        self.focused = Some(tab_id);
        self.servo.spin_event_loop();
        info!(%tab_id, "content tab created");
        Ok(())
    }

    fn close_tab(&mut self, tab_id: TabId) {
        if let Some(wv) = self.views.remove(&tab_id) {
            self.shared.view_ids.borrow_mut().remove(&wv.id());
        }
        self.shared.network.borrow_mut().remove(&tab_id);
        self.shared.screenshot_pending.borrow_mut().remove(&tab_id);
        // Drop the retained damage-tracking buffer if it belongs to this tab.
        if self.prev_frame.as_ref().is_some_and(|(t, ..)| *t == tab_id) {
            self.prev_frame = None;
        }
        if self.focused == Some(tab_id) {
            self.focused = self.views.keys().next().copied();
        }
        self.servo.spin_event_loop();
    }

    fn navigate(&mut self, tab_id: TabId, url: Url) -> BrowserResult<()> {
        let wv = self
            .views
            .get(&tab_id)
            .ok_or_else(|| BrowserError::engine(format!("unknown tab {tab_id}")))?;
        self.shared.push(ContentToBrowser::NavigationStarted {
            tab_id,
            url: url.clone(),
        });
        wv.load(url);
        self.servo.spin_event_loop();
        Ok(())
    }

    fn reload(&mut self, tab_id: TabId) -> BrowserResult<()> {
        let wv = self
            .views
            .get(&tab_id)
            .ok_or_else(|| BrowserError::engine(format!("unknown tab {tab_id}")))?;
        wv.reload();
        self.servo.spin_event_loop();
        Ok(())
    }

    fn go_back(&mut self, tab_id: TabId) -> BrowserResult<()> {
        let wv = self
            .views
            .get(&tab_id)
            .ok_or_else(|| BrowserError::engine(format!("unknown tab {tab_id}")))?;
        if wv.can_go_back() {
            let _ = wv.go_back(1);
            self.servo.spin_event_loop();
        }
        Ok(())
    }

    fn go_forward(&mut self, tab_id: TabId) -> BrowserResult<()> {
        let wv = self
            .views
            .get(&tab_id)
            .ok_or_else(|| BrowserError::engine(format!("unknown tab {tab_id}")))?;
        if wv.can_go_forward() {
            let _ = wv.go_forward(1);
            self.servo.spin_event_loop();
        }
        Ok(())
    }

    fn suspend_tab(&mut self, tab_id: TabId) {
        if let Some(wv) = self.views.get(&tab_id) {
            wv.hide();
        }
        self.servo.spin_event_loop();
    }

    fn resume_tab(&mut self, tab_id: TabId) {
        self.focus(tab_id);
    }

    fn focus(&mut self, tab_id: TabId) {
        for (id, wv) in &self.views {
            if *id == tab_id {
                wv.show();
                wv.focus();
            } else {
                wv.hide();
            }
        }
        self.focused = Some(tab_id);
        self.servo.spin_event_loop();
    }

    fn resize(&mut self, width: u32, height: u32, scale: f64) {
        // Cap the framebuffer to the transport budget: the shared-memory slot
        // size when attached (P1.3, opt-in via RUST_BROWSER_FRAME_MAX_PIXELS),
        // otherwise the binary-safe 3 MP default. The Browser computes the
        // effective hidpi from the capped size, so the CSS viewport stays
        // correct even when capped.
        let max_pixels = self
            .frame_ring
            .as_ref()
            .map(|ring| pixels_for_slot(ring.slot_capacity()))
            .unwrap_or(MAX_IPC_FRAME_PIXELS);
        let (w, h) = clamp_frame_size(width.max(1).min(8192), height.max(1).min(8192), max_pixels);
        if w != width || h != height {
            warn!(
                requested = %format!("{width}x{height}"),
                capped = %format!("{w}x{h}"),
                max_pixels,
                "content framebuffer capped for IPC"
            );
        }
        let size = PhysicalSize::new(w, h);
        self.scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self.page_size = size;
        if self.views.is_empty() {
            let _ = self.context.resize(size);
        } else {
            // Resize through WebView only: it resizes the shared context and also
            // updates the WebRender document view. Resizing the context first makes
            // WebView::resize early-out and leaves the page at the old viewport.
            for wv in self.views.values() {
                wv.resize(size);
                wv.set_hidpi_scale_factor(Scale::new(self.scale as f32));
            }
        }
        if let Ok(mut d) = self.shared.dirty.lock() {
            *d = true;
        }
        self.servo.spin_event_loop();
    }

    fn set_page_zoom(&mut self, tab_id: TabId, zoom: f32) {
        let Some(wv) = self.views.get(&tab_id) else {
            return;
        };
        let zoom = if zoom.is_finite() {
            zoom.clamp(0.1, 10.0)
        } else {
            1.0
        };
        wv.set_page_zoom(zoom);
        if let Ok(mut d) = self.shared.dirty.lock() {
            *d = true;
        }
        self.servo.spin_event_loop();
    }

    fn handle_input(&mut self, tab_id: TabId, event: InputEventMsg) {
        let Some(wv) = self.views.get(&tab_id).cloned() else {
            return;
        };
        match event {
            InputEventMsg::MouseMove { x, y } => {
                let p = servo::DevicePoint::new(x as f32, y as f32);
                wv.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(p.into())));
            }
            InputEventMsg::MouseButton {
                x,
                y,
                button,
                pressed,
            } => {
                let p = servo::DevicePoint::new(x as f32, y as f32);
                let btn = match button {
                    1 => MouseButton::Right,
                    2 => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                let action = if pressed {
                    MouseButtonAction::Down
                } else {
                    MouseButtonAction::Up
                };
                if pressed {
                    wv.focus();
                }
                wv.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                    action,
                    btn,
                    p.into(),
                )));
            }
            InputEventMsg::MouseWheel { x, y, dx, dy } => {
                let p = servo::DevicePoint::new(x as f32, y as f32);
                wv.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                    WheelDelta {
                        x: dx,
                        y: dy,
                        z: 0.0,
                        mode: WheelMode::DeltaPixel,
                    },
                    p.into(),
                )));
            }
            InputEventMsg::Key {
                key,
                pressed,
                modifiers,
            } => {
                let state = if pressed {
                    KeyState::Down
                } else {
                    KeyState::Up
                };
                let servo_key = parse_ipc_key(&key);
                let mut mods = Modifiers::empty();
                if modifiers & ipc_keymap::mods::SHIFT != 0 {
                    mods.insert(Modifiers::SHIFT);
                }
                if modifiers & ipc_keymap::mods::CONTROL != 0 {
                    mods.insert(Modifiers::CONTROL);
                }
                if modifiers & ipc_keymap::mods::ALT != 0 {
                    mods.insert(Modifiers::ALT);
                }
                if modifiers & ipc_keymap::mods::META != 0 {
                    mods.insert(Modifiers::META);
                }
                let keyboard = KeyboardEvent::new_without_event(
                    state,
                    servo_key,
                    servo::Code::Unidentified,
                    servo::Location::Standard,
                    mods,
                    false,
                    false,
                );
                wv.notify_input_event(InputEvent::Keyboard(keyboard));
            }
            InputEventMsg::Text { text } => {
                wv.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
                    state: CompositionState::End,
                    data: text,
                })));
            }
        }
        self.servo.spin_event_loop();
    }

    /// Paint and read the framebuffer back to CPU. Returns the frame plus the
    /// phase timings (paint + GPU→CPU readback), which are the dominant render
    /// costs in the isolated software path.
    fn capture_frame(&mut self, tab_id: TabId) -> Option<(FrameBuffer, FrameTimings)> {
        let mut timings = FrameTimings {
            captured_unix_us: unix_now_us(),
            ..Default::default()
        };
        let paint_started = Instant::now();
        self.views.get(&tab_id)?.paint();
        timings.paint_us = elapsed_us(paint_started);
        let w = self.page_size.width;
        let h = self.page_size.height;
        let started = Instant::now();
        self.read_framebuffer(w, h)?;
        timings.readback_us = elapsed_us(started);
        Some((
            FrameBuffer {
                width: w,
                height: h,
                rgba: std::mem::take(&mut self.readback_buf),
            },
            timings,
        ))
    }

    /// Read the Servo framebuffer into the reused CPU buffer and flip it to
    /// top-down in place.
    ///
    /// This is the P1.5.1 replacement for `RenderingContext::read_to_image`,
    /// which allocates a fresh `Vec`, clones the whole frame, and flips into
    /// the original. `prepare_for_rendering` binds Servo's framebuffer; the
    /// read then goes straight into `readback_buf`, and the flip swaps rows
    /// pairwise without a second allocation.
    fn read_framebuffer(&mut self, width: u32, height: u32) -> Option<()> {
        let w = width as usize;
        let h = height as usize;
        let stride = w.checked_mul(4)?;
        let needed = stride.checked_mul(h)?;
        if needed == 0 {
            return None;
        }
        if self.readback_buf.len() < needed {
            self.readback_buf.resize(needed, 0);
        } else {
            self.readback_buf.truncate(needed);
        }

        self.context.prepare_for_rendering();
        let gl = self.context.gleam_gl_api();
        // Mirrors Servo's OSMesa workaround: never leave a stale VAO bound.
        gl.bind_vertex_array(0);
        gl.read_pixels_into_buffer(
            0,
            0,
            w as i32,
            h as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            &mut self.readback_buf[..needed],
        );
        let gl_error = gl.get_error();
        if gl_error != glow::NO_ERROR {
            warn!(gl_error = format!("0x{gl_error:x}"), "GL error after read_pixels");
        }

        flip_rows_in_place(&mut self.readback_buf, stride, h);
        Some(())
    }

    /// Return a sent full-frame buffer to the readback pool. Rect updates keep
    /// their small buffer; the full frame they diff against lives in
    /// `prev_frame`.
    fn reclaim_frame(&mut self, update: FrameUpdate) {
        if let FrameUpdate::Full(frame) = update {
            if frame.rgba.capacity() >= self.readback_buf.capacity() {
                self.readback_buf = frame.rgba;
            }
        }
    }

    /// Damage-track the freshly captured frame against the previous one and
    /// decide whether to send the full frame or only the changed sub-rect.
    /// Updates `self.prev_frame` (single buffer, for the most recent tab).
    /// Returns the update plus the diff/extract duration.
    fn classify_frame(&mut self, tab_id: TabId, frame: FrameBuffer) -> (FrameUpdate, u32) {
        let started = Instant::now();
        let update = self.classify_frame_inner(tab_id, frame);
        (update, elapsed_us(started))
    }

    fn classify_frame_inner(&mut self, tab_id: TabId, frame: FrameBuffer) -> FrameUpdate {
        let w = frame.width;
        let h = frame.height;
        let cur = frame.rgba;
        let prev = self.prev_frame.take();
        match prev {
            Some((ptab, pw, ph, prev_rgba)) if ptab == tab_id && pw == w && ph == h => {
                if let Some((x, y, rw, rh)) = diff_rects(&prev_rgba, &cur, w, h) {
                    let rect_area = (rw as u64).saturating_mul(rh as u64);
                    let full_area = (w as u64).saturating_mul(h as u64);
                    // Only send a rect when it is clearly smaller than the whole
                    // frame; otherwise the fixed header + fragmentation overhead
                    // makes a full frame cheaper.
                    if rect_area < full_area / 2 {
                        let rgba = extract_rect(&cur, w, x, y, rw, rh);
                        self.prev_frame = Some((tab_id, w, h, cur));
                        self.rect_frames += 1;
                        return FrameUpdate::Rect {
                            x,
                            y,
                            width: rw,
                            height: rh,
                            rgba,
                        };
                    }
                }
                self.prev_frame = Some((tab_id, w, h, cur.clone()));
                self.full_frames += 1;
                FrameUpdate::Full(FrameBuffer {
                    width: w,
                    height: h,
                    rgba: cur,
                })
            }
            _ => {
                self.prev_frame = Some((tab_id, w, h, cur.clone()));
                self.full_frames += 1;
                FrameUpdate::Full(FrameBuffer {
                    width: w,
                    height: h,
                    rgba: cur,
                })
            }
        }
    }

    /// Damage-tracking counters, for metrics.
    fn damage_stats(&self) -> (u64, u64) {
        (self.rect_frames, self.full_frames)
    }

    /// Transport one frame update: shared-memory ring when attached (only a
    /// small [`ContentToBrowser::FrameReady`] notification crosses the socket),
    /// otherwise the binary v8 frame path.
    ///
    /// Returns the pixel bytes moved plus the socket result, or `None` when the
    /// update was skipped (over budget, or the ring is full — the frame is
    /// stale by then and a newer one supersedes it).
    fn send_update(
        &mut self,
        writer: &mut IpcWriter,
        rid: u64,
        seq: u64,
        generation: u64,
        tab_id: TabId,
        update: &FrameUpdate,
        timings: &mut FrameTimings,
    ) -> Option<(usize, Result<(), browser_ipc::IpcError>)> {
        let (kind, x, y, width, height, bytes, rect) = match update {
            FrameUpdate::Full(frame) => (
                FrameKind::Full,
                0,
                0,
                frame.width,
                frame.height,
                frame.rgba.len(),
                false,
            ),
            FrameUpdate::Rect {
                x,
                y,
                width,
                height,
                rgba,
            } => (FrameKind::Rect, *x, *y, *width, *height, rgba.len(), true),
        };

        if let Some(ring) = self.frame_ring.as_ref() {
            let pixels = match update {
                FrameUpdate::Full(frame) => frame.rgba.as_slice(),
                FrameUpdate::Rect { rgba, .. } => rgba.as_slice(),
            };
            let publish_started = Instant::now();
            match ring.publish(
                generation,
                seq,
                kind,
                tab_id,
                x,
                y,
                width,
                height,
                pixels,
                Duration::from_millis(8),
            ) {
                Ok(counter) => {
                    timings.publish_us = elapsed_us(publish_started);
                    writer.generation = generation;
                    let msg = ContentToBrowser::FrameReady {
                        tab_id,
                        counter,
                        rect,
                        x,
                        y,
                        width,
                        height,
                        len: bytes as u32,
                        timings: *timings,
                    };
                    let notify_started = Instant::now();
                    let result = writer.send(&Envelope::full(rid, generation, seq, msg));
                    timings.notify_us = elapsed_us(notify_started);
                    return Some((bytes, result));
                }
                Err(PublishError::Busy) => {
                    // Reader is behind: dropping is cheaper than queueing an
                    // already-stale frame.
                    self.dropped_frames += 1;
                    debug!(tab = %tab_id, bytes, "shm ring full — frame skipped");
                    return None;
                }
                Err(PublishError::TooLarge(n)) => {
                    warn!(n, bytes, "frame exceeds shm slot — binary fallback");
                }
                Err(PublishError::Poisoned(why)) => {
                    warn!(why, "shm ring poisoned — binary fallback");
                    self.frame_ring = None;
                }
            }
        }

        let header = if rect {
            RECT_HEADER_LEN
        } else {
            FRAME_HEADER_LEN
        };
        if bytes + header > browser_ipc::MAX_MESSAGE_SIZE {
            warn!(bytes, "skip frame — would exceed IPC budget");
            return None;
        }
        let notify_started = Instant::now();
        let result = match update {
            FrameUpdate::Full(frame) => writer.send_frame(rid, generation, seq, tab_id, frame),
            FrameUpdate::Rect {
                x,
                y,
                width,
                height,
                rgba,
            } => writer.send_frame_rect(
                rid,
                generation,
                seq,
                tab_id,
                *x,
                *y,
                *width,
                *height,
                rgba,
            ),
        };
        timings.notify_us = elapsed_us(notify_started);
        Some((bytes, result))
    }

    fn evaluate_script(&mut self, request_id: u64, tab_id: TabId, script: String) {
        let Some(wv) = self.views.get(&tab_id) else {
            self.shared.push_reply(
                request_id,
                ContentToBrowser::ScriptResult {
                    tab_id,
                    result: Err(format!("unknown tab {tab_id}")),
                },
            );
            return;
        };
        let shared = self.shared.clone();
        wv.evaluate_javascript(script, move |res| {
            let result = res
                .map(|v| js_value_to_json(&v))
                .map_err(|e| script_error(&e));
            shared.push_reply(
                request_id,
                ContentToBrowser::ScriptResult { tab_id, result },
            );
        });
        self.servo.spin_event_loop();
    }

    fn capture_screenshot(&mut self, request_id: u64, tab_id: TabId) {
        if !self.views.contains_key(&tab_id) {
            self.shared.push_reply(
                request_id,
                ContentToBrowser::Screenshot {
                    tab_id,
                    result: Err(format!("unknown tab {tab_id}")),
                },
            );
            return;
        }
        // Tabs share one rendering surface: only the focused one is painted.
        self.focus(tab_id);
        let shared = self.shared.clone();
        if let Some(wv) = self.views.get(&tab_id) {
            self.shared.screenshot_pending.borrow_mut().insert(tab_id);
            wv.take_screenshot(None, move |res| {
                shared.screenshot_pending.borrow_mut().remove(&tab_id);
                let result = res
                    .map_err(|e| format!("screenshot: {e:?}"))
                    .and_then(|img| encode_png_base64(&img));
                shared.push_reply(request_id, ContentToBrowser::Screenshot { tab_id, result });
            });
        }
        self.servo.spin_event_loop();
    }

    fn drain_events(&self) -> Vec<(Option<u64>, ContentToBrowser)> {
        self.shared
            .events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    fn spin(&mut self) {
        self.wake.store(false, Ordering::SeqCst);
        self.servo.spin_event_loop();
        // Without the frame stream nothing else paints in automation mode.
        let pending: Vec<TabId> = self
            .shared
            .screenshot_pending
            .borrow()
            .iter()
            .copied()
            .collect();
        for tab_id in pending {
            if let Some(wv) = self.views.get(&tab_id) {
                wv.paint();
            }
        }
    }
}

/// Entry point for `--content-process <socket> --content-storage <dir> [--content-host-file <path>]`.
pub fn run_content_process(
    socket: &Path,
    storage: Option<PathBuf>,
    host_file: Option<PathBuf>,
    options: ContentOptions,
) -> BrowserResult<()> {
    info!(
        pid = std::process::id(),
        socket = %socket.display(),
        "content process starting"
    );

    // Browser listens; we connect as client after a short wait for the socket.
    let mut stream = None;
    for _ in 0..100 {
        match connect(socket) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let stream = stream.ok_or_else(|| BrowserError::engine("content ipc connect timeout"))?;
    let mut writer = IpcWriter::new(
        stream
            .try_clone()
            .map_err(|e| BrowserError::engine(e.to_string()))?,
    );
    let mut reader = IpcReader::new(stream);
    // Responsive polling loop; message bodies use a long timeout once started.
    reader.set_read_timeout(Some(Duration::from_millis(10)));

    let mut runtime = ContentRuntime::new(storage, host_file, options)?;
    let mut next_id = 1u64;

    // Wait for Hello
    let mut generation = 0u64;
    let mut out_seq = 1u64;
    loop {
        match reader.try_recv::<BrowserToContent>() {
            Ok(Some(env)) => {
                if let Err(err) = validate_browser_to_content(&env.payload) {
                    warn!(%err, "invalid hello payload");
                    continue;
                }
                if let BrowserToContent::Hello { protocol_version } = env.payload {
                    generation = env.generation.max(1);
                    writer.generation = generation;
                    if protocol_version != PROTOCOL_VERSION {
                        writer
                            .send(&Envelope::with_generation(
                                env.request_id,
                                generation,
                                ContentToBrowser::ProtocolMismatch {
                                    expected: PROTOCOL_VERSION,
                                    got: protocol_version,
                                },
                            ))
                            .map_err(|e| BrowserError::engine(e.to_string()))?;
                        return Err(BrowserError::engine("protocol mismatch"));
                    }
                    writer
                        .send(&Envelope::with_generation(
                            env.request_id,
                            generation,
                            ContentToBrowser::HelloAck {
                                protocol_version: PROTOCOL_VERSION,
                                pid: std::process::id(),
                            },
                        ))
                        .map_err(|e| BrowserError::engine(e.to_string()))?;
                    writer
                        .send(&Envelope::with_generation(
                            0,
                            generation,
                            ContentToBrowser::Ready,
                        ))
                        .map_err(|e| BrowserError::engine(e.to_string()))?;
                    break;
                }
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(BrowserError::engine(e.to_string())),
        }
    }

    reader.expected_generation = Some(generation);
    info!(generation, "content process ready");
    let mut running = true;

    let send_out = |writer: &mut IpcWriter, rid: u64, seq: u64, msg: ContentToBrowser| {
        writer.generation = generation;
        writer.send(&Envelope::full(rid, generation, seq, msg))
    };

    while running {
        runtime.spin();

        match reader.try_recv::<BrowserToContent>() {
            Ok(Some(env)) => {
                if env.generation != 0 && env.generation != generation {
                    warn!(
                        expected = generation,
                        got = env.generation,
                        "stale browser generation — ignore"
                    );
                    continue;
                }
                if let Err(err) = validate_browser_to_content(&env.payload) {
                    warn!(%err, "invalid browser→content payload — ignore");
                    continue;
                }
                let rid = env.request_id;
                match env.payload {
                    BrowserToContent::Hello { .. } => {}
                    BrowserToContent::CreateTab { tab_id, url } => {
                        if let Err(err) = runtime.create_tab(tab_id, url) {
                            let seq = out_seq;
                            out_seq += 1;
                            let _ = send_out(
                                &mut writer,
                                rid,
                                seq,
                                ContentToBrowser::Error {
                                    tab_id: Some(tab_id),
                                    message: err.to_string(),
                                },
                            );
                        }
                    }
                    BrowserToContent::Navigate { tab_id, url } => {
                        if let Err(err) = runtime.navigate(tab_id, url) {
                            let seq = out_seq;
                            out_seq += 1;
                            let _ = send_out(
                                &mut writer,
                                rid,
                                seq,
                                ContentToBrowser::Error {
                                    tab_id: Some(tab_id),
                                    message: err.to_string(),
                                },
                            );
                        }
                    }
                    BrowserToContent::Reload { tab_id } => {
                        let _ = runtime.reload(tab_id);
                    }
                    BrowserToContent::GoBack { tab_id } => {
                        let _ = runtime.go_back(tab_id);
                    }
                    BrowserToContent::GoForward { tab_id } => {
                        let _ = runtime.go_forward(tab_id);
                    }
                    BrowserToContent::Stop { .. } => {}
                    BrowserToContent::CloseTab { tab_id } => runtime.close_tab(tab_id),
                    BrowserToContent::FocusTab { tab_id } => runtime.focus(tab_id),
                    BrowserToContent::SuspendTab { tab_id } => runtime.suspend_tab(tab_id),
                    BrowserToContent::ResumeTab { tab_id } => runtime.resume_tab(tab_id),
                    BrowserToContent::Resize {
                        width,
                        height,
                        scale_factor,
                    } => runtime.resize(width, height, scale_factor),
                    BrowserToContent::SetViewport {
                        tab_id,
                        width,
                        height,
                        scale_factor,
                    } => {
                        runtime.focus(tab_id);
                        runtime.resize(width, height, scale_factor);
                    }
                    BrowserToContent::SetPageZoom { tab_id, zoom } => {
                        runtime.set_page_zoom(tab_id, zoom);
                    }
                    BrowserToContent::Input { tab_id, event } => {
                        runtime.handle_input(tab_id, event);
                    }
                    BrowserToContent::RequestFrame { tab_id, full } => {
                        if full {
                            // Resync: forget the damage baseline so classify_frame
                            // emits a full frame instead of another rect.
                            runtime.prev_frame = None;
                        }
                        if let Some((frame, mut timings)) = runtime.capture_frame(tab_id) {
                            let (update, diff_us) = runtime.classify_frame(tab_id, frame);
                            timings.diff_us = diff_us;
                            let seq = out_seq;
                            out_seq += 1;
                            match runtime.send_update(
                                &mut writer,
                                rid,
                                seq,
                                generation,
                                tab_id,
                                &update,
                                &mut timings,
                            ) {
                                Some((sent_bytes, Ok(()))) => {
                                    runtime.frame_in_flight = Some((tab_id, seq, Instant::now()));
                                    runtime.sent_frames += 1;
                                    debug!(
                                        tab = %tab_id,
                                        bytes = sent_bytes,
                                        paint_us = timings.paint_us,
                                        readback_us = timings.readback_us,
                                        diff_us = timings.diff_us,
                                        publish_us = timings.publish_us,
                                        notify_us = timings.notify_us,
                                        content_us = timings.content_us(),
                                        "frame sent (requested)"
                                    );
                                }
                                Some((_, Err(browser_ipc::IpcError::TooLarge(n)))) => {
                                    warn!(n, "skip oversized frame");
                                    // The frame never reached the Browser: the
                                    // damage baseline is now ahead of the
                                    // texture, so force a full frame next time.
                                    runtime.prev_frame = None;
                                }
                                Some((_, Err(_))) => {
                                    runtime.prev_frame = None;
                                    running = false;
                                }
                                None => {
                                    // Over budget / ring busy: nothing was
                                    // delivered. Never diff against a frame the
                                    // Browser did not receive.
                                    runtime.prev_frame = None;
                                }
                            }
                            runtime.reclaim_frame(update);
                        }
                    }
                    BrowserToContent::FrameAck { tab_id, sequence } => {
                        if let Some((pending_tab, pending_seq, _)) = runtime.frame_in_flight {
                            if pending_tab == tab_id && pending_seq == sequence {
                                runtime.frame_in_flight = None;
                            }
                        }
                    }
                    BrowserToContent::EvaluateScript { tab_id, script } => {
                        runtime.evaluate_script(rid, tab_id, script);
                    }
                    BrowserToContent::CaptureScreenshot { tab_id } => {
                        runtime.capture_screenshot(rid, tab_id);
                    }
                    BrowserToContent::GetNetworkLog { tab_id } => {
                        let requests = runtime
                            .shared
                            .network
                            .borrow()
                            .get(&tab_id)
                            .cloned()
                            .unwrap_or_default();
                        runtime
                            .shared
                            .push_reply(rid, ContentToBrowser::NetworkLog { tab_id, requests });
                    }
                    BrowserToContent::GetCookies { url } => {
                        let cookies = runtime
                            .servo
                            .site_data_manager()
                            .cookies_for_url(url, CookieSource::HTTP)
                            .iter()
                            .map(cookie_info_from_servo)
                            .collect();
                        runtime
                            .shared
                            .push_reply(rid, ContentToBrowser::Cookies { cookies });
                    }
                    BrowserToContent::SetCookies { url, cookies } => {
                        let manager = runtime.servo.site_data_manager();
                        for info in cookies {
                            if let Some(cookie) = cookie_from_info(info) {
                                manager.set_cookie_for_url(url.clone(), cookie, None);
                            }
                        }
                    }
                    BrowserToContent::SetNetworkRoute { mode } => {
                        // Boundary prep only — full Network Core is P2.
                        match mode {
                            NetworkRouteMsg::Direct => {
                                info!("content network route: direct");
                            }
                            NetworkRouteMsg::Proxy { scheme, host, port } => {
                                info!(%scheme, %host, port, "content network route: proxy (not applied yet)");
                            }
                            NetworkRouteMsg::Unavailable { reason } => {
                                warn!(%reason, "content network route unavailable");
                            }
                        }
                    }
                    BrowserToContent::Heartbeat => {
                        let _ = send_out(&mut writer, rid, 0, ContentToBrowser::HeartbeatAck);
                    }
                    BrowserToContent::Shutdown => {
                        let _ = send_out(&mut writer, rid, 0, ContentToBrowser::ShutdownAck);
                        running = false;
                    }
                }
            }
            Ok(None) => {}
            Err(browser_ipc::IpcError::Disconnected) => {
                warn!("browser disconnected — content exit");
                running = false;
            }
            Err(e) => {
                error!(?e, "ipc recv");
                running = false;
            }
        }

        for (reply_to, msg) in runtime.drain_events() {
            let rid = match reply_to {
                Some(rid) => rid,
                None => {
                    next_id += 1;
                    next_id
                }
            };
            let reply_kind = match &msg {
                ContentToBrowser::ScriptResult { tab_id, .. } => Some((*tab_id, true)),
                ContentToBrowser::Screenshot { tab_id, .. } => Some((*tab_id, false)),
                _ => None,
            };
            let seq = out_seq;
            out_seq += 1;
            match send_out(&mut writer, rid, seq, msg) {
                Ok(()) => {}
                // An oversized reply must not kill the process: answer with an error instead.
                Err(browser_ipc::IpcError::TooLarge(n)) if reply_kind.is_some() => {
                    warn!(n, "reply exceeds IPC budget");
                    let (tab_id, is_script) = reply_kind.expect("checked");
                    let err = format!("reply too large: {n} bytes");
                    let replacement = if is_script {
                        ContentToBrowser::ScriptResult {
                            tab_id,
                            result: Err(err),
                        }
                    } else {
                        ContentToBrowser::Screenshot {
                            tab_id,
                            result: Err(err),
                        }
                    };
                    let seq = out_seq;
                    out_seq += 1;
                    let _ = send_out(&mut writer, rid, seq, replacement);
                }
                Err(_) => {
                    running = false;
                    break;
                }
            }
        }

        // Throttled automatic frame for focused tab (not needed for headless automation).
        let dirty =
            !runtime.options.automation && runtime.shared.dirty.lock().map(|d| *d).unwrap_or(false);
        if dirty && runtime.last_frame.elapsed() > runtime.frame_interval {
            if let Some(tab_id) = runtime.focused {
                // Single-frame-in-flight: never spend a readback on a frame the
                // browser has not consumed yet. A lost ack must not freeze the
                // page, so expire the slot after 500 ms.
                let blocked = matches!(
                    runtime.frame_in_flight,
                    Some((pending_tab, _, at))
                        if pending_tab == tab_id
                            && at.elapsed() < Duration::from_millis(500)
                );
                if blocked {
                    runtime.dropped_frames += 1;
                } else {
                    if runtime
                        .frame_in_flight
                        .is_some_and(|(_, _, at)| at.elapsed() >= Duration::from_millis(500))
                    {
                        runtime.frame_in_flight = None;
                    }
                    // Clear dirty before capture: damage arriving while we paint
                    // re-sets it, so a newer state is never lost.
                    if let Ok(mut d) = runtime.shared.dirty.lock() {
                        *d = false;
                    }
                    if let Some((frame, mut timings)) = runtime.capture_frame(tab_id) {
                        let (update, diff_us) = runtime.classify_frame(tab_id, frame);
                        timings.diff_us = diff_us;
                        next_id += 1;
                        let seq = out_seq;
                        out_seq += 1;
                        // `None` when the update was skipped (over budget / ring
                        // full): nothing was written, so no ack slot is taken.
                        let result = runtime.send_update(
                            &mut writer,
                            next_id,
                            seq,
                            generation,
                            tab_id,
                            &update,
                            &mut timings,
                        );
                        match result {
                            Some((sent_bytes, Ok(()))) => {
                                runtime.frame_in_flight = Some((tab_id, seq, Instant::now()));
                                runtime.sent_frames += 1;
                                runtime.last_frame = Instant::now();
                                if runtime.sent_frames % 30 == 0 {
                                    let (rects, fulls) = runtime.damage_stats();
                                    debug!(
                                        tab = %tab_id,
                                        bytes = sent_bytes,
                                        rect_frames = rects,
                                        full_frames = fulls,
                                        paint_us = timings.paint_us,
                                        readback_us = timings.readback_us,
                                        diff_us = timings.diff_us,
                                        publish_us = timings.publish_us,
                                        notify_us = timings.notify_us,
                                        content_us = timings.content_us(),
                                        dropped = runtime.dropped_frames,
                                        "frame sent (dirty)"
                                    );
                                }
                            }
                            Some((_, Err(browser_ipc::IpcError::TooLarge(n)))) => {
                                warn!(n, "skip oversized dirty frame");
                                // Nothing was delivered; resync the baseline.
                                runtime.prev_frame = None;
                            }
                            Some((_, Err(_))) => {
                                runtime.prev_frame = None;
                                running = false;
                            }
                            None => {
                                // Skipped (ring busy / over budget): the
                                // Browser never got this frame.
                                runtime.prev_frame = None;
                            }
                        }
                        runtime.reclaim_frame(update);
                    } else if let Ok(mut d) = runtime.shared.dirty.lock() {
                        // Paint/readback failed: retry on the next loop.
                        *d = true;
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(1));
    }

    info!("content process shutdown");
    Ok(())
}

/// Flip a row-major RGBA image vertically in place. GL reads rows bottom-up;
/// every consumer of the frame (SHM ring, egui texture, screenshots) expects
/// top-down. Swapping row pairs touches half the bytes and needs no second
/// allocation.
pub fn flip_rows_in_place(buf: &mut [u8], stride: usize, height: usize) {
    if stride == 0 || height < 2 {
        return;
    }
    for y in 0..height / 2 {
        let top = y * stride;
        let bottom = (height - 1 - y) * stride;
        let (head, tail) = buf.split_at_mut(bottom);
        head[top..top + stride].swap_with_slice(&mut tail[..stride]);
    }
}

/// `JSValue` → JSON. DOM objects have no JSON form: they become `{"$type", "id"}`.
fn js_value_to_json(value: &JSValue) -> serde_json::Value {
    use serde_json::{json, Value};
    match value {
        JSValue::Undefined | JSValue::Null => Value::Null,
        JSValue::Boolean(b) => Value::Bool(*b),
        JSValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        JSValue::String(s) => Value::String(s.clone()),
        JSValue::Element(id) => json!({ "$type": "element", "id": id }),
        JSValue::ShadowRoot(id) => json!({ "$type": "shadow_root", "id": id }),
        JSValue::Frame(id) => json!({ "$type": "frame", "id": id }),
        JSValue::Window(id) => json!({ "$type": "window", "id": id }),
        JSValue::Array(items) => Value::Array(items.iter().map(js_value_to_json).collect()),
        JSValue::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), js_value_to_json(v)))
                .collect(),
        ),
    }
}

fn script_error(err: &JavaScriptEvaluationError) -> String {
    match err {
        JavaScriptEvaluationError::EvaluationFailure(Some(info)) => {
            format!("script error: {} (line {})", info.message, info.line_number)
        }
        other => format!("script error: {other:?}"),
    }
}

/// Servo cookie → IPC record. Expiry is Unix seconds; `None` = session cookie.
fn cookie_info_from_servo(cookie: &cookie::Cookie<'_>) -> CookieInfo {
    CookieInfo {
        name: cookie.name().to_string(),
        value: cookie.value().to_string(),
        domain: cookie.domain().map(str::to_string),
        path: cookie.path().map(str::to_string),
        secure: cookie.secure().unwrap_or(false),
        http_only: cookie.http_only().unwrap_or(false),
        same_site: cookie.same_site().map(|value| format!("{value:?}")),
        expires_unix: expiration_unix(cookie.expires()),
    }
}

/// `cookie::Expiration` → Unix seconds (`None` = session cookie).
fn expiration_unix(expiration: Option<cookie::Expiration>) -> Option<i64> {
    match expiration? {
        cookie::Expiration::Session => None,
        cookie::Expiration::DateTime(value) => Some(value.unix_timestamp()),
    }
}

/// IPC cookie record → Servo cookie. Invalid names/values are dropped, never panic.
fn cookie_from_info(info: CookieInfo) -> Option<cookie::Cookie<'static>> {
    if info.name.is_empty() || info.name.chars().any(|c| c.is_control()) {
        return None;
    }
    let mut builder = cookie::Cookie::build((info.name, info.value));
    if let Some(domain) = info.domain.filter(|d| !d.is_empty()) {
        builder = builder.domain(domain);
    }
    builder = builder.path(
        info.path
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/".into()),
    );
    if info.secure {
        builder = builder.secure(true);
    }
    if info.http_only {
        builder = builder.http_only(true);
    }
    if let Some(same_site) = info.same_site.as_deref() {
        let value = match same_site.to_ascii_lowercase().as_str() {
            "strict" => cookie::SameSite::Strict,
            "lax" => cookie::SameSite::Lax,
            "none" => cookie::SameSite::None,
            _ => return Some(builder.build()),
        };
        builder = builder.same_site(value);
    }
    if let Some(unix) = info.expires_unix {
        if let Ok(when) = cookie::time::OffsetDateTime::from_unix_timestamp(unix) {
            builder = builder.expires(when);
        }
    }
    Some(builder.build())
}

fn encode_png_base64(img: &servo::RgbaImage) -> Result<String, String> {
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(png.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_rows_is_a_true_vertical_mirror() {
        // 3 rows x 2 px, one distinct value per row.
        let mut buf: Vec<u8> = (0..3).flat_map(|row| [row as u8; 8]).collect();
        flip_rows_in_place(&mut buf, 8, 3);
        let rows: Vec<u8> = buf.chunks(8).map(|r| r[0]).collect();
        assert_eq!(rows, vec![2, 1, 0]);

        // An even height swaps every pair and is idempotent.
        let mut even: Vec<u8> = (0..4).flat_map(|row| [row as u8; 4]).collect();
        flip_rows_in_place(&mut even, 4, 4);
        assert_eq!(even.chunks(4).map(|r| r[0]).collect::<Vec<_>>(), vec![3, 2, 1, 0]);
        flip_rows_in_place(&mut even, 4, 4);
        assert_eq!(even.chunks(4).map(|r| r[0]).collect::<Vec<_>>(), vec![0, 1, 2, 3]);

        // Degenerate sizes are no-ops.
        let mut one = vec![7u8; 4];
        flip_rows_in_place(&mut one, 4, 1);
        assert_eq!(one, vec![7u8; 4]);
        let mut empty: Vec<u8> = Vec::new();
        flip_rows_in_place(&mut empty, 0, 0);
        assert!(empty.is_empty());
    }

    #[test]
    fn frame_interval_defaults_and_clamps() {
        assert_eq!(
            frame_interval_from_ms(None),
            Duration::from_millis(DEFAULT_FRAME_INTERVAL_MS)
        );
        assert_eq!(frame_interval_from_ms(Some(16)), Duration::from_millis(16));
        assert_eq!(
            frame_interval_from_ms(Some(0)),
            Duration::from_millis(MIN_FRAME_INTERVAL_MS)
        );
        assert_eq!(
            frame_interval_from_ms(Some(10_000)),
            Duration::from_millis(MAX_FRAME_INTERVAL_MS)
        );
    }

    #[test]
    fn cookies_roundtrip_through_ipc_records() {
        let expires = cookie::time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let original = cookie::Cookie::build(("sid", "abc"))
            .domain(".example.com")
            .path("/")
            .secure(true)
            .http_only(true)
            .same_site(cookie::SameSite::Lax)
            .expires(expires)
            .build();
        let info = cookie_info_from_servo(&original);
        assert_eq!(info.name, "sid");
        assert_eq!(info.value, "abc");
        // The cookie crate normalizes a leading dot away.
        assert_eq!(info.domain.as_deref(), Some("example.com"));
        assert_eq!(info.path.as_deref(), Some("/"));
        assert!(info.secure && info.http_only);
        assert_eq!(info.same_site.as_deref(), Some("Lax"));
        assert_eq!(info.expires_unix, Some(1_700_000_000));

        let back = cookie_from_info(info.clone()).unwrap();
        assert_eq!(back.name(), "sid");
        assert_eq!(back.value(), "abc");
        assert_eq!(back.domain(), Some("example.com"));
        assert_eq!(back.path(), Some("/"));
        assert_eq!(back.secure(), Some(true));
        assert_eq!(back.http_only(), Some(true));
        assert_eq!(back.same_site(), Some(cookie::SameSite::Lax));
        assert_eq!(back.expires(), Some(cookie::Expiration::DateTime(expires)));

        assert!(cookie_from_info(CookieInfo::default()).is_none());
        assert_eq!(expiration_unix(None), None);
        assert_eq!(expiration_unix(Some(cookie::Expiration::Session)), None);
    }

    #[test]
    fn js_values_convert_to_json() {
        let mut obj = HashMap::new();
        obj.insert("title".to_string(), JSValue::String("Example".into()));
        obj.insert(
            "links".to_string(),
            JSValue::Array(vec![
                JSValue::Number(1.0),
                JSValue::Null,
                JSValue::Boolean(true),
            ]),
        );
        obj.insert("el".to_string(), JSValue::Element("e1".into()));
        let v = js_value_to_json(&JSValue::Object(obj));
        assert_eq!(v["title"], "Example");
        assert_eq!(v["links"], serde_json::json!([1.0, null, true]));
        assert_eq!(v["el"]["$type"], "element");
        assert_eq!(
            js_value_to_json(&JSValue::Number(f64::NAN)),
            serde_json::Value::Null
        );
    }

    #[test]
    fn damage_diff_detects_changed_bounding_box() {
        let (w, h) = (16u32, 8u32);
        let mut prev = vec![0u8; (w * h * 4) as usize];
        let mut cur = prev.clone();
        // Paint a 3x2 block at (5, 3).
        for y in 3..5 {
            for x in 5..8 {
                let i = ((y * w + x) * 4) as usize;
                cur[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        assert_eq!(diff_rects(&prev, &cur, w, h), Some((5, 3, 3, 2)));

        // Identical frames produce no damage.
        assert_eq!(diff_rects(&prev, &prev.clone(), w, h), None);

        // Different-sized buffers are rejected rather than read out of bounds.
        assert_eq!(diff_rects(&prev, &cur[..10], w, h), None);

        let rect = extract_rect(&cur, w, 5, 3, 3, 2);
        assert_eq!(rect.len(), 3 * 2 * 4);
        assert_eq!(&rect[0..4], &[255, 0, 0, 255]);
        prev.fill(0);
        assert_eq!(diff_rects(&prev, &cur, w, h), Some((5, 3, 3, 2)));
    }

    #[test]
    fn damage_diff_merges_rows_into_one_rect() {
        let (w, h) = (4u32, 4u32);
        let prev = vec![0u8; (w * h * 4) as usize];
        let mut cur = prev.clone();
        // Pixel at (1,0) and pixel at (2,3): bounding box spans both.
        cur[1 * 4] = 9;
        cur[((3 * w + 2) * 4) as usize] = 9;
        assert_eq!(diff_rects(&prev, &cur, w, h), Some((1, 0, 2, 4)));
    }

    #[test]
    #[ignore = "perf sample; run with --ignored --nocapture"]
    fn damage_diff_cost_sample() {
        use std::time::Instant;
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (2560, 1440)] {
            let prev = vec![0x40u8; (w * h * 4) as usize];
            let mut cur = prev.clone();
            // Simulate a caret/text-line change: a 40 px tall band in the middle.
            let (rx, ry, rw, rh) = (w / 4, h / 2, w / 2, 40u32);
            for y in ry..(ry + rh).min(h) {
                for x in rx..(rx + rw).min(w) {
                    let i = ((y * w + x) * 4) as usize;
                    cur[i] = 0xE0;
                }
            }
            // Warm up.
            assert!(diff_rects(&prev, &cur, w, h).is_some());

            let n = 20u32;
            let t0 = Instant::now();
            for _ in 0..n {
                let d = diff_rects(&prev, &cur, w, h).unwrap();
                let _ = extract_rect(&cur, w, d.0, d.1, d.2, d.3);
            }
            let per = t0.elapsed() / n;
            let (_, _, dw, dh) = diff_rects(&prev, &cur, w, h).unwrap();
            let saved = 1.0 - (dw as f64 * dh as f64) / (w as f64 * h as f64);
            eprintln!(
                "damage {w}x{h}: diff+extract {per:?}/frame, rect={dw}x{dh} ({:.1}% of frame saved)",
                saved * 100.0
            );
            // Identical frame (no damage) is the cheapest path.
            let t0 = Instant::now();
            for _ in 0..n {
                assert!(diff_rects(&prev, &prev, w, h).is_none());
            }
            eprintln!(
                "damage {w}x{h}: no-change compare {:?}/frame",
                t0.elapsed() / n
            );
        }
    }
}

/// Unused import hush for EngineViewId in this module (kept for future mapping helpers).
#[allow(dead_code)]
fn _engine_view(tab: TabId) -> EngineViewId {
    EngineViewId(tab)
}
