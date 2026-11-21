//! Browser-facing facade over SSC independent VPN instances.
//!
//! Each browser session maps to one SSC `proxy` instance. Instances have their
//! own key, policy, sing-box process, ports and traffic counters, so different
//! sessions can use different VPN profiles simultaneously.

use crate::keys::KeyStore;
use crate::tun_lock::TunLock;
use browser_core::{ProxyConfig, VpnProfileId, VpnState};
use serde::{Deserialize, Serialize};
use ssc::policy::PolicySnapshot;
use ssc::runtime::SingBoxBackend;
use ssc::service::{
    CreateInstanceRequest, InstanceStatusView, ProfileResolver, ResolvedProfile,
    UpdateInstanceRequest, VpnInstanceManager, VpnState as SscVpnState,
};
use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const INSTANCE_PREFIX: &str = "rb-";
const MAX_SLUG: usize = 40;

/// How a session leaves the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VpnMode {
    /// Loopback proxy (no root, many sessions).
    #[default]
    Proxy,
    /// System TUN (root, one per host).
    Tun,
}

impl VpnMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Tun => "tun",
        }
    }
}

/// One browser session's live VPN status (no secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VpnSessionStatus {
    pub session_id: String,
    pub instance_id: String,
    pub state: VpnState,
    /// `proxy` or `tun`.
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<VpnProfileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    pub healthy: bool,
    pub policy_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl VpnSessionStatus {
    /// Local HTTP proxy route for the engine. Only `http://` endpoints are
    /// usable by Servo today; `socks5` would need an adapter.
    pub fn proxy_config(&self) -> Option<ProxyConfig> {
        let endpoint = self.endpoint.as_deref()?;
        if !endpoint.starts_with("http://") {
            return None;
        }
        Some(ProxyConfig {
            http_proxy_uri: endpoint.to_string(),
            https_proxy_uri: endpoint.to_string(),
            no_proxy: "localhost,127.0.0.1,::1".into(),
        })
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state, VpnState::Connected)
    }
}

/// Credential resolver backed by the browser key store.
struct BrowserResolver {
    keys: Arc<KeyStore>,
}

impl ProfileResolver for BrowserResolver {
    fn resolve(&self, id_or_name: &str) -> Result<ResolvedProfile, String> {
        self.keys.resolve(id_or_name)
    }

    fn active(&self) -> Result<ResolvedProfile, String> {
        self.keys.resolve_active()
    }
}

/// Per-session VPN service. Owns the SSC instance manager and a Tokio runtime.
///
/// `SSC_CONFIG_DIR` is process-global, so only one service should be opened per
/// process. Tests and embedders can use [`BrowserVpnService::open_at`].
pub struct BrowserVpnService {
    root: PathBuf,
    keys_root: PathBuf,
    keys: Arc<KeyStore>,
    manager: VpnInstanceManager,
    runtime: tokio::runtime::Runtime,
    /// Host-wide TUN lock (shared key root).
    tun_lock: Mutex<Option<TunLock>>,
    /// Stable loopback port per session. Servo cannot change its proxy after
    /// startup, so a reconnect must reuse the same port.
    session_ports: Mutex<HashMap<String, u16>>,
    ports_file: PathBuf,
    /// Window-scoped root should be removed on shutdown.
    ephemeral_root: bool,
}

impl BrowserVpnService {
    /// Open the browser VPN service with a browser-wide config root.
    ///
    /// On macOS the default root is `~/Library/Application Support/RustBrowser/vpn`.
    pub fn open() -> Result<Self, String> {
        Self::open_at(default_root())
    }

    /// Window-scoped service: one SSC root per browser window/process, shared
    /// key store and host-wide TUN lock. This allows several profile instances
    /// in one process (multi-profile tabs) without registry conflicts between
    /// windows.
    pub fn open_window() -> Result<Self, String> {
        let keys_root = default_root();
        let windows = keys_root.join("windows");
        std::fs::create_dir_all(&windows)
            .map_err(|e| format!("create vpn windows dir: {e}"))?;
        // Stop detached tunnel workers left behind by crashed/exited browser
        // processes before dropping their roots: otherwise sing-box keeps the
        // old loopback proxy/clash ports occupied and reconnects fail with
        // "port N is already in use".
        stop_dead_window_processes(&windows);
        if let Ok(entries) = std::fs::read_dir(&windows) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                if !crate::tun_lock::pid_alive(pid) {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        let root = windows.join(std::process::id().to_string());
        let mut service = Self::open_with_roots(root, keys_root)?;
        service.ephemeral_root = true;
        Ok(service)
    }

    /// Open with an explicit root. Sets `SSC_CONFIG_DIR` to `<root>/ssc` so the
    /// browser never shares instance state with the standalone SSC CLI.
    pub fn open_at(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        Self::open_with_roots(root.clone(), root)
    }

    /// Open with separate SSC/instance root and key-store root. Desktop uses a
    /// per-profile SSC root (parallel windows) but a shared key store.
    pub fn open_with_roots(
        root: impl Into<PathBuf>,
        keys_root: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let root = root.into();
        let keys_root = keys_root.into();
        std::fs::create_dir_all(&root).map_err(|e| format!("create vpn root: {e}"))?;
        let ssc_dir = root.join("ssc");
        std::fs::create_dir_all(&ssc_dir).map_err(|e| format!("create ssc dir: {e}"))?;
        // Resolve sing-box *before* switching SSC_CONFIG_DIR: the binary usually
        // lives in the standalone SSC directory or in PATH.
        if std::env::var_os("SSC_SINGBOX_PATH").is_none() {
            if let Some(path) = ssc::runtime::find_singbox() {
                std::env::set_var("SSC_SINGBOX_PATH", path);
            }
        }
        // Process-global: must happen before the manager loads its registry.
        std::env::set_var("SSC_CONFIG_DIR", &ssc_dir);

        let keys = Arc::new(KeyStore::open(keys_root.clone())?);
        let resolver = Arc::new(BrowserResolver { keys: keys.clone() });
        let manager = VpnInstanceManager::with_backend_and_resolver(
            Arc::new(SingBoxBackend),
            resolver,
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("browser-vpn")
            .build()
            .map_err(|e| format!("vpn runtime: {e}"))?;
        // Reconcile after a crash: never adopt stale browser-owned sing-box
        // processes from a previous run. Auto-connect will start a fresh one.
        let _ = runtime.block_on(manager.shutdown());
        let ports_file = root.join("session_ports.json");
        let session_ports = load_ports(&ports_file);
        Ok(Self {
            root,
            keys_root,
            keys,
            manager,
            runtime,
            tun_lock: Mutex::new(None),
            session_ports: Mutex::new(session_ports),
            ports_file,
            ephemeral_root: false,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn keys(&self) -> &KeyStore {
        &self.keys
    }

    /// Stable SSC instance id for a browser session id.
    pub fn instance_id(session_id: &str) -> String {
        instance_id_for(session_id)
    }

    /// Loopback port reserved for a session, if one has been allocated.
    pub fn session_port(&self, session_id: &str) -> Option<u16> {
        self.session_ports
            .lock()
            .ok()
            .and_then(|ports| ports.get(session_id).copied())
    }

    fn stable_port(&self, session_id: &str) -> Result<u16, String> {
        if let Some(port) = self.session_port(session_id) {
            return Ok(port);
        }
        self.reserve_free_port(session_id, None)
    }

    /// Forget a session's persisted port and reserve a different one.
    ///
    /// Used when SSC reports the saved port as busy (typically macOS TIME_WAIT
    /// sockets left by the previous sing-box). Keeping the stale port would
    /// fail every reconnect until the user restarts the browser.
    fn reallocate_port(&self, session_id: &str, avoid: u16) -> Result<u16, String> {
        if let Ok(mut ports) = self.session_ports.lock() {
            if ports.remove(session_id).is_some() {
                let _ = save_ports(&self.ports_file, &ports);
            }
        }
        self.reserve_free_port(session_id, Some(avoid))
    }

    fn reserve_free_port(&self, session_id: &str, avoid: Option<u16>) -> Result<u16, String> {
        // Reserve a free loopback port. The listener is dropped immediately;
        // SSC will bind it before any content process starts. Retry when the
        // kernel hands back the port we are trying to move away from.
        for _ in 0..16 {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .map_err(|e| format!("allocate VPN proxy port: {e}"))?;
            let port = listener
                .local_addr()
                .map_err(|e| format!("read VPN proxy port: {e}"))?
                .port();
            drop(listener);
            if Some(port) == avoid {
                continue;
            }
            let mut ports = self
                .session_ports
                .lock()
                .map_err(|_| "vpn port lock poisoned")?;
            ports.insert(session_id.to_string(), port);
            save_ports(&self.ports_file, &ports)?;
            return Ok(port);
        }
        Err("could not allocate a free VPN proxy port".into())
    }

    fn ensure_tun_lock(&self) -> Result<(), String> {
        let mut guard = self.tun_lock.lock().map_err(|_| "tun lock poisoned")?;
        if guard.is_none() {
            *guard = Some(TunLock::acquire(&self.keys_root)?);
        }
        Ok(())
    }

    fn release_tun_lock(&self) {
        if let Ok(mut guard) = self.tun_lock.lock() {
            *guard = None;
        }
    }

    /// Connect a session to a key with an isolated policy (loopback proxy).
    pub fn connect(
        &self,
        session_id: &str,
        key_id: &str,
        policy: &PolicySnapshot,
        kill_switch: bool,
        listen_port: Option<u16>,
    ) -> Result<VpnSessionStatus, String> {
        self.connect_with_mode(
            session_id,
            key_id,
            policy,
            kill_switch,
            listen_port,
            VpnMode::Proxy,
        )
    }

    /// Connect a session using either a loopback proxy or a system TUN.
    pub fn connect_with_mode(
        &self,
        session_id: &str,
        key_id: &str,
        policy: &PolicySnapshot,
        kill_switch: bool,
        listen_port: Option<u16>,
        mode: VpnMode,
    ) -> Result<VpnSessionStatus, String> {
        let session_id = session_id.to_string();
        let key_id = key_id.to_string();
        let policy = policy.clone();
        self.runtime.block_on(self.connect_async(
            &session_id,
            &key_id,
            &policy,
            kill_switch,
            listen_port,
            mode,
        ))
    }

    /// Async variant for callers already inside a Tokio runtime.
    pub async fn connect_async(
        &self,
        session_id: &str,
        key_id: &str,
        policy: &PolicySnapshot,
        kill_switch: bool,
        listen_port: Option<u16>,
        mode: VpnMode,
    ) -> Result<VpnSessionStatus, String> {
        let instance_id = instance_id_for(session_id);
        let name = format!("Browser session {session_id}");
        if mode == VpnMode::Tun {
            self.ensure_tun_lock()?;
        }
        let auto_port = mode == VpnMode::Proxy && listen_port.is_none();
        let mut listen_port = match mode {
            VpnMode::Proxy => Some(match listen_port {
                Some(port) => port,
                None => self.stable_port(session_id)?,
            }),
            VpnMode::Tun => None,
        };
        let mode_str = mode.as_str();
        let exists = self.manager.get_config(&instance_id).await.is_ok();

        // SSC refuses an explicit listen port that cannot be bound right now
        // (plain bind, no SO_REUSEADDR). On macOS a reconnect can hit TIME_WAIT
        // sockets left by the previous sing-box for ~30 s, which would make the
        // saved port unusable even though sing-box itself could bind it. Try a
        // fresh loopback port instead of leaving the tunnel stuck in an error.
        const PORT_ATTEMPTS: usize = 3;
        let mut last_error = String::new();
        for attempt in 0..PORT_ATTEMPTS {
            if exists || attempt > 0 {
                self.manager
                    .update(
                        &instance_id,
                        UpdateInstanceRequest {
                            profile_id: Some(key_id.to_string()),
                            mode: Some(mode_str.into()),
                            proxy_kind: Some("mixed".into()),
                            listen_port,
                            clear_ports: mode == VpnMode::Tun,
                            ..Default::default()
                        },
                    )
                    .await?;
            } else {
                self.manager
                    .create(CreateInstanceRequest {
                        id: Some(instance_id.clone()),
                        name: Some(name.clone()),
                        profile_id: Some(key_id.to_string()),
                        mode: Some(mode_str.into()),
                        proxy_kind: Some("mixed".into()),
                        listen_port,
                        clash_api_port: None,
                        auto_reconnect: Some(true),
                        fail_closed: Some(true),
                        kill_switch: Some(kill_switch),
                        start_on_boot: Some(false),
                        policy: Some(policy.clone()),
                    })
                    .await?;
            }
            self.manager.set_policy(&instance_id, &policy).await?;

            match self.manager.start(&instance_id).await {
                Ok(view) => {
                    if mode == VpnMode::Proxy {
                        self.release_tun_lock();
                    }
                    return Ok(map_status(session_id, view));
                }
                Err(err) => {
                    let retry = auto_port
                        && attempt + 1 < PORT_ATTEMPTS
                        && err.contains("is already in use");
                    last_error = err;
                    if !retry {
                        break;
                    }
                    let old = listen_port.unwrap_or(0);
                    listen_port = Some(self.reallocate_port(session_id, old)?);
                }
            }
        }
        Err(last_error)
    }

    pub fn disconnect(&self, session_id: &str) -> Result<VpnSessionStatus, String> {
        let instance_id = instance_id_for(session_id);
        let view = self.runtime.block_on(async {
            match self.manager.status(&instance_id).await {
                Ok(_) => self.manager.stop(&instance_id).await,
                Err(_) => self.manager.status(&instance_id).await,
            }
        })?;
        self.release_tun_lock();
        Ok(map_status(session_id, view))
    }

    /// Update policy; if the instance is running SSC hot-reloads or restarts
    /// only this instance.
    pub fn set_policy(
        &self,
        session_id: &str,
        policy: &PolicySnapshot,
    ) -> Result<VpnSessionStatus, String> {
        let instance_id = instance_id_for(session_id);
        let policy = policy.clone();
        let view = self
            .runtime
            .block_on(async { self.manager.set_policy(&instance_id, &policy).await })?;
        Ok(map_status(session_id, view))
    }

    pub fn status(&self, session_id: &str) -> Result<Option<VpnSessionStatus>, String> {
        let instance_id = instance_id_for(session_id);
        let result = self
            .runtime
            .block_on(async { self.manager.status(&instance_id).await });
        match result {
            Ok(view) => Ok(Some(map_status(session_id, view))),
            Err(_) => Ok(None),
        }
    }

    /// All browser-owned instances. The reserved SSC `default` instance is
    /// excluded.
    pub fn statuses(&self) -> Result<Vec<VpnSessionStatus>, String> {
        let views = self.runtime.block_on(self.manager.list())?;
        Ok(views
            .into_iter()
            .filter(|v| v.id.starts_with(INSTANCE_PREFIX))
            .map(|v| {
                let session = v
                    .id
                    .strip_prefix(INSTANCE_PREFIX)
                    .unwrap_or(&v.id)
                    .to_string();
                map_status(&session, v)
            })
            .collect())
    }

    pub fn traffic(&self, session_id: &str) -> Result<(u64, u64), String> {
        let instance_id = instance_id_for(session_id);
        let snap = self
            .runtime
            .block_on(async { self.manager.poll_traffic(&instance_id).await })?;
        Ok((snap.bytes_sent, snap.bytes_received))
    }

    pub fn log_tail(&self, session_id: &str, max_bytes: usize) -> Result<String, String> {
        let instance_id = instance_id_for(session_id);
        self.runtime
            .block_on(async { self.manager.log_tail(&instance_id, max_bytes).await })
    }

    /// Drop a session instance and its runtime files.
    pub fn remove(&self, session_id: &str) -> Result<(), String> {
        let instance_id = instance_id_for(session_id);
        self.runtime.block_on(async {
            match self.manager.remove(&instance_id).await {
                Ok(()) => Ok(()),
                Err(e) if e.contains("not found") => Ok(()),
                Err(e) => Err(e),
            }
        })
    }

    pub fn shutdown(&self) {
        let _ = self.runtime.block_on(self.manager.shutdown());
    }

    /// The bundled sing-box path, or an actionable error.
    pub fn singbox_path(&self) -> Result<PathBuf, String> {
        ssc::runtime::resolved_singbox_path()
    }

    /// Whether passwordless TUN elevation is available.
    pub fn tun_privileges_ok(&self) -> bool {
        ssc::runtime::passwordless_tunnel_ok()
    }

    /// Prompt for administrator rights and install SSC's TUN sudoers entry.
    pub fn install_tun_privileges(&self) -> Result<(), String> {
        let system = std::path::Path::new(ssc::runtime::SYSTEM_SSC_BIN);
        if !system.is_file() {
            return Err(format!(
                "{} not found — install SSC system-wide first (PKG or `ssc install --system`)",
                system.display()
            ));
        }
        #[cfg(target_os = "macos")]
        {
            let cmd = format!(
                "{} privileges install",
                system.to_string_lossy().replace('\'', "'\"'\"'")
            );
            let apple = format!(
                "do shell script \"{}\" with administrator privileges",
                cmd.replace('\\', "\\\\").replace('"', "\\\"")
            );
            let status = std::process::Command::new("osascript")
                .args(["-e", &apple])
                .status()
                .map_err(|e| format!("osascript: {e}"))?;
            if !status.success() {
                return Err("privileges install was cancelled or failed".into());
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        {
            let status = std::process::Command::new("pkexec")
                .arg(system)
                .arg("privileges")
                .arg("install")
                .status()
                .map_err(|e| format!("pkexec: {e}"))?;
            if !status.success() {
                return Err("privileges install was cancelled or failed".into());
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Err("TUN privileges install is supported on macOS/Linux only".into())
        }
    }
}

impl Drop for BrowserVpnService {
    fn drop(&mut self) {
        // Best effort: never leave orphan sing-box processes behind.
        let _ = self.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.manager.shutdown()).await;
        });
        if self.ephemeral_root {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn map_status(session_id: &str, view: InstanceStatusView) -> VpnSessionStatus {
    let state = match view.state {
        SscVpnState::Disconnected => VpnState::Disconnected,
        SscVpnState::Connecting => VpnState::Connecting,
        SscVpnState::Connected => VpnState::Connected,
        SscVpnState::Disconnecting => VpnState::Disconnecting,
        SscVpnState::Error => VpnState::Failed {
            reason: view
                .last_error
                .clone()
                .unwrap_or_else(|| "VPN instance error".into()),
        },
    };
    VpnSessionStatus {
        session_id: session_id.to_string(),
        instance_id: view.id,
        state,
        mode: view.mode,
        key_id: view.profile_id.map(VpnProfileId::new),
        key_name: view.profile_name,
        server: view.server,
        endpoint: view.endpoint,
        pid: view.pid,
        bytes_sent: view.bytes_sent,
        bytes_received: view.bytes_received,
        latency_ms: view.latency_ms,
        healthy: view.healthy,
        policy_mode: view.policy_mode,
        last_error: view.last_error,
    }
}

/// `session-id` → `rb-<slug>-<fnv32>` (≤ 64 chars, SSC-safe).
pub fn instance_id_for(session_id: &str) -> String {
    let mut slug = String::with_capacity(MAX_SLUG);
    for ch in session_id.chars() {
        if slug.len() >= MAX_SLUG {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "session" } else { slug };
    format!("{INSTANCE_PREFIX}{slug}-{:08x}", fnv1a(session_id.as_bytes()))
}

fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn load_ports(path: &Path) -> HashMap<String, u16> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_ports(path: &Path, ports: &HashMap<String, u16>) -> Result<(), String> {
    let text = serde_json::to_string_pretty(ports).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("write VPN ports: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("replace VPN ports: {e}"))
}

/// Stop tunnel workers/sing-box processes that belong to stale window roots.
///
/// SSC intentionally detaches workers into their own process group, so when the
/// browser is killed they keep running and keep their loopback ports bound. The
/// window root is part of every worker/sing-box command line, which lets us
/// stop exactly the processes owned by dead windows without touching live
/// windows, other instances or foreign VPN clients.
#[cfg(unix)]
fn stop_dead_window_processes(windows: &Path) {
    let needle = format!("{}/", windows.to_string_lossy());
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
    else {
        return;
    };
    let own = std::process::id();
    let mut pids = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = line.trim();
        let Some((pid, command)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if pid == own || !line.contains(&needle) {
            continue;
        }
        let is_singbox = command.to_ascii_lowercase().contains("sing-box");
        if !is_singbox && !command.contains("__tunnel-worker") {
            continue;
        }
        let Some(owner) = window_owner_after(command, &needle) else {
            continue;
        };
        // A live window always has its root directory. Missing root (or dead
        // owner pid) means the browser that spawned this tunnel is gone.
        let stale = !crate::tun_lock::pid_alive(owner) || !windows.join(owner.to_string()).exists();
        if stale {
            pids.push(pid);
        }
    }
    terminate_pids(pids);
}

/// PID encoded in a window path: `<windows>/<pid>/…`.
#[cfg(unix)]
fn window_owner_after(command: &str, needle: &str) -> Option<u32> {
    let rest = command.split_once(needle)?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(unix)]
fn terminate_pids(mut pids: Vec<u32>) {
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return;
    }
    for &pid in &pids {
        // SAFETY: plain POSIX signal to a PID we just matched by its command line.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    for _ in 0..20 {
        if pids.iter().all(|&pid| !crate::tun_lock::pid_alive(pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for &pid in &pids {
        if crate::tun_lock::pid_alive(pid) {
            // SAFETY: same processes; they ignored SIGTERM for 2 s.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

#[cfg(not(unix))]
fn stop_dead_window_processes(_windows: &Path) {}

/// Default browser VPN root.
pub fn default_root() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("org", "RustBrowser", "RustBrowser") {
        return proj.data_dir().join("vpn");
    }
    PathBuf::from("data/vpn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_ids_are_stable_and_safe() {
        let a = instance_id_for("work");
        let b = instance_id_for("work");
        assert_eq!(a, b);
        assert!(a.starts_with("rb-work-"));
        assert!(a.len() <= 64);
        assert!(ssc::core::validate_instance_id(&a).is_ok());
        assert_ne!(instance_id_for("work 1"), instance_id_for("work/1"));
        assert!(instance_id_for("../../etc/passwd").starts_with("rb-"));
        assert!(!instance_id_for("../../etc/passwd").contains(".."));
    }

    #[test]
    fn default_policy_is_selective_direct() {
        let policy = PolicySnapshot::default();
        assert_eq!(policy.settings.mode, ssc::policy::PolicyMode::Selective);
    }

    #[test]
    fn thousand_session_ids_are_unique_and_safe() {
        let mut ids = std::collections::HashSet::new();
        for i in 0..1000 {
            let id = instance_id_for(&format!("profile-{i}/with spaces"));
            assert!(ids.insert(id.clone()), "duplicate instance id: {id}");
            assert!(id.len() <= 64);
            assert!(ssc::core::validate_instance_id(&id).is_ok());
        }
    }
}
