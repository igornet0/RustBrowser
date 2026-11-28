//! Browser-side session to a remote Content Process (Unix IPC).
//!
//! Shared by the desktop UI and the headless automation server.

use crate::shm::{segment_name, FrameRing, DEFAULT_SLOTS};
use crate::{
    content_msg_tab, listen_unix, unix_now_us, validate_content_to_browser, BrowserToContent,
    ContentToBrowser, Envelope, FrameBuffer, FrameMetrics, FrameTimings, InboundOrder,
    InputEventMsg, IpcError, IpcReader, IpcWriter, PresentationAction, PresentationStats,
    PresentationTracker, MAX_FRAME_PIXELS, MAX_IPC_FRAME_PIXELS, PROTOCOL_VERSION,
};
use browser_core::{
    BrowserError, BrowserResult, ContentProcessId, ContentProcessManager, ContentProcessState,
    RestartDecision, TabId,
};
use std::collections::HashMap;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use url::Url;

/// Called from the content reader thread when a message is queued. The desktop
/// UI uses it to wake winit (`EventLoopProxy`) instead of polling every 16 ms.
pub type ContentWake = Arc<dyn Fn() + Send + Sync>;

type ReaderMessage = Result<Envelope<ContentToBrowser>, IpcError>;

struct ReaderThread {
    stop: Arc<AtomicBool>,
    /// Cloned stream used only to unblock the reader on shutdown.
    kick: UnixStream,
    join: Option<JoinHandle<()>>,
}

impl ReaderThread {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.kick.shutdown(Shutdown::Read);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ReaderThread {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Serial number for shm segment names (one segment per content session).
static RING_SERIAL: AtomicU64 = AtomicU64::new(1);

/// Create the shared-memory frame ring unless explicitly disabled.
///
/// `RUST_BROWSER_FRAME_SHM=0` (or `off`) keeps the v8 binary frame path.
/// `RUST_BROWSER_FRAME_SHM_SLOTS` overrides the ring depth (2–4).
/// `RUST_BROWSER_FRAME_MAX_PIXELS` sizes the slots (default 3 MP = 12 MB each;
/// up to `MAX_FRAME_PIXELS`, e.g. 14745600 for full 5120×2880).
fn create_frame_ring() -> Option<(FrameRing, String)> {
    match std::env::var("RUST_BROWSER_FRAME_SHM").as_deref() {
        Ok("0") | Ok("off") | Ok("false") => return None,
        _ => {}
    }
    let slots = std::env::var("RUST_BROWSER_FRAME_SHM_SLOTS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_SLOTS);
    let max_pixels = std::env::var("RUST_BROWSER_FRAME_MAX_PIXELS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(MAX_IPC_FRAME_PIXELS)
        .clamp(1, MAX_FRAME_PIXELS);
    let slot_bytes = max_pixels as usize * 4;
    let name = segment_name(
        std::process::id(),
        RING_SERIAL.fetch_add(1, Ordering::Relaxed),
    );
    match FrameRing::create(&name, slots, slot_bytes) {
        Ok(ring) => {
            info!(
                name = %name,
                slots = ring.slots(),
                slot_bytes = ring.slot_capacity(),
                max_pixels,
                mapped_bytes = ring.byte_len(),
                "frame shm ring created"
            );
            Some((ring, name))
        }
        Err(err) => {
            warn!(%err, "frame shm unavailable — using binary IPC frames");
            None
        }
    }
}

pub struct RemoteContentSession {
    pub manager: ContentProcessManager,
    pub process_id: ContentProcessId,
    writer: Option<IpcWriter>,
    /// Background reader; parsing/base64/binary framing never runs on the UI thread.
    reader_thread: Option<ReaderThread>,
    inbound_rx: Option<mpsc::Receiver<ReaderMessage>>,
    /// P1.2 shared-memory frame ring (browser side owns the segment name).
    frame_ring: Option<FrameRing>,
    /// P1.3 frame transport metrics (consume + end-to-end latency, stale slots).
    frame_metrics: FrameMetrics,
    /// Capture timestamp of the newest resolved frame, per tab (for UI
    /// presentation latency).
    last_capture_us: HashMap<TabId, u64>,
    /// Phase timings of the newest resolved shared-memory frame, per tab.
    last_timings: HashMap<TabId, FrameTimings>,
    /// Deferred frame ACKs: released when the UI applies the frame, not when
    /// the reader resolves it (P1.4 presentation backpressure).
    presentation: PresentationTracker,
    wake: Option<ContentWake>,
    pub pending_events: Vec<ContentToBrowser>,
    /// Replies to request/response commands (script, screenshot), keyed by `request_id`.
    pending_replies: HashMap<u64, ContentToBrowser>,
    pub crash_loop_locked: bool,
    restart_after: Option<Instant>,
    next_request_id: u64,
    next_sequence: u64,
    heartbeat_every: Duration,
    last_heartbeat_sent: Instant,
    hang_timeout: Duration,
    inbound: InboundOrder,
    generation: u64,
}

impl RemoteContentSession {
    pub fn start(content_dir: PathBuf, socket_dir: PathBuf, exe: PathBuf) -> BrowserResult<Self> {
        Self::start_with_host_file(content_dir, socket_dir, exe, None)
    }

    pub fn start_with_host_file(
        content_dir: PathBuf,
        socket_dir: PathBuf,
        exe: PathBuf,
        host_file: Option<PathBuf>,
    ) -> BrowserResult<Self> {
        Self::start_with_options(content_dir, socket_dir, exe, host_file, Vec::new())
    }

    /// Like [`Self::start_with_host_file`], passing `extra_args` to every content spawn.
    pub fn start_with_options(
        content_dir: PathBuf,
        socket_dir: PathBuf,
        exe: PathBuf,
        host_file: Option<PathBuf>,
        extra_args: Vec<String>,
    ) -> BrowserResult<Self> {
        Self::start_with_options_and_waker(
            content_dir,
            socket_dir,
            exe,
            host_file,
            extra_args,
            None,
        )
    }

    /// Like [`Self::start_with_options`], with an optional wake callback invoked
    /// by the background reader whenever a message is ready.
    pub fn start_with_options_and_waker(
        content_dir: PathBuf,
        socket_dir: PathBuf,
        exe: PathBuf,
        host_file: Option<PathBuf>,
        extra_args: Vec<String>,
        wake: Option<ContentWake>,
    ) -> BrowserResult<Self> {
        let mut manager =
            ContentProcessManager::with_host_file(content_dir, socket_dir, exe, host_file)?;
        manager.extra_args = extra_args;
        let process_id = ContentProcessId::new();
        let path = manager.socket_for(process_id);
        let listener = listen_unix(&path).map_err(|e| BrowserError::Other(e.to_string()))?;
        // P1.2: frames travel through a POSIX shared-memory ring when enabled.
        // The segment is created before the spawn so Content can attach by name
        // at startup; on any failure we silently keep the v8 binary path.
        let (frame_ring, frame_shm_name) = match create_frame_ring() {
            Some((ring, name)) => (Some(ring), Some(name)),
            None => (None, None),
        };
        if let Some(name) = frame_shm_name {
            manager.frame_shm = Some(name);
        }
        manager.spawn_with_id(process_id)?;
        let generation = manager.generation_of(process_id).unwrap_or(1);

        let mut session = Self {
            manager,
            process_id,
            writer: None,
            reader_thread: None,
            inbound_rx: None,
            wake,
            frame_ring,
            frame_metrics: FrameMetrics::default(),
            last_capture_us: HashMap::new(),
            last_timings: HashMap::new(),
            presentation: PresentationTracker::default(),
            pending_events: Vec::new(),
            pending_replies: HashMap::new(),
            crash_loop_locked: false,
            restart_after: None,
            next_request_id: 1,
            next_sequence: 1,
            heartbeat_every: Duration::from_secs(2),
            last_heartbeat_sent: Instant::now(),
            hang_timeout: Duration::from_secs(15),
            inbound: InboundOrder::new(generation),
            generation,
        };
        session.accept_hello(listener)?;
        Ok(session)
    }

    fn accept_hello(&mut self, listener: std::os::unix::net::UnixListener) -> BrowserResult<()> {
        listener
            .set_nonblocking(false)
            .map_err(|e| BrowserError::Other(e.to_string()))?;
        let (stream, _) = listener
            .accept()
            .map_err(|e| BrowserError::Other(format!("accept content: {e}")))?;
        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
        let kick = stream
            .try_clone()
            .map_err(|e| BrowserError::Other(e.to_string()))?;

        let mut writer = IpcWriter::new(
            stream
                .try_clone()
                .map_err(|e| BrowserError::Other(e.to_string()))?,
        );
        writer.generation = self.generation;
        let mut reader = IpcReader::new(stream);
        reader.set_read_timeout(Some(Duration::from_millis(5)));
        // During hello, Content may not yet echo generation; accept gen 0 or current.
        reader.expected_generation = None;

        let rid = self.alloc_rid();
        writer
            .send(&Envelope::with_generation(
                rid,
                self.generation,
                BrowserToContent::Hello {
                    protocol_version: PROTOCOL_VERSION,
                },
            ))
            .map_err(|e| BrowserError::Other(e.to_string()))?;

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut got_ack = false;
        let mut got_ready = false;
        while Instant::now() < deadline && !(got_ack && got_ready) {
            match reader.try_recv_content_to_browser() {
                Ok(Some(env)) => {
                    if let Err(err) = validate_content_to_browser(&env.payload) {
                        return Err(BrowserError::Other(err.to_string()));
                    }
                    match env.payload {
                        ContentToBrowser::HelloAck { pid, .. } => {
                            info!(pid, generation = self.generation, "content hello ack");
                            if let Some(h) = self.manager.processes.get_mut(&self.process_id) {
                                h.pid = Some(pid);
                            }
                            got_ack = true;
                        }
                        ContentToBrowser::ProtocolMismatch { expected, got } => {
                            return Err(BrowserError::Other(format!(
                                "protocol mismatch expected={expected} got={got}"
                            )));
                        }
                        ContentToBrowser::Ready => {
                            got_ready = true;
                            self.manager.mark_ready(self.process_id);
                        }
                        other => self.pending_events.push(other),
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(BrowserError::Other(e.to_string())),
            }
        }
        if !(got_ack && got_ready) {
            return Err(BrowserError::Other(
                "content process did not become ready".into(),
            ));
        }

        reader.expected_generation = Some(self.generation);
        // The reader now runs on its own thread, so it can block on the socket.
        // A polling timeout here would risk desyncing framing if it fired in the
        // middle of a 4-byte length prefix. Shutdown is done via `kick`.
        reader.set_read_timeout(None);
        self.writer = Some(writer);
        self.start_reader(reader, kick)?;
        self.inbound.reset(self.generation);
        info!(%self.process_id, generation = self.generation, "remote content session ready");
        Ok(())
    }

    /// Move the blocking socket reader onto its own thread. The UI thread only
    /// drains a channel, so a 12 MiB frame never stalls egui/winit.
    fn start_reader(&mut self, mut reader: IpcReader, kick: UnixStream) -> BrowserResult<()> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<ReaderMessage>();
        let thread_stop = stop.clone();
        let wake = self.wake.clone();
        let name = format!("content-reader-{}", self.process_id);
        let join = std::thread::Builder::new()
            .name(name)
            .spawn(move || {
                let mut frames = 0u64;
                let mut bytes = 0u64;
                let mut read_time = Duration::ZERO;
                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let t0 = Instant::now();
                    let msg = reader.recv_content_to_browser();
                    let elapsed = t0.elapsed();
                    match msg {
                        Ok(env) => {
                            let payload_bytes = match &env.payload {
                                ContentToBrowser::Frame { frame, .. } => Some(frame.byte_len()),
                                ContentToBrowser::FrameRect { rgba, .. } => Some(rgba.len()),
                                _ => None,
                            };
                            if let Some(n) = payload_bytes {
                                frames += 1;
                                bytes += n as u64;
                                read_time += elapsed;
                                if frames % 30 == 0 {
                                    debug!(
                                        frames,
                                        avg_read_us =
                                            (read_time.as_micros() / frames as u128) as u64,
                                        bytes,
                                        "frame ipc read"
                                    );
                                }
                            }
                            if tx.send(Ok(env)).is_err() {
                                break;
                            }
                            if let Some(wake) = &wake {
                                wake();
                            }
                        }
                        Err(IpcError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            if let Some(wake) = &wake {
                                wake();
                            }
                            break;
                        }
                    }
                }
            })
            .map_err(|e| BrowserError::Other(format!("spawn content reader: {e}")))?;

        self.reader_thread = Some(ReaderThread {
            stop,
            kick,
            join: Some(join),
        });
        self.inbound_rx = Some(rx);
        Ok(())
    }

    fn stop_reader(&mut self) {
        self.inbound_rx = None;
        if let Some(mut thread) = self.reader_thread.take() {
            thread.stop();
        }
    }

    fn alloc_rid(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1).max(1);
        s
    }

    fn send(&mut self, payload: BrowserToContent) -> BrowserResult<()> {
        self.send_with_rid(payload).map(|_| ())
    }

    fn send_with_rid(&mut self, payload: BrowserToContent) -> BrowserResult<u64> {
        let rid = self.alloc_rid();
        let seq = self.alloc_seq();
        let Some(writer) = self.writer.as_mut() else {
            return Err(BrowserError::Other("content ipc not connected".into()));
        };
        writer.generation = self.generation;
        writer
            .send(&Envelope::full(rid, self.generation, seq, payload))
            .map_err(|e| BrowserError::Other(e.to_string()))?;
        Ok(rid)
    }

    pub fn create_tab(&mut self, tab_id: TabId, url: Option<Url>) -> BrowserResult<()> {
        self.manager.assign_tab(tab_id, self.process_id)?;
        self.send(BrowserToContent::CreateTab { tab_id, url })
    }

    pub fn navigate(&mut self, tab_id: TabId, url: Url) -> BrowserResult<()> {
        self.send(BrowserToContent::Navigate { tab_id, url })
    }

    pub fn reload(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::Reload { tab_id })
    }

    pub fn go_back(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::GoBack { tab_id })
    }

    pub fn go_forward(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::GoForward { tab_id })
    }

    pub fn close_tab(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.manager.tab_to_process.remove(&tab_id);
        self.send(BrowserToContent::CloseTab { tab_id })
    }

    pub fn focus_tab(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::FocusTab { tab_id })
    }

    pub fn resize(&mut self, width: u32, height: u32, scale_factor: f64) -> BrowserResult<()> {
        self.send(BrowserToContent::Resize {
            width,
            height,
            scale_factor,
        })
    }

    pub fn set_viewport(
        &mut self,
        tab_id: TabId,
        width: u32,
        height: u32,
        scale_factor: f64,
    ) -> BrowserResult<()> {
        self.send(BrowserToContent::SetViewport {
            tab_id,
            width,
            height,
            scale_factor,
        })
    }

    /// Set the page zoom for one tab (1.0 = 100 %).
    pub fn set_page_zoom(&mut self, tab_id: TabId, zoom: f32) -> BrowserResult<()> {
        self.send(BrowserToContent::SetPageZoom {
            tab_id,
            zoom: zoom.clamp(0.1, 10.0),
        })
    }

    pub fn suspend_tab(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::SuspendTab { tab_id })
    }

    pub fn resume_tab(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::ResumeTab { tab_id })
    }

    pub fn input(&mut self, tab_id: TabId, event: InputEventMsg) -> BrowserResult<()> {
        self.send(BrowserToContent::Input { tab_id, event })
    }

    pub fn request_frame(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::RequestFrame {
            tab_id,
            full: false,
        })
    }

    /// Ask Content for a full frame, bypassing damage tracking. Used when the
    /// UI had to drop un-applied damage rects and needs a clean base.
    pub fn request_full_frame(&mut self, tab_id: TabId) -> BrowserResult<()> {
        self.send(BrowserToContent::RequestFrame {
            tab_id,
            full: true,
        })
    }

    /// The UI applied the newest frame for `tab` to its texture. Releases
    /// Content's single in-flight slot (presentation-aware backpressure).
    pub fn ack_presented(&mut self, tab_id: TabId) -> BrowserResult<()> {
        if let Some(PresentationAction::Ack { tab, sequence }) =
            self.presentation.presented(tab_id)
        {
            self.send(BrowserToContent::FrameAck {
                tab_id: tab,
                sequence,
            })?;
        }
        Ok(())
    }

    /// The frame will never be presented (tab/view closed). Release the slot
    /// without counting a presentation.
    pub fn discard_presented(&mut self, tab_id: TabId) {
        if let Some(PresentationAction::Ack { tab, sequence }) =
            self.presentation.discard(tab_id)
        {
            if let Err(err) = self.send(BrowserToContent::FrameAck {
                tab_id: tab,
                sequence,
            }) {
                warn!(?err, tab = %tab, "discard frame ack failed");
            }
        }
    }

    pub fn presentation_stats(&self) -> PresentationStats {
        self.presentation.stats()
    }

    pub fn presentation_pending(&self, tab_id: TabId) -> Option<u64> {
        self.presentation.pending_sequence(tab_id)
    }

    /// P1.2 diagnostics: `(write, read)` ring counters when frames travel
    /// through shared memory, `None` on the binary IPC path.
    pub fn frame_ring_counters(&self) -> Option<(u64, u64)> {
        self.frame_ring.as_ref().map(|ring| ring.counters())
    }

    /// Bytes per shared-memory slot when the ring is attached. The UI uses it
    /// to derive the framebuffer pixel budget (P1.3 adaptive sizing).
    pub fn frame_slot_capacity(&self) -> Option<usize> {
        self.frame_ring.as_ref().map(|ring| ring.slot_capacity())
    }

    /// P1.3 transport metrics: resolved frames, stale/mismatched notifications,
    /// FPS, consume and end-to-end (capture→resolve) latencies.
    pub fn frame_metrics(&self) -> crate::FrameMetricsSnapshot {
        self.frame_metrics.snapshot()
    }

    /// Capture timestamp (Unix microseconds) of the newest resolved frame for
    /// `tab`. The UI subtracts it from the upload time to get presentation
    /// latency.
    pub fn last_frame_capture_us(&self, tab: TabId) -> Option<u64> {
        self.last_capture_us.get(&tab).copied()
    }

    /// Phase timings (paint/readback/diff/publish) of the newest resolved
    /// shared-memory frame for `tab`. `None` on the binary fallback.
    pub fn last_frame_timings(&self, tab: TabId) -> Option<FrameTimings> {
        self.last_timings.get(&tab).copied()
    }

    /// Clear the transport metric window (benchmark phases).
    pub fn reset_frame_metrics(&mut self) {
        self.frame_metrics.reset();
        self.last_timings.clear();
        self.last_capture_us.clear();
    }

    /// Start a script evaluation; poll, then fetch the answer with [`Self::take_reply`].
    pub fn evaluate_script(&mut self, tab_id: TabId, script: String) -> BrowserResult<u64> {
        self.send_with_rid(BrowserToContent::EvaluateScript { tab_id, script })
    }

    /// Request the tab's network log; the answer arrives via [`Self::take_reply`].
    pub fn network_log(&mut self, tab_id: TabId) -> BrowserResult<u64> {
        self.send_with_rid(BrowserToContent::GetNetworkLog { tab_id })
    }

    /// Request a PNG screenshot; the answer arrives via [`Self::take_reply`].
    pub fn capture_screenshot(&mut self, tab_id: TabId) -> BrowserResult<u64> {
        self.send_with_rid(BrowserToContent::CaptureScreenshot { tab_id })
    }

    /// Read cookies (including HttpOnly) for `url`; the answer arrives via
    /// [`Self::take_reply`] as [`crate::ContentToBrowser::Cookies`].
    pub fn get_cookies(&mut self, url: Url) -> BrowserResult<u64> {
        self.send_with_rid(BrowserToContent::GetCookies { url })
    }

    /// Import cookies for `url` into the content cookie jar.
    pub fn set_cookies(&mut self, url: Url, cookies: Vec<crate::CookieInfo>) -> BrowserResult<u64> {
        self.send_with_rid(BrowserToContent::SetCookies { url, cookies })
    }

    /// Reply to a request/response command, once [`Self::poll`] has received it.
    pub fn take_reply(&mut self, request_id: u64) -> Option<ContentToBrowser> {
        self.pending_replies.remove(&request_id)
    }

    /// Drop a reply that will no longer be awaited (timed out / cancelled).
    pub fn forget_reply(&mut self, request_id: u64) {
        self.pending_replies.remove(&request_id);
    }

    pub fn poll(&mut self) -> BrowserResult<Vec<ContentToBrowser>> {
        self.pump_reader()?;
        self.expire_presentation();
        self.maybe_heartbeat()?;
        self.check_liveness()?;
        Ok(std::mem::take(&mut self.pending_events))
    }

    /// Watchdog for frames the UI never presented (hidden window, background
    /// tab): ack them so Content does not wait, and request a full resync when
    /// a damage rect was missed. Content's own 500 ms in-flight expiry is the
    /// hard backstop if this message is lost.
    fn expire_presentation(&mut self) {
        let actions = self.presentation.expire(Instant::now());
        for action in actions {
            let (msg, what) = match action {
                PresentationAction::Ack { tab, sequence } => (
                    BrowserToContent::FrameAck {
                        tab_id: tab,
                        sequence,
                    },
                    "presentation timeout ack",
                ),
                PresentationAction::RequestFull { tab } => (
                    BrowserToContent::RequestFrame {
                        tab_id: tab,
                        full: true,
                    },
                    "presentation resync",
                ),
            };
            if let Err(err) = self.send(msg) {
                warn!(?err, what, "presentation watchdog send failed");
            }
        }
    }

    fn pump_reader(&mut self) -> BrowserResult<()> {
        // Take the receiver out so the loop can mutate `self` (ordering,
        // pending events, death handling) without borrow conflicts.
        let Some(rx) = self.inbound_rx.take() else {
            return Ok(());
        };
        let mut keep_rx = true;
        // Immediate acks: frames dropped before they became a UI payload, plus
        // frames superseded by a newer one. Resolved frames are deferred until
        // the UI presents them (P1.4).
        let mut frame_acks: Vec<(TabId, u64)> = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(Ok(env)) => {
                    let frame_tab = if matches!(
                        &env.payload,
                        ContentToBrowser::Frame { .. }
                            | ContentToBrowser::FrameRect { .. }
                            | ContentToBrowser::FrameReady { .. }
                    ) {
                        content_msg_tab(&env.payload)
                    } else {
                        None
                    };
                    if let Err(err) = validate_content_to_browser(&env.payload) {
                        if let Some(tab) = frame_tab {
                            frame_acks.push((tab, env.sequence));
                        }
                        warn!(%err, "dropping invalid content message");
                        continue;
                    }
                    match self.inbound.accept(
                        env.generation,
                        env.sequence,
                        content_msg_tab(&env.payload),
                    ) {
                        Ok(false) => {
                            if let Some(tab) = frame_tab {
                                frame_acks.push((tab, env.sequence));
                            }
                            warn!(
                                generation = env.generation,
                                sequence = env.sequence,
                                "dropping stale/duplicate content event"
                            );
                            continue;
                        }
                        Err(err) => {
                            if let Some(tab) = frame_tab {
                                frame_acks.push((tab, env.sequence));
                            }
                            warn!(%err, "dropping content event (generation/sequence)");
                            continue;
                        }
                        Ok(true) => {}
                    }
                    match &env.payload {
                        ContentToBrowser::HeartbeatAck => {
                            self.manager.note_heartbeat(self.process_id);
                        }
                        ContentToBrowser::ScriptResult { .. }
                        | ContentToBrowser::Screenshot { .. }
                        | ContentToBrowser::NetworkLog { .. }
                        | ContentToBrowser::Cookies { .. } => {
                            self.pending_replies.insert(env.request_id, env.payload);
                            continue;
                        }
                        _ => {}
                    }
                    // Resolve the shared-memory notification into the same
                    // payloads the binary path produces, so the UI stays
                    // transport-agnostic.
                    let payload = match env.payload {
                        ContentToBrowser::FrameReady {
                            tab_id,
                            counter,
                            rect,
                            width,
                            height,
                            len,
                            timings,
                            ..
                        } => {
                            let Some(ring) = self.frame_ring.as_ref() else {
                                warn!(tab = %tab_id, "frame ready without shm ring");
                                continue;
                            };
                            let mut pixels = Vec::new();
                            let take_started = Instant::now();
                            let taken = ring.take(counter, env.generation, &mut pixels);
                            let take_us = take_started.elapsed().as_micros() as u64;
                            match taken {
                                Some(frame)
                                    if frame.tab == tab_id
                                        && frame.len == len as usize
                                        && frame.width == width
                                        && frame.height == height =>
                                {
                                    let e2e = if timings.captured_unix_us == 0 {
                                        None
                                    } else {
                                        let us =
                                            unix_now_us().saturating_sub(timings.captured_unix_us);
                                        // A clock jump or a bogus peer timestamp
                                        // must not poison the percentiles.
                                        (us < 60_000_000).then_some(us)
                                    };
                                    self.frame_metrics.note_resolved(Some(take_us), e2e);
                                    if timings.captured_unix_us != 0 {
                                        self.last_capture_us
                                            .insert(tab_id, timings.captured_unix_us);
                                    }
                                    self.last_timings.insert(tab_id, timings);
                                    if self.frame_metrics.resolved_count() % 60 == 0 {
                                        debug!(
                                            tab = %tab_id,
                                            metrics = %self.frame_metrics.snapshot(),
                                            paint_us = timings.paint_us,
                                            readback_us = timings.readback_us,
                                            diff_us = timings.diff_us,
                                            publish_us = timings.publish_us,
                                            "frame metrics"
                                        );
                                    }
                                    self.defer_frame(
                                        tab_id,
                                        env.sequence,
                                        rect,
                                        &mut frame_acks,
                                    );
                                    if rect {
                                        ContentToBrowser::FrameRect {
                                            tab_id,
                                            x: frame.x,
                                            y: frame.y,
                                            width: frame.width,
                                            height: frame.height,
                                            rgba: pixels,
                                        }
                                    } else {
                                        ContentToBrowser::Frame {
                                            tab_id,
                                            frame: FrameBuffer {
                                                width: frame.width,
                                                height: frame.height,
                                                rgba: pixels,
                                            },
                                        }
                                    }
                                }
                                Some(frame) => {
                                    self.frame_metrics.note_mismatched();
                                    frame_acks.push((tab_id, env.sequence));
                                    warn!(
                                        tab = %tab_id,
                                        counter,
                                        got = ?frame,
                                        "shm frame metadata mismatch — dropped"
                                    );
                                    continue;
                                }
                                None => {
                                    // Slot reused or torn: the newer frame wins.
                                    self.frame_metrics.note_stale();
                                    frame_acks.push((tab_id, env.sequence));
                                    debug!(tab = %tab_id, counter, "stale shm frame dropped");
                                    continue;
                                }
                            }
                        }
                        other => {
                            // Binary fallback: no in-process consume
                            // measurement and no capture timestamp in the v8
                            // frame header.
                            if let ContentToBrowser::Frame { tab_id, .. }
                            | ContentToBrowser::FrameRect { tab_id, .. } = &other
                            {
                                let rect = matches!(&other, ContentToBrowser::FrameRect { .. });
                                self.defer_frame(*tab_id, env.sequence, rect, &mut frame_acks);
                                self.frame_metrics.note_resolved(None, None);
                            }
                            other
                        }
                    };
                    self.pending_events.push(payload);
                }
                Ok(Err(IpcError::Disconnected)) => {
                    warn!("content ipc disconnected");
                    keep_rx = false;
                    self.stop_reader();
                    self.handle_death()?;
                    break;
                }
                Ok(Err(IpcError::Validation(msg))) => {
                    warn!(%msg, "ipc validation failed — fail-closed drop");
                    continue;
                }
                Ok(Err(IpcError::VersionMismatch { expected, got })) => {
                    self.stop_reader();
                    return Err(BrowserError::Other(format!(
                        "protocol mismatch expected={expected} got={got}"
                    )));
                }
                Ok(Err(IpcError::TooLarge(n))) => {
                    warn!(n, "oversized content message dropped");
                    continue;
                }
                Ok(Err(e)) => {
                    warn!(?e, "content reader failed");
                    keep_rx = false;
                    self.stop_reader();
                    self.handle_death()?;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if self.reader_thread.is_some() {
                        warn!("content reader stopped");
                        keep_rx = false;
                        self.stop_reader();
                        self.handle_death()?;
                    }
                    break;
                }
            }
        }
        if keep_rx {
            self.inbound_rx = Some(rx);
        }
        for (tab_id, sequence) in frame_acks {
            if let Err(err) = self.send(BrowserToContent::FrameAck { tab_id, sequence }) {
                warn!(?err, "frame ack failed");
            }
        }
        Ok(())
    }

    /// Record a resolved frame as awaiting presentation. If it supersedes an
    /// older un-presented frame for the same tab, queue an ack for the old
    /// sequence so Content does not wait on a frame the UI will never apply.
    fn defer_frame(
        &mut self,
        tab: TabId,
        sequence: u64,
        rect: bool,
        immediate: &mut Vec<(TabId, u64)>,
    ) {
        if let Some(PresentationAction::Ack { tab, sequence }) =
            self.presentation
                .resolve(tab, sequence, rect, Instant::now())
        {
            immediate.push((tab, sequence));
        }
    }

    fn maybe_heartbeat(&mut self) -> BrowserResult<()> {
        if self.writer.is_none() {
            return Ok(());
        }
        if self.last_heartbeat_sent.elapsed() >= self.heartbeat_every {
            self.send(BrowserToContent::Heartbeat)?;
            self.last_heartbeat_sent = Instant::now();
        }
        Ok(())
    }

    /// Time until the next heartbeat / restart attempt. The UI uses this instead
    /// of waking the event loop every 16 ms while idle.
    pub fn next_heartbeat_in(&self) -> Option<Duration> {
        if self.writer.is_none() {
            return self
                .restart_after
                .map(|at| at.saturating_duration_since(Instant::now()));
        }
        let heartbeat = self
            .heartbeat_every
            .saturating_sub(self.last_heartbeat_sent.elapsed());
        // A pending un-presented frame must wake the UI at the watchdog
        // deadline, otherwise a hidden window sleeps for the full heartbeat
        // interval and Content pays its 500 ms in-flight expiry (a wasted
        // readback) for every frame.
        let now = Instant::now();
        let presentation = self
            .presentation
            .next_deadline()
            .map(|at| at.saturating_duration_since(now))
            .unwrap_or(heartbeat);
        Some(heartbeat.min(presentation))
    }

    fn check_liveness(&mut self) -> BrowserResult<()> {
        if self.manager.shutting_down {
            self.restart_after = None;
            return Ok(());
        }
        if let Some(at) = self.restart_after {
            if Instant::now() >= at && !self.crash_loop_locked {
                self.restart_after = None;
                self.respawn_and_restore()?;
            }
            return Ok(());
        }

        let alive = self
            .manager
            .processes
            .get_mut(&self.process_id)
            .map(|h| h.is_alive())
            .unwrap_or(false);

        if !alive {
            self.handle_death()?;
            return Ok(());
        }

        if self
            .manager
            .heartbeat_timed_out(self.process_id, self.hang_timeout)
        {
            warn!("content hang — terminating process");
            let _ = self.manager.terminate(self.process_id);
            self.handle_death()?;
        }
        Ok(())
    }

    fn handle_death(&mut self) -> BrowserResult<()> {
        self.stop_reader();
        self.writer = None;
        match self.manager.on_crash(self.process_id)? {
            RestartDecision::CrashLoop => {
                self.crash_loop_locked = true;
                self.pending_events.push(ContentToBrowser::Error {
                    tab_id: None,
                    message: "Web content process repeatedly crashed. [Retry]".into(),
                });
            }
            RestartDecision::RestartAfter(delay) => {
                if self.manager.shutting_down {
                    return Ok(());
                }
                self.restart_after = Some(Instant::now() + delay);
                self.pending_events.push(ContentToBrowser::Error {
                    tab_id: None,
                    message: format!("Content process died — restarting in {delay:?}"),
                });
            }
            RestartDecision::Gone => {}
        }
        Ok(())
    }

    pub fn retry_after_crash_loop(&mut self) -> BrowserResult<()> {
        if self.manager.shutting_down {
            return Err(BrowserError::Other("browser shutting down".into()));
        }
        self.crash_loop_locked = false;
        if let Some(h) = self.manager.processes.get_mut(&self.process_id) {
            h.crash_times.clear();
            h.crash_loop = false;
            h.backoff = self.manager.crash_cfg.initial_backoff;
            h.state = ContentProcessState::Restarting;
        }
        self.respawn_and_restore()
    }

    fn respawn_and_restore(&mut self) -> BrowserResult<()> {
        if self.manager.shutting_down {
            return Err(BrowserError::Other(
                "refusing content respawn during browser shutdown".into(),
            ));
        }
        self.stop_reader();
        let tabs: Vec<TabId> = self.manager.tab_to_process.keys().copied().collect();
        let old_pid = self
            .manager
            .processes
            .get(&self.process_id)
            .and_then(|h| h.pid);
        let old_sock = self.manager.socket_for(self.process_id);
        let new_id = ContentProcessId::new();
        for tab in &tabs {
            self.manager.tab_to_process.insert(*tab, new_id);
        }
        self.manager.processes.remove(&self.process_id);
        let _ = std::fs::remove_file(&old_sock);
        if let Some(pid) = old_pid {
            warn!(old_pid = pid, "discarding stale content pid after restart");
        }
        let path = self.manager.socket_for(new_id);
        let listener = listen_unix(&path).map_err(|e| BrowserError::Other(e.to_string()))?;
        self.manager.spawn_with_id(new_id)?;
        self.process_id = new_id;
        self.generation = self.manager.generation_of(new_id).unwrap_or(1);
        self.inbound.reset(self.generation);
        // Old-generation frames will never be presented; drop their deferred
        // acks rather than sending them to the new process. Capture timings
        // also belong to the old process and would poison UI latency.
        self.presentation = PresentationTracker::default();
        self.last_capture_us.clear();
        self.last_timings.clear();
        self.next_sequence = 1;
        self.accept_hello(listener)?;
        self.pending_events.push(ContentToBrowser::Error {
            tab_id: None,
            message: format!(
                "content restarted (generation={}) — restore {} tabs",
                self.generation,
                tabs.len()
            ),
        });
        Ok(())
    }

    pub fn content_pid(&self) -> Option<u32> {
        self.manager
            .processes
            .get(&self.process_id)
            .and_then(|h| h.pid)
    }

    pub fn content_generation(&self) -> u64 {
        self.generation
    }

    pub fn writer_connected(&self) -> bool {
        self.writer.is_some() && self.reader_thread.is_some()
    }

    pub fn shutdown(&mut self) {
        self.manager.shutting_down = true;
        self.restart_after = None;
        let was_connected = self.writer.is_some();
        if was_connected {
            let _ = self.send(BrowserToContent::Shutdown);
        }
        self.stop_reader();
        if was_connected {
            // Give Servo time to flush `cookie_jar.json` / `auth_cache.json` before
            // the process is killed. Without this wait a restart loses the session.
            self.manager
                .wait_for_exit(self.process_id, std::time::Duration::from_secs(3));
        }
        self.manager.shutdown_all();
        self.writer = None;
    }

    pub fn needs_tab_restore(&self) -> bool {
        matches!(
            self.manager
                .processes
                .get(&self.process_id)
                .map(|h| &h.state),
            Some(ContentProcessState::Ready | ContentProcessState::Running)
        ) && self.restart_after.is_none()
            && self.writer.is_some()
    }
}

impl Drop for RemoteContentSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}
