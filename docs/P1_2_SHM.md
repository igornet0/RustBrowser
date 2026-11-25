# P1.2 — Shared-memory frame ring

## Design

`crates/browser-ipc/src/shm.rs` implements a POSIX (`shm_open` + `mmap`)
segment shared by Browser and Content:

```text
header (4 KiB): magic/version/slots/slot_capacity/data_off/total_len
                write_counter AtomicU64, read_counter AtomicU64
slot table:     slots × 64 B {counter, generation, tab, kind, x,y,w,h,len,seq}
payloads:       slots × slot_capacity bytes
```

* **2 slots by default** (`RUST_BROWSER_FRAME_SHM_SLOTS=2..4`), each sized for
  the largest frame the v8 socket path can carry (`MAX_MESSAGE_SIZE` = 16 MiB,
  so 2560×1440 fits). mmap is lazy, so RSS grows with frames actually written.
* **Writer (Content)**: waits only while `write - read >= slots`
  (backpressure), fills a slot, publishes with a `Release` store of the slot
  counter, then sends a ~120 byte `ContentToBrowser::FrameReady { counter,
  rect, x, y, w, h, len }` notification. If the ring stays full for 8 ms the
  frame is **skipped** (it is stale by definition), never blocking the Servo
  loop.
* **Reader (Browser)**: validates the notification (`len == w*h*4`, origin),
  locates `counter % slots`, re-checks the counter after copying (seqlock
  style, detects torn reads), then advances `read_counter` with `fetch_max`.
  A reused slot is dropped — the newer frame supersedes it.
* **Full frames and damage rects** both use the ring (`kind` in slot metadata).
* **Lifetime**: the Browser owns the name and `shm_unlink`s on session drop.
  Content attaches by name at startup, so a restarted Content process
  re-attaches to the same segment and rewinds `write_counter` to
  `read_counter`; a crashed Content process simply leaves the mapping to the
  OS — the Browser still reads the last published frames and keeps working.
* **Protocol**: unchanged v8. `FrameReady` is additive and only emitted when
  the ring is attached; `RUST_BROWSER_FRAME_SHM=0` restores the binary path
  bit-for-bit. The ring name is passed to Content via
  `RUST_BROWSER_FRAME_SHM` in `ContentProcessManager::spawn_with_id`.

## Measured (release, producer→consumer, single frame in flight)

`cargo test -p browser-ipc --release --test p1_frame_bench -- --ignored --nocapture`

| Frame | Binary IPC | SHM ring + notify | Speedup |
|-------|-----------|-------------------|---------|
| 1280×720 (3.5 MiB) | 2.096 ms, 137 ms CPU | **0.269 ms, 15.5 ms CPU** | 7.8× / 8.9× |
| 1920×1080 (7.9 MiB) | 4.818 ms, 199 ms CPU | **0.564 ms, 22.1 ms CPU** | 8.5× / 9.0× |
| 2560×1440 (14.1 MiB) | 8.459 ms, 210 ms CPU | **1.134 ms, 27.1 ms CPU** | 7.5× / 7.7× |
| 1280×40 rect (200 KiB) | 0.101 ms | **0.017 ms** | 5.9× |

Notes:

* "CPU" is `getrusage` user+sys of the two transport threads over the whole
  run (both sides live in the benchmark process; the syscall path is the same
  as with two processes).
* Pixel bytes copied: socket path = 2 kernel copies + 2 user copies per frame;
  ring path = 1 user copy on each side (write into the slot, copy out).
  Throughput at 1080p: 1.6 GiB/s (socket) vs 14 GiB/s (ring).
* RSS delta measured: 1080p +8.0 MiB (socket) vs +15.8 MiB (ring, 2 slots);
  1440p +12.3 MiB vs +28.2 MiB. The ring trades RAM for latency/copy removal;
  `RUST_BROWSER_FRAME_SHM=0` or `..._SLOTS=2` bounds it.
* Backpressure test: with 2 unread slots and no reader, publishes 2 frames and
  skips 8 (`PublishError::Busy`), never blocks.

## End-to-end

`cargo test -p browser-ipc --test p1_shm_e2e -- --ignored --nocapture` starts a
real isolated Content Process, creates a tab, and asserts a frame arrives with
the ring counters at `(1, 1)` (published and consumed). It passes here for the
first frame; the second paint aborts on the Metal issue above, so FPS/UI
latency/scroll measurements still need a graphical session.

## Rollout and rollback

| Knob | Default | Effect |
|------|---------|--------|
| `RUST_BROWSER_FRAME_SHM` | on | `0`/`off`/`false` → binary v8 frames only |
| `RUST_BROWSER_FRAME_SHM_SLOTS` | `2` | ring depth, clamped to 2–4 |

Failure handling is per-frame and fail-open:

* segment cannot be created → Browser logs a warning and never sets the env
  var; Content stays on binary frames;
* segment cannot be attached by Content → Content logs a warning and sends
  binary frames; the Browser still consumes both (it resolves `FrameReady`
  itself, everything else passes through);
* frame larger than a slot → that frame goes over the socket;
* ring full (reader behind) → frame skipped and counted in `dropped_frames`;
* slot reused before the reader copies → notification dropped, ack still sent,
  newer frame wins (no stall);
* Browser/Content crash → OS reclaims the mapping; the Browser unlinks the
  name on session drop, and a restarted Content re-attaches to the same
  segment with a rewound counter.

Isolation is unchanged: the segment is created by the Browser, opened
`O_RDWR` by the content process only, contains pixels and frame metadata, and
is unlinked by its owner. No new file descriptors cross the process boundary
(the name travels via the child environment).

## Files and tests

* `crates/browser-ipc/src/shm.rs` — segment create/open, atomic handshake,
  publish/take, backpressure, Drop/unlink.
* `crates/browser-ipc/src/session.rs` — ring ownership, `FrameReady` →
  `Frame`/`FrameRect` resolution, ack/ordering unchanged.
* `crates/browser-engine/src/content_runtime.rs` — attach at startup and
  `send_update` (ring first, socket fallback).
* `crates/browser-core/src/process_manager.rs` — `frame_shm` env plumbing.
* `crates/browser-ipc/tests/shm_ring.rs` — roundtrip, generation mismatch,
  backpressure/stale slot, oversized frame, restart rewind, cross-process
  publish + writer-exit survival.
* `crates/browser-ipc/tests/p1_shm_e2e.rs` — real content process, one frame
  through the ring (GUI session required).
* `crates/browser-ipc/tests/p1_frame_bench.rs` — the table above.

## Not measured yet (needs a GUI session)

* FPS / dropped frames during scrolling (end-to-end, 3 tabs).
* UI-thread frame latency (`NewFrameReady` → egui upload).
* Browser/Content CPU split via Activity Monitor (the transport split is in the
  table above).
* 1440p Retina (5120×2880) does not fit either transport today: it exceeds
  `MAX_MESSAGE_SIZE` (16 MiB) and `MAX_FRAME_BYTES`. Raising that limit is a
  separate change (and would need a bigger slot capacity).

