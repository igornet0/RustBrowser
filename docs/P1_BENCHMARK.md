# P1 / P1.1 / P1.2 Benchmarks

**Date:** 2026-11-22
**Build:** release `cargo test -p browser-ipc --release` (+ debug numbers for context)
**Rule:** measured numbers only; GUI process CPU/RAM still partly manual.

---

## P0 rendering optimizations — implemented and measured

P0 replaced the JSON+base64 frame channel with a binary raw-RGBA channel and
moved frame reading off the UI thread. This section records the transport
numbers that changed. (The other P0 items — reader thread, backpressure, input
coalescing, upload without per-pixel conversion, idle-wake — are structural; their
effects show up as UI-thread responsiveness and dropped-frame counts rather than
socket RTT.)

### Frame transport: before (JSON+base64) vs after (binary raw RGBA)

Same Unix-socket round-trip harness (`send frame → recv → ack`), 5 frames each,
`serde_json` of `FrameBuffer.rgba: Vec<u8>` uses base64 (~1.33× raw) in the old
path; the new path writes the raw RGBA after a 60-byte binary header.

**Release build** (`cargo test -p browser-ipc --release`):

| Resolution | Raw bytes/frame | JSON+base64 avg | Binary avg | Binary p95 | Speedup |
|------------|-----------------|-----------------|------------|------------|---------|
| 1280×720   | 3 686 400      | ~9.5 ms         | **~4.7 ms** | ~6.6 ms    | ~2.0× |
| 1920×1080  | 8 294 400      | ~17.5 ms        | **~5.6 ms** | ~6.8 ms    | ~3.2× |
| 2560×1440  | 14 745 600     | **cannot send** (19.6 MiB > 16 MiB cap) | **~8.3 ms** | ~10.2 ms | enables Retina |

Binary throughput ≈ 745 MB/s (720p), 1.42 GB/s (1080p), 1.70 GB/s (1440p).

**Debug build** (for contrast — base64 serde dominates in debug):

| Resolution | JSON+base64 avg | Binary avg |
|------------|-----------------|------------|
| 800×600    | ~50.0 ms        | —          |
| 1280×720   | ~95.9 ms        | ~1.50 ms   |
| 1920×1080  | ~219.6 ms       | ~3.42 ms   |
| 2560×1440  | cannot send     | ~6.66 ms   |

> The 2560×1440 (Retina) row is the deciding one: JSON+base64 exceeds the
> 16 MiB fail-closed `MAX_MESSAGE_SIZE`, so Retina was simply unsendable before
> P0; the binary channel fits it with ~4.5 MiB of headroom.

### IPC heartbeat

`cargo test -p browser-ipc heartbeat_roundtrip_latency_sample -- --nocapture`

| Metric | Debug | Release |
|--------|-------|---------|
| RTT avg (n=50) | ~16 µs | ~26 µs |

### New instrumentation (log-only metrics)

| Metric | Where | Trigger |
|--------|-------|---------|
| `readback_us` | content `content_runtime.rs` | Servo `read_to_image` duration per frame |
| `write_us` | content | `send_frame` socket write duration |
| `avg_read_us` / `bytes` | browser reader thread | rolling frame read avg (every 30 frames) |
| `frame_uploads` | UI `page_backend.rs` | RGBA→texture uploads (full + partial rects, every 60) |
| `dropped` | content | frames skipped while a frame is already in flight |
| `rect_frames` / `full_frames` | content | damage-tracked sub-rects vs full frames sent |

Run with `RUST_LOG=debug` to see them. `dropped` also accrues when a frame is
skipped because the previous one has not been acked (single-frame-in-flight).

## P1.1 Damage tracking (implemented)

Protocol v8 adds a binary sub-rect message (`RBRR` magic, 68-byte header with
`x,y,width,height`), so frames that only change part of the page send only the
changed bounding box instead of the whole viewport.

- **Detection**: the Content Process keeps the last captured RGBA buffer for the
  most recently captured tab (one buffer, bounded memory). Each capture is
  compared row-by-row; unchanged rows are rejected by `memcmp`, changed rows are
  scanned per pixel to compute a bounding box.
- **Policy**: a rect is sent only when its area is `< 1/2` of the full frame
  (otherwise header/fragmentation overhead makes a full frame cheaper). A tab
  switch or size change forces a full frame. If `read_to_image` fails the dirty
  flag is restored and the next loop retries.
- **Transport**: `FrameRect` travels as binary `RBRR`; it is acked exactly like a
  full frame (same single-frame-in-flight backpressure), and ordering is per-tab
  so a rect can never be applied over a newer full frame.
- **UI**: `pending_rects` are composited with `TextureHandle::set_partial` on top
  of the cached full-frame texture. A full frame clears any queued rects. No new
  texture is allocated per rect, so the existing "release RGBA after upload"
  memory guarantee is unchanged.

Expected effect: typing, caret blink, cursor hover and small scrolls send only
the damaged band (typically a few hundred KiB instead of 3.5–8 MiB at
1280×720…1920×1080). New counters: `rect_frames` / `full_frames` in the
`frame sent (dirty)` debug line.

Measured diff cost (`cargo test -p browser-engine --release --lib
damage_diff_cost_sample -- --ignored --nocapture`), synthetic 40 px changed band:

| Frame | diff+extract | no-change compare | bytes saved |
|-------|--------------|-------------------|-------------|
| 1280×720 | 0.35 ms | 0.6 µs | 97.2 % |
| 1920×1080 | 0.56 ms | 0.9 µs | 98.1 % |
| 2560×1440 | 0.64 ms | 1.0 µs | 98.6 % |

The diff runs in the Content Process on the same thread as `read_to_image`
(which costs an order of magnitude more), so it does not add UI-thread work.

### P0 long-load validation status

`crates/browser-ipc/tests/p0_stress.rs` drives 3 tabs, rapid focus switching,
resize and intensive scrolling through the real Content Process. It stays
`#[ignore]`d because the isolated Content Process **SIGABRTs in native
WebRender/GL on its second `paint()`** — see the root cause below: it is an
environment limitation, not a RustBrowser bug. The first frame round-trips
end-to-end (binary IPC and shared memory), and `p1_process` covers the v8
handshake with a real process.

---

## Stage 1 — SIGABRT on the second `paint()`: root cause

**Verdict: environment, not code.** The abort is `MTLCompilerService`
becoming unreachable inside this non-GUI (launchd/agent) session:

```text
thread #3, queue = 'com.apple.MTLCompilerConnectionQueue'
stop reason = abort with payload or reason
  x0 = 18 (SIGABRT), x4 -> "Unable to reach MTLCompilerService. The process is
  unavailable because the compiler is no longer active. Latest invalidation
  reason: Connection init failed at lookup with error 141 - Reentrancy avoided
  (MTLCompilerErrorFatalError)"
```

Evidence:

1. `lldb` breakpoint on `abort_with_payload` in the Content Process: the abort
   happens on Apple's `com.apple.MTLCompilerConnectionQueue`, with the Metal
   error string as payload — no Rust panic, no unwinding.
2. The same abort happens with the readback path disabled (`wv.paint()` only,
   no `read_to_image`), so it is not the framebuffer/retained-buffer lifetime.
3. An independent 10-line Swift program that only calls
   `device.makeLibrary(source:)` aborts with the identical error in this
   session — the shader compiler service is unavailable to *any* process
   started from this launchd context (`launchctl print gui/$UID` also fails
   with `141: Reentrancy avoided`).
4. The first frame renders and is delivered (both transports), which is
   consistent with a lazily-compiled second shader batch failing.

Consequences:

* Nothing in `RenderingContext` / framebuffer / thread ownership needs fixing;
  no masking workaround was added.
* `p0_stress` and any Servo/WebRender test must be run from a real graphical
  session (Terminal.app / Dock / Xcode), where `MTLCompilerService` is
  reachable. The test's doc comment now says this explicitly.
* On such a machine, re-run:
  `cargo test -p browser-ipc --test p0_stress -- --ignored --nocapture`.

---

## P1.2 — Shared-memory frame ring

Design, rollout and benchmark results: [`P1_2_SHM.md`](P1_2_SHM.md).

### GUI / process (manual checklist — still to fill locally)

| Metric | Status |
|--------|--------|
| Browser cold start | fill locally |
| Content startup (Hello→Ready) | integration test passes (v8); wall-clock fill locally |
| First frame / nav→first frame | fill locally (expect dominated by Servo readback, not IPC) |
| CPU Browser / Content | fill via Activity Monitor |
| RAM Browser / Content | fill via Activity Monitor |
| RAM per tab | RGBA buffer is released after texture upload; verify via Activity Monitor |

---

## P1.3 — phase instrumentation and adaptive slot capacity

**Date:** 2026-11-25
**Build:** `cargo test -p browser-ipc --release` (headless transport measurements)

Every shared-memory frame now reports `paint`, `readback`, `diff` and `publish`
durations in `FrameReady`; `notify` is measured Content-side and logged locally
(the wire copy is 0 because the write happens after the message is built).
Binary-IPC frames carry no timings. The Browser
records consume and capture→queue latency, and the UI records texture-upload
and capture→upload latency. All are
bounded histograms (1024 samples), logged at `RUST_LOG=debug`, and exposed as
`RemoteContentSession::frame_metrics()` / `PageBackend::ui_metrics()`.

### Adaptive shared-memory slots (headless, release)

Slot capacity now follows `RUST_BROWSER_FRAME_MAX_PIXELS` (default 3 MP = 12 MB
per slot) instead of a fixed 16 MiB, and the validation ceiling is
`MAX_FRAME_BYTES = 7680×4320×4` rather than 16 MiB. mmap is demand-paged, so
RSS follows the frames actually written, not the capacity.

| Frame | Slot capacity | Mapped (2 slots) | publish+take p50 |
|-------|---------------|------------------|------------------|
| 1280×720 | 3.5 MiB | 7.0 MiB | 0.24 ms |
| 1920×1080 | 7.9 MiB | 15.8 MiB | 0.50 ms |
| 2560×1440 | 14.1 MiB | 28.1 MiB | 0.90 ms |
| 2304×1296 (3 MP default) | 11.4 MiB | 22.8 MiB | 0.70 ms |
| 5120×2880 (opt-in) | 56.2 MiB | 112.5 MiB | 4.4 ms |

Single run per size; expect roughly ±30 % run-to-run variance (the 1280×720
case ranged 0.18–0.40 ms across runs). Treat these as order-of-magnitude, not
as a regression gate.

Decision:

* **Default stays 3 MP.** The ring itself can carry full 5K (4.4 ms for
  2×56 MB). First-frame readback is ~8–10 ms at 3 MP versus ~30–50 ms at full
  5K, and full 5K measured ~236 MiB Content + ~141 MiB Browser RSS (the ring
  alone is 112 MiB). Texture upload and steady-state FPS still need the GUI
  run.
* **Opt-in, not a hard ceiling:** `RUST_BROWSER_FRAME_MAX_PIXELS=3686400`
  removes the 1440p downscale; `14745600` removes the 5120×2880 downscale.
  The Browser derives both the slot capacity and the framebuffer cap from the
  same value, so Content and Browser stay consistent.
* **Multi-rect transport is deferred.** The current single bounding box is
  already capped at half the frame (otherwise a full frame is sent); splitting
  into several rects would add protocol/ordering surface for at most a 2×
  byte reduction on sparse damage. Revisit only if the GUI run shows
  diff/publish as the bottleneck — the new `diff_us`/`publish_us` split makes
  that directly measurable.

### First-frame phase cost per viewport (release, isolated Content Process)

A fresh Content Process per size, resized **before** the tab is created, then
one paint. This works in the sandboxed agent session where long runs abort
(`MTLCompilerService` unreachable after a few paints); it measures the costs
that scale with frame size. `paint_us` is only `WebView::paint()` (scene
enqueue) — the render + GPU→CPU copy happens inside `read_to_image`, so
`readback_us` dominates.

Full resolution (`RUST_BROWSER_FRAME_MAX_PIXELS=14745600`):

| Requested | Delivered | paint | readback | diff | publish | consume | e2e | Content RSS | Browser RSS |
|-----------|-----------|-------|----------|------|---------|---------|-----|-------------|-------------|
| 1280×720 | 1280×720 | 39 µs | 5.03 ms | 0.16 ms | 0.38 ms | 0.48 ms | 6.64 ms | 64 MiB | 9 MiB |
| 1920×1080 | 1920×1080 | 18 µs | 9.16 ms | 0.69 ms | 0.69 ms | 1.58 ms | 14.31 ms | 75 MiB | 22 MiB |
| 2560×1440 | 2560×1440 | 18 µs | 11.67 ms | 1.32 ms | 1.20 ms | 2.60 ms | 17.27 ms | 101 MiB | 42 MiB |
| 5120×2880 | 5120×2880 | 16 µs | 50.09 ms | 4.29 ms | 4.50 ms | 12.30 ms | 71.48 ms | 236 MiB | 141 MiB |

Default 3 MP cap:

| Requested | Delivered | paint | readback | diff | publish | consume | e2e | Content RSS | Browser RSS |
|-----------|-----------|-------|----------|------|---------|---------|-----|-------------|-------------|
| 1280×720 | 1280×720 | 9 µs | 4.32 ms | 70 µs | 0.27 ms | 0.49 ms | 6.48 ms | 65 MiB | 9 MiB |
| 1920×1080 | 1920×1080 | 9 µs | 6.33 ms | 0.69 ms | 0.60 ms | 1.06 ms | 10.07 ms | 76 MiB | 22 MiB |
| 2560×1440 | 2309×1299 | 12 µs | 8.45 ms | 1.11 ms | 0.84 ms | 1.79 ms | 13.56 ms | 103 MiB | 37 MiB |
| 5120×2880 | 2309×1299 | 12 µs | 9.94 ms | 1.14 ms | 1.10 ms | 1.30 ms | 13.63 ms | 89 MiB | 37 MiB |

Three runs per configuration; readback varied ±25–40 % and the full-5K e2e
ranged 47–71 ms. RSS is `ps rss` right after the first frame and includes the
test harness on the Browser side; treat it as ±20 %. **The 3 MP cap cuts
first-frame end-to-end from ~47–71 ms to ~14 ms at 5K and saves ~150 MiB in
Content and ~100 MiB in Browser RSS**, which is why it stays the default.
Diff/publish together are ~1–2 ms at 3 MP (≈10 % of e2e), so multi-rect
transport is not the next bottleneck — readback is. Steady-state FPS, scroll
and UI texture upload still require the egui loop.

Command:

```bash
RUST_BROWSER_FRAME_MAX_PIXELS=14745600 \
  cargo test -p browser-ipc --release --test p1_first_frame_phases -- --ignored --nocapture
```

### Frame pacing ceiling (code finding, not yet GUI-validated)

The automatic push path had a hard-coded 33 ms floor between dirty frames,
which caps a continuously repainting page at ~30 fps regardless of how fast the
transport is. It is now `RUST_BROWSER_FRAME_INTERVAL_MS` (default 16, clamped
8–500). Given the measured readback of 4–10 ms up to the 3 MP default, the
default now allows 60 fps at common viewports; a slow 5K readback simply spaces
captures out via the single-frame-in-flight gate. `RUST_BROWSER_FRAME_INTERVAL_MS=33`
restores the old behaviour. The GUI loop has not been validated in this
environment, so this default is the one result that still needs a desktop run.

### End-to-end harness (needs a graphical session)

```bash
cargo build -p browser-app
cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture
RUST_BROWSER_FRAME_SHM=0 cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture
```

Or run the whole acceptance set (first-frame table, SHM e2e, SHM + binary
3-tab/+5120×2880 run, and the P0 stress loop) with CPU/RSS sampling:

```bash
scripts/p1_gui_bench.sh
```

It writes per-test logs and `cpu.log` under `/tmp/rb-p1-gui-*`. `SKIP_STRESS=1`
skips the 2-minute stress loop.

The first command prints per-size frames/s, consume p50, end-to-end p50/p95 and
stale counts for 720p/1080p/1440p/5120×2880 with three tabs, scrolling and
resize. `RUST_LOG=debug` adds the Content-side phase split. The 5120×2880 row
prints the delivered size next to the request, so a downscale is visible.

---

## P1.4: presentation-aware backpressure (implemented)

The P1.3 `FrameAck` was sent as soon as the Browser reader thread resolved a
frame. That bounded frames in transport, not frames un-presented, so a slow
egui upload could fall behind while Content kept emitting damage rects.

P1.4 defers the ack until `PageBackend::paint_page_egui` has written the pixels
into the texture:

| Piece | Behaviour |
| --- | --- |
| `PresentationTracker` | one un-presented frame per tab; a newer frame supersedes and immediately acks the older sequence |
| ACK point | after full-frame upload or after draining damage rects |
| Watchdog | 250 ms: ack an un-presented frame; if it was a rect, also request a full resync |
| Content backstop | existing 500 ms in-flight expiry |
| Rect queue | `MAX_PENDING_RECTS = 8`; overflow clears the queue, releases the slot, requests a full frame |
| Protocol | `RequestFrame.full: bool` additive with `serde(default)`; still v8 |
| Close | `destroy_view` discards any un-presented frame |

Tests: `cargo test -p browser-ipc presentation` and the protocol default test.
The unit tests simulate a slow UI (frames resolving every 10 ms, presenting
every 50 ms) and assert the tracker never exceeds one entry per tab.

The 250 ms watchdog is deliberately short: an artificial 300 ms upload causes a
full resync every ~250 ms instead of blocking Content. That is the intended
failure mode — recover pixels, never wait forever. It still needs the desktop
GUI run to quantify how often the watchdog fires under real texture upload.

## P1.5: audit, stress model, and readback research

### Audit fixes

Reviewing P1.4 against the concurrent paths found three defects, all fixed:

| Defect | Fix |
| --- | --- |
| `classify_frame_inner` advanced `prev_frame` *before* `send_update`; a failed/`None` send left the damage baseline ahead of what Browser received, so the next rect was diffed against an unseen frame | `runtime.prev_frame = None` on every unsuccessful `RequestFrame`/dirty send, forcing the next capture to be a full frame |
| `last_capture_us` / `last_timings` survived a Content respawn, so a tab's latency mixed old-generation numbers | `respawn_and_restore` clears both |
| The watchdog deadline was invisible to the idle loop, which slept up to 2 s, so a hidden window's 250 ms expiry could fire late | `PresentationTracker::next_deadline()`; `next_heartbeat_in` now takes `min(heartbeat, deadline)` |

The bounded rect queue is now a shared helper (`queue_rect_bounded`,
`MAX_PENDING_RECTS`) so the UI and the stress model exercise the same code.

### Deterministic stress model

`crates/browser-ipc/tests/p1_presentation_stress.rs` models the Content
single-in-flight loop, the real `PresentationTracker`, a lossy/delayed wire,
reordering ACKs, a slow UI, tab switches, layout changes (full frames), rect
overflow and window hide/show. Over 20 s of simulated chaos per seed it asserts:

* at most one un-presented frame per tab and at most `MAX_PENDING_RECTS` queued
  rects (bounded state, no growth);
* Content keeps sending and the UI keeps presenting (no deadlock);
* after the chaos stops, every tab converges to a texture byte-identical to the
  page (no lost change).

A hidden-window test runs 10 s with no paint and confirms the watchdog alone
drains pending state, then re-shows and converges.

```bash
cargo test -p browser-ipc --test p1_presentation_stress -- --nocapture
```

This is a model, not the production loops (those need Servo and are private),
but the tracker and rect helper are the real implementations.

### Readback prototype

`crates/browser-engine/tests/readback_bench.rs` compares three CPU readback
paths on the macOS `SoftwareRenderingContext` (CGL, IOSurface-backed, Apple M4,
`GL 4.1 Metal 90.5`). The surface is cleared once; the benchmark measures
GPU→CPU transfer plus userspace copies, which scale with buffer size.

| Viewport | Bytes | `read_to_image` (clone+flip) | `read_pixels` → reused buffer | PBO + fence (double-buffered) |
| --- | --- | --- | --- | --- |
| 2304×1296 (3 MP cap) | 11.4 MiB | 2.62 ms | 0.81 ms | **0.31 ms** |
| 2560×1440 | 14.1 MiB | 3.49 ms | 1.06 ms | **0.47 ms** |
| 5120×2880 (5K) | 56.2 MiB | 14.08 ms | 4.19 ms | **1.67 ms** |

Mean over 10 iterations, release build; fence wait is ~0.01 ms because the
double buffer gives the transfer a full iteration to complete.

Findings:

* PBO and fence sync are **core in GL 4.1** even though `supported_extensions()`
  reports `GL_ARB_pixel_buffer_object` / `GL_ARB_sync` as absent. The probe must
  attempt the path, not gate on the extension string.
* The production `read_to_image` costs 8× the PBO path at 5K and ~2× at 3 MP;
  the clone + per-row flip dominate the non-GL part. At the default 3 MP cap,
  dropping the clone/flip alone saves ~1.8 ms per frame.
* PBO + fence is the only path with headroom at 5K: 1.67 ms vs the 16 ms frame
  budget, where the current path is 14 ms of the budget on transfer alone.

Recommendation: prototype the PBO path behind a flag before productionising it.
It needs a `gleam` fence handle, a double buffer, and a synchronous map/copy
step; the measured win (up to ~10 ms/frame at 5K, ~2 ms at 3 MP) is real but the
integration touches the readback → publish path, so it stays research until a
GUI run confirms the win under a real Servo paint. No async readback was merged.

```bash
# one context per process (the Metal GL driver can crash on repeated contexts)
RB_READBACK_SIZE=2304x1296 cargo test -p browser-engine --release --test readback_bench -- --ignored --nocapture
```

## How to re-run

```bash
# transport RTT + throughput (debug and release)
cargo test -p browser-ipc --lib -- --nocapture binary_frame_ipc_throughput frame_ipc_throughput_sample heartbeat_roundtrip_latency_sample
cargo test -p browser-ipc --release --lib -- --nocapture binary_frame_ipc_throughput frame_ipc_throughput_sample heartbeat_roundtrip_latency_sample

# real content-process isolation / handshake (needs a built binary)
cargo build -p browser-app
cargo test -p browser-core --test p1_process -- --ignored --nocapture

# P1.1 damage diff cost (synthetic changed band)
cargo test -p browser-engine --release --lib damage_diff_cost_sample -- --ignored --nocapture

# P1.2 shared-memory ring correctness (unit + cross-process)
cargo test -p browser-ipc --test shm_ring

# P1.2 transport benchmark: binary IPC vs shm (release)
cargo test -p browser-ipc --release --test p1_frame_bench -- --ignored --nocapture

# P1.3 adaptive slot sizing (headless, exact capacity incl. 5120×2880)
cargo test -p browser-ipc --release --test p1_frame_bench p1_adaptive_slot_bench -- --ignored --nocapture

# P1.3 end-to-end phase metrics: 4 viewports, 3 tabs, scroll+resize (GUI session)
cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture

# P1.5 deterministic presentation stress (headless, no GUI)
cargo test -p browser-ipc --test p1_presentation_stress -- --nocapture

# P1.5 readback research: one GL context per process, pick a size
RB_READBACK_SIZE=2304x1296 cargo test -p browser-engine --release --test readback_bench -- --ignored --nocapture

# P1.2 end-to-end with a real content process (needs a graphical session)
cargo test -p browser-ipc --test p1_shm_e2e -- --ignored --nocapture

# P0 long-load stress (ignored: needs a graphical session — MTLCompilerService)
cargo test -p browser-ipc --test p0_stress -- --ignored --nocapture
```
