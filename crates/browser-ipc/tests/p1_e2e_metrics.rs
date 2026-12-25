//! P1.3 end-to-end frame metrics: 720p / 1080p / 1440p / Retina, three tabs,
//! scrolling and repeated resize, with the real isolated Content Process.
//!
//! Requires a graphical session (Servo/WebRender needs a working Metal shader
//! compiler) and a built `rust-browser`:
//!
//! ```text
//! cargo build -p browser-app
//! cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture
//! RUST_BROWSER_FRAME_SHM=0 cargo test ... # binary-IPC comparison
//! ```
//!
//! What is measured per viewport:
//!
//! * delivered frames and frames/s (requested at ~60 Hz while scrolling);
//! * browser-side consume (`ring.take`) and end-to-end latency
//!   (Content capture start → Browser queue), p50/p95/max;
//! * stale shared-memory notifications (slot reused before the browser copied);
//! * content-side paint / readback / diff / publish / notify split, logged by
//!   the Content Process (`RUST_LOG=debug`).
//!
//! The UI upload/presentation half needs the egui loop; it is reported by
//! `PageBackend::ui_metrics()` / the `frame texture upload` debug line in a real
//! app run, not here.

use browser_core::TabId;
use browser_ipc::{ContentToBrowser, InputEventMsg, RemoteContentSession};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use url::Url;

/// Viewport sizes from the acceptance criteria. 5120×2880 exceeds the current
/// 3 MP framebuffer cap, so the delivered size is printed alongside the
/// request (the cap is a separate decision — see docs/FRAME_TRANSPORT.md).
const SIZES: [(u32, u32); 4] = [(1280, 720), (1920, 1080), (2560, 1440), (5120, 2880)];

fn browser_exe() -> PathBuf {
    if let Ok(p) = std::env::var("RUST_BROWSER_EXE") {
        return PathBuf::from(p);
    }
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target");
    for profile in ["release", "debug"] {
        let exe = target.join(profile).join("rust-browser");
        if exe.exists() {
            return exe;
        }
    }
    target.join("debug").join("rust-browser")
}

fn temp_dirs() -> (PathBuf, PathBuf) {
    let id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    #[cfg(unix)]
    let root = PathBuf::from("/tmp").join(format!("rb-e2e-metrics-{id}"));
    #[cfg(not(unix))]
    let root = std::env::temp_dir().join(format!("rb-e2e-metrics-{id}"));
    (root.join("content"), root.join("sock"))
}

/// Three tall pages with a CSS animation and text, so scrolling and animation
/// both produce damage. Kept well under the 8 KiB URL limit.
fn page_doc(n: usize) -> String {
    let html = format!(
        "<body style='margin:0;height:8000px;background:#fff'>\
         <div id=a style='height:120px;background:hsl({} 80% 60%);animation:p 1s infinite alternate'>\
         </div><style>@keyframes p{{from{{margin-left:0}}to{{margin-left:600px}}}}</style>\
         <div style='font:24px/40px monospace'>tab {n} scroll line</div>\
         <div style='height:7000px'></div></body>",
        n * 90
    );
    format!("data:text/html,{}", html.replace('#', "%23"))
}

fn drain(session: &mut RemoteContentSession, dur: Duration) -> u64 {
    let deadline = Instant::now() + dur;
    let mut frames = 0;
    while Instant::now() < deadline {
        if let Ok(msgs) = session.poll() {
            for msg in msgs {
                if matches!(
                    msg,
                    ContentToBrowser::Frame { .. } | ContentToBrowser::FrameRect { .. }
                ) {
                    frames += 1;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    frames
}

#[test]
#[ignore = "requires a graphical session (Servo/WebRender) and a built rust-browser"]
fn e2e_frame_metrics_by_size() {
    let exe = browser_exe();
    assert!(exe.exists(), "build rust-browser first: {exe:?}");
    let (content_dir, socket_dir) = temp_dirs();
    let mut session = RemoteContentSession::start_with_options_and_waker(
        content_dir,
        socket_dir,
        exe,
        None,
        vec![],
        None,
    )
    .expect("start content session");

    let tabs = [TabId::new(), TabId::new(), TabId::new()];
    for (i, tab) in tabs.iter().enumerate() {
        session
            .create_tab(*tab, Some(Url::parse(&page_doc(i + 1)).unwrap()))
            .expect("create tab");
    }
    // Let the initial paints settle.
    drain(&mut session, Duration::from_millis(800));
    session.resize(1280, 720, 1.0).expect("initial resize");
    drain(&mut session, Duration::from_millis(300));

    let transport = if session.frame_ring_counters().is_some() {
        "shm"
    } else {
        "binary-ipc"
    };
    println!("\n=== P1.3 end-to-end frame metrics (transport={transport}) ===");
    println!(
        "{:<12} {:<12} {:>7} {:>7} {:>8} {:>9} {:>9} {:>7}",
        "requested", "delivered", "frames", "fps", "consume", "e2e p50", "e2e p95", "stale"
    );

    let mut crashes = 0u64;
    for (w, h) in SIZES {
        session.resize(w, h, 1.0).expect("resize");
        drain(&mut session, Duration::from_millis(400));
        session.reset_frame_metrics();

        let mut delivered = 0u64;
        let mut full_dims: Option<(u32, u32)> = None;
        let start = Instant::now();
        let deadline = start + Duration::from_secs(2);
        let mut i = 0usize;
        while Instant::now() < deadline {
            let tab = tabs[i % tabs.len()];
            session.focus_tab(tab).expect("focus");
            session
                .input(
                    tab,
                    InputEventMsg::MouseWheel {
                        x: 320.0,
                        y: 240.0,
                        dx: 0.0,
                        dy: if i % 2 == 0 { 120.0 } else { -80.0 },
                    },
                )
                .expect("scroll");
            session.request_frame(tab).expect("request frame");
            match session.poll() {
                Ok(msgs) => {
                    for msg in msgs {
                        match msg {
                            ContentToBrowser::Frame { frame, .. } => {
                                delivered += 1;
                                full_dims = Some((frame.width, frame.height));
                            }
                            ContentToBrowser::FrameRect { .. } => delivered += 1,
                            ContentToBrowser::Error { message, .. }
                                if message.contains("died")
                                    || message.contains("hang")
                                    || message.contains("restart") =>
                            {
                                crashes += 1;
                            }
                            _ => {}
                        }
                    }
                }
                Err(err) => panic!("poll failed at {w}x{h}: {err}"),
            }
            i += 1;
            std::thread::sleep(Duration::from_millis(16));
        }
        let elapsed = start.elapsed().as_secs_f64().max(1e-3);
        let m = session.frame_metrics();
        let delivered_size = full_dims
            .map(|(dw, dh)| format!("{dw}x{dh}"))
            .unwrap_or_else(|| "rect-only".to_string());
        println!(
            "{:<12} {:<12} {:>7} {:>7.1} {:>8} {:>9} {:>9} {:>7}",
            format!("{w}x{h}"),
            delivered_size,
            delivered,
            delivered as f64 / elapsed,
            format!("{}us", m.consume_p50_us),
            format!("{}us", m.e2e_p50_us),
            format!("{}us", m.e2e_p95_us),
            m.stale,
        );
        assert!(delivered > 0, "no frames delivered at {w}x{h}");
    }

    assert_eq!(crashes, 0, "content crashed/hung during the run");
    assert!(session.writer_connected(), "content disconnected");
    println!(
        "\ncontent phases (paint/readback/diff/publish/notify) are in the Content Process log; \
         run with RUST_LOG=debug to see them.\n"
    );
    session.shutdown();
}
