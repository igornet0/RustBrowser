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

* **2 slots by default** (`RUST_BROWSER_FRAME_SHM_SLOTS=2..4`). Slot capacity is
  **adaptive**: `RUST_BROWSER_FRAME_MAX_PIXELS` (default 3 MP) × 4 bytes. With
  the default that is 12 MB per slot, so 2 slots map 24 MB of virtual address
  space. mmap is lazy, so RSS grows only with frames actually written (≈2 ×
  frame bytes for a full ring).
* **Retina opt-in**: set `RUST_BROWSER_FRAME_MAX_PIXELS=3686400` for full
  2560×1440 (14.7 MB/slot) or `14745600` for full 5120×2880 (59 MB/slot,
  ≈112 MB resident with 2 slots). The Browser derives both the ring capacity
  and the framebuffer cap from the same number, so Content and Browser agree;
  no downscale happens when the budget allows the viewport.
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

### P1.3 adaptive slot capacity (release, headless)

`cargo test -p browser-ipc --release --test p1_frame_bench p1_adaptive_slot_bench -- --ignored --nocapture`

| Frame | Slot capacity | Mapped (2 slots) | Touched | RSS growth¹ | publish+take p50 |
|-------|---------------|------------------|---------|-------------|------------------|
| 1280×720 | 3.5 MiB | 7.0 MiB | 7.0 MiB | +14.2 MiB | 0.24 ms |
| 1920×1080 | 7.9 MiB | 15.8 MiB | 15.8 MiB | +31.7 MiB | 0.50 ms |
| 2560×1440 | 14.1 MiB | 28.1 MiB | 28.1 MiB | +56.3 MiB | 0.90 ms |
| 2304×1296 (3 MP) | 11.4 MiB | 22.8 MiB | 22.8 MiB | +22.8 MiB | 0.70 ms |
| **5120×2880** | **56.2 MiB** | **112.5 MiB** | **112.5 MiB** | +225.0 MiB | **4.4 ms** |

Single run per size; expect roughly ±30 % run-to-run variance.

¹ The benchmark also holds the source and destination `Vec`s, so RSS includes
≈4 frame buffers; in the app each side holds ~2 (frame + slot copy). RSS tracks
*touched* slots, not capacity — a fixed 16 MiB slot maps 32 MiB but only costs
the frames written. Therefore adaptive capacity mainly removes virtual address
space waste and, more importantly, removes the old 16 MiB ceiling: full 5K now
round-trips through shared memory (publish+take ~4.4 ms for 2×56 MB, ~25 GiB/s).

The default stays at 3 MP because CPU readback + texture upload, not the ring,
dominate at full 5K; `RUST_BROWSER_FRAME_MAX_PIXELS` raises it when quality
matters more than the 60 fps target.

## P1.3 phase instrumentation

Every shared-memory frame now carries `FrameTimings` in `FrameReady` (additive,
`serde(default)`, protocol v8 unchanged). Binary-IPC frames have no timings;
their end-to-end latency is not reported:

| Phase | Produced by | Meaning |
|-------|-------------|---------|
| `paint_us` | Content | `WebView::paint()` |
| `readback_us` | Content | `read_context.read_to_image` |
| `diff_us` | Content | damage detection + rect extraction |
| `publish_us` | Content | `FrameRing::publish` (copy into slot) |
| `notify_us` | Content (log only) | `FrameReady` socket write; the wire copy is 0 because it is measured after the write |
| consume | Browser | `FrameRing::take` (copy out), logged as p50/p95 |
| end-to-end | Browser | `now - captured_unix_us` (capture start → UI queue) |
| upload / present | UI | `TextureHandle::set` duration; `now - captured_unix_us` at upload |

`FrameMetrics` (transport) and `UiMetrics` (upload) are always collected with
bounded 1024-sample histograms. They are logged at `RUST_LOG=debug` and exposed
as `RemoteContentSession::frame_metrics()`, `PageBackend::ui_metrics()`, and in
the end-to-end tests. A stale shared-memory notification is counted separately
(`stale`), as is a full frame superseded before the UI uploaded it (`dropped`).

### Frame pacing

The UI does **not** call `RequestFrame` per egui paint: on Retina that forces a
readback even when nothing changed and starves the content event loop. Content
instead pushes a frame when Servo reports new damage (`notify_new_frame_ready`)
and at most one frame is in flight per tab. That push path had a hard-coded
33 ms floor, i.e. a ~30 fps ceiling for any continuously repainting page, so a
60 fps target was unreachable by construction. The floor is now
`RUST_BROWSER_FRAME_INTERVAL_MS` (default 16, clamped 8–500). The default is 16
because the measured readback is ~4–10 ms up to the 3 MP default, which fits a
16 ms budget; `33` restores the old ~30 fps / lower-CPU behaviour. This is the
one pacing change that still needs a GUI run to confirm the steady-state
numbers — the readback measurement is per-frame, not a full loop.

The dirty flag and the single-frame-in-flight gate bound the work regardless of
the interval: a 5K readback (~30–50 ms) simply delays the next capture instead
of queueing stale frames. The Browser forwards the value to Content explicitly
because Content runs with `env_clear`. `RequestFrame` still exists for
automation and tests, but it bypasses the dirty check and the in-flight gate,
so it must not be driven per UI paint.

## End-to-end

`cargo test -p browser-ipc --test p1_shm_e2e -- --ignored --nocapture` starts a
real isolated Content Process, creates a tab, and asserts a frame arrives with
the ring counters at `(1, 1)` (published and consumed). It passes here for the
first frame. Multi-paint runs (`p0_stress`, `p1_e2e_metrics`) abort in a
sandboxed/agent session because `MTLCompilerService` is unreachable
(`error 141 - Reentrancy avoided`), so FPS/UI latency/scroll measurements must
be run from Terminal.app or a real desktop session.

## Rollout and rollback

| Knob | Default | Effect |
|------|---------|--------|
| `RUST_BROWSER_FRAME_SHM` | on | `0`/`off`/`false` → binary v8 frames only |
| `RUST_BROWSER_FRAME_SHM_SLOTS` | `2` | ring depth, clamped to 2–4 |
| `RUST_BROWSER_FRAME_MAX_PIXELS` | `3000000` | framebuffer/slot budget; `3686400` = full 1440p, `14745600` = full 5120×2880 |
| `RUST_BROWSER_FRAME_INTERVAL_MS` | `16` | minimum spacing between dirty-path pushes (clamped 8–500); `33` restores ~30 fps |

Failure handling is per-frame and fail-open:

* segment cannot be created → Browser logs a warning and never sets the env
  var; Content stays on binary frames;
* segment cannot be attached by Content → Content logs a warning and sends
  binary frames; the Browser still consumes both (it resolves `FrameReady`
  itself, everything else passes through);
* frame larger than a slot → that frame goes over the socket when it fits
  `MAX_MESSAGE_SIZE`, otherwise it is skipped with a warning (the budget and
  slot capacity are derived from the same knob, so this is a misconfiguration
  guard, not a normal path);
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
* `crates/browser-ipc/src/metrics.rs` — `FrameTimings`, bounded latency
  histograms, transport/UI snapshots.
* `crates/browser-ipc/src/session.rs` — ring ownership, `FrameReady` →
  `Frame`/`FrameRect` resolution, consume/e2e metrics, ack/ordering unchanged.
* `crates/browser-engine/src/content_runtime.rs` — attach at startup,
  `send_update` (ring first, socket fallback), per-phase timings.
* `crates/browser-ui/src/page_backend.rs` — upload/presentation metrics and
  dropped-frame accounting.
* `crates/browser-core/src/process_manager.rs` — `frame_shm` env plumbing and
  explicit forwarding of `RUST_BROWSER_FRAME_INTERVAL_MS` (Content runs with
  `env_clear`).
* `crates/browser-ipc/tests/shm_ring.rs` — roundtrip, generation mismatch,
  backpressure/stale slot, oversized frame, restart rewind, cross-process
  publish + writer-exit survival.
* `crates/browser-ipc/tests/p1_shm_e2e.rs` — real content process, one frame
  through the ring, metrics assertions (GUI session required).
* `crates/browser-ipc/tests/p1_first_frame_phases.rs` — fresh Content Process
  per viewport, one paint, phase-cost table (works without a long GUI run).
* `crates/browser-ipc/tests/p1_e2e_metrics.rs` — 720p/1080p/1440p/5120×2880,
  3 tabs, scroll+resize, per-size FPS/e2e table (GUI session required).
* `crates/browser-ipc/tests/p1_frame_bench.rs` — transport and adaptive-slot
  tables above.

## Not measured yet (needs a GUI session)

In this agent session the GUI route is blocked at the OS level, not just by
missing shaders: `osascript` cannot reach Terminal (`-1728`), `open` of
`/System/Applications/Utilities/Terminal.app` fails with
`kLSNoExecutableErr`, and `launchctl print gui/501` returns the same
`141: Reentrancy avoided` seen from `MTLCompilerService`. Run the commands
below from a real Terminal.app/desktop login.

* FPS / dropped frames during scrolling (end-to-end, 3 tabs) — harness ready:
  `cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture`.
* UI-thread frame latency (`NewFrameReady` → egui upload) — collected by
  `UiMetrics`; needs a real app run, not just the content-process test.
* Browser/Content CPU split via Activity Monitor (first-frame RSS is in
  `P1_BENCHMARK.md`; the transport split is in the table above).
* Readback and texture-upload cost at full 5120×2880. First-frame readback is
  measured (~30–50 ms at 5K, ~8–10 ms at the 3 MP cap; see
  `P1_BENCHMARK.md`), but steady-state readback and UI texture upload still
  require Servo/WebRender in the egui loop.

## Readback is the bottleneck: async / hardware options

The first-frame table makes the ordering unambiguous: at the 3 MP default,
`readback_us` is 8–10 ms while `diff_us` + `publish_us` together are ~1–2 ms
(≈10 % of end-to-end). Therefore:

* **Multi-rect transport stays deferred.** It would attack the 1–2 ms slice,
  not the 8–10 ms one.
* **Worker-thread diff/extract is not worth it.** The buffer is a plain
  `Vec<u8>` and could be moved, but the measured cost is already small and the
  copy into the ring (`publish`) is on the same path.
* **Worker-thread readback is not a small change.** `RenderingContext` is
  `!Send` (`Rc`, `RefCell`, `glow`), and `read_to_image` reads the GL surface
  bound to the Servo thread. Moving it off-thread needs a second GL
  context/PBO or an IOSurface handoff — i.e. the P2 zero-copy design, not a
  refactor of the current loop.
* **"Software adapter" is not the problem on macOS.** `SoftwareRenderingContext`
  calls `surfman::Connection::create_software_adapter`, but the CGL/IO-surface
  backend maps that to `create_low_power_adapter()` (only `is_low_power = true`;
  there is no CPU rasterizer). Servo therefore already renders through the
  hardware CGL context, and WebRender logs `is_software: false`. Switching to
  `WindowRenderingContext`/`OffscreenRenderingContext` would not remove the
  synchronous `read_to_image` copy; the copy is the cost, not the adapter.
* **The real fix is the zero-copy path (P2).** A `RenderingContext` that
  exposes the rendered texture (`create_texture`) and hands the Browser an
  IOSurface would remove the CPU copy and the `publish` copy entirely. That is
  gated on the GUI run confirming texture upload/presentation costs, per the
  plan, and is explicitly out of scope until those numbers exist.

### Stale-frame accounting (what is and is not bounded)

Full frames are bounded: `PageBackend` keeps one `frames[tab]` and one texture
version, so a newer full frame replaces an un-uploaded one (counted as
`dropped`). Damage rects are different: `pending_rects[tab]` is a `Vec` that is
drained on the egui paint, and every rect is needed to reconstruct the frame,
so they cannot be dropped without leaving stale pixels. P1.4 closes this gap
(see below): the ack is now deferred until the UI applies the frame, so Content
keeps at most one un-presented frame per tab and the rect queue is bounded by
construction. A `MAX_PENDING_RECTS` safety net turns any residual backlog into
a full-frame resync instead of unbounded growth.

### P1.4: presentation-aware backpressure

The P1.3 ack was sent by the Browser reader thread as soon as a frame was
resolved, so it bounded frames *in transport*, not frames *un-presented*. A
slow egui upload could fall behind while Content kept producing damage rects.

P1.4 moves the ack to the moment the UI has actually written the pixels into
the texture:

* `PresentationTracker` (`crates/browser-ipc/src/presentation.rs`) holds at
  most one un-presented frame per tab. `resolve` records it; a newer frame
  supersedes the older one and immediately acks the older sequence so Content
  is never left waiting on a frame the UI will never apply.
* `PageBackend::paint_page_egui` calls `ack_presented(tab)` after a full-frame
  upload or after draining damage rects. Content's single in-flight slot is
  only released at that point.
* A 250 ms watchdog (`DEFAULT_ACK_TIMEOUT`) acks a frame the UI never presents
  (hidden window, background tab) so Content cannot stall. If the expired frame
  was a damage rect, it also sends `RequestFrame { full: true }`; Content drops
  its damage baseline (`prev_frame = None`) and emits a clean full frame, so the
  un-applied change is recovered rather than lost.
* Content keeps its own 500 ms in-flight expiry as the hard backstop if the ack
  or resync message is lost.
* `pending_rects[tab]` is capped at `MAX_PENDING_RECTS = 8`. On overflow the
  queue is cleared, the pending frame is discarded (releasing the slot), and a
  full resync is requested — no stale pixels, no double in-flight.
* `destroy_view` discards any un-presented frame before closing the tab.

The `RequestFrame.full` flag is additive with `#[serde(default)]`, so the
protocol stays at v8 and older peers treat it as `false`. The tracker is
covered by unit tests (`slow_ui_never_accumulates`, `newer_frame_supersedes_older`,
`timeout_acks_and_resyncs_rect`, `discard_releases_without_counting_presentation`),
and the default-deserialization of `full` by `request_frame_without_full_flag_defaults_false`.

The 250 ms watchdog means a genuinely stalled UI (e.g. an artificial 300 ms
upload) will cause a full resync roughly every 250 ms rather than freezing
Content. That is the intended failure mode: recover the pixels, never block.

Until then the default 3 MP cap is the lever that keeps readback under the
16 ms frame budget at common viewports.

### P1.5: audit fixes and stress model

Three P1.4 defects were found in review and fixed:

* `classify_frame_inner` advanced `prev_frame` before `send_update`. A failed or
  skipped send left the damage baseline ahead of what Browser received, so the
  next rect was diffed against a frame the UI never got. Every unsuccessful
  send now sets `prev_frame = None`, forcing a full frame.
* `last_capture_us` / `last_timings` were not cleared on a Content respawn, so a
  tab's latency mixed old-generation numbers. `respawn_and_restore` now clears
  them.
* The watchdog deadline was invisible to the idle sleep (up to 2 s), so a hidden
  window's 250 ms expiry could fire late. `PresentationTracker::next_deadline()`
  is now folded into `next_heartbeat_in()` via `min`.

The bounded rect queue is a shared helper (`queue_rect_bounded`,
`MAX_PENDING_RECTS`) used by both `PageBackend` and the stress model.

`crates/browser-ipc/tests/p1_presentation_stress.rs` models the Content
single-in-flight loop, the real `PresentationTracker`, a lossy/delayed wire,
reordering ACKs, a slow UI, tab switches, layout changes, rect overflow and
window hide/show. It asserts bounded pending state (≤ 1 per tab, ≤ 8 rects), no
deadlock under a slower UI, and byte-exact convergence after the chaos stops.
A hidden-window run confirms the watchdog drains pending state with no paint.

### Readback: PBO + fence prototype

A headless benchmark (`crates/browser-engine/tests/readback_bench.rs`) measured
the CPU readback paths on the macOS CGL/IOSurface context (Apple M4, GL 4.1
Metal). At 3 MP the production `read_to_image` takes 2.62 ms, a reused-buffer
`read_pixels` 0.81 ms, and a double-buffered PBO + fence 0.31 ms. At 5K the
numbers are 14.08 / 4.19 / 1.67 ms. The clone + vertical flip inside
`read_to_image` are most of the non-GL cost. PBO/fence are core GL 4.1 even
though the extension string omits them, so the probe must attempt the path.

The win is real (≈ 2 ms/frame at 3 MP, ≈ 12 ms at 5K) but integrating it touches
the readback → publish path, so it stays a prototype until a GUI run confirms it
under a real Servo paint. Nothing async was merged. Details and the full table
are in `docs/P1_BENCHMARK.md` (P1.5).

