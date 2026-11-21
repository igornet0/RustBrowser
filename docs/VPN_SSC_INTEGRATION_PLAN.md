# План интеграции SSC (VPN) в Rust Browser

**Дата:** 2026-11-19  
**Статус:** этапы 1–8 выполнены. Desktop: панель VPN, per-profile policy, параллельные окна и профили в одном окне с отдельными Content Process, LRU-эвикция, TUN, locks, импорт/экспорт, предпросмотр policy, поиск/сортировка.  
**Библиотека:** `ssc = { git = "https://github.com/igornet0/SSC", branch = "main" }`  
**Зафиксированная ревизия в `Cargo.lock`:** `9cc5ce4464ba7fe5ba5aa13fbdf4405b14efb30b` (multi-instance SSC)

---

## 1. Краткий вывод

SSC можно и нужно переиспользовать, но **не через `VpnManager::global()`**.
`VpnManager` — это глобальный singleton с одним активным профилем, одним
`policy.json` и одним TUN-туннелем на всю машину. Для браузера с разными
настройками в разных сессиях это неприемлемо.

Правильная схема:

- **Ключи** (share-URI `vless://`, `vmess://`, `trojan://`) — парсим и храним
  средствами `ssc-core` (Keychain + `profiles.json`-совместимый формат).
- **Правила** — используем `ssc-policy` (`PolicySnapshot`, `PolicyRule`,
  `PolicyEngine`, `compile_route_rules`).
- **Конфиг sing-box** — генерируем через
  `ssc_core::build_singbox_config_from_parsed()`.
- **Туннель для браузера** — запускаем **отдельный процесс sing-box в
  proxy-режиме на каждую сессию**: mixed/HTTP inbound на `127.0.0.1:<port>`,
  без TUN и без root. Каждая сессия получает свой порт, свой ключ, свои правила.
- **Движок** (Servo) направляется на этот локальный HTTP-прокси через
  `network_http_proxy_uri` / `network_https_proxy_uri`.
- **TUN-режим SSC** оставляем как отдельный необязательный «системный VPN» для
  одной активной сессии: он требует root, меняет маршруты ОС и не может
  работать параллельно с другим TUN.

Ключевое ограничение Servo 0.5: прокси читается при **создании**
HTTP-клиента в content-процессе. Поэтому прокси нужно передавать content-процессу
**при старте**, а не менять на лету. Смена VPN-настроек сессии = перезапуск
её content-процесса (с восстановлением вкладок) либо переключение на другой
content-процесс.

### 1.1 Обновление SSC: multi-instance

В ревизии `9cc5ce4` SSC получил `VpnInstanceManager` и независимые инстансы:

- `mode = proxy` — локальный mixed/HTTP/SOCKS inbound на loopback, **без root**;
- любое количество proxy-инстансов одновременно;
- у каждого инстанса свой ключ (`profile_id`), своя `PolicySnapshot`, свои порты,
  процесс, trafic-счётчики и лог;
- TUN-инстанс может быть только один на хост;
- SSC сам выделяет порты, проверяет `sing-box`, поднимает/останавливает процесс,
  делает health-check и reconnect.

Поэтому **собственный runner писать не нужно**. Интеграция использует
`ssc::service::VpnInstanceManager` напрямую, а `browser-vpn` добавляет только:

- браузерное хранилище ключей (metadata + Keychain);
- `ProfileResolver`, читающий ключи из этого хранилища;
- отображение `session_id → SSC instance_id`;
- стабильный per-session API для UI/automation.

### 1.2 Что уже реализовано (этап 1)

Новый крейт `crates/browser-vpn`:

- `keys.rs` — `KeyStore`: `vless/vmess/trojan` URI → публичные метаданные в
  `keys.json`, секрет в Keychain (macOS) или `0600`-файл (fallback/тесты);
- `service.rs` — `BrowserVpnService` поверх `VpnInstanceManager`:
  `connect(session, key, policy)`, `disconnect`, `status`, `set_policy`,
  `traffic`, `log_tail`, `remove`, `shutdown`;
- `worker.rs` — скрытая команда `__tunnel-worker`, которую SSC запускает через
  `current_exe` для каждого `sing-box`;
- `browser-core/src/network/vpn.rs` — backend-agnostic модели.
- `browser-engine`: `ContentOptions.proxy_url` и
  `build_preferences_with_proxy()` — прокси применяется до создания Servo
  network client.
- `browser-app`: `__tunnel-worker`, `--content-proxy-url`;
  `browser-ui`: `LaunchOptions.content_proxy` и передача аргумента
  content-процессу.

Проверено локально:

- два proxy-инстанса одновременно → разные loopback-порты;
- Full-VPN сессия: `https://example.com` → HTTP 200 через локальный VLESS;
- Selective + `Block example.com`: запрос из этой сессии падает, пока Full
  сессия продолжает работать;
- у каждого инстанса свой Clash API;
- reconnect после `kill sing-box` поднимается на **том же порту**, и
  content-процесс продолжает ходить через VPN;
- в automation API: `POST /render` с `"session"` реально использует
  content-процесс этой сессии (подтверждено логом `ProxyConnector`);
- после остановки процессы sing-box завершаются.

---

## 2. Что внутри SSC

### 2.1 Крейты

| Крейт | Что даёт | Пригодность для браузера |
|-------|----------|--------------------------|
| `ssc-core` | парсинг URI, профили, Keychain, генерация sing-box JSON, netinfo | **Да, основное** |
| `ssc-policy` | модель правил, движок, компиляция в route rules sing-box | **Да, целиком** |
| `ssc-runtime` | поиск/установка sing-box, TUN-туннель, probe, privileges | Частично: бинарник и probe |
| `ssc-service` | глобальный `VpnManager`, traffic, kill switch, diagnostics | **Нет** для per-session |
| `ssc-api` | локальный HTTP/WS API + web UI | Не нужен, у нас свой UI |
| `ssc-cli` | CLI | Не нужен |

### 2.2 Полезные публичные API

```rust
// ssc-core
ssc_core::parse_share_uri(&str) -> Result<ParsedShare, UriError>
ssc_core::build_singbox_config_from_parsed(&ParsedShare, &PolicySnapshot) -> Result<Value, String>
ssc_core::store_secret(account, secret) / load_secret(account) / delete_secret(account)
ssc_core::server_of(&Profile)

// ssc-policy
PolicySnapshot { settings, groups, rules }
PolicyRule::new(MatchKind, value, Action)
PolicyEngine::new(snapshot).decide(&RuleMatch)
compile_route_rules(&PolicySnapshot) -> CompiledPolicy { route_rules, final_outbound, ... }

// ssc-runtime
ssc_runtime::find_singbox() -> Option<PathBuf>
ssc_runtime::resolved_singbox_path() -> Result<PathBuf, String>
ssc_runtime::probe_tcp(host, port, timeout) -> Result<Duration, String>
```

### 2.3 Модель правил SSC

- `PolicyMode::Selective` — по умолчанию `DIRECT`, в VPN идут только правила `vpn`.
- `PolicyMode::Full` — по умолчанию `VPN`, исключения `direct`.
- `MatchKind`: `Domain` (включая `*.example.com`), `Ip`, `Cidr`, `Port` (`tcp:443`).
- `Action`: `Direct`, `Vpn`, `Block`.
- `RuleGroup` — именованный набор правил, включается/выключается целиком.
- Приоритет в `PolicyEngine`: точный домен → самый длинный wildcard-суффикс →
  точный IP → самый специфичный CIDR → порт.

Этого достаточно для требования «настройка правил транспортирования трафика».

### 2.4 Ограничения SSC, которые определяют архитектуру

1. **Один глобальный туннель.** `VpnManager::global()` хранит одно состояние,
   `ssc_runtime::connect()` читает фиксированный `runtime/singbox-ephemeral.json`.
   Два параллельных TUN-подключения невозможны.
2. **Глобальные пути.** `ssc_core::config_dir()` читает `SSC_CONFIG_DIR` или
   дефолтный каталог. Профили и policy — общие на процесс.
3. **TUN требует привилегий.** Для браузера это лишний барьер и конфликт с
   другими VPN.
4. **Нет понятия «сессия».** SSC не знает про browser profile / automation
   session. Сессии нужно вести самим.
5. **sing-box 1.13.** В конфиге нельзя использовать legacy-поля inbound
   (`sniff` и т.п.) — проверено на бинарнике `1.13.13`: `sing-box check`
   отклоняет такие поля. SSC-генератор их не добавляет; при своих правках
   нужно использовать rule actions.
6. **Один `clash_api` порт по умолчанию (`9090`).** Для нескольких экземпляров
   нужен уникальный порт на сессию.

---

## 3. Что есть в браузере сейчас

### 3.1 Слои сети

```
BrowserController::network_router()        // из settings.profile
  → SettingsNetworkRouter::route()
  → Route::{Direct, Proxy, Vpn, Unavailable, Block}
  → PageBackend::apply_route()
  → Content Process → Servo
```

- `browser-core/src/network/` — модели `Route`, `ProxyConfig`, `RequestContext`,
  `VpnProfileId`, `VpnState`, trait `VpnBackend`.
- `browser-ui/src/controller.rs` — `network_router()` и
  `navigate_engine()`; сейчас VPN честно возвращает `Unavailable`.
- `browser-ui/src/page_backend.rs` — для isolated content process прокси
  **не применяется**.
- `browser-ipc` — уже есть `BrowserToContent::SetNetworkRoute` и
  `NetworkRouteMsg::{Direct, Proxy, Unavailable}`, но content process только
  логирует.
- `browser-engine/src/content_runtime.rs` — `ContentOptions`, создание Servo,
  `build_preferences()` вызывается один раз до `ServoBuilder::build()`.
- `browser-engine/src/identity.rs` — место, где задаются `Preferences`.
- `browser-automation/src/sessions.rs` — **каждая automation-сессия уже имеет
  свой content-процесс и свой `content_dir`**. Это готовая основа для
  per-session VPN.
- Desktop UI сейчас использует **один** content-процесс на всё окно.

### 3.2 Важное открытие про прокси в Servo

`servo-net` создаёт `ServoClient` один раз при старте network thread.
`ProxyConnector::new()` читает `network_http_proxy_uri` **в этот момент**.
Последующий `set_preference()` не пересоздаёт клиент. Следовательно:

- `SetNetworkRoute` после старта **не может** надёжно переключить прокси;
- для смены маршрута нужен **перезапуск content-процесса** с новыми
  `Preferences`;
- для параллельных сессий с разными VPN нужен **отдельный content-процесс
  на сессию**.

Это же объясняет, почему в `docs/P1.2_NETWORK_BOUNDARY.md` применение прокси
осталось «gap».

---

## 4. Целевая архитектура

### 4.1 Два режима VPN

| Режим | Что делает | Привилегии | Параллельность |
|-------|------------|------------|----------------|
| **Session proxy (основной)** | sing-box на сессию, mixed/HTTP inbound на loopback | нет | много сессий одновременно |
| **System TUN (опционально)** | SSC `VpnManager` + TUN на всю ОС | root/sudoers | одна глобальная |

Для браузера по умолчанию используем **session proxy**. Он не меняет
маршруты ОС, не конфликтует с другими VPN и позволяет разным сессиям иметь
разные ключи и правила.

### 4.2 Схема

```
Browser Process
  ├─ VpnSessionManager (browser-vpn)
  │    ├─ session A: sing-box #1 (ключ A, policy A) → 127.0.0.1:41001
  │    ├─ session B: sing-box #2 (ключ B, policy B) → 127.0.0.1:41002
  │    └─ statuses / rules / secrets
  │
  ├─ Content Process A  --content-proxy http://127.0.0.1:41001
  │    └─ Servo prefs: network_http_proxy_uri / https_proxy_uri
  │
  └─ Content Process B  --content-proxy http://127.0.0.1:41002
       └─ Servo prefs: network_http_proxy_uri / https_proxy_uri
```

Каждый sing-box:

```
inbounds:  mixed/HTTP 127.0.0.1:<port>
outbounds: proxy (VLESS/VMess/Trojan), direct
route:     sniff/dns → private-direct → server-direct → правила сессии → final
clash_api: 127.0.0.1:<port+1> (только для статистики)
```

Секреты ключа **не уходят в content process и не попадают в логи**.
Content process получает только `http://127.0.0.1:<port>`.

### 4.3 Маршрутизация на двух уровнях

1. **Browser level (`NetworkRouter`)**: Direct / Proxy / Vpn / Block.
   Если выбрано VPN и сессия подключена — навигация разрешается, а движку
   передаётся локальный proxy. Если VPN выбран, но туннель не поднят —
   `Unavailable`, без тихого fallback в Direct.
2. **Tunnel level (`ssc-policy`)**: внутри sing-box решается, какие домены/IP
   идут в VPN, напрямую или блокируются. Это работает и для подресурсов,
   которые браузерный роутер не видит.

---

## 5. Модель данных

### 5.1 Файлы на browser profile (сессию)

```
<profile>/vpn/
  profiles.json          # публичные метаданные ключей, без секретов
  policy.json            # ssc_policy::PolicySnapshot
  session.json           # enabled, active_profile_id, autoconnect
  runtime/
    <session-id>/
      singbox.json       # 0600, удаляется после остановки
      singbox.log        # redacted, ротация
```

### 5.2 Ключи

```jsonc
// profiles.json — только метаданные
{
  "profiles": [
    {
      "id": "uuid",
      "name": "Amsterdam",
      "protocol": "vless",
      "server": "vpn.example.com",
      "port": 443,
      "created_at_ms": 0,
      "keychain_account": "rb-vpn-<profile-id>-<key-id>"
    }
  ],
  "active_id": "uuid"
}
```

Сам share-URI хранится в macOS Keychain через
`ssc_core::store_secret(account, uri)` (сервис `SSC VPN`, account с префиксом
`rb-vpn-...`, чтобы не пересекаться с SSC CLI). На Linux/Windows — fallback
SSC `secrets/` с правами `0600`; в плане предусмотреть переход на
`browser-profile` credential backend.

### 5.3 Сессия

```jsonc
// session.json
{
  "enabled": true,
  "active_profile_id": "uuid",
  "mode": "selective",        // дублирует policy.settings.mode для UI
  "autoconnect": false,
  "reconnect": true
}
```

### 5.4 Runtime-статус (не персистится)

```rust
pub struct VpnSessionStatus {
    pub session_id: String,
    pub state: VpnState,             // browser-core
    pub profile_id: Option<VpnProfileId>,
    pub proxy: Option<ProxyConfig>,  // host/port only
    pub latency_ms: Option<u64>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub last_error: Option<String>,
    pub singbox_pid: Option<u32>,
}
```

---

## 6. Новый крейт `browser-vpn`

Фактическая структура (реализовано):

```
crates/browser-vpn/
  Cargo.toml
  src/lib.rs        // публичные экспорты, default_policy/policy_with_mode
  src/keys.rs       // KeyStore: metadata + Keychain/file secrets
  src/service.rs    // BrowserVpnService поверх ssc::service::VpnInstanceManager
  src/worker.rs     // hidden __tunnel-worker для SSC process backend
  examples/local_proxy.rs // dev-проверка одного/двух инстансов
```

`BrowserVpnService::connect(session, key, policy)`:

1. `instance_id = rb-<session-slug>-<fnv32>` (SSC-safe, ≤ 64 символов);
2. если инстанса нет — `CreateInstanceRequest { mode: proxy, profile_id, policy }`;
3. если есть — `UpdateInstanceRequest` + `set_policy`;
4. `manager.start(id)` — SSC сам выделяет порт, пишет `0600` конфиг, запускает
   `sing-box`, проверяет health и возвращает `endpoint`;
5. наружу отдаётся `VpnSessionStatus` с `endpoint` (`http://127.0.0.1:PORT`).

Секреты не покидают `BrowserVpnService`: SSC получает URI через
`ProfileResolver`, а content-процесс — только endpoint.

### 6.1 Исторический вариант (не используется)

> Ниже — первоначальный эскиз собственного runner. После появления
> multi-instance SSC он не нужен: используйте `VpnInstanceManager`.

```rust
pub fn build_proxy_singbox_config(
    uri: &str,
    policy: &ssc::policy::PolicySnapshot,
    proxy_port: u16,
    clash_port: u16,
) -> Result<serde_json::Value, String> {
    let parsed = ssc::core::parse_share_uri(uri).map_err(|e| e.to_string())?;
    let mut cfg = ssc::core::build_singbox_config_from_parsed(&parsed, policy)?;

    // TUN -> loopback proxy. Никаких привилегий и маршрутов ОС.
    cfg["inbounds"] = serde_json::json!([{
        "type": "mixed",
        "tag": "proxy-in",
        "listen": "127.0.0.1",
        "listen_port": proxy_port
    }]);
    cfg["experimental"]["clash_api"]["external_controller"] =
        serde_json::json!(format!("127.0.0.1:{clash_port}"));

    Ok(cfg)
}
```

Примечания:

- `mixed` даёт HTTP и SOCKS; Servo использует HTTP-прокси.
- Убрать `sniff` и другие legacy-поля, если они появятся.
- Порт выбирать через `TcpListener::bind("127.0.0.1:0")`, затем отпускать;
  при гонке — retry 3–5 раз.
- `clash_port` = следующий свободный; статистика опциональна.
- Конфиг писать с правами `0600`, удалять после остановки.
- Логи redact: никаких UUID/паролей/полного URI.

### 6.2 Запуск

```rust
let bin = ssc::runtime::resolved_singbox_path()?; // или find_singbox()
Command::new(bin)
    .arg("run").arg("-c").arg(&config_path)
    .stdout(Stdio::from(log))
    .stderr(Stdio::from(log_err))
    .env("SSC_CONFIG_DIR", runtime_dir) // чтобы не задеть глобальный SSC
    .spawn()
```

Readiness: TCP connect к `127.0.0.1:<proxy_port>` каждые 50 мс, таймаут 5–10 с.
Если процесс умер — вернуть stderr-хвост (без секретов).

Остановка: `kill()`, `wait()`, удалить временный конфиг, обновить статус.

### 6.3 Manager

```rust
pub struct VpnSessionManager {
    sessions: Mutex<HashMap<String, SessionEntry>>,
}

impl VpnSessionManager {
    pub fn connect(&self, session: &str, cfg: &SessionVpnConfig) -> Result<VpnSessionStatus, VpnError>;
    pub fn disconnect(&self, session: &str) -> Result<(), VpnError>;
    pub fn reload(&self, session: &str) -> Result<(), VpnError>; // restart sing-box
    pub fn status(&self, session: &str) -> Option<VpnSessionStatus>;
    pub fn statuses(&self) -> Vec<VpnSessionStatus>;
    pub fn shutdown(&self);
}
```

Каждая сессия независима. Именно это закрывает требование «VPN работает в
сессиях по разным настройкам».

---

## 7. Изменения по крейтам

### 7.1 `browser-core` (частично уже сделано)

- Модели `VpnProfileId`, `VpnState`, `VpnProfile`, `VpnBackend`,
  `VpnConnectionInfo`, `VpnError`, `VpnManager` — backend-agnostic.
- `RequestContext` уже содержит `profile_id`; при мультисессиях добавить
  `session_id: Option<String>` (или использовать `profile_id` как session id).
- `Route::Vpn(VpnProfileId)` можно оставить как «намерение», но движку
  передавать `Route::Proxy(ProxyConfig)` после разрешения туннеля.
- Убрать зависимость `ssc` из `browser-core`: SSC не должен быть в ядре.
  Зависимость переносится в `browser-vpn`.

### 7.2 `browser-engine` / `browser-ipc`

- [x] `ContentOptions { proxy_url: Option<String>, ... }`.
- [x] `build_preferences_with_proxy(locale, proxy)`:
  ```rust
  if let Some(url) = proxy {
      preferences.network_http_proxy_uri = url.to_string();
      preferences.network_https_proxy_uri = url.to_string();
      preferences.network_http_no_proxy = "localhost,127.0.0.1,::1".into();
  }
  ```
- [x] CLI-аргумент content-процесса:
  `--content-proxy-url http://127.0.0.1:41001`.
- [x] `browser-app` парсит аргумент и передаёт в `ContentOptions`.
- `SetNetworkRoute`:
  - оставить только для диагностики/Direct (не обещать горячую смену);
  - при `Proxy` возвращать ошибку «требуется перезапуск content-процесса».
- [x] `RemoteContentSession::start_with_options` получает `extra_args`, туда
  добавляется `--content-proxy-url`.

### 7.3 `browser-profile`

- `ProfilePaths::vpn_dir` / `vpn_profiles` / `vpn_policy` / `vpn_session`.
- `Settings::network_mode` остаётся, но VPN-настройки хранятся отдельно,
  per-profile, а не в общем `preferences.json`.
- При switch профиля: остановить текущий VPN-раннер и content-процесс,
  поднять новый с настройками выбранного профиля (или переключить на уже
  существующий процесс сессии).

### 7.4 `browser-ui` — реализовано

- `crates/browser-ui/src/vpn.rs` — `VpnUi`:
  - `Arc<BrowserVpnService>`, per-profile `ProfileVpnStore`;
  - кэш ключей, policy, settings, статуса;
  - `connect/disconnect/apply_policy/add_rule/...`;
  - фоновые операции через `mpsc` (UI не блокируется);
  - `startup_proxy()` для auto-connect до content-процесса.
- `BrowserController`:
  - `pub vpn: VpnUi`;
  - `vpn_startup_proxy()`;
  - `poll_vpn(engine)` — применяет результаты и перезапускает content-процесс
    при смене Direct ↔ Proxy.
- `network_router()`:
  - VPN intent + connected → `Route::Proxy(proxy)`;
  - VPN intent + не подключён → `Unavailable` (fail-closed);
  - без VPN intent — прежняя логика `NetworkMode`.
- `PageBackend::restart_isolated()` — сохраняет launch-параметры и поднимает
  новый content-процесс с `--content-proxy-url`, затем
  `BrowserController::sync_engine_views()` восстанавливает вкладки.
- `settings_panel::draw_vpn`: статус, ключи, policy, правила, группы,
  диагностика.
- Popover: реальный статус, ключ, сервер, latency, endpoint, Connect/Disconnect.
- i18n: ключи добавлены для EN/RU (остальные языки падают в EN).

Файлы policy/настроек:

```
<profile>/vpn/policy.json    # PolicySnapshot
<profile>/vpn/session.json   # выбранный key_id + auto_connect
```

Ключи остаются browser-wide (`<app-data>/vpn/keys.json` + Keychain).

Поведение запуска:

- если в профиле есть ключи (или включён auto-connect / CLI proxy), desktop
  автоматически использует **isolated Content Process** — только он умеет
  менять прокси перезапуском;
- при auto-connect VPN поднимается **до** `startSession` content-процесса,
  endpoint передаётся как `--content-proxy-url`;
- если в legacy/in-process режиме пользователь пытается подключиться вручную,
  UI честно просит перезапуск: Servo читает proxy prefs только при создании
  network client;
- при старте `BrowserVpnService::open_at` останавливает stale browser-owned
  SSC instances после падения предыдущего процесса (reconcile), затем
  auto-connect поднимает свежий tunnel;
- смена правил/ключа не перезагружает страницу: SSC перезапускает sing-box
  на том же стабильном порту.

### 7.5 `browser-automation` (первый полигон per-session) — реализовано

- `CreateSessionRequest`:
  ```jsonc
  {
    "id": "work",
    "vpn": {
      "key": "Work key",        // id или display name из key store
      "mode": "selective",      // selective | full
      "policy": null            // optional полный PolicySnapshot
    }
  }
  ```
- `SessionRegistry`:
  1. перед spawn вызывает `BrowserVpnService::connect(session, key, policy)`;
  2. получает `endpoint` (`http://127.0.0.1:PORT`);
  3. передаёт `--content-proxy-url` content-процессу;
  4. при `stop`/shutdown останавливает только VPN этой сессии;
  5. при смене VPN у живой сессии пересоздаёт content-процесс.
- Ключи добавляются в automation process через браузерный `KeyStore`:
  ```text
  GET    /vpn/keys
  POST   /vpn/keys        {"uri":"vless://…#Name"}
  DELETE /vpn/keys/{id}
  GET    /vpn/sessions
  ```
- `POST /render` принимает `"session": "<id>"`; без поля используется `default`.
- Две сессии с разными `vpn.key` получают разные loopback-порты и правила.
- Порт сессии фиксируется в `<vpn-root>/session_ports.json`. Это важно:
  Servo не умеет менять прокси после старта, поэтому reconnect SSC обязан
  поднимать sing-box на **том же порту**. При потере процесса SSC
  переподключается, порт сохраняется, content-процесс продолжает работать.

### 7.6 Desktop: параллельные сессии — реализовано (вариант C)

Выбран вариант **отдельное окно/процесс на профиль**:

- `rust-browser --profile <id|name>` открывает параллельную сессию;
- в Settings → Profiles есть кнопка **New window**;
- каждое окно владеет своим Content Process, своим
  `<profile>/content`, своим `<profile>/vpn-runtime/ssc` и своим sing-box;
- key store общий (`<app-data>/vpn/keys.json` + Keychain);
- SSC registry не пересекается: у каждого окна собственный `SSC_CONFIG_DIR`,
  поэтому два sing-box не конфликтуют за порты/instance id.

Runtime-switch внутри окна:

1. сохраняется сессия текущего профиля;
2. старый VPN service останавливается;
3. открывается новый `ProfileStore`, `SessionState`, `VpnUi` и policy;
4. content-процесс перезапускается с новой storage-директорией и proxy;
5. вкладки нового профиля восстанавливаются.

Ограничение: переключение в одном окне требует isolated Content Process;
в legacy доступна кнопка New window.

### 7.7 TUN, импорт ключей и экспорт policy

- `VpnSessionSettings.mode: proxy | tun`;
- TUN работает через `VpnInstanceManager` (`mode: "tun"`), один на хост,
  требует `/etc/sudoers.d/ssc`; UI показывает статус `sudo -n`;
- при TUN content-процесс остаётся Direct — маршрутизацией занимается ОС;
- TUN-инстансы в разных профилях используют разные SSC roots, поэтому
  host-wide exclusivity остаётся best-effort: второй TUN обычно падает на
  уровне ОС/SSC (см. «Что осталось»);
- импорт ключей: файл (`txt/json`) или буфер обмена; поддерживается
  «одна URI на строку» и JSON-массив;
- policy экспортируется/импортируется как JSON (`PolicySnapshot`).

### 7.8 Desktop: смешанные профили в одном окне — реализовано

- `Tab.profile_id: Option<String>` + `SessionTab.profile_id`;
- tab strip показывает `Profile · Tab` для фоновых профилей;
- Profiles → **New tab** открывает вкладку в выбранном профиле;
- активный профиль владеет единственным Content Process; переход на вкладку
  другого профиля останавливает старый VPN, открывает store/policy нового,
  перезапускает content-процесс с его storage и proxy;
- `save_all_sessions` сохраняет вкладки каждого профиля в его `session.json`;
- профили без активных вкладок тоже восстанавливаются при старте (до лимита
  памяти).
- `ProfileLock` не даёт открыть один профиль двумя окнами;
- host-wide `tun.lock` не даёт двум окнам поднять TUN.

В этапе 7 это ограничение снято: каждый профиль с вкладками получает свой
Content Process, и они работают одновременно. Отдельные окна остаются удобны
для полной изоляции окон/мониторов.

---

## 8. UI: панель VPN

### 8.1 Настройки → VPN

1. **Статус сессии**
   - имя browser profile / session id;
   - состояние (`Disconnected / Connecting / Connected / Error`);
   - активный ключ, сервер, latency;
   - трафик up/down;
   - кнопки `Connect`, `Disconnect`, `Reconnect`.

2. **Ключи**
   - список: имя, протокол, сервер, активен;
   - `Add key` — вставка `vless://` / `vmess://` / `trojan://`;
   - предпросмотр после парсинга: имя, протокол, сервер, транспорт, TLS/Reality;
   - `Remove`, `Use`;
   - секрет после сохранения не показывается;
   - импорт из файла/буфера обмена (опционально).

3. **Правила трафика**
   - режим `Selective` / `Full`;
   - таблица правил: тип, значение, действие, группа, включено;
   - добавление: Domain (`example.com`, `*.example.com`), IP, CIDR, Port;
   - действия `Direct` / `VPN` / `Block`;
   - группы правил с общим toggle;
   - kill switch (для proxy-режима: при падении sing-box блокировать
     VPN-маршруты; минимум — не отправлять трафик в Direct).

4. **Сессии**
   - матрица «browser profile / automation session → ключ + policy»;
   - `Auto-connect` для сессии;
   - кнопка «Применить» (перезапуск content-процесса сессии).

5. **Диагностика**
   - путь и версия sing-box;
   - локальный порт;
   - последняя ошибка;
   - `Open log`, `Test latency`;
   - `Reinstall runtime` (через `ssc::runtime`).

### 8.2 Popover в тулбаре

- состояние и цвет щита;
- активный ключ + сервер;
- latency;
- `Connect / Disconnect`;
- `Settings` → вкладка VPN.

### 8.3 UX-правила

- VPN выбран, но ключ не добавлен → `Unavailable` с понятной ошибкой.
- Ошибка запуска sing-box → статус `Error`, трафик не идёт напрямую,
  если включён fail-closed.
- Смена ключа/правил при активной сессии → подтверждение «перезапустить
  сессию» (кратковременный разрыв).

---

## 9. Этапы внедрения

### Этап 0. Разблокировать сборку

- [x] Починить `browser-core/src/network` (модули, модели, дубли экспортов).
- [x] Починить вызов `cookie_header` в `browser-automation/plugins/media.rs`.
- [ ] Зафиксировать `pkcs1 = 0.8.0-rc.4` (иначе `rsa 0.10.0-rc.18` не
      компилируется с `pkcs1 0.8.0`).
- [ ] Не смешивать с текущей правкой `servo → vendored servo-script`;
      сначала стабилизировать её, иначе `cargo check --workspace` падает
      на пути `crates/browser-engine/crates/vendor/servo-script`.

**Критерий:** `cargo check --workspace` зелёный.

### Этап 1. `browser-vpn`: ядро без UI — выполнено

- [x] `keys`, `service`, `worker` (через `VpnInstanceManager`, без своего runner).
- [x] Юнит-тесты: парсинг ключа, отсутствие секретов в `keys.json`,
  стабильные/безопасные instance id.
- [x] E2E-проверка: два одновременных proxy-инстанса, разные порты и политики.

**Критерий:** из теста можно поднять/остановить туннель и получить proxy URL —
выполнено.

### Этап 2. Content process: прокси при старте — выполнено

- [x] `ContentOptions.proxy_url`, `build_preferences_with_proxy()`, CLI-аргумент.
- [x] `browser-app` пробрасывает `--content-proxy-url`.
- [ ] Проверка навигации внутри реального Servo content-процесса (следующий шаг).

**Критерий:** навигация управляется локальным прокси без прав root.

### Этап 3. Automation: настоящие per-session VPN — выполнено

- [x] `CreateSessionRequest.vpn { key, mode | policy }`.
- [x] Старт/стоп SSC proxy-инстанса вместе с сессией.
- [x] `--content-proxy-url` в content-процессе automation-сессии.
- [x] `/vpn/keys`, `/vpn/sessions` API; `POST /render` с `session`.
- [x] E2E: Full-сессия получает 200, Selective+Block-сессия — network error,
      обе работают одновременно.
- [x] Стабильный порт сессии при reconnect.

**Критерий:** две сессии имеют разные `proxy_url`, разные правила и разные
выходные IP (при наличии двух реальных ключей) — архитектурно выполнено,
проверено на локальном VLESS-сервере.

### Этап 4. Desktop UI — выполнено

- [x] Панель VPN: статус, ключи, Connect/Disconnect/Reconnect.
- [x] Policy: режим Selective/Full, kill switch, auto-connect.
- [x] Правила domain/IP/CIDR/port и группы правил.
- [x] Policy и выбранный ключ сохраняются **в каталоге browser profile**
      (`<profile>/vpn/{policy.json,session.json}`).
- [x] Popover показывает реальный статус, ключ, сервер, latency, endpoint.
- [x] Auto-connect выполняется **до** запуска content-процесса.
- [x] Connect/Disconnect перезапускает content-процесс с новым прокси.
- [x] Изменение правил/ключа не рвёт страницу: SSC перезапускает sing-box
      на том же порту.

**Критерий:** пользователь добавляет ключ в UI, подключается, видит статус,
правила применяются — выполнено.

### Этап 5. Параллельные desktop-сессии, TUN, импорт/экспорт — выполнено

- [x] Один content-процесс на browser profile/VPN-сессию.
- [x] Параллельные окна: `--profile <id|name>`; кнопка «New window» в Profiles.
      Каждое окно — свой процесс, свой content-процесс, свой SSC root и
      собственный sing-box; общий только key store.
- [x] Runtime-switch профиля внутри окна: перезагрузка ProfileStore, VPN policy,
      SSC instance и content-процесса с новой storage dir и proxy.
- [x] Опциональный системный TUN (`proxy | tun`) через
      `VpnInstanceManager`; предупреждение о root/одном TUN на хост и проверка
      `sudo -n`.
- [x] Импорт ключей из файла и буфера обмена (одна URI на строку или JSON-массив).
- [x] Экспорт/импорт policy JSON.

**Критерий:** несколько desktop-сессий работают параллельно через разные
туннели — выполнено (проверено на двух окнах: разные content-процессы,
разные proxy-порты, Full 200 и Selective+Block reset).

### Этап 6. Смешанные профили в одном окне, locks, UI-полировка — выполнено

- [x] Вкладки разных профилей в одном окне: у `Tab` появился `profile_id`,
      tab strip показывает имя профиля; в Profiles → New tab можно открыть
      вкладку в другом профиле.
- [x] Активный профиль владеет единственным Content Process; при переходе на
      вкладку другого профиля content-процесс перезапускается с его storage,
      VPN policy и proxy. Фоновые вкладки остаются вкладками, но их процесс
      не запущен (экономия памяти/туннелей).
- [x] `ProfileLock` (PID lock в `<profile>/window.lock`): один профиль нельзя
      открыть двумя окнами; stale lock от упавшего процесса переиспользуется.
- [x] Host-wide `tun.lock` в общем key root: второй TUN из другого окна
      отклоняется до старта.
- [x] Кнопка **Install TUN privileges…** в панели VPN (osascript/pkexec →
      `ssc privileges install`).
- [x] Поиск и сортировка правил (manual / value / action).
- [x] Drag-and-drop `.txt/.json` с ключами прямо на панель VPN.

Ограничение этапа 6 снято этапом 7 (несколько Content Process в одном окне).

### Этап 7. Несколько Content Process в одном окне, locks, поиск групп — выполнено

- [x] `PageBackend::Isolated` теперь хранит `HashMap<session, IsolatedSession>`
      и `view_sessions`; у каждого профиля свой `RemoteContentSession`,
      storage dir, host file и proxy args.
- [x] Все вкладки всех профилей создаются в своих Content Process сразу:
      в одном окне одновременно живут N процессов и N sing-box instances.
- [x] `sync_engine_views` поднимает/досоздаёт только недостающие сессии/views.
- [x] VPN-сервис один на окно: `BrowserVpnService::open_window()` с root
      `<shared-keys>/windows/<pid>` (shared key store, window-scoped SSC root).
- [x] `parked_vpns`: у каждого профиля свой `VpnUi`; активный переключается
      без остановки остальных туннелей.
- [x] Респавн одного Content Process восстанавливает только его вкладки.
- [x] Unit-тесты lock-файлов: acquire/release, reentrant same-pid, stale pid,
      live foreign pid (ProfileLock и TunLock).
- [x] Поиск/сортировка групп правил (manual / name / state).
- [x] Drag-and-drop policy JSON (определяется по `settings`/`rules`) и ключей.

**Критерий:** два профиля в одном окне одновременно используют два разных
Content Process и два VPN — проверено на локальном VLESS:
разные storage/порты, A=HTTP 200, B=connection reset.

### Этап 8. LRU, нагрузочные тесты, CI, UI-полировка — выполнено

- [x] LRU-эвикция фоновых Content Process:
      `RUST_BROWSER_MAX_LIVE_SESSIONS` (default 6).
      Активный профиль всегда живой; остальные — по последнему использованию.
      Эвикнутый профиль сохраняет вкладки в tab strip и VpnUi; его процесс и
      views пересоздаются при активации.
- [x] Тесты LRU: active kept, most-recent kept, cap=1, dozens of profiles.
- [x] Нагрузочные/security-тесты locks:
      100 независимых ProfileLock, stale reclaim, owner-only `0600`,
      live foreign PID, 1000 уникальных session id.
- [x] CI workflow `.github/workflows/vpn-locks.yml` для macOS/Ubuntu/Windows:
      `cargo test -p browser-profile --lib window_lock`,
      `cargo test -p browser-vpn --lib tun_lock`.
- [x] Цветовой индикатор профиля: цветная полоса у вкладки + имя профиля.
- [x] Drop policy JSON → предпросмотр (mode/rules/groups/kill switch) с
      кнопками Apply/Cancel; ключи по-прежнему импортируются сразу.

---

## 10. Тестирование

### Unit

- `build_proxy_singbox_config`: TUN отсутствует, inbound loopback, уникальные
  порты, правило `Block` → `action: reject`, `Full` → final `proxy`,
  `Selective` → final `direct`.
- Store: roundtrip JSON, миграция, отсутствие `uri` в `profiles.json`.
- Policy: приоритеты домен/IP/CIDR, wildcard, группы.
- Runner: занятый порт, отсутствующий бинарник, падение процесса, cleanup.

### Integration

- `sing-box check` для сгенерированного конфига (версия 1.13.x).
- Запуск sing-box с mixed inbound и локальным HTTP-сервером.
- Content process: прокси в prefs реально применяется (запрос к локальному
  прокси-серверу-заглушке).
- Automation: 2 сессии → 2 разных порта, независимые правила.
- Рестарт content-процесса при смене настроек.

### E2E

- Реальный `vless://` ключ: подключение, внешний IP, переключение
  `Direct`/`VPN` правилом.
- `Block`-правило: навигация отклоняется.
- Обрыв sing-box: статус `Error`, нет тихого Direct.
- Утечка секретов: grep по логам/IPC/JSON.

---

## 11. Безопасность

- Share-URI — только Keychain; в JSON — только метаданные.
- Content process получает только `http://127.0.0.1:<port>`, без секретов.
- sing-box слушает только `127.0.0.1`, не `0.0.0.0`.
- Конфиг и логи — `0600`, каталог runtime — `0700`.
- Логи redact: UUID, пароли, `public_key`, `short_id` не писать.
- Fail-closed: при выбранном VPN и недоступном туннеле — `Unavailable`,
  никогда не Direct.
- Ограничение доступа к локальному порту: случайный порт + проверка, что
  порт всё ещё наш (PID/сокет), защита от подмены.
- Очистка: `Drop`/shutdown убивает дочерние процессы, удаляет временные
  конфиги; при аварии — startup cleanup по pid-файлу.
- Не запускать TUN без явного согласия пользователя и объяснения root.

---

## 12. Риски и открытые вопросы

1. **Servo и горячая смена прокси.** Подтверждено: клиент создаётся один раз.
   Нужен рестарт content-процесса. Это влияет на UX — предупредить.
2. **SOCKS vs HTTP.** Servo поддерживает HTTP-прокси; используем `mixed`
   inbound и HTTP URL. Если понадобится SOCKS-only — потребуется доработка
   Servo или локальный HTTP→SOCKS мост.
3. **DNS.** В proxy-режиме DNS внутри sing-box. Нужно проверить утечки для
   `Direct`-правил и localhost/LAN.
4. **UDP/QUIC.** HTTP-прокси не покрывает UDP; QUIC/WebRTC могут пойти
   напрямую. Нужен отдельный policy для `network_mode` или отключение QUIC
   в Servo при VPN.
5. **Мультипроцессность desktop.** Вариант B требует привязки вкладки к
   сессии и процесса; это отдельная архитектурная работа.
6. **Ключи и лимиты.** SSC поддерживает `vless/vmess/trojan`; WireGuard и
   другие протоколы — вне SSC v1.
7. **Лицензия.** SSC — MIT; можно использовать и модифицировать, сохранить
   уведомление.
8. **Версии sing-box.** SSC фиксирует `1.13.13`; CLI-флаги и схема конфига
   могут меняться. Нужен `sing-box check` перед запуском.
9. **Текущая конкурентная правка `servo-script`.** Не смешивать с VPN-
   изменениями; сначала стабилизировать сборку.

---

## 13. Что осталось

1. LRU применяется к Content Process; VPN-инстансы фоновых профилей остаются
   запущены. Для десятков профилей можно добавить suspend и для sing-box.
2. Полноценный stress-тест с реальными 20+ профилями и окнами.
3. Windows-тесты locks включены в CI, но нужен прогон на реальном раннере.
4. Мелкий UX: легенда цветов профилей, настройка лимита live-сессий в UI.
5. Предпросмотр diff policy (какие правила добавятся/удалятся), а не только
   сводка.

---

## Приложение A. Проверка гипотезы

На локальном `sing-box 1.13.13` был сгенерирован конфиг из SSC
(`build_singbox_config_from_parsed`), TUN заменён на:

```json
{
  "type": "mixed",
  "tag": "proxy-in",
  "listen": "127.0.0.1",
  "listen_port": 18080
}
```

Результат:

- `sing-box check` — `CONFIG_OK` (после удаления legacy-поля `sniff`);
- процесс запущен без root и слушает `127.0.0.1:18080`;
- HTTP-запрос через `http://127.0.0.1:18080` выполнен успешно;
- Clash API на отдельном порту отвечает.

Это подтверждает: **proxy-режим на сессию технически возможен без TUN и без
привилегий**. Для полноценного E2E нужен реальный share-URI и проверка
выходного IP.
