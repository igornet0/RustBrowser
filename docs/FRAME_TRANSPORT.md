# Frame transport (isolated mode)

Used only when Servo runs in a Content Process. The default desktop GPU path
does not copy frames over IPC.

Protocol: `PROTOCOL_VERSION = 8`. Control messages are length-prefixed JSON.
Pixel frames are binary RGBA, or a shared-memory ring plus a small `FrameReady`
notification.

## Shared-memory ring

`crates/browser-ipc/src/shm.rs`: POSIX `shm_open` + `mmap` on Unix; Windows
uses a pagefile-backed section (`Local\rb-fr-…`).

- Default **2 slots** (`RUST_BROWSER_FRAME_SHM_SLOTS=2..4`)
- Slot capacity follows `RUST_BROWSER_FRAME_MAX_PIXELS` (default 3 MP × 4 bytes)
- Content publishes; Browser copies out, seqlock-style counter check
- Full frames and damage rects both use the ring
- Browser owns the name and unlinks on session drop
- Restarted Content re-attaches and rewinds its write counter

`RUST_BROWSER_FRAME_SHM=0` falls back to binary IPC frames.

## Pacing and backpressure

Content pushes a frame when Servo reports damage, at most one in flight per
tab. Default interval: `RUST_BROWSER_FRAME_INTERVAL_MS=16` (clamped 8–500).
`33` restores the older ~30 fps / lower-CPU behaviour.

The Browser acks after the UI has uploaded pixels (`PresentationTracker`).
A 250 ms watchdog acks frames the UI never presents (hidden window) and
requests a full resync if a damage rect was dropped. `pending_rects` is capped
at 8; overflow forces a full-frame resync.

## Knobs

| Knob | Default | Effect |
|------|---------|--------|
| `RUST_BROWSER_FRAME_SHM` | on | `0` / `off` / `false` → binary frames |
| `RUST_BROWSER_FRAME_SHM_SLOTS` | `2` | ring depth, clamped 2–4 |
| `RUST_BROWSER_FRAME_MAX_PIXELS` | `3000000` | framebuffer / slot budget; raise for full Retina / 5K |
| `RUST_BROWSER_FRAME_INTERVAL_MS` | `16` | min spacing between dirty-path pushes |

The default 3 MP cap keeps CPU readback inside a 16 ms budget on common
viewports. Full 5120×2880 needs a higher pixel budget and is slower.

## Bottleneck

At the 3 MP default, readback dominates transport. The SHM ring removes extra
copies versus sockets; it does not remove `read_to_image`. A zero-copy GPU
handoff is future work.

## Tests

```bash
cargo test -p browser-ipc --test shm_ring
cargo test -p browser-ipc --release --test p1_frame_bench -- --ignored --nocapture
cargo test -p browser-ipc --test p1_shm_e2e -- --ignored --nocapture
```

GUI FPS / scroll measurements need a real desktop session (Metal / display).
