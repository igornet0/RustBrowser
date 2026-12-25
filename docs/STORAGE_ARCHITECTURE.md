# Storage Architecture

All durable browser data is profile-scoped. There is no global cookie or
credential pool across containers.

Default profiles root:

`directories::ProjectDirs::from("org", "RustBrowser", "RustBrowser")` →
`…/profiles/<id>/`

## Profile layout

```
<profile>/
├── history.db
├── bookmarks.db
├── downloads.db + downloads/
├── passwords.db          # metadata only
├── permissions.db
├── preferences.json
├── session.json          # atomic checkpoint
├── running.lock
├── window.lock           # one window per profile
├── local_hosts
├── content/              # isolated Servo config_dir (cookies, DOM storage)
├── storage/              # in-process Servo storage
├── cache/
└── vpn/
    ├── policy.json
    └── session.json
```

VPN keys live outside the profile: `<app-data>/vpn/keys.json` plus the OS
keychain. See [VPN.md](VPN.md).

## Ownership

| Store | Writer | Reader |
|-------|--------|--------|
| History / bookmarks / downloads / settings / session | `browser-profile` / UI | UI |
| Password secrets | keyring or encrypted file | autofill / settings |
| Cookies / DOM storage | Servo | Servo + SiteDataManager |
| HTTP cache | Servo | clear-cache actions |

## Site data

`SiteDataManager` is the app entry for listing / clearing cookies, local and
session storage, and HTTP cache. IndexedDB is enabled in Servo prefs; app-level
partitioning beyond the profile `config_dir` is not claimed. Service workers
remain experimental / off in this Servo 0.5 build.

Clearing a container removes `content/`, `storage/`, and `cache/` for that
profile only.

## Credentials

SQLite may store id, origin, username, note, timestamps, and the keyring
account key. SQLite must not store password plaintext after migration.
