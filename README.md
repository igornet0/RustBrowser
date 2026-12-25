# Rust Browser

Desktop browser powered by Servo.

## Features

- Servo HTML/CSS/JS rendering
- GStreamer `<video>` / `<audio>` playback, with a YouTube fallback player
- GPU in-process rendering by default; isolated Content Process via `RUST_BROWSER_CONTENT=isolated`
- Tabs, zoom, history, bookmarks, downloads, session restore
- Containers (profiles) with separate storage and optional per-container VPN
- VPN via SSC / sing-box (proxy mode per container, optional system TUN)
- Headless automation API with multi-account sessions
- DeepSeek plugin for signed-in chat automation

## Architecture

```
Browser UI (winit + egui)
    ↓
Browser Controller / Core
    ↓
Engine backend (in-process Servo, or Content Process + IPC)
    ↓
Servo 0.5.0
```

Docs: [docs/README.md](docs/README.md).

## Requirements

- Rust ≥ 1.88
- macOS / Linux / Windows
- See [docs/BUILD.md](docs/BUILD.md)

## Build

```bash
cargo build -p browser-app
```

First build compiles Servo and takes a long time.

Packaging and icons: [docs/PACKAGING.md](docs/PACKAGING.md).

## Run

```bash
cargo run -p browser-app
```

## Development

```bash
cargo check --workspace
cargo test --workspace
RUST_LOG=info,browser=debug cargo run -p browser-app
```

## Roadmap

See [docs/ROADMAP.md](docs/ROADMAP.md).

## Branding

Assets live in `assets/`:

| File | Use |
|------|-----|
| `icon.png` | Embedded application/window icon and splash icon |
| `icons/windows/app.ico` | Windows PE resource (taskbar/Explorer) |
| `icons/macos/AppIcon.icns` | macOS `.app` bundle icon (Dock/Cmd+Tab) |
| `icons/linux/*/app.png` | Linux hicolor icons for the desktop entry |
| `logo.png` / `logo-256.png` | Source brand artwork |
