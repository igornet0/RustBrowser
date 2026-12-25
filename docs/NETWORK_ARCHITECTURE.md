# Network Architecture

Every navigation is decided from the **tab's own container**, never from
whichever container currently has focus.

## Flow

```
Navigation
  → RequestContext (url, tab, profile_id)
  → SessionRoutePolicy for that profile
  → session_route / session_proxy
  → Direct | Proxy(loopback or user proxy) | Unavailable / Block
  → Content Process Servo prefs (proxy applied at process start)
```

Servo 0.5 reads `network_http_proxy_uri` when the HTTP client is created.
Changing VPN or proxy therefore restarts that container's Content Process.
`SetNetworkRoute` on IPC is not a reliable hot-swap.

## Modes

| Mode | Engine sees | Notes |
|------|-------------|--------|
| Direct | No proxy | Default Servo + rustls |
| Proxy | User `proxy_uri` | Missing URI → fail-closed dead proxy |
| VPN proxy | `http://127.0.0.1:<session-port>` | One sing-box per container |
| VPN TUN | Direct | OS routes traffic; one TUN per host |
| VPN required, tunnel down | `http://127.0.0.1:9` | Never silent Direct |

`FAIL_CLOSED_PROXY_URI` is `http://127.0.0.1:9`. When that URI is set,
`network_http_no_proxy` is cleared so localhost cannot bypass the block.

## Two routing layers (VPN)

1. **Browser:** Direct / Proxy / VPN intent. If VPN is required and the tunnel
   is down, navigation is unavailable and the engine is fail-closed.
2. **sing-box (`ssc-policy`):** Selective (default Direct, listed rules via
   VPN) or Full (default VPN). Match kinds: domain, IP, CIDR, port. Actions:
   Direct, VPN, Block. This also covers subresources the browser router never
   sees.

A container created with network mode VPN (or auto-connect) gets a default
**Full** policy when it has no saved `policy.json`. The library default
Selective-with-no-rules would otherwise send unmatched traffic Direct while
the UI looks connected.

## Limits

- TLS stays with Servo / rustls. Certificate checks are not disabled.
- HTTP proxy does not carry UDP. QUIC and WebRTC can leak outside a proxy-mode
  tunnel.
- TUN is host-wide. Per-container TUN isolation is not provided.
- Custom DoH / DoT and HTTP/3 policy knobs are out of scope.

See [VPN.md](VPN.md) and [CONTAINERS.md](CONTAINERS.md).
