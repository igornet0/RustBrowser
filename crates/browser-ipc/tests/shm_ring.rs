//! P1.2 shared-memory frame ring: correctness, backpressure, staleness and
//! cross-process behaviour.
//!
//! Run the cross-process case with `--ignored` (it re-executes this test binary
//! as the writer process).

use browser_core::TabId;
use browser_ipc::shm::{segment_name, FrameKind, FrameRing, PublishError};
use std::process::Command;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn unique_name(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    // Darwin shm names are limited to 30 bytes.
    segment_name(std::process::id(), u64::from(nanos) ^ (tag.len() as u64))
}

fn tab() -> TabId {
    TabId(Uuid::new_v4())
}

#[test]
fn ring_publish_take_roundtrip() {
    let name = unique_name("roundtrip");
    let ring = FrameRing::create(&name, 2, 64 * 1024).expect("create");
    let t = tab();

    let full: Vec<u8> = (0..16 * 16 * 4).map(|i| (i % 251) as u8).collect();
    let counter = ring
        .publish(7, 11, FrameKind::Full, t, 0, 0, 16, 16, &full, Duration::ZERO)
        .expect("publish full");
    assert_eq!(counter, 1);

    let mut out = Vec::new();
    let frame = ring.take(counter, 7, &mut out).expect("take full");
    assert_eq!(frame.kind, FrameKind::Full);
    assert_eq!(frame.tab, t);
    assert_eq!((frame.width, frame.height), (16, 16));
    assert_eq!(frame.sequence, 11);
    assert_eq!(out, full);

    let rect: Vec<u8> = (0..4 * 4 * 4).map(|i| 255 - (i % 200) as u8).collect();
    let counter = ring
        .publish(7, 12, FrameKind::Rect, t, 5, 6, 4, 4, &rect, Duration::ZERO)
        .expect("publish rect");
    let frame = ring.take(counter, 7, &mut out).expect("take rect");
    assert_eq!(frame.kind, FrameKind::Rect);
    assert_eq!((frame.x, frame.y, frame.width, frame.height), (5, 6, 4, 4));
    assert_eq!(out, rect);

    let (w, r) = ring.counters();
    assert_eq!((w, r), (2, 2));
}

#[test]
fn ring_rejects_wrong_generation() {
    let name = unique_name("gen");
    let ring = FrameRing::create(&name, 2, 4096).expect("create");
    let counter = ring
        .publish(3, 1, FrameKind::Full, tab(), 0, 0, 1, 1, &[1, 2, 3, 4], Duration::ZERO)
        .expect("publish");
    let mut out = Vec::new();
    assert!(ring.take(counter, 4, &mut out).is_none());
    assert!(ring.take(counter, 3, &mut out).is_some());
}

#[test]
fn ring_backpressure_then_stale_slot() {
    let name = unique_name("stale");
    let ring = FrameRing::create(&name, 2, 4096).expect("create");
    let t = tab();
    let pixels = [9u8; 16];

    let c1 = ring
        .publish(1, 1, FrameKind::Full, t, 0, 0, 2, 2, &pixels, Duration::ZERO)
        .expect("publish 1");
    let c2 = ring
        .publish(1, 2, FrameKind::Full, t, 0, 0, 2, 2, &pixels, Duration::ZERO)
        .expect("publish 2");
    // Both slots are unread: a third publish must not block the content loop.
    let started = Instant::now();
    assert_eq!(
        ring.publish(1, 3, FrameKind::Full, t, 0, 0, 2, 2, &pixels, Duration::from_millis(2)),
        Err(PublishError::Busy)
    );
    assert!(started.elapsed() < Duration::from_millis(250));

    // Consume the first frame, then publish again: the new frame reuses c1's
    // slot, so the stale notification for c1 must be rejected.
    let mut out = Vec::new();
    assert!(ring.take(c1, 1, &mut out).is_some());
    let c3 = ring
        .publish(1, 3, FrameKind::Full, t, 0, 0, 2, 2, &pixels, Duration::ZERO)
        .expect("publish 3");
    assert_eq!(c3, c1 + 2);
    assert!(ring.take(c1, 1, &mut out).is_none(), "stale slot must not decode");
    assert!(ring.take(c2, 1, &mut out).is_some());
    assert!(ring.take(c3, 1, &mut out).is_some());
}

#[test]
fn ring_oversized_frame_is_reported() {
    let name = unique_name("oversize");
    let ring = FrameRing::create(&name, 2, 4096).expect("create");
    let pixels = vec![0u8; 4097];
    assert_eq!(
        ring.publish(1, 1, FrameKind::Full, tab(), 0, 0, 32, 32, &pixels, Duration::ZERO),
        Err(PublishError::TooLarge(4097))
    );
}

#[test]
fn ring_reopen_rewinds_writer_counter() {
    let name = unique_name("reopen");
    let owner = FrameRing::create(&name, 2, 4096).expect("create");
    {
        let writer = FrameRing::open(&name).expect("writer attach");
        for i in 0..2u64 {
            writer
                .publish(1, i + 1, FrameKind::Full, tab(), 0, 0, 1, 1, &[7; 4], Duration::ZERO)
                .expect("publish");
        }
    }
    let mut out = Vec::new();
    assert!(owner.take(1, 1, &mut out).is_some());
    assert!(owner.take(2, 1, &mut out).is_some());

    // A restarted writer continues after the reader, so counters never collide.
    let writer = FrameRing::open(&name).expect("writer reattach");
    let counter = writer
        .publish(2, 3, FrameKind::Full, tab(), 0, 0, 1, 1, &[8; 4], Duration::ZERO)
        .expect("publish after rewind");
    assert_eq!(counter, 3);
    assert!(owner.take(1, 1, &mut out).is_none(), "old generation rejected");
    assert!(owner.take(counter, 2, &mut out).is_some());
    drop(writer);
    // Owner still owns the name: dropping it unlinks the segment.
    drop(owner);
    assert!(FrameRing::open(&name).is_err(), "creator unlinks on drop");
}

#[test]
fn ring_open_missing_segment_fails_cleanly() {
    let name = unique_name("missing");
    let err = FrameRing::open(&name).expect_err("must fail");
    assert!(
        err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error().is_some(),
        "unexpected error: {err}"
    );
}

/// Child half of [`ring_survives_writer_process_exit`]: publishes two frames/// and exits without dropping the mapping (simulating a content crash).
#[test]
#[ignore]
fn shm_child_publish() {
    let Ok(name) = std::env::var("RB_SHM_CHILD_NAME") else {
        return;
    };
    let tab = TabId(Uuid::parse_str(&std::env::var("RB_SHM_CHILD_TAB").unwrap()).unwrap());
    let ring = FrameRing::open(&name).expect("child open");
    let pixels = vec![0xABu8; 32 * 32 * 4];
    let c1 = ring
        .publish(1, 1, FrameKind::Full, tab, 0, 0, 32, 32, &pixels, Duration::from_millis(5))
        .expect("child publish 1");
    let c2 = ring
        .publish(1, 2, FrameKind::Rect, tab, 4, 4, 8, 8, &pixels[..8 * 8 * 4], Duration::from_millis(5))
        .expect("child publish 2");
    println!("CHILD_COUNTERS {c1} {c2}");
    std::process::exit(0);
}

#[test]
fn ring_survives_writer_process_exit() {
    let name = unique_name("xproc");
    let ring = FrameRing::create(&name, 2, 64 * 1024).expect("create");
    let t = tab();
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .args(["--exact", "shm_child_publish", "--ignored", "--nocapture"])
        .env("RB_SHM_CHILD_NAME", &name)
        .env("RB_SHM_CHILD_TAB", t.to_string())
        .output()
        .expect("spawn child");
    assert!(
        out.status.success(),
        "child failed: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    // The child exited without unmapping; the parent mapping still sees the
    // published pixels and can consume both frames.
    let mut pixels = Vec::new();
    let f1 = ring.take(1, 1, &mut pixels).expect("frame 1");
    assert_eq!(f1.tab, t);
    assert_eq!(f1.len, 32 * 32 * 4);
    assert!(pixels.iter().all(|b| *b == 0xAB));
    let f2 = ring.take(2, 1, &mut pixels).expect("frame 2");
    assert_eq!(f2.kind, FrameKind::Rect);
    assert_eq!((f2.x, f2.y, f2.width, f2.height), (4, 4, 8, 8));
}

/// Soak: a producer and a consumer race for a few thousand frames. Every
/// successful take must contain a coherent frame (seqlock re-check), stale
/// notifications must be dropped, and the writer must never block.
#[test]
fn ring_soak_no_torn_frames() {
    let name = unique_name("soak");
    let ring = std::sync::Arc::new(FrameRing::create(&name, 2, 256 * 256 * 4).expect("create"));
    let t = tab();
    let (w, h) = (256u32, 256u32);
    let len = (w as usize) * (h as usize) * 4;
    let frames = 1500u64;

    let producer = {
        let ring = ring.clone();
        std::thread::spawn(move || {
            let mut ok = 0u64;
            let mut skipped = 0u64;
            let mut pixels = vec![0u8; len];
            for seq in 1..=frames {
                for (i, b) in pixels.iter_mut().enumerate() {
                    *b = ((seq as usize * 31 + i) % 251) as u8;
                }
                match ring.publish(
                    1,
                    seq,
                    FrameKind::Full,
                    t,
                    0,
                    0,
                    w,
                    h,
                    &pixels,
                    Duration::from_millis(2),
                ) {
                    Ok(_) => ok += 1,
                    Err(PublishError::Busy) => skipped += 1,
                    Err(e) => panic!("publish failed: {e}"),
                }
            }
            (ok, skipped)
        })
    };

    let mut out = Vec::new();
    let mut consumed = 0u64;
    let mut stale = 0u64;
    while !producer.is_finished() {
        let (write, read) = ring.counters();
        for counter in (read + 1)..=write {
            match ring.take(counter, 1, &mut out) {
                Some(frame) => {
                    let seq = frame.sequence as usize;
                    assert_eq!(out.len(), len);
                    for i in (0..len).step_by(1024).chain([len - 1]) {
                        assert_eq!(
                            out[i] as usize,
                            (seq * 31 + i) % 251,
                            "torn frame seq={seq} at byte {i}"
                        );
                    }
                    consumed += 1;
                }
                None => stale += 1,
            }
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    let (published, skipped) = producer.join().expect("producer");
    let (write, read) = ring.counters();
    for counter in (read + 1)..=write {
        if ring.take(counter, 1, &mut out).is_some() {
            consumed += 1;
        }
    }
    println!(
        "soak: published={published} skipped={skipped} consumed={consumed} stale={stale}"
    );
    assert_eq!(published + skipped, frames, "every frame is published or skipped");
    assert!(published > 0 && consumed > 0);
    assert!(consumed <= published);
}

/// P1.3: the ring must accept frames larger than the binary socket ceiling.
/// Full 5120×2880 is ~56 MiB per slot, > the 16 MiB `MAX_MESSAGE_SIZE`.
#[test]
fn accepts_slot_capacity_above_socket_limit() {
    let cap: usize = 5120 * 2880 * 4;
    assert!(cap > browser_ipc::MAX_MESSAGE_SIZE);
    let name = unique_name("bigslot");
    let ring = FrameRing::create(&name, 2, cap).expect("create big ring");
    assert_eq!(ring.slot_capacity(), cap);
    assert_eq!(ring.slots(), 2);
}
