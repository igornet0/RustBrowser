# P1 / P1.1 / P1.2 Benchmarks

**Date:** 2026-11-22
**Build:** release `cargo test -p browser-ipc --release` (+ debug numbers for context)
**Rule:** measured numbers only; GUI process CPU/RAM still partly manual.

---

## P0 rendering optimizations — implemented and measured

P0 replaced the JSON+base64 frame channel with a binary raw-RGBA channel and
moved frame reading off the UI thread. This section records the transport
numbers that changed. (The other P0 items — reader thread, backpressure, input
coalescing, zero-copy upload, idle-wake — are structural; their effects show up
as UI-thread responsiveness and dropped-frame counts rather than socket RTT.)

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
| `frame_uploads` | UI `page_backend.rs` | RGBA→texture uploads (every 60) |
| `dropped` | content | frames skipped while a frame is already in flight |

Run with `RUST_LOG=debug` to see them. `dropped` also accrues when a frame is
skipped because the previous one has not been acked (single-frame-in-flight).

### GUI / process (manual checklist — still to fill locally)

| Metric | Status |
|--------|--------|
| Browser cold start | fill locally |
| Content startup (Hello→Ready) | integration test passes (v7); wall-clock fill locally |
| First frame / nav→first frame | fill locally (expect dominated by Servo readback, not IPC) |
| CPU Browser / Content | fill via Activity Monitor |
| RAM Browser / Content | fill via Activity Monitor |
| RAM per tab | RGBA buffer is released after texture upload; verify via Activity Monitor |

---

## How to re-run

```bash
# transport RTT + throughput (debug and release)
cargo test -p browser-ipc --lib -- --nocapture binary_frame_ipc_throughput frame_ipc_throughput_sample heartbeat_roundtrip_latency_sample
cargo test -p browser-ipc --release --lib -- --nocapture binary_frame_ipc_throughput frame_ipc_throughput_sample heartbeat_roundtrip_latency_sample

# real content-process isolation / handshake (needs a built binary)
cargo build -p browser-app
cargo test -p browser-core --test p1_process -- --ignored --nocapture
```
