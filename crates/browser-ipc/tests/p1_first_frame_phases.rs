//! P1.3 first-frame phase cost per viewport.
//!
//! Each size gets a **fresh** Content Process and one paint: in a sandboxed
//! agent session the Metal shader compiler becomes unreachable after a few
//! paints (`error 141 - Reentrancy avoided`), so a long FPS run is impossible
//! there. The first paint always works, and it is enough to measure the costs
//! that scale with frame size: Servo paint, GPU→CPU readback, damage
//! diff/extract, shared-memory publish and Browser consume.
//!
//! ```text
//! cargo build -p browser-app --release
//! RUST_BROWSER_FRAME_MAX_PIXELS=14745600 \
//!   cargo test -p browser-ipc --release --test p1_first_frame_phases -- \
//!   --ignored --nocapture
//! ```
//!
//! Set `RUST_BROWSER_FRAME_MAX_PIXELS` to at least `w*h` to measure a size at
//! full resolution; the default 3 MP downscales 1440p and 5120×2880 (the
//! delivered size is printed).
//!
//! What this does **not** measure: UI texture upload/presentation (needs the
//! egui loop) and steady-state FPS/scroll (needs a graphical session).

use browser_core::TabId;
use browser_ipc::{ContentToBrowser, RemoteContentSession};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use url::Url;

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

fn temp_dirs(tag: &str) -> (PathBuf, PathBuf) {
    let id = format!(
        "{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    #[cfg(unix)]
    let root = PathBuf::from("/tmp").join(format!("rb-first-frame-{id}"));
    #[cfg(not(unix))]
    let root = std::env::temp_dir().join(format!("rb-first-frame-{id}"));
    (root.join("content"), root.join("sock"))
}

fn page_doc() -> String {
    "data:text/html,<body style='margin:0;height:4000px;background:%23fff'>\
     <div style='font:24px/40px monospace;background:%230a0'>first frame phases</div>\
     </body>"
        .to_string()
}

/// Resident set size in MiB for `pid` (macOS `ps`).
fn rss_mb(pid: u32) -> Option<f64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kb: f64 = String::from_utf8(out.stdout).ok()?.trim().parse().ok()?;
    Some(kb / 1024.0)
}

struct Row {
    delivered: Option<(u32, u32)>,
    paint_us: u32,
    readback_us: u32,
    diff_us: u32,
    publish_us: u32,
    consume_us: u64,
    e2e_us: u64,
    content_rss_mb: Option<f64>,
    browser_rss_mb: Option<f64>,
}

/// Spawn a fresh Content Process, resize *before* creating the tab (so the
/// first paint is already at the target size), and wait for one frame.
fn measure(exe: &PathBuf, w: u32, h: u32) -> Row {
    let (content_dir, socket_dir) = temp_dirs(&format!("{w}x{h}"));
    let mut session = RemoteContentSession::start_with_options_and_waker(
        content_dir.clone(),
        socket_dir,
        exe.clone(),
        None,
        vec![],
        None,
    )
    .expect("start content session");

    session.resize(w, h, 1.0).expect("resize before tab");
    let tab = TabId::new();
    session
        .create_tab(tab, Some(Url::parse(&page_doc()).unwrap()))
        .expect("create tab");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut delivered = None;
    while Instant::now() < deadline && delivered.is_none() {
        match session.poll() {
            Ok(msgs) => {
                for msg in msgs {
                    match msg {
                        ContentToBrowser::Frame { frame, .. } => {
                            delivered = Some((frame.width, frame.height));
                        }
                        ContentToBrowser::FrameRect { width, height, .. } => {
                            delivered = Some((width, height));
                        }
                        ContentToBrowser::Error { message, .. } => {
                            eprintln!("content error at {w}x{h}: {message}");
                        }
                        _ => {}
                    }
                }
            }
            Err(err) => panic!("poll failed at {w}x{h}: {err}"),
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    let timings = session.last_frame_timings(tab).unwrap_or_default();
    let metrics = session.frame_metrics();
    let content_rss_mb = session.content_pid().and_then(rss_mb);
    let browser_rss_mb = rss_mb(std::process::id());
    session.shutdown();
    let _ = std::fs::remove_dir_all(&content_dir);

    Row {
        delivered,
        paint_us: timings.paint_us,
        readback_us: timings.readback_us,
        diff_us: timings.diff_us,
        publish_us: timings.publish_us,
        consume_us: metrics.consume_p50_us,
        e2e_us: metrics.e2e_p50_us,
        content_rss_mb,
        browser_rss_mb,
    }
}

#[test]
#[ignore = "requires a graphical session (Servo/WebRender) and a built rust-browser"]
fn first_frame_phase_cost_by_size() {
    let exe = browser_exe();
    assert!(exe.exists(), "build rust-browser first: {exe:?}");
    let shm = std::env::var("RUST_BROWSER_FRAME_SHM").as_deref() != Ok("0");
    let budget = std::env::var("RUST_BROWSER_FRAME_MAX_PIXELS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(3_000_000);
    println!(
        "\n=== P1.3 first-frame phases (transport={}, budget={budget} px) ===",
        if shm { "shm" } else { "binary-ipc" }
    );
    println!(
        "{:<12} {:<12} {:>8} {:>9} {:>7} {:>8} {:>8} {:>8} {:>9} {:>9}",
        "requested", "delivered", "paint", "readback", "diff", "publish", "consume", "e2e",
        "contentRSS", "browserRSS"
    );

    for (w, h) in SIZES {
        let row = measure(&exe, w, h);
        let Some((dw, dh)) = row.delivered else {
            panic!("no frame delivered at {w}x{h}");
        };
        let capped = if (dw, dh) == (w, h) { "" } else { " (capped)" };
        let rss = |v: Option<f64>| v.map_or_else(|| "n/a".to_string(), |m| format!("{m:.0}M"));
        println!(
            "{:<12} {:<12} {:>7}us {:>8}us {:>6}us {:>7}us {:>7}us {:>7}us {:>9} {:>9}",
            format!("{w}x{h}"),
            format!("{dw}x{dh}{capped}"),
            row.paint_us,
            row.readback_us,
            row.diff_us,
            row.publish_us,
            row.consume_us,
            row.e2e_us,
            rss(row.content_rss_mb),
            rss(row.browser_rss_mb),
        );
        if shm {
            assert!(
                row.paint_us > 0 && row.readback_us > 0,
                "shared-memory frame at {w}x{h} must carry phase timings"
            );
            assert!(
                row.e2e_us > 0,
                "shared-memory frame at {w}x{h} must carry a capture timestamp"
            );
        }
    }
    println!(
        "\nNote: paint/readback are first-paint costs; texture upload and steady-state FPS \
         need the egui loop / a graphical session.\n"
    );
}
