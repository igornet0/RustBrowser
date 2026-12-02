//! P0 prolonged-load stress test (no GUI).
//!
//! Drives a real isolated Content Process through the P0 frame path —
//! binary raw-RGBA frames, background reader thread, single-frame-in-flight
//! backpressure and `FrameAck` — under rapid tab switching, repeated resize,
//! and intensive scrolling. Fails on disconnect, protocol error, crash, or a
//! structurally malformed frame.
//!
//! NOTE: the isolated Content Process SIGABRTs (signal 6) in native
//! WebRender/GL on its **second** paint when this test runs outside a graphical
//! session. The abort is raised on Apple's `com.apple.MTLCompilerConnectionQueue`
//! with `Unable to reach MTLCompilerService ... error 141 - Reentrancy avoided`,
//! i.e. the Metal shader compiler is unreachable from a launchd/agent context —
//! any Metal program (even `device.makeLibrary(source:)` in Swift) fails the
//! same way there. It is not a RustBrowser bug. The first frame round-trips
//! correctly (which exercises the full frame IPC + reader thread + ack path
//! end-to-end). Run this test from Terminal.app / a real desktop session for
//! the full multi-tab run.

use browser_core::TabId;
use browser_ipc::{ContentToBrowser, InputEventMsg, RemoteContentSession};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use url::Url;

fn browser_exe() -> PathBuf {
    if let Ok(p) = std::env::var("RUST_BROWSER_EXE") {
        return PathBuf::from(p);
    }
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target");
    for profile in ["debug", "release"] {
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
    let root = PathBuf::from("/tmp").join(format!("rb-p0stress-{id}"));
    #[cfg(not(unix))]
    let root = std::env::temp_dir().join(format!("rb-p0stress-{id}"));
    (root.join("content"), root.join("sock"))
}

/// A short, tall, scrollable offline document (no network, deterministic, < 8 KiB URL).
fn doc() -> String {
    "data:text/html,<body style='height:6000px'><div style='font-size:24px;line-height:40px'>scroll test line</div></body>".to_string()
}

fn drain(session: &mut RemoteContentSession, dur: Duration) -> Vec<ContentToBrowser> {
    let deadline = Instant::now() + dur;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match session.poll() {
            Ok(msgs) => out.extend(msgs),
            Err(e) => panic!("poll error during stress: {e}"),
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    out
}

#[test]
#[ignore = "requires built rust-browser binary; run: cargo build -p browser-app && cargo test -p browser-ipc --test p0_stress -- --ignored --nocapture"]
fn p0_prolonged_load() {
    let exe = browser_exe();
    assert!(exe.exists(), "build rust-browser first: {:?}", exe);

    let (content_dir, socket_dir) = temp_dirs();
    let mut session = RemoteContentSession::start_with_options_and_waker(
        content_dir.clone(),
        socket_dir,
        exe,
        None,
        vec![],
        None,
    )
    .expect("start content session");

    let tabs = [TabId::new(), TabId::new(), TabId::new()];
    let url = doc();
    for t in tabs {
        session
            .create_tab(t, Some(Url::parse(&url).unwrap()))
            .expect("create tab");
    }
    // Let the first paints happen before the storm.
    drain(&mut session, Duration::from_millis(600));
    session.resize(1280, 720, 1.0).expect("resize");
    drain(&mut session, Duration::from_millis(200));

    let sizes = [(800u32, 600u32), (1280, 720), (1024, 768), (640, 480), (960, 540)];
    let mut total_frames = 0u64;
    let mut crash_messages = 0u64;
    let mut rng = 0x9e3779b97f4a7c15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let start = Instant::now();
    let iters = 400u32;
    for i in 0..iters {
        let tab = tabs[(i % 3) as usize];
        session.focus_tab(tab).expect("focus");

        // Intensive scrolling + pointer movement.
        let dy = (next() % 400) as f64 - 200.0;
        let x = (next() % 700) as f64;
        let y = (next() % 500) as f64;
        session
            .input(tab, InputEventMsg::MouseWheel { x, y, dx: 0.0, dy })
            .expect("scroll");
        session
            .input(tab, InputEventMsg::MouseMove { x, y })
            .expect("move");

        // Periodic resize.
        if i % 40 == 0 {
            let (w, h) = sizes[(i / 40) as usize % sizes.len()];
            session.resize(w, h, 1.0).expect("resize");
        }

        session.request_frame(tab).expect("request frame");

        let msgs = session.poll().expect("poll");
        for m in msgs {
            match m {
                ContentToBrowser::Frame { frame, .. } => {
                    total_frames += 1;
                    let expected = frame.width as usize * frame.height as usize * 4;
                    assert_eq!(
                        frame.rgba.len(),
                        expected,
                        "malformed frame: {}x{} -> {} bytes (expected {expected})",
                        frame.width,
                        frame.height,
                        frame.rgba.len()
                    );
                    assert!(frame.width > 0 && frame.height > 0);
                }
                ContentToBrowser::Error { message, .. } => {
                    if message.contains("died")
                        || message.contains("hang")
                        || message.contains("restart")
                    {
                        crash_messages += 1;
                    }
                }
                _ => {}
            }
        }

        assert!(
            session.writer_connected(),
            "content disconnected at iteration {i}"
        );
        std::thread::sleep(Duration::from_millis(2));

        if start.elapsed() > Duration::from_secs(120) {
            eprintln!("P0 stress: timeout at iteration {i}");
            break;
        }
    }

    // Final drain: allow the last in-flight frames/acks to settle.
    drain(&mut session, Duration::from_millis(400));

    assert!(
        session.writer_connected(),
        "content disconnected by end of stress run"
    );
    assert!(total_frames > 0, "no frames were received during the run");
    assert_eq!(
        crash_messages, 0,
        "content process crashed/hung {crash_messages} times during stress"
    );

    let elapsed = start.elapsed();
    eprintln!(
        "P0 stress OK: iterations={iters} frames={total_frames} crashes={crash_messages} elapsed={elapsed:?} ({:.0} frames/s)",
        total_frames as f64 / elapsed.as_secs_f64().max(1e-3)
    );
    eprintln!("P1.3 transport metrics: {}", session.frame_metrics());

    session.shutdown();
    let _ = std::fs::remove_dir_all(&content_dir);
}
