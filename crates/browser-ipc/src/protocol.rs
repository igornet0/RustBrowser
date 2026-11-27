use browser_core::TabId;
use serde::{Deserialize, Serialize};
use url::Url;

/// Bump when breaking wire format. Mismatch → content process rejected.
///
/// v7: frames travel as binary messages (raw RGBA) and the browser acknowledges
/// them with [`BrowserToContent::FrameAck`] for single-frame-in-flight backpressure.
/// v8: adds [`ContentToBrowser::FrameRect`] — a binary sub-rect update (damage
/// tracking) so only changed pixels cross the wire during typing/scroll/caret.
pub const PROTOCOL_VERSION: u32 = 8;

/// Serializable cookie record used by the session API.
///
/// `expires_unix` is the cookie expiry as a Unix timestamp (seconds); `None` means a
/// session cookie. `same_site` is `"Strict"`, `"Lax"` or `"None"` when present.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookieInfo {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub version: u32,
    pub request_id: u64,
    /// Content session generation. Stale after Content restart.
    #[serde(default)]
    pub generation: u64,
    /// Optional ordering for frames / load events (per tab when applicable).
    #[serde(default)]
    pub sequence: u64,
    pub payload: T,
}

impl<T> Envelope<T> {
    pub fn new(request_id: u64, payload: T) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            generation: 0,
            sequence: 0,
            payload,
        }
    }

    pub fn with_generation(request_id: u64, generation: u64, payload: T) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            generation,
            sequence: 0,
            payload,
        }
    }

    pub fn with_sequence(request_id: u64, sequence: u64, payload: T) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            generation: 0,
            sequence,
            payload,
        }
    }

    pub fn full(request_id: u64, generation: u64, sequence: u64, payload: T) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            generation,
            sequence,
            payload,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BrowserToContent {
    Hello {
        protocol_version: u32,
    },
    CreateTab {
        tab_id: TabId,
        url: Option<Url>,
    },
    Navigate {
        tab_id: TabId,
        url: Url,
    },
    Reload {
        tab_id: TabId,
    },
    GoBack {
        tab_id: TabId,
    },
    GoForward {
        tab_id: TabId,
    },
    Stop {
        tab_id: TabId,
    },
    CloseTab {
        tab_id: TabId,
    },
    FocusTab {
        tab_id: TabId,
    },
    SuspendTab {
        tab_id: TabId,
    },
    ResumeTab {
        tab_id: TabId,
    },
    Resize {
        width: u32,
        height: u32,
        scale_factor: f64,
    },
    SetViewport {
        tab_id: TabId,
        width: u32,
        height: u32,
        scale_factor: f64,
    },
    /// Per-tab page zoom (1.0 = 100 %). Applied by Servo to layout and paint.
    SetPageZoom {
        tab_id: TabId,
        zoom: f32,
    },
    Input {
        tab_id: TabId,
        event: InputEventMsg,
    },
    /// Ask content to paint + send a frame for the focused tab.
    RequestFrame {
        tab_id: TabId,
        /// Force a full frame even when damage tracking would send a rect.
        /// Used to resync after the UI missed a damage rect. Additive with a
        /// serde default, so older peers treat it as `false`.
        #[serde(default)]
        full: bool,
    },
    /// Browser consumed (or dropped as stale) a frame. Content keeps at most one
    /// frame in flight per tab, so a slow UI naturally backpressures rendering.
    FrameAck {
        tab_id: TabId,
        sequence: u64,
    },
    /// Evaluate JavaScript in the tab's main frame. Answered by
    /// [`ContentToBrowser::ScriptResult`] with the same `request_id`.
    EvaluateScript {
        tab_id: TabId,
        script: String,
    },
    /// PNG screenshot of the viewport once the page has settled (fonts, images).
    /// Answered by [`ContentToBrowser::Screenshot`] with the same `request_id`.
    CaptureScreenshot {
        tab_id: TabId,
    },
    /// Requests the tab has made so far (automation network log).
    /// Answered by [`ContentToBrowser::NetworkLog`] with the same `request_id`.
    GetNetworkLog {
        tab_id: TabId,
    },
    /// Apply proxy routing policy (no secrets — host/port/scheme only).
    SetNetworkRoute {
        mode: NetworkRouteMsg,
    },
    /// Return cookies for `url` (including HttpOnly) from the public cookie jar.
    /// Answered by [`ContentToBrowser::Cookies`] with the same `request_id`.
    GetCookies {
        url: Url,
    },
    /// Import cookies for `url` into the public cookie jar.
    SetCookies {
        url: Url,
        cookies: Vec<CookieInfo>,
    },
    Heartbeat,
    Shutdown,
}

/// One resource request seen by the engine (no bodies — those come from the page hook).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkRequestMsg {
    pub url: String,
    pub method: String,
    /// Fetch destination: `document`, `script`, `image`, … `empty` = fetch()/XHR.
    pub destination: String,
    pub main_frame: bool,
    /// Blocked by the content process (private network in automation mode).
    #[serde(default)]
    pub blocked: bool,
}

/// Serializable proxy/route hint for Content (P1.2 boundary prep — not full Network Core).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum NetworkRouteMsg {
    Direct,
    Proxy {
        scheme: String,
        host: String,
        port: u16,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputEventMsg {
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseButton {
        x: f64,
        y: f64,
        button: u8,
        pressed: bool,
    },
    MouseWheel {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    Key {
        key: String,
        pressed: bool,
        modifiers: u8,
    },
    Text {
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ContentToBrowser {
    HelloAck {
        protocol_version: u32,
        pid: u32,
    },
    Ready,
    ProtocolMismatch {
        expected: u32,
        got: u32,
    },
    NavigationStarted {
        tab_id: TabId,
        url: Url,
    },
    NavigationFinished {
        tab_id: TabId,
        url: Url,
    },
    UrlChanged {
        tab_id: TabId,
        url: Url,
    },
    TitleChanged {
        tab_id: TabId,
        title: String,
    },
    LoadStatusChanged {
        tab_id: TabId,
        loading: bool,
    },
    LoadProgress {
        tab_id: TabId,
        progress: f32,
    },
    HistoryChanged {
        tab_id: TabId,
        can_go_back: bool,
        can_go_forward: bool,
    },
    Frame {
        tab_id: TabId,
        frame: FrameBuffer,
    },
    /// A sub-rect of a frame that changed since the previous one (damage
    /// tracking). `x`,`y` are the top-left of the rect within the full frame;
    /// `rgba` holds exactly `width * height * 4` bytes. The browser composites
    /// it over its existing texture for `tab_id`.
    FrameRect {
        tab_id: TabId,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        #[serde(with = "crate::bytes_b64")]
        rgba: Vec<u8>,
    },
    /// Notification that a frame (or damage rect) was published into the
    /// shared-memory ring (P1.2). Pixels are not in the socket message; the
    /// browser reads slot `counter % slots` from the segment it created and
    /// verifies the generation, geometry and length below before using them.
    ///
    /// Additive to v8: only sent when both sides enabled the ring, so a v8
    /// peer that never negotiates shared memory never sees this variant.
    FrameReady {
        tab_id: TabId,
        /// Ring publication counter returned by `FrameRing::publish`.
        counter: u64,
        /// `false` = full frame, `true` = damage rect at `(x, y)`.
        rect: bool,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        /// Payload length in bytes (`width * height * 4`).
        len: u32,
        /// Phase timings captured by the Content Process (P1.3). Additive:
        /// older peers deserialize the default (all zeroes).
        #[serde(default)]
        timings: crate::metrics::FrameTimings,
    },
    ConsoleMessage {
        tab_id: TabId,
        level: String,
        message: String,
    },
    TabCrashed {
        tab_id: TabId,
        reason: String,
    },
    /// Reply to [`BrowserToContent::EvaluateScript`] (same `request_id`).
    /// DOM nodes / windows come back as opaque id strings.
    ScriptResult {
        tab_id: TabId,
        result: Result<serde_json::Value, String>,
    },
    /// Reply to [`BrowserToContent::CaptureScreenshot`] (same `request_id`).
    Screenshot {
        tab_id: TabId,
        result: Result<String, String>,
    },
    /// Reply to [`BrowserToContent::GetNetworkLog`] (same `request_id`).
    NetworkLog {
        tab_id: TabId,
        requests: Vec<NetworkRequestMsg>,
    },
    /// Reply to [`BrowserToContent::GetCookies`] (same `request_id`).
    Cookies {
        cookies: Vec<CookieInfo>,
    },
    Error {
        tab_id: Option<TabId>,
        message: String,
    },
    HeartbeatAck,
    ShutdownAck,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    /// RGBA8 row-major pixels (may be empty for placeholder). Encoded as a
    /// base64 string on the JSON wire — ~4× smaller than a number array.
    #[serde(with = "crate::bytes_b64")]
    pub rgba: Vec<u8>,
}

impl FrameBuffer {
    pub fn placeholder(width: u32, height: u32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            rgba: Vec::new(),
        }
    }

    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// Tab id extracted from payload for sequence tracking (if any).
pub fn content_msg_tab(msg: &ContentToBrowser) -> Option<TabId> {
    match msg {
        ContentToBrowser::NavigationStarted { tab_id, .. }
        | ContentToBrowser::NavigationFinished { tab_id, .. }
        | ContentToBrowser::UrlChanged { tab_id, .. }
        | ContentToBrowser::TitleChanged { tab_id, .. }
        | ContentToBrowser::LoadStatusChanged { tab_id, .. }
        | ContentToBrowser::LoadProgress { tab_id, .. }
        | ContentToBrowser::HistoryChanged { tab_id, .. }
        | ContentToBrowser::Frame { tab_id, .. }
        | ContentToBrowser::FrameRect { tab_id, .. }
        | ContentToBrowser::FrameReady { tab_id, .. }
        | ContentToBrowser::ConsoleMessage { tab_id, .. }
        | ContentToBrowser::TabCrashed { tab_id, .. }
        | ContentToBrowser::ScriptResult { tab_id, .. }
        | ContentToBrowser::Screenshot { tab_id, .. }
        | ContentToBrowser::NetworkLog { tab_id, .. } => Some(*tab_id),
        ContentToBrowser::Error { tab_id, .. } => *tab_id,
        _ => None,
    }
}
