//! Desktop VPN state: per-profile policy, key selection and SSC instances.

use browser_core::{VpnState, FAIL_CLOSED_PROXY_URI};
use browser_vpn::{
    Action, BrowserVpnService, MatchKind, PolicyMode, PolicyRule, PolicySnapshot, ProfileVpnStore,
    RuleGroup, VpnKey, VpnMode, VpnSessionSettings, VpnSessionStatus,
};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

enum VpnEvent {
    Connected(VpnSessionStatus),
    Disconnected,
    PolicyApplied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuleSort {
    #[default]
    Manual,
    Value,
    Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupSort {
    #[default]
    Manual,
    Name,
    State,
}

#[derive(Debug, Clone)]
pub struct PolicyPreview {
    pub source: String,
    pub policy: PolicySnapshot,
}

pub struct VpnUi {
    pub service: Option<Arc<BrowserVpnService>>,
    pub store: Option<ProfileVpnStore>,
    pub session_id: String,
    pub keys: Vec<VpnKey>,
    pub policy: PolicySnapshot,
    pub settings: VpnSessionSettings,
    pub status: Option<VpnSessionStatus>,
    pub applied_proxy: Option<String>,
    /// True when the engine can switch routes at runtime (isolated content process).
    pub runtime_switch_ok: bool,
    /// User wants VPN for this session. Kept true across transient errors so a
    /// dropped tunnel fails closed instead of silently switching to Direct.
    pub intent: bool,
    /// This session's policy requires a tunnel. Unlike [`Self::intent`], this is
    /// not cleared by a failed connection or by auto-connect being unavailable;
    /// the content process then gets a dead loopback proxy instead of Direct.
    pub required: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub key_input: String,
    pub rule_kind: MatchKind,
    pub rule_value: String,
    pub rule_action: Action,
    pub rule_group: Option<String>,
    pub group_name: String,
    pub group_query: String,
    pub group_sort: GroupSort,
    pub rule_query: String,
    pub rule_sort: RuleSort,
    pub policy_preview: Option<PolicyPreview>,
    pub last_refresh: Instant,
    tun_privileges_ok: Option<bool>,
    tun_privileges_at: Instant,
    pending: Option<Receiver<Result<VpnEvent, String>>>,
}

impl VpnUi {
    pub fn open(
        service: Option<Arc<BrowserVpnService>>,
        profile_dir: &Path,
        session_id: String,
    ) -> Self {
        let vpn_dir = profile_dir.join("vpn");
        let store = ProfileVpnStore::open(&vpn_dir).ok();
        let error = if service.is_none() {
            Some("VPN runtime is not available".to_string())
        } else {
            None
        };
        let policy = store
            .as_ref()
            .map(|s| s.load_policy())
            .unwrap_or_else(browser_vpn::default_policy);
        let settings = store
            .as_ref()
            .map(|s| s.load_settings())
            .unwrap_or_default();
        let intent = settings.auto_connect;
        let mut ui = Self {
            service,
            store,
            session_id,
            keys: Vec::new(),
            policy,
            settings,
            status: None,
            applied_proxy: None,
            runtime_switch_ok: false,
            intent,
            required: intent,
            busy: false,
            error,
            key_input: String::new(),
            rule_kind: MatchKind::Domain,
            rule_value: String::new(),
            rule_action: Action::Vpn,
            rule_group: None,
            group_name: String::new(),
            group_query: String::new(),
            group_sort: GroupSort::Manual,
            rule_query: String::new(),
            rule_sort: RuleSort::Manual,
            policy_preview: None,
            last_refresh: Instant::now() - Duration::from_secs(10),
            tun_privileges_ok: None,
            tun_privileges_at: Instant::now() - Duration::from_secs(60),
            pending: None,
        };
        ui.refresh_keys();
        ui.refresh_status();
        ui
    }

    pub fn has_saved_policy(&self) -> bool {
        self.store
            .as_ref()
            .map(ProfileVpnStore::has_policy)
            .unwrap_or(false)
    }

    /// Connecting a session that never had an explicit policy means "protect
    /// this session", not "split-tunnel everything Direct". The library default
    /// is Selective with no rules; that is indistinguishable from Direct even
    /// though the tunnel reports Connected.
    fn ensure_default_full_policy(&mut self) {
        if !self.has_saved_policy() && self.policy.settings.mode != PolicyMode::Full {
            self.policy.settings.mode = PolicyMode::Full;
            self.persist_policy();
        }
    }

    pub fn refresh_keys(&mut self) {
        if let Some(service) = &self.service {
            match service.keys().list() {
                Ok(keys) => {
                    self.keys = keys;
                    if self.settings.key_id.is_none() {
                        self.settings.key_id = self.keys.first().map(|k| k.id.clone());
                    }
                }
                Err(err) => self.error = Some(err),
            }
        }
    }

    pub fn refresh_status(&mut self) {
        if self.busy {
            return;
        }
        let Some(service) = &self.service else {
            return;
        };
        match service.status(&self.session_id) {
            Ok(Some(mut status)) => {
                if status.is_connected() {
                    if let Ok((sent, received)) = service.traffic(&self.session_id) {
                        status.bytes_sent = sent;
                        status.bytes_received = received;
                    }
                }
                self.status = Some(status);
            }
            Ok(None) => self.status = None,
            Err(err) => self.error = Some(err),
        }
    }

    pub fn poll(&mut self) -> Option<Result<(), String>> {
        let rx = self.pending.as_ref()?;
        match rx.try_recv() {
            Ok(result) => {
                self.pending = None;
                self.busy = false;
                match result {
                    Ok(VpnEvent::Connected(status)) => {
                        self.status = Some(status);
                        self.error = None;
                        Some(Ok(()))
                    }
                    Ok(VpnEvent::Disconnected) => {
                        self.status = None;
                        self.error = None;
                        Some(Ok(()))
                    }
                    Ok(VpnEvent::PolicyApplied) => {
                        self.refresh_status();
                        self.error = None;
                        Some(Ok(()))
                    }
                    Err(err) => {
                        self.error = Some(err.clone());
                        Some(Err(err))
                    }
                }
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.busy = false;
                let err = "VPN action thread stopped unexpectedly".to_string();
                self.error = Some(err.clone());
                Some(Err(err))
            }
        }
    }

    /// Blocking connect used before the content process starts.
    pub fn startup_proxy(&mut self) -> Option<String> {
        self.refresh_keys();
        if !self.settings.auto_connect {
            self.intent = false;
            return None;
        }
        self.intent = true;
        self.ensure_default_full_policy();
        let Some(key) = self.active_key_id() else {
            self.intent = false;
            self.error = Some(
                "Auto-connect is on but no VPN key is selected — this container is network-blocked"
                    .into(),
            );
            return None;
        };
        let service = self.service.as_ref()?.clone();
        let policy = self.policy.clone();
        match service.connect_with_mode(
            &self.session_id,
            &key,
            &policy,
            policy.settings.kill_switch,
            None,
            self.settings.mode,
        ) {
            Ok(status) => {
                let proxy = if self.settings.mode == VpnMode::Proxy {
                    status.endpoint.clone()
                } else {
                    None
                };
                self.status = Some(status);
                self.applied_proxy = proxy.clone();
                proxy
            }
            Err(err) => {
                // Keep `required` set. The controller substitutes a dead
                // loopback proxy for this session, so a failed mandatory VPN
                // never leaks traffic through Direct.
                self.intent = false;
                self.error = Some(format!(
                    "VPN auto-connect failed — this session is network-blocked: {err}"
                ));
                None
            }
        }
    }

    pub fn active_key_id(&self) -> Option<String> {
        self.settings
            .key_id
            .clone()
            .or_else(|| self.keys.first().map(|k| k.id.clone()))
    }

    pub fn active_key_name(&self) -> Option<&str> {
        let id = self.active_key_id()?;
        self.keys
            .iter()
            .find(|k| k.id == id)
            .map(|k| k.name.as_str())
    }

    pub fn active_proxy(&self) -> Option<String> {
        if self.settings.mode != VpnMode::Proxy {
            return None;
        }
        self.status
            .as_ref()
            .filter(|s| s.is_connected())
            .and_then(|s| s.endpoint.clone())
    }

    pub fn is_tun(&self) -> bool {
        self.settings.mode == VpnMode::Tun
    }

    /// Proxy the content process should use right now. While the tunnel is
    /// reconnecting we keep the last proxy (fail-closed), never fall back to
    /// Direct unless the user explicitly disconnected. A required session that
    /// never established a tunnel gets a dead loopback proxy instead of `None`.
    pub fn desired_proxy(&self) -> Option<String> {
        if !self.intent {
            if self.required {
                return Some(
                    self.applied_proxy
                        .clone()
                        .unwrap_or_else(|| FAIL_CLOSED_PROXY_URI.to_string()),
                );
            }
            return None;
        }
        self.active_proxy()
            .or_else(|| self.applied_proxy.clone())
            .or_else(|| {
                self.required
                    .then(|| FAIL_CLOSED_PROXY_URI.to_string())
            })
    }

    pub fn is_connected(&self) -> bool {
        self.status
            .as_ref()
            .map(VpnSessionStatus::is_connected)
            .unwrap_or(false)
    }

    pub fn ui_state(&self) -> crate::controller::VpnUiState {
        use crate::controller::VpnUiState;
        if self.busy {
            return VpnUiState::Connecting;
        }
        match &self.status {
            Some(status) => match &status.state {
                VpnState::Connected => VpnUiState::On,
                VpnState::Connecting | VpnState::Reconnecting => VpnUiState::Connecting,
                VpnState::Failed { .. } => VpnUiState::Error,
                _ => VpnUiState::Off,
            },
            None if self.error.is_some() => VpnUiState::Error,
            None => VpnUiState::Off,
        }
    }

    pub fn persist_policy(&mut self) {
        if let Some(store) = &self.store {
            if let Err(err) = store.save_policy(&self.policy) {
                self.error = Some(err);
            }
        }
    }

    pub fn persist_settings(&mut self) {
        if let Some(store) = &self.store {
            if let Err(err) = store.save_settings(&self.settings) {
                self.error = Some(err);
            }
        }
    }

    pub fn connect(&mut self) {
        if self.busy {
            return;
        }
        if !self.runtime_switch_ok && self.settings.mode == VpnMode::Proxy {
            self.error = Some(
                "Restart the browser to enable this VPN key (isolated Content Process required)"
                    .into(),
            );
            return;
        }
        let Some(service) = self.service.as_ref().cloned() else {
            self.error = Some("VPN service is not available".into());
            return;
        };
        let Some(key) = self.active_key_id() else {
            self.error = Some("Add a VPN key first".into());
            return;
        };
        self.ensure_default_full_policy();
        self.persist_settings();
        let session = self.session_id.clone();
        let policy = self.policy.clone();
        let kill_switch = policy.settings.kill_switch;
        let mode = self.settings.mode;
        self.intent = true;
        self.required = true;
        self.busy = true;
        self.error = None;
        self.spawn(move || {
            service
                .connect_with_mode(&session, &key, &policy, kill_switch, None, mode)
                .map(VpnEvent::Connected)
        });
    }

    pub fn disconnect(&mut self) {
        if self.busy {
            return;
        }
        if !self.runtime_switch_ok
            && self.settings.mode == VpnMode::Proxy
            && self.applied_proxy.is_some()
        {
            self.error = Some(
                "Restart the browser to disable this VPN (isolated Content Process required)"
                    .into(),
            );
            return;
        }
        let Some(service) = self.service.as_ref().cloned() else {
            return;
        };
        let session = self.session_id.clone();
        // Explicit user action: this session may fall back to Direct unless its
        // container network policy still requires VPN (checked by the router).
        self.intent = false;
        self.required = false;
        self.busy = true;
        self.error = None;
        self.spawn(move || {
            service.disconnect(&session)?;
            Ok(VpnEvent::Disconnected)
        });
    }

    pub fn apply_policy(&mut self) {
        self.persist_policy();
        if self.busy || !self.is_connected() {
            return;
        }
        let Some(service) = self.service.as_ref().cloned() else {
            return;
        };
        let session = self.session_id.clone();
        let policy = self.policy.clone();
        self.busy = true;
        self.error = None;
        self.spawn(move || {
            service.set_policy(&session, &policy)?;
            Ok(VpnEvent::PolicyApplied)
        });
    }

    fn spawn<F>(&mut self, job: F)
    where
        F: FnOnce() -> Result<VpnEvent, String> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let _ = std::thread::Builder::new()
            .name("browser-vpn-ui".into())
            .spawn(move || {
                let _ = tx.send(job());
            });
    }

    pub fn add_key(&mut self) -> Result<(), String> {
        let uri = self.key_input.trim().to_string();
        if uri.is_empty() {
            return Err("Paste a vless://, vmess:// or trojan:// key".into());
        }
        let Some(service) = &self.service else {
            return Err("VPN service is not available".into());
        };
        let key = service.keys().add_uri(&uri)?;
        self.key_input.clear();
        self.settings.key_id = Some(key.id);
        self.persist_settings();
        self.refresh_keys();
        Ok(())
    }

    pub fn remove_key(&mut self, id: &str) {
        let active = self.status.as_ref().and_then(|s| s.key_id.as_ref()).map(|k| k.0.as_str())
            == Some(id);
        if active && self.applied_proxy.is_some() && !self.runtime_switch_ok {
            self.error = Some(
                "Restart the browser before removing the key used by the active tunnel".into(),
            );
            return;
        }
        let Some(service) = &self.service else {
            return;
        };
        if let Err(err) = service.keys().remove(id) {
            self.error = Some(err);
            return;
        }
        if active {
            self.disconnect();
        }
        if self.settings.key_id.as_deref() == Some(id) {
            self.settings.key_id = None;
        }
        self.persist_settings();
        self.refresh_keys();
    }

    pub fn select_key(&mut self, id: &str) {
        self.settings.key_id = Some(id.to_string());
        self.persist_settings();
    }

    /// Import one or more share URIs from text (one per line, or a JSON array).
    pub fn import_keys_from_text(&mut self, text: &str) -> Result<usize, String> {
        let Some(service) = &self.service else {
            return Err("VPN service is not available".into());
        };
        let entries: Vec<String> = {
            let trimmed = text.trim();
            if trimmed.starts_with('[') {
                serde_json::from_str::<Vec<String>>(trimmed)
                    .map_err(|e| format!("parse key list: {e}"))?
            } else {
                trimmed
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(str::to_string)
                    .collect()
            }
        };
        let mut added = 0usize;
        let mut errors = Vec::new();
        let mut first_id = None;
        for (index, uri) in entries.iter().enumerate() {
            match service.keys().add_uri(uri) {
                Ok(key) => {
                    added += 1;
                    first_id.get_or_insert(key.id);
                }
                Err(err) => errors.push(format!("line {}: {err}", index + 1)),
            }
        }
        if added == 0 {
            return Err(if errors.is_empty() {
                "no VPN keys found".into()
            } else {
                errors.join("; ")
            });
        }
        if self.settings.key_id.is_none() {
            self.settings.key_id = first_id;
            self.persist_settings();
        }
        self.refresh_keys();
        if errors.is_empty() {
            Ok(added)
        } else {
            Err(format!("imported {added}, skipped: {}", errors.join("; ")))
        }
    }

    pub fn import_keys_from_file(&mut self, path: &std::path::Path) -> Result<usize, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        self.import_keys_from_text(&text)
    }

    pub fn import_keys_from_clipboard(&mut self) -> Result<usize, String> {
        let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("clipboard: {e}"))?;
        let text = clipboard.get_text().map_err(|e| format!("clipboard: {e}"))?;
        self.import_keys_from_text(&text)
    }

    pub fn export_policy_to(&self, path: &std::path::Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&self.policy).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn import_policy_from(&mut self, path: &std::path::Path) -> Result<(), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        self.import_policy_from_text(&text)
    }

    pub fn import_policy_from_text(&mut self, text: &str) -> Result<(), String> {
        let policy: PolicySnapshot =
            serde_json::from_str(text).map_err(|e| format!("parse policy: {e}"))?;
        self.policy = policy;
        self.persist_policy();
        self.apply_policy();
        Ok(())
    }

    /// Parse a policy without applying it; the UI shows a preview first.
    pub fn preview_policy_from_text(
        &mut self,
        text: &str,
        source: impl Into<String>,
    ) -> Result<(), String> {
        let policy: PolicySnapshot =
            serde_json::from_str(text).map_err(|e| format!("parse policy: {e}"))?;
        self.policy_preview = Some(PolicyPreview {
            source: source.into(),
            policy,
        });
        Ok(())
    }

    pub fn apply_policy_preview(&mut self) {
        let Some(preview) = self.policy_preview.take() else {
            return;
        };
        self.policy = preview.policy;
        self.persist_policy();
        self.apply_policy();
    }

    pub fn cancel_policy_preview(&mut self) {
        self.policy_preview = None;
    }

    pub fn set_mode(&mut self, mode: PolicyMode) {
        self.policy.settings.mode = mode;
        self.persist_policy();
        self.apply_policy();
    }

    pub fn set_kill_switch(&mut self, enabled: bool) {
        self.policy.settings.kill_switch = enabled;
        self.persist_policy();
        self.apply_policy();
    }

    /// Switch between loopback proxy and system TUN. A live tunnel is stopped;
    /// the user connects again with the new transport.
    pub fn set_tunnel_mode(&mut self, mode: VpnMode) {
        if self.settings.mode == mode {
            return;
        }
        if !self.runtime_switch_ok && self.applied_proxy.is_some() {
            self.error = Some(
                "Restart the browser to change the VPN transport (isolated Content Process required)"
                    .into(),
            );
            return;
        }
        self.settings.mode = mode;
        self.persist_settings();
        if self.is_connected() {
            self.disconnect();
        }
    }

    pub fn add_rule(&mut self) {
        let value = self.rule_value.trim();
        if value.is_empty() {
            return;
        }
        let mut rule = PolicyRule::new(self.rule_kind, value, self.rule_action);
        if let Some(group) = self.rule_group.clone() {
            rule = rule.with_group(group);
        }
        self.policy.rules.push(rule);
        self.rule_value.clear();
        self.persist_policy();
        self.apply_policy();
    }

    pub fn remove_rule(&mut self, id: &str) {
        self.policy.rules.retain(|r| r.id != id);
        self.persist_policy();
        self.apply_policy();
    }

    pub fn toggle_rule(&mut self, id: &str) {
        if let Some(rule) = self.policy.rules.iter_mut().find(|r| r.id == id) {
            rule.enabled = !rule.enabled;
            self.persist_policy();
            self.apply_policy();
        }
    }

    pub fn add_group(&mut self) {
        let name = self.group_name.trim();
        if name.is_empty() {
            return;
        }
        self.policy.groups.push(RuleGroup::new(name));
        self.group_name.clear();
        self.persist_policy();
        self.apply_policy();
    }

    pub fn toggle_group(&mut self, id: &str) {
        if let Some(group) = self.policy.groups.iter_mut().find(|g| g.id == id) {
            group.enabled = !group.enabled;
            self.persist_policy();
            self.apply_policy();
        }
    }

    pub fn remove_group(&mut self, id: &str) {
        self.policy.groups.retain(|g| g.id != id);
        for rule in &mut self.policy.rules {
            if rule.group_id.as_deref() == Some(id) {
                rule.group_id = None;
            }
        }
        if self.rule_group.as_deref() == Some(id) {
            self.rule_group = None;
        }
        self.persist_policy();
        self.apply_policy();
    }

    pub fn group_name_for(&self, id: &str) -> Option<&str> {
        self.policy
            .groups
            .iter()
            .find(|g| g.id == id)
            .map(|g| g.name.as_str())
    }

    pub fn singbox_path(&self) -> Option<String> {
        self.service
            .as_ref()
            .and_then(|s| s.singbox_path().ok())
            .map(|p| p.display().to_string())
    }

    pub fn tun_privileges_ok(&mut self) -> bool {
        if self.tun_privileges_at.elapsed() < Duration::from_secs(30) {
            return self.tun_privileges_ok.unwrap_or(false);
        }
        self.tun_privileges_at = Instant::now();
        let ok = self
            .service
            .as_ref()
            .map(|s| s.tun_privileges_ok())
            .unwrap_or(false);
        self.tun_privileges_ok = Some(ok);
        ok
    }

    pub fn install_tun_privileges(&mut self) -> Result<(), String> {
        let Some(service) = &self.service else {
            return Err("VPN service is not available".into());
        };
        service.install_tun_privileges()?;
        self.tun_privileges_ok = None;
        self.tun_privileges_at = Instant::now() - Duration::from_secs(60);
        Ok(())
    }

    pub fn refresh_status_periodically(&mut self) {
        if self.busy {
            return;
        }
        if self.last_refresh.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_refresh = Instant::now();
        self.refresh_status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ui(name: &str) -> VpnUi {
        let dir = std::env::temp_dir().join(format!(
            "rb-vpn-route-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let ui = VpnUi::open(None, &dir, name.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        ui
    }

    #[test]
    fn required_session_without_tunnel_uses_dead_proxy() {
        let mut ui = test_ui("required");
        ui.settings.auto_connect = false;
        ui.required = true;
        ui.intent = false;
        ui.applied_proxy = None;
        assert_eq!(
            ui.desired_proxy().as_deref(),
            Some(FAIL_CLOSED_PROXY_URI)
        );

        ui.required = false;
        assert_eq!(ui.desired_proxy(), None);
    }

    #[test]
    fn explicit_disconnect_allows_direct_only_when_not_required() {
        let mut ui = test_ui("disconnect");
        ui.required = false;
        ui.intent = false;
        ui.applied_proxy = Some("http://127.0.0.1:18080".into());
        assert_eq!(ui.desired_proxy(), None);
    }

    #[test]
    fn first_connect_defaults_to_full_policy() {
        let dir = std::env::temp_dir().join(format!(
            "rb-vpn-full-policy-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ui = VpnUi::open(None, &dir, "container".into());
        assert_eq!(ui.policy.settings.mode, PolicyMode::Selective);
        ui.ensure_default_full_policy();
        assert_eq!(ui.policy.settings.mode, PolicyMode::Full);
        assert!(ui.has_saved_policy());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_selective_policy_survives_connect_default() {
        let dir = std::env::temp_dir().join(format!(
            "rb-vpn-selective-policy-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ProfileVpnStore::open(dir.join("vpn")).unwrap();
        let mut policy = browser_vpn::default_policy();
        policy.settings.mode = PolicyMode::Selective;
        store.save_policy(&policy).unwrap();

        let mut ui = VpnUi::open(None, &dir, "container".into());
        ui.ensure_default_full_policy();
        assert_eq!(ui.policy.settings.mode, PolicyMode::Selective);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
