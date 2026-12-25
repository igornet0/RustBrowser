# Security Model

Do **not** describe this product as a secure sandbox, a fully isolated browser,
or safe against compromised page content. Process isolation is optional on the
desktop, and there is no OS sandbox.

## Current split

| Property | Status |
|----------|--------|
| Default desktop rendering | In-process Servo + GPU |
| Optional process isolation | `RUST_BROWSER_CONTENT=isolated` |
| Isolated forced for VPN / proxy | Yes — Content Process needed to set proxy at start |
| IPC boundary | Versioned (`PROTOCOL_VERSION = 8`), sized, generation-scoped |
| Crash recovery | Content death / hang / backoff; session checkpoint |
| OS sandbox | **Not implemented** |
| Site isolation | **Not implemented** |
| Network process | **Not implemented** — Servo nets in the renderer process |
| GPU sandbox | **Not implemented** |

Compromised Content (or in-process Servo) still has the privileges of its OS
process until a sandbox exists.

## Privilege split (isolated mode)

| Asset | Browser | Content |
|-------|---------|---------|
| Password DB / OS keyring | Yes | No |
| VPN share URIs | Yes (keychain / `0600` file) | No — only `http://127.0.0.1:<port>` |
| Session / tab truth | Yes | Disposable |
| Profile `content/` | Creates | Engine storage |
| Proxy policy | Owns | Receives proxy URL at process start |

In-process mode puts Servo, cookies, and the UI in one address space. That
path cannot isolate containers from each other.

## IPC fail-closed

- Unknown / mismatched `PROTOCOL_VERSION` → reject
- Oversized messages / frames → reject or drop
- Invalid frame dimensions / buffer length → reject
- Stale `generation` after Content restart → drop
- Duplicate / stale `sequence` → drop

Transport: Unix domain sockets on macOS/Linux, named pipes on Windows.
Isolated frames default to a shared-memory ring; see
[FRAME_TRANSPORT.md](FRAME_TRANSPORT.md).

## Secrets

- Site passwords: metadata in SQLite, secret in the OS keyring or encrypted
  file fallback. No plaintext passwords in SQLite after migration.
- VPN keys: public metadata in `keys.json`, share URI in the keychain
  (account prefix `rb-vpn-`) or a `0600` fallback file.
- Session JSON stores URLs and window geometry, never passwords or cookies.
- Do not log passwords, cookies, tokens, share URIs, or auth headers.

## Network fail-closed

If a container requires VPN or a proxy and the tunnel is down, the Content
Process is pointed at `http://127.0.0.1:9`. Localhost is **not** excluded from
that dead proxy, so loopback cannot escape Direct. See
[NETWORK_ARCHITECTURE.md](NETWORK_ARCHITECTURE.md).

Known gap: HTTP proxying does not cover UDP. QUIC / WebRTC may leave the host
outside the tunnel until the engine or OS policy blocks them.

## Automation

The headless API drives Content Processes. Loopback and private URLs are
rejected. Bind to loopback or set a bearer token; a public listen address
without a token is refused. Session profiles hold live cookies — treat
`--automation-data` like a password store. Login / captcha / 2FA are manual.
See [AUTOMATION.md](AUTOMATION.md).

## Watchdog

A background thread watches UI/engine heartbeats. If the whole process is
frozen, recovery is exit + session restore. Watchdog ≠ isolation. See
[CRASH_RECOVERY.md](CRASH_RECOVERY.md).
