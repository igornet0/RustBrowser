//! Production page backend: Content Process via IPC (default) or legacy in-process Servo.
//!
//! Default desktop path constructs Servo in-process. Isolated mode
//! (`RUST_BROWSER_CONTENT=isolated`, or VPN/proxy) keeps Servo in a Content Process.

use browser_core::Route;
use browser_core::{BrowserError, BrowserResult, TabId};
use browser_engine::{
    BrowserEngine, EngineEvent, EngineViewId, ServoEngine, ServoEngineConfig, UiSurface,
};
use browser_ipc::RemoteContentSession;
use browser_ipc::{
    clamp_frame_size, pixels_for_slot, queue_rect_bounded, unix_now_us, ContentToBrowser,
    ContentWake, FrameBuffer, InputEventMsg, UiMetrics, MAX_IPC_FRAME_PIXELS,
    MAX_PENDING_RECTS,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use url::Url;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{
    ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent,
};
use winit::keyboard::ModifiersState;
use winit::raw_window_handle::{DisplayHandle, WindowHandle};

/// Cursor moves are coalesced to ~125 Hz; only the last position matters.
const MOUSE_COALESCE: Duration = Duration::from_millis(8);
/// Window resizes are throttled to ~30 Hz with a trailing send.
const VIEWPORT_DEBOUNCE: Duration = Duration::from_millis(33);

/// Build an egui image from Servo's premultiplied RGBA.
///
/// Servo's bytes map 1:1 onto `egui::Color32`, but `bytemuck::cast_vec` cannot
/// be used here: it requires `align_of::<u8>() == align_of::<Color32>()`, which
/// is never true (1 vs 4), so it panics with `AlignmentMismatch` regardless of
/// the pointer's actual alignment. We reinterpret the slice instead, which only
/// needs the runtime pointer to be aligned (true for any real `Vec` allocation)
/// and the byte length to be a multiple of 4.
/// Capture→presentation latency in microseconds, discarding implausible
/// samples (wall-clock jump or a bogus peer timestamp).
fn present_us(capture_unix_us: u64) -> Option<u64> {
    let us = unix_now_us().saturating_sub(capture_unix_us);
    (us < 60_000_000).then_some(us)
}

fn color_image_from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> egui::ColorImage {
    debug_assert_eq!(
        rgba.len(),
        (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4)
    );
    let pixels: Vec<egui::Color32> = match bytemuck::try_cast_slice::<u8, egui::Color32>(&rgba) {
        Ok(aligned) => aligned.to_vec(),
        Err(_) => rgba
            .chunks_exact(4)
            .map(|p| egui::Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3]))
            .collect(),
    };
    egui::ColorImage::new([width as usize, height as usize], pixels)
}

/// One isolated Servo Content Process owned by a profile/session.
struct IsolatedSession {
    remote: RemoteContentSession,
    content_dir: PathBuf,
    host_file: Option<PathBuf>,
    content_args: Vec<String>,
    needs_tab_restore: bool,
}

pub enum PageBackend {
    /// P1.1 production: UiSurface for egui GL + remote Servo in Content Process.
    Isolated {
        surface: UiSurface,
        sessions: HashMap<String, IsolatedSession>,
        active_session: String,
        socket_dir: PathBuf,
        exe: PathBuf,
        /// Tab → session key (profile id).
        view_sessions: HashMap<TabId, String>,
        frames: HashMap<TabId, FrameBuffer>,
        nav: HashMap<TabId, (bool, bool)>,
        focused: Option<TabId>,
        content_origin_x: f64,
        content_origin_y: f64,
        /// Full content viewport in window pixels (hit-testing / layout sync).
        requested_size: PhysicalSize<u32>,
        /// Servo/IPC framebuffer (may be capped under [`clamp_ipc_frame_size`]).
        page_size: PhysicalSize<u32>,
        /// Window/UI scale factor (egui pixels per point).
        scale: f64,
        /// Last requested page zoom; reused when a view is recreated.
        page_zoom: f32,
        /// Monotonic version per tab, bumped when a new frame arrives.
        frame_versions: HashMap<TabId, u64>,
        frame_counter: u64,
        /// Cached egui texture per tab (version, handle) — avoids allocating a
        /// new GPU texture every frame.
        textures: HashMap<TabId, (u64, egui::TextureHandle)>,
        /// Damage-tracked sub-rects awaiting texture upload, per tab (P1.1).
        pending_rects: HashMap<TabId, Vec<(u32, u32, u32, u32, Vec<u8>)>>,
        last_mouse: PhysicalPosition<f64>,
        modifiers: ModifiersState,
        events: Vec<EngineEvent>,
        /// Sessions whose process restarted and need their tabs recreated.
        restore_sessions: Vec<String>,
        /// Wakes winit when the content reader thread has a message.
        wake: Option<ContentWake>,
        /// Latest cursor position not yet sent to Content.
        pending_mouse: Option<(TabId, f64, f64)>,
        last_mouse_sent: Instant,
        /// Trailing edge of a resize burst.
        pending_viewport_at: Option<Instant>,
        last_viewport_sent: Instant,
        /// Number of RGBA→texture uploads (for frame metrics).
        frame_uploads: u64,
        /// Capture timestamp (Unix µs) of the frame waiting in `frames`, per tab.
        frame_capture_us: HashMap<TabId, u64>,
        /// P1.3 UI-side upload / presentation metrics.
        ui_metrics: UiMetrics,
    },
    /// Legacy/debug only (`RUST_BROWSER_CONTENT=inprocess`).
    Legacy(ServoEngine),
}

impl PageBackend {
    pub fn start_isolated(
        display_handle: DisplayHandle<'_>,
        window_handle: WindowHandle<'_>,
        window_size: PhysicalSize<u32>,
        content_dir: PathBuf,
        socket_dir: PathBuf,
        exe: PathBuf,
        host_file: Option<PathBuf>,
        extra_args: Vec<String>,
        wake: Option<ContentWake>,
        session_key: String,
    ) -> BrowserResult<Self> {
        let surface = UiSurface::new(display_handle, window_handle, window_size)?;
        let remote = RemoteContentSession::start_with_options_and_waker(
            content_dir.clone(),
            socket_dir.clone(),
            exe.clone(),
            host_file.clone(),
            extra_args.clone(),
            wake.clone(),
        )?;
        info!(
            pid = ?remote.content_pid(),
            session = %session_key,
            "P1.1 isolated content process attached — Browser owns no Servo"
        );
        let toolbar = (f64::from(crate::theme::size::CHROME_H)).max(1.0);
        let requested = PhysicalSize::new(
            window_size.width.max(1),
            window_size.height.saturating_sub(toolbar as u32).max(1),
        );
        let (cw, ch) = {
            let max_pixels = remote
                .frame_slot_capacity()
                .map(pixels_for_slot)
                .unwrap_or(MAX_IPC_FRAME_PIXELS);
            clamp_frame_size(requested.width, requested.height, max_pixels)
        };
        let mut sessions = HashMap::new();
        sessions.insert(
            session_key.clone(),
            IsolatedSession {
                remote,
                content_dir,
                host_file,
                content_args: extra_args,
                needs_tab_restore: false,
            },
        );
        Ok(Self::Isolated {
            surface,
            sessions,
            active_session: session_key,
            socket_dir,
            exe,
            view_sessions: HashMap::new(),
            frames: HashMap::new(),
            nav: HashMap::new(),
            focused: None,
            content_origin_x: 0.0,
            content_origin_y: toolbar,
            requested_size: requested,
            page_size: PhysicalSize::new(cw, ch),
            scale: 1.0,
            page_zoom: 1.0,
            frame_versions: HashMap::new(),
            frame_counter: 0,
            textures: HashMap::new(),
            pending_rects: HashMap::new(),
            last_mouse: PhysicalPosition::new(0.0, 0.0),
            modifiers: ModifiersState::default(),
            events: Vec::new(),
            restore_sessions: Vec::new(),
            wake,
            pending_mouse: None,
            last_mouse_sent: Instant::now(),
            pending_viewport_at: None,
            last_viewport_sent: Instant::now(),
            frame_uploads: 0,
            frame_capture_us: HashMap::new(),
            ui_metrics: UiMetrics::default(),
        })
    }

    pub fn start_legacy(config: ServoEngineConfig<'_>) -> BrowserResult<Self> {
        warn!(
            "WARNING: RUST_BROWSER_CONTENT=inprocess is legacy/debug mode. It disables P1 process isolation."
        );
        Ok(Self::Legacy(ServoEngine::new(config)?))
    }

    pub fn is_isolated(&self) -> bool {
        matches!(self, Self::Isolated { .. })
    }

    pub fn has_view(&self, id: EngineViewId) -> bool {
        match self {
            Self::Isolated { view_sessions, .. } => view_sessions.contains_key(&id.0),
            Self::Legacy(_) => false,
        }
    }

    pub fn active_session_key(&self) -> Option<&str> {
        match self {
            Self::Isolated { active_session, .. } => Some(active_session),
            Self::Legacy(_) => None,
        }
    }

    pub fn set_active_session(&mut self, key: &str) -> bool {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                ..
            } if sessions.contains_key(key) => {
                *active_session = key.to_string();
                true
            }
            _ => false,
        }
    }

    /// Ensure a profile/session has a live Content Process with the given
    /// storage dir, host file and launch args. No-op when already correct.
    pub fn ensure_session(
        &mut self,
        key: &str,
        content_dir: PathBuf,
        host_file: Option<PathBuf>,
        extra_args: Vec<String>,
    ) -> BrowserResult<()> {
        match self {
            Self::Isolated { sessions, .. } => {
                if let Some(existing) = sessions.get(key) {
                    if existing.content_dir == content_dir
                        && existing.host_file == host_file
                        && existing.content_args == extra_args
                    {
                        return Ok(());
                    }
                }
                // Route/storage changed: restart the process AND drop ownership
                // of its old views so the caller recreates them in the new one.
                // Keeping stale `view_sessions` entries produced blank tabs.
                self.restart_session(key, content_dir, host_file, extra_args)
            }
            Self::Legacy(_) => Err(BrowserError::engine(
                "profile sessions require the isolated Content Process",
            )),
        }
    }

    /// Restart one profile/session process and drop its cached views.
    pub fn restart_session(
        &mut self,
        key: &str,
        content_dir: PathBuf,
        host_file: Option<PathBuf>,
        extra_args: Vec<String>,
    ) -> BrowserResult<()> {
        match self {
            Self::Isolated {
                sessions,
                socket_dir,
                exe,
                view_sessions,
                frames,
                nav,
                focused,
                frame_versions,
                textures,
                restore_sessions,
                wake,
                pending_rects,
                ..
            } => {
                if let Some(mut old) = sessions.remove(key) {
                    old.remote.shutdown();
                }
                std::fs::create_dir_all(&content_dir).ok();
                let remote = RemoteContentSession::start_with_options_and_waker(
                    content_dir.clone(),
                    socket_dir.clone(),
                    exe.clone(),
                    host_file.clone(),
                    extra_args.clone(),
                    wake.clone(),
                )?;
                sessions.insert(
                    key.to_string(),
                    IsolatedSession {
                        remote,
                        content_dir,
                        host_file,
                        content_args: extra_args,
                        needs_tab_restore: false,
                    },
                );
                view_sessions.retain(|_, owner| owner != key);
                restore_sessions.retain(|k| k != key);
                let ids: Vec<TabId> = frames
                    .keys()
                    .copied()
                    .filter(|id| !view_sessions.contains_key(id))
                    .collect();
                for id in ids {
                    frames.remove(&id);
                    nav.remove(&id);
                    frame_versions.remove(&id);
                    textures.remove(&id);
                    pending_rects.remove(&id);
                    if *focused == Some(id) {
                        *focused = None;
                    }
                }
                Ok(())
            }
            Self::Legacy(_) => Err(BrowserError::engine(
                "runtime profile switching requires the isolated Content Process",
            )),
        }
    }

    /// Drop view ownership after a Content Process respawn; caller recreates tabs.
    pub fn forget_session_views(&mut self, key: &str) {
        if let Self::Isolated {
            view_sessions,
            frames,
            nav,
            frame_versions,
            textures,
            pending_rects,
            focused,
            ..
        } = self
        {
            let ids: Vec<TabId> = view_sessions
                .iter()
                .filter(|(_, owner)| owner.as_str() == key)
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                view_sessions.remove(&id);
                frames.remove(&id);
                nav.remove(&id);
                frame_versions.remove(&id);
                textures.remove(&id);
                pending_rects.remove(&id);
                if *focused == Some(id) {
                    *focused = None;
                }
            }
        }
    }

    pub fn remove_session(&mut self, key: &str) {
        if let Self::Isolated {
            sessions,
            view_sessions,
            frames,
            nav,
            frame_versions,
            textures,
            pending_rects,
            focused,
            ..
        } = self
        {
            if let Some(mut old) = sessions.remove(key) {
                old.remote.shutdown();
            }
            let ids: Vec<TabId> = view_sessions
                .iter()
                .filter(|(_, owner)| owner.as_str() == key)
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                view_sessions.remove(&id);
                frames.remove(&id);
                nav.remove(&id);
                frame_versions.remove(&id);
                textures.remove(&id);
                pending_rects.remove(&id);
                if *focused == Some(id) {
                    *focused = None;
                }
            }
        }
    }

    /// Restart the active session with new launch arguments (VPN proxy).
    pub fn restart_isolated(&mut self, extra_args: Vec<String>) -> BrowserResult<()> {
        let key = self
            .active_session_key()
            .map(str::to_string)
            .ok_or_else(|| {
                BrowserError::engine("VPN route changes require the isolated Content Process")
            })?;
        self.restart_isolated_with_for(&key, extra_args)
    }

    /// Restart a specific session with new launch arguments, keeping its dir.
    pub fn restart_isolated_with_for(
        &mut self,
        key: &str,
        extra_args: Vec<String>,
    ) -> BrowserResult<()> {
        let (dir, host) = match self {
            Self::Isolated { sessions, .. } => sessions
                .get(key)
                .map(|s| (s.content_dir.clone(), s.host_file.clone()))
                .ok_or_else(|| BrowserError::engine(format!("unknown session {key}")))?,
            Self::Legacy(_) => {
                return Err(BrowserError::engine(
                    "VPN route changes require the isolated Content Process",
                ))
            }
        };
        self.restart_session(key, dir, host, extra_args)
    }

    /// Restart active session with a different profile storage directory.
    pub fn restart_isolated_with(
        &mut self,
        new_content_dir: PathBuf,
        new_host_file: Option<PathBuf>,
        extra_args: Vec<String>,
    ) -> BrowserResult<()> {
        let key = self
            .active_session_key()
            .map(str::to_string)
            .ok_or_else(|| {
                BrowserError::engine(
                    "runtime profile switching requires the isolated Content Process",
                )
            })?;
        self.restart_session(&key, new_content_dir, new_host_file, extra_args)
    }

    pub fn glow_context(&self) -> Arc<glow::Context> {
        match self {
            Self::Isolated { surface, .. } => surface.glow_context(),
            Self::Legacy(engine) => engine.glow_context(),
        }
    }

    pub fn content_pid(&self) -> Option<u32> {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                ..
            } => sessions
                .get(active_session)
                .and_then(|s| s.remote.content_pid()),
            Self::Legacy(_) => None,
        }
    }

    pub fn set_content_rect(&mut self, x: f64, y: f64) {
        match self {
            Self::Isolated {
                content_origin_x,
                content_origin_y,
                ..
            } => {
                *content_origin_x = x.max(0.0);
                *content_origin_y = y.max(0.0);
            }
            Self::Legacy(engine) => engine.set_content_rect(x, y),
        }
    }

    pub fn set_redraw_callback(&self, cb: impl Fn() + Send + 'static) {
        match self {
            Self::Legacy(engine) => engine.set_redraw_callback(cb),
            Self::Isolated { .. } => {
                // Frames arrive via IPC poll; Browser requests redraw itself.
                drop(cb);
            }
        }
    }

    pub fn clear_redraw_callback(&self) {
        if let Self::Legacy(engine) = self {
            engine.clear_redraw_callback();
        }
    }

    pub fn take_restore_sessions(&mut self) -> Vec<String> {
        match self {
            Self::Isolated {
                restore_sessions, ..
            } => std::mem::take(restore_sessions),
            Self::Legacy(_) => Vec::new(),
        }
    }

    pub fn take_needs_restore(&mut self) -> bool {
        !self.take_restore_sessions().is_empty()
    }

    pub fn scale_factor(&self) -> f64 {
        match self {
            Self::Isolated { scale, .. } => *scale,
            Self::Legacy(engine) => engine.scale_factor(),
        }
    }

    pub fn last_mouse(&self) -> PhysicalPosition<f64> {
        match self {
            Self::Isolated { last_mouse, .. } => *last_mouse,
            Self::Legacy(engine) => engine.last_mouse(),
        }
    }

    pub fn set_last_mouse(&mut self, position: PhysicalPosition<f64>) {
        match self {
            Self::Isolated { last_mouse, .. } => *last_mouse = position,
            Self::Legacy(engine) => engine.set_last_mouse(position),
        }
    }

    /// Apply zoom to every view (used as a fallback; the UI prefers
    /// [`Self::set_view_zoom`] so each tab keeps its own level).
    pub fn set_page_zoom(&mut self, zoom: f32) {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                focused,
                page_zoom,
                ..
            } => {
                let zoom = zoom.clamp(0.1, 10.0);
                *page_zoom = zoom;
                if let (Some(tab), Some(session)) = (*focused, sessions.get_mut(active_session)) {
                    let _ = session.remote.set_page_zoom(tab, zoom);
                }
            }
            Self::Legacy(engine) => engine.set_page_zoom(zoom),
        }
    }

    /// Apply zoom to one tab's view.
    pub fn set_view_zoom(&mut self, id: EngineViewId, zoom: f32) {
        let zoom = if zoom.is_finite() {
            zoom.clamp(0.1, 10.0)
        } else {
            1.0
        };
        match self {
            Self::Isolated {
                sessions,
                active_session,
                view_sessions,
                page_zoom,
                ..
            } => {
                *page_zoom = zoom;
                let key = view_sessions
                    .get(&id.0)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                if let Some(session) = sessions.get_mut(&key) {
                    if let Err(err) = session.remote.set_page_zoom(id.0, zoom) {
                        warn!(?err, "set page zoom");
                    }
                }
            }
            Self::Legacy(engine) => {
                engine.set_view_page_zoom(id, zoom);
            }
        }
    }

    pub fn resize_window(&mut self, size: PhysicalSize<u32>) {
        match self {
            Self::Isolated { surface, .. } => surface.resize_window(size),
            Self::Legacy(engine) => engine.resize_window(size),
        }
    }

    /// Push the current viewport to Content. The framebuffer may be smaller
    /// than the on-screen content area; the hidpi factor is derived from the
    /// ratio so Servo lays the page out at the *correct CSS viewport size*
    /// (physical / window-scale) instead of the capped pixel size.
    fn sync_isolated_viewport(&mut self) {
        let Self::Isolated {
            sessions,
            requested_size,
            page_size,
            scale,
            ..
        } = self
        else {
            return;
        };
        let req_w = requested_size.width.max(1);
        let req_h = requested_size.height.max(1);
        // P1.3: the framebuffer budget follows the shared-memory slot size when
        // the ring is attached (opt-in larger than 3 MP), otherwise the
        // binary-safe default.
        let max_pixels = sessions
            .values()
            .filter_map(|s| s.remote.frame_slot_capacity())
            .map(pixels_for_slot)
            .max()
            .unwrap_or(MAX_IPC_FRAME_PIXELS);
        let (w, h) = clamp_frame_size(req_w, req_h, max_pixels);
        *page_size = PhysicalSize::new(w, h);
        let window_scale = if scale.is_finite() && *scale > 0.0 {
            *scale
        } else {
            1.0
        };
        // hidpi = window_scale × (framebuffer / requested) keeps
        // CSS viewport = requested / window_scale.
        let hidpi = (window_scale * (w as f64 / req_w as f64)).clamp(0.1, 8.0);
        for session in sessions.values_mut() {
            let _ = session.remote.resize(w, h, hidpi);
        }
    }

    pub fn set_scale_factor(&mut self, scale: f64) {
        match self {
            Self::Isolated { scale: s, .. } => {
                *s = if scale.is_finite() && scale > 0.0 {
                    scale
                } else {
                    1.0
                };
                self.sync_isolated_viewport();
            }
            Self::Legacy(engine) => engine.set_scale_factor(scale),
        }
    }

    pub fn prepare_parent_for_rendering(&self) {
        match self {
            Self::Isolated { surface, .. } => surface.prepare_for_rendering(),
            Self::Legacy(engine) => engine.prepare_parent_for_rendering(),
        }
    }

    pub fn present(&mut self) -> BrowserResult<()> {
        match self {
            Self::Isolated { surface, .. } => {
                surface.present();
                Ok(())
            }
            Self::Legacy(engine) => engine.present(),
        }
    }

    pub fn frame_for(&self, tab: TabId) -> Option<&FrameBuffer> {
        match self {
            Self::Isolated { frames, .. } => frames.get(&tab),
            Self::Legacy(_) => None,
        }
    }

    /// P1.3 UI-side metrics: texture upload time, capture→upload latency, and
    /// full frames superseded before they were painted.
    pub fn ui_metrics(&self) -> browser_ipc::UiMetricsSnapshot {
        match self {
            Self::Isolated { ui_metrics, .. } => ui_metrics.snapshot(),
            Self::Legacy(_) => browser_ipc::UiMetricsSnapshot::default(),
        }
    }

    pub fn page_size(&self) -> PhysicalSize<u32> {
        match self {
            // Layout sync compares against the full viewport, not the capped framebuffer.
            Self::Isolated { requested_size, .. } => *requested_size,
            Self::Legacy(engine) => engine.page_size(),
        }
    }

    /// Draw page pixels into an egui rect (isolated path). Legacy uses GL blit instead.
    pub fn paint_page_egui(&mut self, ui: &mut egui::Ui, rect: egui::Rect, tab: TabId) {
        let Self::Isolated {
            frames,
            frame_versions,
            textures,
            pending_rects,
            frame_uploads,
            frame_capture_us,
            ui_metrics,
            sessions,
            view_sessions,
            ..
        } = self
        else {
            return;
        };
        // Do not request_frame every egui paint — Content pushes dirty frames on its own.
        // Spamming RequestFrame on Retina stalls Content on encode and freezes loads.
        //
        // P1.4: ACK only after the pixels are actually in the texture. Until
        // then Content keeps the single in-flight slot, so a slow UI cannot
        // accumulate stale frames or damage rects.
        let mut applied = false;
        let version = frame_versions.get(&tab).copied().unwrap_or(0);
        // Capture timestamp of the frame that produced this version (Unix µs).
        let capture_us = frame_capture_us.get(&tab).copied();
        let cached_is_current = textures
            .get(&tab)
            .map(|(v, _)| *v == version)
            .unwrap_or(false);
        if !cached_is_current {
            if let Some(frame) = frames.get_mut(&tab) {
                let expected = (frame.width as usize)
                    .saturating_mul(frame.height as usize)
                    .saturating_mul(4);
                if frame.rgba.len() == expected {
                    // Take ownership of the pixel buffer: Servo already produced
                    // premultiplied RGBA, so the bytes map 1:1 onto `Color32`.
                    // Reinterpreting avoids a per-pixel multiply over the frame.
                    let rgba = std::mem::take(&mut frame.rgba);
                    let color = color_image_from_rgba(frame.width, frame.height, rgba);
                    let upload_started = Instant::now();
                    match textures.entry(tab) {
                        std::collections::hash_map::Entry::Occupied(mut entry) => {
                            let (cached_version, tex) = entry.get_mut();
                            tex.set(color, egui::TextureOptions::LINEAR);
                            *cached_version = version;
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            let tex = ui.ctx().load_texture(
                                format!("content-frame-{tab}"),
                                color,
                                egui::TextureOptions::LINEAR,
                            );
                            entry.insert((version, tex));
                        }
                    }
                    *frame_uploads = frame_uploads.wrapping_add(1);
                    ui_metrics.note_upload(
                        upload_started.elapsed().as_micros() as u64,
                        capture_us.and_then(present_us),
                    );
                    applied = true;
                }
            }
        }
        // Apply damage-tracked sub-rects (P1.1) over the current texture. Each is
        // a delta on top of the last full frame, so they only make sense once the
        // base texture is current.
        if let Some(rects) = pending_rects.get_mut(&tab) {
            let apply = !rects.is_empty() && textures.get(&tab).is_some_and(|(v, _)| *v == version);
            if apply {
                if let Some((_, tex)) = textures.get_mut(&tab) {
                    for (x, y, w, h, rgba) in rects.drain(..) {
                        let img = color_image_from_rgba(w, h, rgba);
                        let upload_started = Instant::now();
                        tex.set_partial(
                            [x as usize, y as usize],
                            img,
                            egui::TextureOptions::LINEAR,
                        );
                        *frame_uploads = frame_uploads.wrapping_add(1);
                        ui_metrics.note_partial_upload(
                            upload_started.elapsed().as_micros() as u64,
                            capture_us.and_then(present_us),
                        );
                    }
                    applied = true;
                }
            }
        }
        if applied {
            if let Some(key) = view_sessions.get(&tab) {
                if let Some(session) = sessions.get_mut(key) {
                    if let Err(err) = session.remote.ack_presented(tab) {
                        debug!(?err, tab = %tab, "presentation ack failed");
                    }
                }
            }
        }
        if *frame_uploads % 60 == 0 && *frame_uploads > 0 {
            debug!(
                uploads = *frame_uploads,
                tab = %tab,
                metrics = %ui_metrics.snapshot(),
                "frame texture upload"
            );
        }
        if let Some((_, tex)) = textures.get(&tab) {
            ui.put(rect, egui::Image::new(tex).fit_to_exact_size(rect.size()));
            return;
        }
        ui.painter()
            .rect_filled(rect, 0.0, egui::Color32::from_rgb(18, 20, 28));
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Loading…",
            egui::FontId::proportional(16.0),
            egui::Color32::from_rgb(160, 165, 180),
        );
    }

    pub fn crash_loop_locked(&self) -> bool {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                ..
            } => sessions
                .get(active_session)
                .map(|s| s.remote.crash_loop_locked)
                .unwrap_or(false),
            Self::Legacy(_) => false,
        }
    }

    pub fn retry_crash_loop(&mut self) -> BrowserResult<()> {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                restore_sessions,
                ..
            } => {
                if let Some(session) = sessions.get_mut(active_session) {
                    session.remote.retry_after_crash_loop()?;
                    session.needs_tab_restore = true;
                    if !restore_sessions.iter().any(|k| k == active_session) {
                        restore_sessions.push(active_session.clone());
                    }
                }
                Ok(())
            }
            Self::Legacy(_) => Ok(()),
        }
    }

    // —— BrowserEngine-shaped API ——

    pub fn create_view(&mut self, id: EngineViewId, url: Option<Url>) -> BrowserResult<()> {
        let key = match self {
            Self::Isolated { active_session, .. } => active_session.clone(),
            Self::Legacy(engine) => return engine.create_view(id, url),
        };
        self.create_view_in(&key, id, url)
    }

    /// Create a tab view inside a specific profile/session Content Process.
    pub fn create_view_in(
        &mut self,
        session_key: &str,
        id: EngineViewId,
        url: Option<Url>,
    ) -> BrowserResult<()> {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                view_sessions,
                focused,
                ..
            } => {
                let session = sessions.get_mut(session_key).ok_or_else(|| {
                    BrowserError::engine(format!("unknown session {session_key}"))
                })?;
                session.remote.create_tab(id.0, url)?;
                view_sessions.insert(id.0, session_key.to_string());
                if active_session == session_key {
                    *focused = Some(id.0);
                    session.remote.focus_tab(id.0)?;
                }
                Ok(())
            }
            Self::Legacy(engine) => engine.create_view(id, url),
        }
    }

    pub fn destroy_view(&mut self, id: EngineViewId) -> BrowserResult<()> {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                view_sessions,
                frames,
                nav,
                focused,
                frame_versions,
                textures,
                pending_rects,
                ..
            } => {
                let key = view_sessions
                    .remove(&id.0)
                    .unwrap_or_else(|| active_session.clone());
                frames.remove(&id.0);
                nav.remove(&id.0);
                frame_versions.remove(&id.0);
                textures.remove(&id.0);
                pending_rects.remove(&id.0);
                if *focused == Some(id.0) {
                    *focused = None;
                }
                if let Some(session) = sessions.get_mut(&key) {
                    // Release any un-presented frame before the tab goes away.
                    session.remote.discard_presented(id.0);
                    session.remote.close_tab(id.0)
                } else {
                    Ok(())
                }
            }
            Self::Legacy(engine) => engine.destroy_view(id),
        }
    }

    pub fn recreate_view(&mut self, id: EngineViewId, url: Option<Url>) -> BrowserResult<()> {
        self.destroy_view(id)?;
        self.create_view(id, url)
    }

    pub fn focus_view(&mut self, id: EngineViewId) -> BrowserResult<()> {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                view_sessions,
                focused,
                ..
            } => {
                let key = view_sessions
                    .get(&id.0)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                *active_session = key.clone();
                *focused = Some(id.0);
                if let Some(session) = sessions.get_mut(&key) {
                    session.remote.focus_tab(id.0)?;
                }
                Ok(())
            }
            Self::Legacy(engine) => engine.focus_view(id),
        }
    }

    fn view_remote_mut(&mut self, id: EngineViewId) -> Option<&mut RemoteContentSession> {
        match self {
            Self::Isolated {
                sessions,
                active_session,
                view_sessions,
                ..
            } => {
                let key = view_sessions
                    .get(&id.0)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                sessions.get_mut(&key).map(|s| &mut s.remote)
            }
            Self::Legacy(_) => None,
        }
    }

    pub fn navigate(&mut self, id: EngineViewId, url: Url) -> BrowserResult<()> {
        if let Self::Legacy(engine) = self {
            return engine.navigate(id, url);
        }
        self.view_remote_mut(id)
            .ok_or_else(|| BrowserError::engine("no session for view"))?
            .navigate(id.0, url)
    }

    pub fn reload(&mut self, id: EngineViewId) -> BrowserResult<()> {
        if let Self::Legacy(engine) = self {
            return engine.reload(id);
        }
        self.view_remote_mut(id)
            .ok_or_else(|| BrowserError::engine("no session for view"))?
            .reload(id.0)
    }

    pub fn go_back(&mut self, id: EngineViewId) -> BrowserResult<()> {
        if let Self::Legacy(engine) = self {
            return engine.go_back(id);
        }
        self.view_remote_mut(id)
            .ok_or_else(|| BrowserError::engine("no session for view"))?
            .go_back(id.0)
    }

    pub fn go_forward(&mut self, id: EngineViewId) -> BrowserResult<()> {
        if let Self::Legacy(engine) = self {
            return engine.go_forward(id);
        }
        self.view_remote_mut(id)
            .ok_or_else(|| BrowserError::engine("no session for view"))?
            .go_forward(id.0)
    }

    pub fn can_go_back(&self, id: EngineViewId) -> bool {
        match self {
            Self::Isolated { nav, .. } => nav.get(&id.0).map(|(b, _)| *b).unwrap_or(false),
            Self::Legacy(engine) => engine.can_go_back(id),
        }
    }

    pub fn can_go_forward(&self, id: EngineViewId) -> bool {
        match self {
            Self::Isolated { nav, .. } => nav.get(&id.0).map(|(_, f)| *f).unwrap_or(false),
            Self::Legacy(engine) => engine.can_go_forward(id),
        }
    }

    /// Evaluate JavaScript in `id`. Isolated mode returns an IPC request id;
    /// in-process mode completes through [`Self::take_script_result`].
    pub fn evaluate_script(
        &mut self,
        id: EngineViewId,
        script: String,
    ) -> BrowserResult<Option<u64>> {
        match self {
            Self::Isolated {
                sessions,
                view_sessions,
                active_session,
                ..
            } => {
                let key = view_sessions
                    .get(&id.0)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                let session = sessions.get_mut(&key).ok_or_else(|| {
                    BrowserError::engine(format!("no content session for tab {}", id.0))
                })?;
                Ok(Some(session.remote.evaluate_script(id.0, script)?))
            }
            Self::Legacy(engine) => {
                engine.evaluate_javascript(id, script)?;
                Ok(None)
            }
        }
    }

    /// Collect a finished script evaluation started by [`Self::evaluate_script`].
    pub fn take_script_result(
        &mut self,
        request_id: Option<u64>,
        tab: EngineViewId,
    ) -> Option<Result<serde_json::Value, String>> {
        match self {
            Self::Isolated {
                sessions,
                view_sessions,
                active_session,
                ..
            } => {
                let rid = request_id?;
                let key = view_sessions
                    .get(&tab.0)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                let session = sessions.get_mut(&key)?;
                match session.remote.take_reply(rid)? {
                    ContentToBrowser::ScriptResult { result, .. } => Some(result),
                    other => Some(Err(format!("unexpected script reply: {other:?}"))),
                }
            }
            Self::Legacy(engine) => engine.take_script_result(),
        }
    }

    /// Cookie header for `url`. Isolated mode returns a request id to poll.
    pub fn request_cookie_header(
        &mut self,
        tab: EngineViewId,
        url: Url,
    ) -> BrowserResult<Option<(u64, String)>> {
        match self {
            Self::Isolated {
                sessions,
                view_sessions,
                active_session,
                ..
            } => {
                let key = view_sessions
                    .get(&tab.0)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                let session = sessions.get_mut(&key).ok_or_else(|| {
                    BrowserError::engine(format!("no content session for tab {}", tab.0))
                })?;
                Ok(Some((session.remote.get_cookies(url)?, String::new())))
            }
            Self::Legacy(engine) => Ok(Some((0, engine.cookie_header_for_url(&url)))),
        }
    }

    /// Finish a cookie request started by [`Self::request_cookie_header`].
    pub fn take_cookie_header(&mut self, request_id: u64) -> Option<String> {
        match self {
            Self::Isolated { sessions, .. } => {
                for session in sessions.values_mut() {
                    if let Some(reply) = session.remote.take_reply(request_id) {
                        return match reply {
                            ContentToBrowser::Cookies { cookies } => Some(
                                cookies
                                    .into_iter()
                                    .map(|cookie| format!("{}={}", cookie.name, cookie.value))
                                    .collect::<Vec<_>>()
                                    .join("; "),
                            ),
                            _ => Some(String::new()),
                        };
                    }
                }
                None
            }
            Self::Legacy(_) => None,
        }
    }

    pub fn apply_route(&mut self, route: &Route) -> BrowserResult<()> {
        match self {
            Self::Isolated { .. } => {
                // Networking runs inside Content Process Servo. Proxy prefs need an IPC
                // extension; Direct is the default. Do not silently treat Vpn as Direct.
                match route {
                    Route::Direct => Ok(()),
                    Route::Proxy(_) => Ok(()),
                    Route::Vpn(_) | Route::Unavailable { .. } | Route::Block { .. } => Err(
                        BrowserError::engine("route not available for content process".to_string()),
                    ),
                }
            }
            Self::Legacy(engine) => engine.apply_route(route),
        }
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) -> BrowserResult<()> {
        match self {
            Self::Isolated { requested_size, .. } => *requested_size = size,
            Self::Legacy(engine) => return engine.resize(size),
        }
        // The UI surface resizes immediately (see `resize_window`); the Servo
        // viewport is throttled so a drag doesn't restart layout on every pixel.
        self.schedule_viewport_sync();
        Ok(())
    }

    /// Send the viewport now, or arm a trailing send ~30 Hz during a drag.
    fn schedule_viewport_sync(&mut self) {
        let now = Instant::now();
        let (last_sent, pending) = match self {
            Self::Isolated {
                last_viewport_sent,
                pending_viewport_at,
                ..
            } => (*last_viewport_sent, *pending_viewport_at),
            Self::Legacy(_) => return,
        };
        if pending.is_none() && now.duration_since(last_sent) >= VIEWPORT_DEBOUNCE {
            self.sync_isolated_viewport();
            if let Self::Isolated {
                last_viewport_sent,
                pending_viewport_at,
                ..
            } = self
            {
                *last_viewport_sent = now;
                *pending_viewport_at = None;
            }
        } else if let Self::Isolated {
            pending_viewport_at,
            ..
        } = self
        {
            *pending_viewport_at = Some(last_sent + VIEWPORT_DEBOUNCE);
        }
    }

    /// Time until the active Content sessions need a heartbeat or restart.
    /// `None` means no timer is pending (the UI can wait indefinitely).
    pub fn next_content_deadline(&self) -> Option<Duration> {
        let Self::Isolated { sessions, .. } = self else {
            return None;
        };
        sessions
            .values()
            .filter_map(|s| s.remote.next_heartbeat_in())
            .min()
    }

    /// Earliest deadline for coalesced input (mouse) or a trailing resize.
    /// The UI loop sleeps until this instead of polling every frame.
    pub fn next_input_deadline(&self) -> Option<Duration> {
        let Self::Isolated {
            pending_mouse,
            last_mouse_sent,
            pending_viewport_at,
            ..
        } = self
        else {
            return None;
        };
        let now = Instant::now();
        let mouse = pending_mouse
            .is_some()
            .then(|| MOUSE_COALESCE.saturating_sub(now.duration_since(*last_mouse_sent)));
        let viewport = pending_viewport_at.map(|at| at.saturating_duration_since(now));
        match (mouse, viewport) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Flush a coalesced mouse position / throttled viewport once its deadline
    /// passes. Called from the UI tick; cheap when nothing is pending.
    pub fn flush_pending_input(&mut self) {
        let now = Instant::now();
        let flush_viewport = match self {
            Self::Isolated {
                pending_viewport_at,
                ..
            } => pending_viewport_at.is_some_and(|at| now >= at),
            Self::Legacy(_) => false,
        };
        if flush_viewport {
            self.sync_isolated_viewport();
            if let Self::Isolated {
                last_viewport_sent,
                pending_viewport_at,
                ..
            } = self
            {
                *last_viewport_sent = now;
                *pending_viewport_at = None;
            }
        }
        let send_mouse = match self {
            Self::Isolated {
                pending_mouse,
                last_mouse_sent,
                ..
            } => pending_mouse.is_some() && now.duration_since(*last_mouse_sent) >= MOUSE_COALESCE,
            Self::Legacy(_) => false,
        };
        if send_mouse {
            let Self::Isolated {
                sessions,
                view_sessions,
                active_session,
                pending_mouse,
                last_mouse_sent,
                ..
            } = self
            else {
                return;
            };
            if let Some((tab_id, x, y)) = pending_mouse.take() {
                let key = view_sessions
                    .get(&tab_id)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                if let Some(session) = sessions.get_mut(&key) {
                    let _ = session
                        .remote
                        .input(tab_id, InputEventMsg::MouseMove { x, y });
                }
                *last_mouse_sent = now;
            }
        }
    }

    /// Re-send the current viewport to every session (after adding a process).
    pub fn refresh_viewport(&mut self) {
        self.sync_isolated_viewport();
    }

    pub fn paint_webview(&mut self) -> BrowserResult<()> {
        match self {
            // Isolated frames are pushed by Content when dirty — no per-paint RequestFrame.
            Self::Isolated { .. } => Ok(()),
            Self::Legacy(engine) => engine.paint_webview(),
        }
    }

    pub fn render_to_parent_callback(
        &self,
    ) -> Option<Box<dyn Fn(&glow::Context, euclid::default::Rect<i32>) + Send + Sync>> {
        match self {
            Self::Isolated { .. } => None, // CPU frames via egui texture
            Self::Legacy(engine) => engine.render_to_parent_callback(),
        }
    }

    pub fn spin(&mut self) {
        if let Self::Legacy(engine) = self {
            engine.spin();
        }
    }

    pub fn poll_events(&mut self) -> Vec<EngineEvent> {
        match self {
            Self::Isolated {
                sessions,
                frames,
                nav,
                events,
                restore_sessions,
                frame_versions,
                frame_counter,
                textures,
                pending_rects,
                frame_capture_us,
                ui_metrics,
                ..
            } => {
                let mut all = Vec::new();
                for (key, session) in sessions.iter_mut() {
                    match session.remote.poll() {
                        Ok(msgs) => {
                            for msg in msgs {
                                all.push((key.clone(), msg));
                            }
                        }
                        Err(err) => error!(?err, session = %key, "remote poll"),
                    }
                }
                for (key, msg) in all {
                    match msg {
                        ContentToBrowser::UrlChanged { tab_id, url } => {
                            events.push(EngineEvent::UrlChanged {
                                view: EngineViewId(tab_id),
                                url,
                            });
                        }
                        ContentToBrowser::TitleChanged { tab_id, title } => {
                            events.push(EngineEvent::TitleChanged {
                                view: EngineViewId(tab_id),
                                title: Some(title),
                            });
                        }
                        ContentToBrowser::LoadStatusChanged { tab_id, loading } => {
                            events.push(EngineEvent::LoadStatusChanged {
                                view: EngineViewId(tab_id),
                                loading,
                            });
                        }
                        ContentToBrowser::HistoryChanged {
                            tab_id,
                            can_go_back,
                            can_go_forward,
                        } => {
                            nav.insert(tab_id, (can_go_back, can_go_forward));
                            events.push(EngineEvent::HistoryChanged {
                                view: EngineViewId(tab_id),
                                can_go_back,
                                can_go_forward,
                            });
                        }
                        ContentToBrowser::Frame { tab_id, frame } => {
                            // A full frame that supersedes one the UI never
                            // uploaded is a dropped presentation, not a bug.
                            if let Some(prev) = frame_versions.get(&tab_id).copied() {
                                let uploaded =
                                    textures.get(&tab_id).is_some_and(|(v, _)| *v == prev);
                                if !uploaded {
                                    ui_metrics.note_dropped();
                                }
                            }
                            if let Some(capture) = sessions
                                .get(&key)
                                .and_then(|s| s.remote.last_frame_capture_us(tab_id))
                            {
                                frame_capture_us.insert(tab_id, capture);
                            }
                            *frame_counter = frame_counter.wrapping_add(1);
                            frame_versions.insert(tab_id, *frame_counter);
                            // A new full frame invalidates any in-flight damage rects.
                            pending_rects.remove(&tab_id);
                            frames.insert(tab_id, frame);
                            events.push(EngineEvent::NewFrameReady {
                                view: EngineViewId(tab_id),
                            });
                        }
                        ContentToBrowser::FrameRect {
                            tab_id,
                            x,
                            y,
                            width,
                            height,
                            rgba,
                        } => {
                            if let Some(capture) = sessions
                                .get(&key)
                                .and_then(|s| s.remote.last_frame_capture_us(tab_id))
                            {
                                frame_capture_us.insert(tab_id, capture);
                            }
                            // Safety net: a rect cannot be dropped without
                            // leaving stale pixels, so a backlog is resolved by
                            // asking for a full frame instead of growing.
                            let overflow = {
                                let rects = pending_rects.entry(tab_id).or_default();
                                queue_rect_bounded(rects, (x, y, width, height, rgba), MAX_PENDING_RECTS)
                            };
                            if overflow {
                                if let Some(session) = sessions.get_mut(&key) {
                                    // Release the un-presented slot first: the
                                    // full frame below supersedes it, and Content
                                    // must not end up with two frames in flight.
                                    session.remote.discard_presented(tab_id);
                                    if let Err(err) = session.remote.request_full_frame(tab_id) {
                                        warn!(?err, tab = %tab_id, "full-frame resync failed");
                                    }
                                }
                            }
                            events.push(EngineEvent::NewFrameReady {
                                view: EngineViewId(tab_id),
                            });
                        }
                        ContentToBrowser::TabCrashed { tab_id, reason } => {
                            events.push(EngineEvent::Crashed {
                                view: EngineViewId(tab_id),
                                reason,
                            });
                        }
                        ContentToBrowser::Error { tab_id, message } => {
                            if message.contains("restarted")
                                || message.contains("died")
                                || message.contains("hang")
                            {
                                if let Some(session) = sessions.get_mut(&key) {
                                    session.needs_tab_restore = true;
                                }
                                if !restore_sessions.contains(&key) {
                                    restore_sessions.push(key.clone());
                                }
                            }
                            warn!(%message, session = %key, "content process message");
                            // Failed navigate / unknown tab must not leave the spinner spinning.
                            if let Some(tab_id) = tab_id {
                                events.push(EngineEvent::LoadStatusChanged {
                                    view: EngineViewId(tab_id),
                                    loading: false,
                                });
                            }
                        }
                        ContentToBrowser::NavigationFinished { tab_id, url } => {
                            events.push(EngineEvent::UrlChanged {
                                view: EngineViewId(tab_id),
                                url,
                            });
                            events.push(EngineEvent::LoadStatusChanged {
                                view: EngineViewId(tab_id),
                                loading: false,
                            });
                        }
                        _ => {}
                    }
                }
                std::mem::take(events)
            }
            Self::Legacy(engine) => engine.poll_events(),
        }
    }

    pub fn handle_window_event(
        &mut self,
        event: &WindowEvent,
        content_origin_y: f64,
        scale_factor: f64,
    ) {
        match self {
            Self::Legacy(engine) => {
                engine.handle_window_event(event, content_origin_y, scale_factor);
            }
            Self::Isolated {
                sessions,
                active_session,
                view_sessions,
                focused,
                content_origin_x,
                content_origin_y: origin_y,
                last_mouse,
                pending_mouse,
                last_mouse_sent,
                requested_size,
                page_size,
                modifiers,
                ..
            } => {
                *origin_y = content_origin_y;
                if let WindowEvent::ModifiersChanged(mods) = event {
                    *modifiers = mods.state();
                    return;
                }
                let Some(tab_id) = *focused else {
                    return;
                };
                let key = view_sessions
                    .get(&tab_id)
                    .cloned()
                    .unwrap_or_else(|| active_session.clone());
                let Some(remote) = sessions.get_mut(&key).map(|s| &mut s.remote) else {
                    return;
                };
                let hit_w = requested_size.width.max(1) as f64;
                let hit_h = requested_size.height.max(1) as f64;
                let page_w = page_size.width.max(1) as f64;
                let page_h = page_size.height.max(1) as f64;
                let in_page = |pos: PhysicalPosition<f64>| -> Option<(f64, f64)> {
                    let x = pos.x - *content_origin_x;
                    let y = pos.y - *origin_y;
                    if x < 0.0 || y < 0.0 || x > hit_w || y > hit_h {
                        return None;
                    }
                    // Map viewport coords → capped Servo framebuffer.
                    Some((x * page_w / hit_w, y * page_h / hit_h))
                };
                let mods_byte = {
                    let mut m = 0u8;
                    if modifiers.shift_key() {
                        m |= 0x01;
                    }
                    if modifiers.control_key() {
                        m |= 0x02;
                    }
                    if modifiers.alt_key() {
                        m |= 0x04;
                    }
                    if modifiers.super_key() {
                        m |= 0x08;
                    }
                    m
                };
                match event {
                    WindowEvent::CursorMoved { position, .. } => {
                        *last_mouse = *position;
                        if let Some((x, y)) = in_page(*position) {
                            // Coalesce pointer moves: Content only needs the
                            // latest position, and each one triggers hit-testing.
                            let now = Instant::now();
                            if now.duration_since(*last_mouse_sent) >= MOUSE_COALESCE {
                                let _ = remote.input(tab_id, InputEventMsg::MouseMove { x, y });
                                *last_mouse_sent = now;
                                *pending_mouse = None;
                            } else {
                                *pending_mouse = Some((tab_id, x, y));
                            }
                        }
                    }
                    WindowEvent::MouseInput { state, button, .. } => {
                        let Some((x, y)) = in_page(*last_mouse) else {
                            return;
                        };
                        let button = match button {
                            WinitMouseButton::Right => 1,
                            WinitMouseButton::Middle => 2,
                            _ => 0,
                        };
                        let pressed = matches!(state, ElementState::Pressed);
                        let _ = remote.input(
                            tab_id,
                            InputEventMsg::MouseButton {
                                x,
                                y,
                                button,
                                pressed,
                            },
                        );
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        let Some((x, y)) = in_page(*last_mouse) else {
                            return;
                        };
                        let (dx, dy) = match delta {
                            MouseScrollDelta::LineDelta(dx, dy) => {
                                ((*dx as f64) * 76.0, (*dy as f64) * 76.0)
                            }
                            MouseScrollDelta::PixelDelta(p) => (p.x, p.y),
                        };
                        let _ = remote.input(tab_id, InputEventMsg::MouseWheel { x, y, dx, dy });
                    }
                    WindowEvent::KeyboardInput {
                        event: key_event, ..
                    } => {
                        // Space is `Named(Space)` in winit but a character in
                        // `keyboard-types`; the shared encoder handles that.
                        let Some(key) = browser_engine::encode_ipc_key(&key_event.logical_key)
                        else {
                            return;
                        };
                        let _ = remote.input(
                            tab_id,
                            InputEventMsg::Key {
                                key,
                                pressed: key_event.state.is_pressed(),
                                modifiers: mods_byte,
                            },
                        );
                    }
                    WindowEvent::Ime(Ime::Commit(text)) => {
                        let _ = remote.input(tab_id, InputEventMsg::Text { text: text.clone() });
                    }
                    WindowEvent::Ime(Ime::Preedit(text, _)) => {
                        let _ = remote.input(tab_id, InputEventMsg::Text { text: text.clone() });
                    }
                    WindowEvent::Focused(true) => {
                        // Content focuses the active tab on FocusTab; no-op here.
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn focus_page_input(&mut self) {
        if let Self::Legacy(engine) = self {
            engine.focus_page_input();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::color_image_from_rgba;

    #[test]
    fn color_image_reinterprets_rgba_bytes() {
        // Two pixels, premultiplied RGBA, byte length a multiple of 4.
        let rgba = vec![10, 20, 30, 40, 50, 60, 70, 80];
        let img = color_image_from_rgba(2, 1, rgba);
        assert_eq!(img.size, [2, 1]);
        assert_eq!(
            img.pixels[0],
            egui::Color32::from_rgba_premultiplied(10, 20, 30, 40)
        );
        assert_eq!(
            img.pixels[1],
            egui::Color32::from_rgba_premultiplied(50, 60, 70, 80)
        );
    }
}
