//! P1.2 end-to-end: a real isolated Content Process publishes frames through
//! the shared-memory ring.
//!
//! Requires the GUI build and a graphical session (Servo/WebRender needs a
//! working Metal shader compiler). Run:
//!
//! ```text
//! cargo build -p browser-app
//! cargo test -p browser-ipc --test p1_shm_e2e -- --ignored --nocapture
//! ```
//!
//! `RUST_BROWSER_FRAME_SHM=0` runs the same flow over binary IPC frames for a
//! side-by-side comparison.

use browser_core::TabId;
use browser_ipc::{ContentToBrowser, RemoteContentSession};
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

#[test]
#[ignore = "requires a graphical session (Servo/WebRender) and a built rust-browser"]
fn isolated_frames_arrive_via_shm() {
    let exe = browser_exe();
    assert!(exe.exists(), "build rust-browser first: {exe:?}");

    let id = format!("{}-{}", std::process::id(), Instant::now().elapsed().as_nanos());
    #[cfg(unix)]
    let root = PathBuf::from("/tmp").join(format!("rb-shm-e2e-{id}"));
    #[cfg(not(unix))]
    let root = std::env::temp_dir().join(format!("rb-shm-e2e-{id}"));
    let mut session = RemoteContentSession::start_with_options_and_waker(
        root.join("content"),
        root.join("sock"),
        exe,
        None,
        vec![],
        None,
    )
    .expect("start content session");

    let tab = TabId::new();
    let url = Url::parse(
        "data:text/html,<body style='height:4000px;background:%23fff'>shm frame</body>",
    )
    .unwrap();
    session.create_tab(tab, Some(url)).expect("create tab");
    session.resize(1280, 720, 1.0).expect("resize");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut full = 0u32;
    let mut rect = 0u32;
    let mut first: Option<(u32, u32)> = None;
    while Instant::now() < deadline && full + rect == 0 {
        match session.poll() {
            Ok(msgs) => {
                for msg in msgs {
                    match msg {
                        ContentToBrowser::Frame { frame, .. } => {
                            full += 1;
                            first.get_or_insert((frame.width, frame.height));
                        }
                        ContentToBrowser::FrameRect {
                            width, height, ..
                        } => {
                            rect += 1;
                            first.get_or_insert((width, height));
                        }
                        ContentToBrowser::Error { message, .. } => {
                            eprintln!("content error: {message}");
                        }
                        _ => {}
                    }
                }
            }
            Err(err) => {
                eprintln!("poll error (content died?): {err}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!("frames: full={full} rect={rect} first={first:?}");
    eprintln!("shm ring counters: {:?}", session.frame_ring_counters());
    eprintln!("P1.3 metrics: {}", session.frame_metrics());
    assert!(
        full + rect > 0,
        "no frame arrived through the shared-memory ring"
    );
    let metrics = session.frame_metrics();
    assert_eq!(
        metrics.resolved,
        u64::from(full + rect),
        "every delivered frame must be counted once"
    );
    if std::env::var("RUST_BROWSER_FRAME_SHM").as_deref() != Ok("0") {
        let (write, read) = session
            .frame_ring_counters()
            .expect("shared-memory ring must be attached");
        assert!(write > 0, "content never published into the ring");
        assert_eq!(write, read, "ring must be fully consumed");
        assert!(
            metrics.e2e_samples > 0,
            "shared-memory frames must carry capture timestamps"
        );
    }
}
