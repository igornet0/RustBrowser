# Build

## Requirements

- Rust ≥ 1.88
- macOS / Linux / Windows (desktop targets supported by Servo 0.5)
- C toolchain, cmake, pkg-config
- GStreamer (default media backend): macOS `brew install gstreamer libnice-gstreamer`
- macOS: Xcode command-line tools
- Windows: Visual Studio 2022 C++ tools and a Windows SDK ≥ 10.0.19041.0
  (`x86_64-pc-windows-msvc`)

Pinned stack: `servo = "=0.5.0"`, `winit` 0.30, `egui` 0.34. First build
compiles Servo / SpiderMonkey and takes a long time.

Do **not** call `Servo::setup_logging` after installing the process
`tracing` subscriber.

## Build and run

```bash
cargo build -p browser-app
cargo run -p browser-app
cargo test --workspace
```

Useful environment:

```bash
RUST_LOG=info,browser=debug cargo run -p browser-app
RUST_BROWSER_CONTENT=isolated cargo run -p browser-app
```

Default desktop rendering is in-process GPU. Isolated mode is slower (CPU
frames). VPN keys or a startup proxy force isolated mode.

## Media

Default builds enable GStreamer playback (`browser-app/media` →
`browser-engine/media` → `servo/media-gstreamer`). `<video>` / `<audio>`
need a working GStreamer install.

```bash
# macOS
brew install gstreamer libnice-gstreamer

cargo build -p browser-app
cargo run -p browser-app
```

To compile without GStreamer (dummy backend, no playback):

```bash
cargo build -p browser-app --no-default-features
```

On macOS, Servo loads plugin libraries from `<dir of the executable>/lib`.
`browser-engine` symlinks the host plugins there at startup
(`media_support::prepare_media_platform`). Search order:
`RUST_BROWSER_GST_PLUGIN_DIR`, `/opt/homebrew/lib/gstreamer-1.0`,
`/usr/local/lib/gstreamer-1.0`, the official GStreamer framework path.

`libnice-gstreamer` is a separate formula. Without it the backend refuses to
initialize. Linux uses the normal GStreamer registry.

Homebrew caveat: H.264 may decode via `gstlibav` while Servo's native
`canPlayType('video/mp4')` still returns `""`. The engine shim reports
`'maybe'` for MP4/AAC so sites still attempt playback.

## Windows IPC

Named pipes instead of Unix sockets; same protocol. Frames use a pagefile
section; `RUST_BROWSER_FRAME_SHM=0` falls back to binary IPC.

```powershell
cargo build -p browser-app
cargo run -p browser-app
cargo test -p browser-ipc --test named_pipe
```

Cross-check from macOS/Linux (verification only):

```bash
cargo install cargo-xwin
rustup target add x86_64-pc-windows-msvc
cargo xwin build -p browser-app --target x86_64-pc-windows-msvc
```

## Vendored `servo-net`

Workspace `[patch.crates-io]` points `servo-net` at `vendor/servo-net` to
raise the HTTP/2 response header list limit (YouTube and similar). Re-apply
that one-line change when bumping Servo. See `vendor/servo-net/PATCHES.md`.

## Engine limits (Servo 0.5)

- Pre-1.0 API; keep the exact pin
- Incomplete web compatibility versus Chromium / Gecko
- No Media Source Extensions. Direct media files play through GStreamer.
  YouTube watch pages use a fallback player: muxed progressive MP4/WebM when
  present, otherwise synced adaptive video+audio URLs from the innertube
  player API. Sessions that only return SABR, or that YouTube answers with
  `LOGIN_REQUIRED` / bot-check, still cannot play.
- No full embedder download-manager callback; the app uses its own HTTP client
- Proxy is applied at Content Process start, not hot-swapped

## References

- https://crates.io/crates/servo
- https://book.servo.org/embedding/overview.html
- https://book.servo.org/building/macos.html
- https://book.servo.org/building/windows.html
