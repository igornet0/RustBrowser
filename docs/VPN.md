# VPN

Per-container tunnels use [SSC](https://github.com/igornet0/SSC) and sing-box.
The browser does **not** use SSC's global `VpnManager`. Each session gets an
independent `VpnInstanceManager` instance.

## Modes

| Mode | What runs | Privileges | Parallelism |
|------|-----------|------------|-------------|
| Proxy (default) | sing-box mixed/HTTP inbound on `127.0.0.1` | none | many containers at once |
| TUN | system tunnel | root / installed privileges | one per host (`tun.lock`) |

Proxy mode is the browser default: it does not change OS routes and lets two
containers use different keys and policies at the same time.

## Data

Keys are **browser-wide**. Policy and session settings are **per profile**.

```
<app-data>/vpn/keys.json          # metadata only
OS keychain (rb-vpn-…)            # share URI
<profile>/vpn/policy.json         # ssc PolicySnapshot
<profile>/vpn/session.json        # key, auto-connect, proxy|tun
```

Supported share URIs: `vless://`, `vmess://`, `trojan://`.

The Content Process receives only the loopback proxy URL. Secrets stay in
`browser-vpn`.

## Runtime

```
Browser Process
  └─ BrowserVpnService
       ├─ container A → sing-box → 127.0.0.1:<port A>
       └─ container B → sing-box → 127.0.0.1:<port B>
Content Process A  --content-proxy-url http://127.0.0.1:<port A>
Content Process B  --content-proxy-url http://127.0.0.1:<port B>
```

Servo applies the proxy at Content Process start. Connect / disconnect
restarts that process and restores its tabs. Policy or key changes ask SSC to
restart sing-box on the **same** port so the page does not need a reload.

If VPN keys exist, VPN is intended, or a startup proxy is set, the desktop
window starts in isolated Content Process mode. In-process Servo cannot change
proxy after launch.

On startup, stale browser-owned SSC instances from a previous crash are
reconciled, then auto-connect runs **before** the Content Process starts.

## Fail-closed

VPN selected but disconnected → dead loopback proxy, not Direct. See
[NETWORK_ARCHITECTURE.md](NETWORK_ARCHITECTURE.md).

## UI

- Toolbar VPN popover: status, key, server, latency, connect / disconnect
- Settings → VPN: keys, Selective / Full, rules, groups, import / export,
  diagnostics, TUN privileges
- Settings → Containers: per-container network mode and VPN shortcuts

## Limits

- HTTP proxy does not cover UDP (QUIC / WebRTC leak risk)
- One TUN on the host
- Background Content Processes may be LRU-evicted
  (`RUST_BROWSER_MAX_LIVE_SESSIONS`, default 6); their sing-box instances are
  not currently suspended with them
- WireGuard and other non-SSC protocols are out of scope
