//! P1.2 transport benchmark: binary IPC frames vs shared-memory ring.
//!
//! The app keeps a single frame in flight (ack-driven), so the number that
//! matters is the publish → consume latency of one frame, including the
//! notification message. Both transports run here as a producer thread and a
//! consumer thread over a real `UnixStream` pair / POSIX segment, which is the
//! same kernel path as the two processes.
//!
//! ```text
//! cargo test -p browser-ipc --release --test p1_frame_bench -- --ignored --nocapture
//! ```

use browser_core::TabId;
use browser_ipc::shm::{segment_name, FrameKind, FrameRing};
use browser_ipc::{ContentToBrowser, Envelope, FrameBuffer, IpcReader, IpcWriter};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const RESOLUTIONS: [(u32, u32); 3] = [(1280, 720), (1920, 1080), (2560, 1440)];

struct Stats {
    frames: usize,
    total: Duration,
    per_frame: Duration,
    p50: Duration,
    p95: Duration,
    mb_per_s: f64,
    cpu_ms: f64,
    rss_mb: f64,
    pixel_bytes: u64,
}

fn cpu_ms() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe {
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
    }
    let user = usage.ru_utime.tv_sec as f64 * 1e3 + usage.ru_utime.tv_usec as f64 / 1e3;
    let sys = usage.ru_stime.tv_sec as f64 * 1e3 + usage.ru_stime.tv_usec as f64 / 1e3;
    user + sys
}

fn rss_mb() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe {
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
    }
    // macOS reports ru_maxrss in bytes.
    usage.ru_maxrss as f64 / (1024.0 * 1024.0)
}

fn stats(frames: usize, total: Duration, mut lat: Vec<Duration>, pixel_bytes: u64, cpu0: f64, rss0: f64) -> Stats {
    lat.sort();
    let p50 = lat[lat.len() / 2];
    let p95 = lat[(lat.len() as f64 * 0.95) as usize % lat.len()];
    Stats {
        frames,
        total,
        per_frame: total / frames as u32,
        p50,
        p95,
        mb_per_s: (pixel_bytes as f64 / (1024.0 * 1024.0)) / total.as_secs_f64(),
        cpu_ms: cpu_ms() - cpu0,
        rss_mb: (rss_mb() - rss0).max(0.0),
        pixel_bytes,
    }
}

/// Binary v8 frames over a Unix socket pair (what the app uses today).
fn bench_socket(w: u32, h: u32, frames: usize) -> Stats {
    let (a, b) = UnixStream::pair().expect("socketpair");
    let mut writer = IpcWriter::new(a);
    writer.generation = 1;
    let mut reader = IpcReader::new(b);
    reader.set_read_timeout(None);
    let frame = FrameBuffer {
        width: w,
        height: h,
        rgba: vec![0x5A; (w as usize) * (h as usize) * 4],
    };
    let tab = TabId::new();
    let (tx, rx) = mpsc::channel::<()>();
    let consumer = std::thread::spawn(move || {
        for _ in 0..frames {
            let env = reader.recv_content_to_browser().expect("recv frame");
            match env.payload {
                ContentToBrowser::Frame { .. } | ContentToBrowser::FrameRect { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
            tx.send(()).expect("ack");
        }
    });

    let cpu0 = cpu_ms();
    let rss0 = rss_mb();
    let mut lat = Vec::with_capacity(frames);
    let started = Instant::now();
    for i in 0..frames {
        let t = Instant::now();
        writer
            .send_frame(0, 1, i as u64 + 1, tab, &frame)
            .expect("send frame");
        rx.recv().expect("wait consume");
        lat.push(t.elapsed());
    }
    let total = started.elapsed();
    consumer.join().expect("consumer");
    stats(
        frames,
        total,
        lat,
        frame.rgba.len() as u64 * frames as u64,
        cpu0,
        rss0,
    )
}

/// Shared-memory ring + `FrameReady` notification over a socket pair.
fn bench_shm(w: u32, h: u32, frames: usize) -> Stats {
    let name = segment_name(std::process::id(), 0xBEEF_0000 + u64::from(w));
    let ring = FrameRing::create(&name, 2, browser_ipc::MAX_MESSAGE_SIZE).expect("create ring");
    let ring = std::sync::Arc::new(ring);
    let pixels = vec![0x5A; (w as usize) * (h as usize) * 4];
    let tab = TabId::new();

    let (a, b) = UnixStream::pair().expect("socketpair");
    let mut writer = IpcWriter::new(a);
    writer.generation = 1;
    let mut reader = IpcReader::new(b);
    reader.set_read_timeout(None);

    let consumer_ring = ring.clone();
    let (tx, rx) = mpsc::channel::<()>();
    let consumer = std::thread::spawn(move || {
        let mut buf = Vec::new();
        for _ in 0..frames {
            let env = reader.recv_content_to_browser().expect("recv ready");
            let ContentToBrowser::FrameReady {
                counter,
                width,
                height,
                len,
                ..
            } = env.payload
            else {
                panic!("expected FrameReady");
            };
            let frame = consumer_ring
                .take(counter, 1, &mut buf)
                .expect("take from ring");
            assert_eq!(frame.width, width);
            assert_eq!(frame.height, height);
            assert_eq!(frame.len, len as usize);
            tx.send(()).expect("ack");
        }
    });

    let cpu0 = cpu_ms();
    let rss0 = rss_mb();
    let mut lat = Vec::with_capacity(frames);
    let started = Instant::now();
    for i in 0..frames {
        let seq = i as u64 + 1;
        let t = Instant::now();
        let counter = ring
            .publish(1, seq, FrameKind::Full, tab, 0, 0, w, h, &pixels, Duration::from_millis(8))
            .expect("publish");
        writer
            .send(&Envelope::full(
                0,
                1,
                seq,
                ContentToBrowser::FrameReady {
                    tab_id: tab,
                    counter,
                    rect: false,
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    len: pixels.len() as u32,
                },
            ))
            .expect("notify");
        rx.recv().expect("wait consume");
        lat.push(t.elapsed());
    }
    let total = started.elapsed();
    consumer.join().expect("consumer");
    stats(
        frames,
        total,
        lat,
        pixels.len() as u64 * frames as u64,
        cpu0,
        rss0,
    )
}

fn print_row(label: &str, s: &Stats) {
    println!(
        "{label:<22} {:>4}f  total {:>8.2}ms  frame {:>8.3}ms  p50 {:>8.3}ms  p95 {:>8.3}ms  {:>8.1} MiB/s  cpu {:>7.1}ms  rss +{:>5.1}MiB  moved {:>7.1}MiB",
        s.frames,
        s.total.as_secs_f64() * 1e3,
        s.per_frame.as_secs_f64() * 1e3,
        s.p50.as_secs_f64() * 1e3,
        s.p95.as_secs_f64() * 1e3,
        s.mb_per_s,
        s.cpu_ms,
        s.rss_mb,
        s.pixel_bytes as f64 / (1024.0 * 1024.0),
    );
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn p1_frame_transport_bench() {
    println!("\n=== P1.2 frame transport: binary IPC vs shared memory ===");
    println!("(single frame in flight, producer→consumer latency incl. notification)\n");
    for (w, h) in RESOLUTIONS {
        let frames = match w {
            1280 => 60,
            1920 => 40,
            _ => 24,
        };
        let socket = bench_socket(w, h, frames);
        let shm = bench_shm(w, h, frames);
        println!("-- {w}x{h} ({} MiB/frame) --", (w as u64 * h as u64 * 4) / (1024 * 1024));
        print_row("binary IPC frame", &socket);
        print_row("shm ring + notify", &shm);
        println!(
            "   speedup: {:.2}x latency, {:.2}x cpu\n",
            socket.per_frame.as_secs_f64() / shm.per_frame.as_secs_f64(),
            socket.cpu_ms / shm.cpu_ms.max(0.001),
        );
    }

    // Damage-rect case: the transport overhead dominates at small sizes.
    let (w, h) = (1280u32, 40u32);
    println!("-- 1280x40 damage rect ({} KiB/frame) --", (w as u64 * h as u64 * 4) / 1024);
    let (a, b) = UnixStream::pair().expect("socketpair");
    let mut writer = IpcWriter::new(a);
    writer.generation = 1;
    let mut reader = IpcReader::new(b);
    reader.set_read_timeout(None);
    let tab = TabId::new();
    let rgba = vec![0x33; (w as usize) * (h as usize) * 4];
    let frames = 200usize;
    let (tx, rx) = mpsc::channel::<()>();
    let consumer = std::thread::spawn(move || {
        for _ in 0..frames {
            let env = reader.recv_content_to_browser().expect("recv rect");
            assert!(matches!(env.payload, ContentToBrowser::FrameRect { .. }));
            tx.send(()).unwrap();
        }
    });
    let mut lat = Vec::new();
    let cpu0 = cpu_ms();
    let rss0 = rss_mb();
    let started = Instant::now();
    for i in 0..frames {
        let t = Instant::now();
        writer
            .send_frame_rect(0, 1, i as u64 + 1, tab, 0, 100, w, h, &rgba)
            .expect("send rect");
        rx.recv().unwrap();
        lat.push(t.elapsed());
    }
    let total = started.elapsed();
    consumer.join().unwrap();
    let s = stats(frames, total, lat, rgba.len() as u64 * frames as u64, cpu0, rss0);
    print_row("binary IPC rect", &s);

    let name = segment_name(std::process::id(), 0xBEEF_9000);
    let ring = std::sync::Arc::new(FrameRing::create(&name, 2, 1024 * 1024).expect("ring"));
    let (a, b) = UnixStream::pair().expect("socketpair");
    let mut writer = IpcWriter::new(a);
    writer.generation = 1;
    let mut reader = IpcReader::new(b);
    reader.set_read_timeout(None);
    let consumer_ring = ring.clone();
    let (tx, rx) = mpsc::channel::<()>();
    let consumer = std::thread::spawn(move || {
        let mut buf = Vec::new();
        for _ in 0..frames {
            let env = reader.recv_content_to_browser().expect("recv ready");
            let ContentToBrowser::FrameReady { counter, .. } = env.payload else {
                panic!("expected FrameReady");
            };
            consumer_ring.take(counter, 1, &mut buf).expect("take");
            tx.send(()).unwrap();
        }
    });
    let mut lat = Vec::new();
    let cpu0 = cpu_ms();
    let rss0 = rss_mb();
    let started = Instant::now();
    for i in 0..frames {
        let seq = i as u64 + 1;
        let t = Instant::now();
        let counter = ring
            .publish(1, seq, FrameKind::Rect, tab, 0, 100, w, h, &rgba, Duration::from_millis(8))
            .expect("publish");
        writer
            .send(&Envelope::full(
                0,
                1,
                seq,
                ContentToBrowser::FrameReady {
                    tab_id: tab,
                    counter,
                    rect: true,
                    x: 0,
                    y: 100,
                    width: w,
                    height: h,
                    len: rgba.len() as u32,
                },
            ))
            .expect("notify");
        rx.recv().unwrap();
        lat.push(t.elapsed());
    }
    let total = started.elapsed();
    consumer.join().unwrap();
    let s = stats(frames, total, lat, rgba.len() as u64 * frames as u64, cpu0, rss0);
    print_row("shm ring + notify", &s);

    // Backpressure: a slow consumer must make the writer skip, never stall.
    let name = segment_name(std::process::id(), 0xBEEF_A000);
    let ring = FrameRing::create(&name, 2, 4096).expect("ring");
    let mut busy = 0u32;
    let mut ok = 0u32;
    for i in 0..10u64 {
        match ring.publish(1, i + 1, FrameKind::Full, tab, 0, 0, 32, 32, &[0; 4096], Duration::ZERO) {
            Ok(_) => ok += 1,
            Err(browser_ipc::shm::PublishError::Busy) => busy += 1,
            Err(e) => panic!("{e}"),
        }
    }
    println!("\nbackpressure (2 slots, no reader): published={ok} skipped={busy}");
    assert_eq!((ok, busy), (2, 8));
}
