//! Per-browser-profile VPN settings.
//!
//! Keys are browser-wide (one key store), while the routing policy and the
//! selected key are stored inside each browser profile. That lets two profiles
//! use different tunnels/policies without duplicating secrets.

use serde::{Deserialize, Serialize};
use ssc::policy::PolicySnapshot;
use std::path::{Path, PathBuf};

use crate::service::VpnMode;

/// Small session-level settings stored next to the policy.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VpnSessionSettings {
    /// Selected key id (not a name, so renames do not break the binding).
    #[serde(default)]
    pub key_id: Option<String>,
    /// Connect this profile's VPN before the content process starts.
    #[serde(default)]
    pub auto_connect: bool,
    /// Loopback proxy or system TUN.
    #[serde(default)]
    pub mode: VpnMode,
}

pub struct ProfileVpnStore {
    dir: PathBuf,
}

impl ProfileVpnStore {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| format!("create vpn profile dir: {e}"))?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn policy_path(&self) -> PathBuf {
        self.dir.join("policy.json")
    }

    /// True when this profile already has an explicit policy. A missing policy
    /// loads the library default (Selective), which is not the same as a user
    /// choice.
    pub fn has_policy(&self) -> bool {
        self.policy_path().is_file()
    }

    fn session_path(&self) -> PathBuf {
        self.dir.join("session.json")
    }

    pub fn load_policy(&self) -> PolicySnapshot {
        std::fs::read_to_string(self.policy_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(crate::default_policy)
    }

    pub fn save_policy(&self, policy: &PolicySnapshot) -> Result<(), String> {
        let text = serde_json::to_string_pretty(policy).map_err(|e| e.to_string())?;
        atomic_write(&self.policy_path(), &text)
    }

    pub fn load_settings(&self) -> VpnSessionSettings {
        std::fs::read_to_string(self.session_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save_settings(&self, settings: &VpnSessionSettings) -> Result<(), String> {
        let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
        atomic_write(&self.session_path(), &text)
    }
}

fn atomic_write(path: &Path, body: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create vpn dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("write {}: {e}", path.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PolicyMode, PolicyRule, MatchKind, Action};

    #[test]
    fn policy_and_settings_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileVpnStore::open(dir.path()).unwrap();
        let mut policy = crate::policy_with_mode(PolicyMode::Full);
        policy.rules.push(PolicyRule::new(
            MatchKind::Domain,
            "example.com",
            Action::Block,
        ));
        store.save_policy(&policy).unwrap();

        let loaded = store.load_policy();
        assert_eq!(loaded.settings.mode, PolicyMode::Full);
        assert_eq!(loaded.rules.len(), 1);

        store
            .save_settings(&VpnSessionSettings {
                key_id: Some("k1".into()),
                auto_connect: true,
                mode: VpnMode::Proxy,
            })
            .unwrap();
        let settings = store.load_settings();
        assert_eq!(settings.key_id.as_deref(), Some("k1"));
        assert!(settings.auto_connect);
    }
}
