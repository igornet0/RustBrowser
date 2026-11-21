//! Plugin layer: manifests, an install/enable registry, and the built-in
//! media download plugin.
//!
//! Plugins are declared as JSON manifests under `<automation-data>/plugins`.
//! A manifest lists the capabilities a plugin provides; the automation server
//! refuses to run a plugin whose manifest is missing or disabled. The `media`
//! plugin ships built-in and provides `media_scan` + `media_download`.

pub mod media;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Capabilities a plugin may advertise. Unknown capabilities are rejected on
/// install so the registry stays a closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    /// Scan a rendered page for downloadable media URLs.
    MediaScan,
    /// Download a media URL with the session's cookies.
    MediaDownload,
}

impl PluginCapability {
    pub const ALL: [Self; 2] = [Self::MediaScan, Self::MediaDownload];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MediaScan => "media_scan",
            Self::MediaDownload => "media_download",
        }
    }
}

pub const MEDIA_PLUGIN_ID: &str = "media";
pub const MAX_PLUGIN_ID_LENGTH: usize = 64;
pub const MAX_PLUGIN_NAME: usize = 128;
pub const MAX_PLUGIN_VERSION: usize = 32;
pub const MAX_PLUGIN_DESCRIPTION: usize = 512;

/// A plugin's declared identity and capabilities.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    /// Built-in plugins cannot be uninstalled; users may only disable them.
    #[serde(default)]
    pub builtin: bool,
    /// Disabled plugins keep their manifest but refuse new jobs.
    #[serde(default)]
    pub enabled: bool,
}

impl PluginManifest {
    pub fn media_builtin() -> Self {
        Self {
            id: MEDIA_PLUGIN_ID.into(),
            name: "Media Downloader".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            description: "Scans a page for videos, audio and images, and downloads them with the session's cookies.".into(),
            capabilities: vec![PluginCapability::MediaScan, PluginCapability::MediaDownload],
            builtin: true,
            enabled: true,
        }
    }

    /// Validate a caller-supplied manifest before install.
    pub fn validate(self) -> Result<Self, String> {
        let id = self.id.trim().to_string();
        if id.is_empty() || id.len() > MAX_PLUGIN_ID_LENGTH {
            return Err(format!(
                "plugin id must be 1..={MAX_PLUGIN_ID_LENGTH} characters"
            ));
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("plugin id may contain only letters, digits, '-' and '_'".into());
        }
        if self.builtin {
            return Err("builtin plugins cannot be installed from a manifest".into());
        }
        let name = self.name.trim().to_string();
        if name.is_empty() || name.chars().count() > MAX_PLUGIN_NAME {
            return Err(format!(
                "plugin name must be 1..={MAX_PLUGIN_NAME} characters"
            ));
        }
        let version = self.version.trim().to_string();
        if version.is_empty() || version.len() > MAX_PLUGIN_VERSION {
            return Err(format!(
                "plugin version must be 1..={MAX_PLUGIN_VERSION} characters"
            ));
        }
        if self.capabilities.is_empty() {
            return Err("plugin must declare at least one capability".into());
        }
        Ok(Self {
            id,
            name,
            version,
            description: self
                .description
                .trim()
                .chars()
                .take(MAX_PLUGIN_DESCRIPTION)
                .collect(),
            capabilities: self.capabilities,
            builtin: false,
            enabled: self.enabled,
        })
    }
}

/// `POST /plugins/{id}/enabled`
#[derive(Debug, Clone, Deserialize)]
pub struct PluginEnabledRequest {
    pub enabled: bool,
}

/// Installed plugin manifests, persisted as one JSON file per plugin.
pub struct PluginRegistry {
    dir: PathBuf,
    inner: Mutex<BTreeMap<String, PluginManifest>>,
}

impl PluginRegistry {
    /// Load manifests from `dir`, ensuring the built-in media plugin exists.
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let mut map = BTreeMap::new();

        let media = Self::load_media(dir)?;
        map.insert(media.id.clone(), media);

        for entry in std::fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw) else {
                tracing::warn!(path = %path.display(), "skipping invalid plugin manifest");
                continue;
            };
            if manifest.builtin || manifest.id == MEDIA_PLUGIN_ID {
                continue;
            }
            map.insert(manifest.id.clone(), manifest);
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            inner: Mutex::new(map),
        })
    }

    fn load_media(dir: &Path) -> Result<PluginManifest, String> {
        let path = dir.join(format!("{MEDIA_PLUGIN_ID}.json"));
        let mut manifest = PluginManifest::media_builtin();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(existing) = serde_json::from_str::<PluginManifest>(&raw) {
                if existing.id == MEDIA_PLUGIN_ID {
                    manifest.enabled = existing.enabled;
                }
            }
        }
        Self::write_manifest(dir, &manifest)?;
        Ok(manifest)
    }

    fn write_manifest(dir: &Path, manifest: &PluginManifest) -> Result<(), String> {
        let path = dir.join(format!("{}.json", manifest.id));
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, data).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))?;
        Ok(())
    }

    pub fn list(&self) -> Vec<PluginManifest> {
        self.inner
            .lock()
            .expect("plugin registry poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<PluginManifest> {
        self.inner
            .lock()
            .expect("plugin registry poisoned")
            .get(id)
            .cloned()
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        self.get(id).is_some_and(|m| m.enabled)
    }

    pub fn install(&self, manifest: PluginManifest) -> Result<PluginManifest, String> {
        let manifest = manifest.validate()?;
        Self::write_manifest(&self.dir, &manifest)?;
        self.inner
            .lock()
            .expect("plugin registry poisoned")
            .insert(manifest.id.clone(), manifest.clone());
        Ok(manifest)
    }

    pub fn uninstall(&self, id: &str) -> Result<(), String> {
        let mut map = self.inner.lock().expect("plugin registry poisoned");
        let Some(existing) = map.get(id) else {
            return Err(format!("plugin `{id}` is not installed"));
        };
        if existing.builtin {
            return Err(format!("plugin `{id}` is built-in and cannot be uninstalled"));
        }
        let path = self.dir.join(format!("{id}.json"));
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
        map.remove(id);
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<PluginManifest, String> {
        let updated = {
            let mut map = self.inner.lock().expect("plugin registry poisoned");
            let Some(manifest) = map.get_mut(id) else {
                return Err(format!("plugin `{id}` is not installed"));
            };
            manifest.enabled = enabled;
            manifest.clone()
        };
        Self::write_manifest(&self.dir, &updated)?;
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn builtin_media_is_always_present_and_persists_toggle() {
        let dir = tempdir().unwrap();
        let reg = PluginRegistry::open(dir.path()).unwrap();
        assert!(reg.is_enabled(MEDIA_PLUGIN_ID));
        reg.set_enabled(MEDIA_PLUGIN_ID, false).unwrap();

        let reopened = PluginRegistry::open(dir.path()).unwrap();
        assert!(!reopened.is_enabled(MEDIA_PLUGIN_ID), "disabled state persisted");
        assert!(
            reopened.uninstall(MEDIA_PLUGIN_ID).is_err(),
            "builtin cannot be uninstalled"
        );
    }

    #[test]
    fn installs_and_removes_third_party_plugins() {
        let dir = tempdir().unwrap();
        let reg = PluginRegistry::open(dir.path()).unwrap();
        let manifest: PluginManifest = serde_json::from_value(json!({
            "id": "extra",
            "name": "Extra",
            "version": "1.0.0",
            "capabilities": ["media_scan"]
        }))
        .unwrap();
        let installed = reg.install(manifest).unwrap();
        assert!(!installed.builtin);
        assert!(reg.get("extra").is_some());

        let reopened = PluginRegistry::open(dir.path()).unwrap();
        assert!(reopened.get("extra").is_some(), "manifest persisted to disk");

        reopened.uninstall("extra").unwrap();
        assert!(reopened.get("extra").is_none());
    }

    #[test]
    fn rejects_bad_manifests() {
        let base = PluginManifest {
            id: "ok".into(),
            name: "x".into(),
            version: "1".into(),
            description: String::new(),
            capabilities: vec![PluginCapability::MediaScan],
            builtin: false,
            enabled: true,
        };

        let bad_id = PluginManifest {
            id: "../etc".into(),
            ..base.clone()
        };
        assert!(bad_id.validate().is_err());

        let builtin = PluginManifest {
            builtin: true,
            ..base.clone()
        };
        assert!(builtin.validate().is_err());

        let no_caps = PluginManifest {
            capabilities: vec![],
            ..base
        };
        assert!(no_caps.validate().is_err());
    }
}
