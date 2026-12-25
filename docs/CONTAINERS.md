# Containers / Browser Sessions

RustBrowser's container feature is implemented on top of the existing
`browser-profile` profile system. There is **one** session manager:
`ProfileManager`. No second container registry exists.

## Model

A container is a `BrowserProfile` with additional UI/policy metadata:

| Field | Meaning |
|-------|---------|
| `id` | Stable UUID used as the Content Process session key and VPN session id |
| `name` | User-visible container name |
| `directory` | Profile root (cookies/storage/history/session/vpn live below it) |
| `icon` | Icon id used by the tab-bar menu and manager |
| `color` | Accent palette used by tab stripes and menu rows |
| `storage_mode` | `Persistent` or `Temporary` |

`profiles.json` remains backwards compatible: missing icon/color/storage fields
are backfilled on open. Existing profiles are assigned palette colors.

## Isolation model

Per-container cookie jars require the isolated Content Process path. On that
path each profile that has tabs gets its own OS Content Process:

```
Browser Process
  ├── Content Process A (profile A)  config_dir = <A>/content
  ├── Content Process B (profile B)  config_dir = <B>/content
  └── Content Process C (profile C)  config_dir = <C>/content
```

Servo `Opts.config_dir` points at the profile's `content/` directory, so the
cookie jar, localStorage, sessionStorage, IndexedDB, cache and other
engine-owned storage are scoped to that directory. The Browser Process never
creates a WebView, so it cannot share another profile's cookie jar.

Default desktop rendering is in-process Servo. That path uses one engine in
the Browser Process and cannot isolate containers from each other. Isolated
mode is opt-in (`RUST_BROWSER_CONTENT=isolated`) and is forced when VPN keys,
VPN intent, or a startup proxy are present.

Per-tab ownership is stored in `Tab.profile_id` and persisted in
`session.json` (`SessionTab.profile_id`). Restoring a window re-creates each tab
inside the Content Process that owns its container.

## Network / VPN model

Every container has:

- `preferences.json` → `network_mode` (`Direct`, `Proxy`, `Vpn`) and
  `proxy_uri`.
- `vpn/session.json` → selected key, auto-connect and transport
  (`Proxy` or `Tun`).
- `vpn/policy.json` → routing policy.

Content Processes are launched with `--content-proxy-url` derived *only* from
that container's own settings/VPN state. The decision is centralized in
`browser-core::network::session_proxy` / `session_route` and is unit tested.

A container created with network mode **VPN** (or auto-connect) gets a default
**Full** policy when it has no saved `policy.json`. The same applies when the
user presses Connect for the first time in a container. The library default is
Selective with no rules, which would send unmatched traffic Direct while the
tunnel looks connected. Once the user saves an explicit policy, the app
respects it.

Fail-closed rules:

- A required VPN that is down gets `http://127.0.0.1:9` (a dead loopback proxy),
  not `None`. It cannot silently fall back to Direct.
- Proxy mode without a proxy URI also gets the dead proxy.
- TUN mode is the only case where the engine is Direct, and only while the
  tunnel reports connected (the OS routes traffic).
- Navigation checks the tab's own `profile_id`; it never borrows the focused
  container's route.

## Tab-bar context menu

Right-clicking empty tab-strip space opens the container menu. It is built from
`ProfileManager::list()` on open, so a newly created container appears without
a restart. Right-clicking an existing tab does not open this menu.

Menu actions:

- New tab in the active/default session
- New tab in any listed container (`new_tab_in_profile`, which activates the
  container first so the view is created inside its Content Process)
- Add container → Settings → Containers editor
- Manage containers → Settings → Containers

The menu is a single `Option<TabContextMenu>` state (only one can exist),
fades in/out, follows the pointer, is constrained to the window, closes on
outside click, Escape or action.

## Manager

Settings → Containers provides:

- create (name/icon/color/storage/network/VPN auto-connect)
- rename, icon, color
- per-container VPN and network settings shortcuts
- new tab in container
- clear cookies/site storage/cache/service-worker data (profile-scoped)
- delete container: closes its tabs, stops its Content Process, stops its VPN
  instance, removes its directory
- storage mode and directory path visibility

## Known engine limits

- Servo 0.5 support for Service Workers is experimental/off in this build.
  There is no app-level SW manager; if enabled later, it would be scoped by the
  same per-profile `config_dir`.
- TUN VPN is host-wide by nature. Container-level routing correctness relies on
  the tunnel's kill switch / TUN routes; proxy transport is fully per-container.
- Default desktop rendering is in-process Servo. That path cannot give each
  container its own cookie jar. Per-container isolation needs the Content
  Process path (`RUST_BROWSER_CONTENT=isolated`, or automatically when VPN /
  proxy is active).
