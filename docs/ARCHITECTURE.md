# Architecture

Rust Browser is a Servo 0.5 desktop shell. Chrome is `winit` + `egui`. Page
content is Servo. Persistence lives in `browser-profile`. VPN is a per-container
SSC / sing-box instance.

## Layering

```
Browser UI (winit + egui)
    ↓
Browser Controller
    ↓
Browser Core (tabs, lifecycle, network policy)
    ↓
Page backend
    ├── default: in-process Servo (GPU compositor)
    └── isolated: Content Process + IPC frames
            ↓
         Servo 0.5.0
```

UI talks to the engine through `browser-engine` / `PageBackend`. Isolated mode
never hands Servo types to the Browser Process.

## Crates

| Crate | Role |
|-------|------|
| `browser-app` | Binary `rust-browser` (UI, `--content-process`, automation, `__tunnel-worker`) |
| `browser-ui` | Event loop, chrome, containers, VPN panel |
| `browser-core` | Tabs, process manager, lifecycle, network routes |
| `browser-engine` | Servo backend, content runtime, site data |
| `browser-ipc` | Versioned IPC (`PROTOCOL_VERSION = 8`), SHM frames |
| `browser-profile` | SQLite / JSON persistence, profile locks |
| `browser-vpn` | Key store + per-session SSC instances |
| `browser-automation` | Headless HTTP API |

Workspace version is `0.1.5`. Servo is pinned to `=0.5.0`. `vendor/servo-net`
raises the HTTP/2 response header limit so large sites (YouTube) load; see
`vendor/servo-net/PATCHES.md`.

## Process model

**Default desktop path:** Servo runs in the Browser Process and paints through
the GPU compositor. This is the fast path (full resolution, HiDPI, page zoom).

**Isolated path:** `RUST_BROWSER_CONTENT=isolated` (aliases: `process`, `oop`,
`1`). Servo runs in `--content-process`. Frames travel as CPU bitmaps over IPC
(shared memory by default). Isolated mode is also forced when the window has
VPN keys, VPN intent, or a startup proxy — Servo reads proxy prefs only when
the network client is created, so the Content Process must start with
`--content-proxy-url`.

`RUST_BROWSER_CONTENT=inprocess` forces the GPU path. Isolated start failure
does **not** fall back to in-process Servo.

Automation always uses Content Processes.

Each container (profile) that has tabs can own its own Content Process and
storage directory. See [CONTAINERS.md](CONTAINERS.md).

## Engine embedding

| Piece | Choice |
|-------|--------|
| Engine | `servo = "=0.5.0"` |
| Window | `winit` 0.30 |
| Chrome | `egui` + `egui_glow` |
| TLS | Servo / rustls + `aws-lc-rs` |
| Media | GStreamer (`media` feature, default on). After playback starts, the toolbar offers a download menu for format and quality. |

In-process flow: window + `WindowRenderingContext` / offscreen page surface,
`ServoBuilder` → `WebView` per tab, paint under egui chrome.

Isolated flow: Content paints with a software/offscreen context, copies RGBA,
publishes through the SHM ring (or binary IPC), Browser uploads an egui
texture. See [FRAME_TRANSPORT.md](FRAME_TRANSPORT.md).

## Networking

Every navigation goes through a session route:

```
tab.profile_id → SessionRoutePolicy → Direct | Proxy | fail-closed
```

VPN in proxy mode becomes a loopback HTTP proxy for that container's Content
Process. A required tunnel that is down gets `http://127.0.0.1:9`, never
silent Direct. Details: [NETWORK_ARCHITECTURE.md](NETWORK_ARCHITECTURE.md),
[VPN.md](VPN.md).

Certificate validation is not disabled. There is no `accept_invalid_certs`.

## Persistence

History, bookmarks, downloads, settings, session, passwords, and permissions
live under the profile directory. Engine cookies and site storage live in the
profile `content/` (isolated) or `storage/` (in-process) directory. See
[STORAGE_ARCHITECTURE.md](STORAGE_ARCHITECTURE.md).
