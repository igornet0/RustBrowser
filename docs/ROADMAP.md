# Roadmap

## Done

- Browser chrome, tabs, history, bookmarks, downloads, profiles, session restore
- Servo 0.5 embedding, GStreamer media in the default build
- Toolbar download menu for started audio/video (quality and format)
- YouTube fallback player when MediaSource is missing (progressive or adaptive A/V)
- Crash / hang detection and session checkpoint
- Credential store (keyring / encrypted fallback)
- Optional Content Process isolation, IPC v8, SHM frames, crash-loop handling
- Containers: per-profile storage, Content Process, locks, LRU live sessions
- VPN via SSC: per-container proxy tunnels, fail-closed routing, optional TUN
- Headless automation API, multi-account sessions, DeepSeek plugin
- Platform icons and macOS / Linux packaging scripts

## Current default

Desktop rendering is **in-process GPU**. Isolated Content Process is opt-in
(`RUST_BROWSER_CONTENT=isolated`) and is forced when VPN / proxy needs a
process-start proxy URL.

## Not done

- OS sandbox for Content
- Site isolation (one renderer per site)
- Dedicated network / GPU processes
- Zero-copy frame path (IOSurface / shared GPU texture) — isolated mode still
  CPU-readbacks every frame
- UDP / QUIC / WebRTC policy under proxy VPN
- Suspend idle sing-box instances together with LRU-evicted Content Processes
- Full workspace CI (today only VPN/profile lock tests run in GitHub Actions)
- Installer packages (MSI / NSIS / notarized dmg)
- Media Source Extensions (needed for native YouTube / adaptive streaming)
- DevTools, extensions, a11y, updater, crash reports

## Honest product limits

Servo 0.5 is pre-1.0 and incomplete versus Chromium. Isolated mode is slower
than the GPU path. This is not a sandboxed browser.
