use crate::paths::ProfilePaths;
use crate::session::SessionStore;
use crate::settings::Settings;
use crate::store::ProfileStore;
use browser_core::{BrowserError, BrowserResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::info;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProfileId(pub Uuid);

impl ProfileId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ProfileId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ProfileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Icon shown for a container in the tab-bar context menu and manager.
///
/// Stored in `profiles.json` as a stable string so the UI can evolve without
/// invalidating existing containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProfileIcon {
    #[default]
    Profile,
    Work,
    Bank,
    Shopping,
    Personal,
    Secure,
    Globe,
    Star,
    Home,
    Folder,
}

impl ProfileIcon {
    pub const ALL: [Self; 10] = [
        Self::Profile,
        Self::Work,
        Self::Bank,
        Self::Shopping,
        Self::Personal,
        Self::Secure,
        Self::Globe,
        Self::Star,
        Self::Home,
        Self::Folder,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Profile => "Profile",
            Self::Work => "Work",
            Self::Bank => "Banking",
            Self::Shopping => "Shopping",
            Self::Personal => "Personal",
            Self::Secure => "Secure",
            Self::Globe => "Globe",
            Self::Star => "Star",
            Self::Home => "Home",
            Self::Folder => "Folder",
        }
    }
}

/// Accent color for a container. Kept as a closed palette so every platform
/// renders the same colors and no invalid CSS/hex value can be persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ContainerColor {
    #[default]
    Violet,
    Blue,
    Green,
    Orange,
    Red,
    Pink,
    Teal,
    Gray,
}

impl ContainerColor {
    pub const ALL: [Self; 8] = [
        Self::Violet,
        Self::Blue,
        Self::Green,
        Self::Orange,
        Self::Red,
        Self::Pink,
        Self::Teal,
        Self::Gray,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Violet => "Violet",
            Self::Blue => "Blue",
            Self::Green => "Green",
            Self::Orange => "Orange",
            Self::Red => "Red",
            Self::Pink => "Pink",
            Self::Teal => "Teal",
            Self::Gray => "Gray",
        }
    }
}

/// Whether the container's data survives browser restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StorageMode {
    /// Cookies, storage, history, VPN settings and tabs persist.
    #[default]
    Persistent,
    /// Located under `<profiles>/.temporary` and deleted on shutdown / next startup.
    Temporary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserProfile {
    pub id: ProfileId,
    pub name: String,
    pub directory: PathBuf,
    #[serde(default)]
    pub icon: ProfileIcon,
    #[serde(default)]
    pub color: Option<ContainerColor>,
    #[serde(default)]
    pub storage_mode: StorageMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProfilesIndex {
    active: ProfileId,
    profiles: Vec<BrowserProfile>,
}

/// Manages profile directories under a root (e.g. `~/Library/.../profiles` or `./data/profiles`).
pub struct ProfileManager {
    root: PathBuf,
    index_path: PathBuf,
    index: ProfilesIndex,
}

impl ProfileManager {
    pub fn open(root: impl Into<PathBuf>) -> BrowserResult<Self> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(|e| BrowserError::profile(e.to_string()))?;
        let index_path = root.join("profiles.json");
        let had_index = index_path.exists();
        let index = if had_index {
            let data = fs::read_to_string(&index_path)?;
            serde_json::from_str(&data).map_err(|e| BrowserError::profile(e.to_string()))?
        } else {
            let id = ProfileId::new();
            let directory = root.join("Default");
            fs::create_dir_all(&directory).map_err(|e| BrowserError::profile(e.to_string()))?;
            ProfilesIndex {
                active: id,
                profiles: vec![BrowserProfile {
                    id,
                    name: "Default".into(),
                    directory,
                    icon: ProfileIcon::Profile,
                    color: Some(ContainerColor::Violet),
                    storage_mode: StorageMode::Persistent,
                }],
            }
        };
        let mut mgr = Self {
            root,
            index_path,
            index,
        };
        mgr.normalize_index()?;
        if !had_index {
            mgr.save_index()?;
        }
        Ok(mgr)
    }

    /// Drop ephemeral containers from the previous run, repair an empty index,
    /// and backfill colors/icons for legacy `profiles.json` files.
    fn normalize_index(&mut self) -> BrowserResult<()> {
        let mut changed = false;

        let ephemeral: Vec<BrowserProfile> = self
            .index
            .profiles
            .iter()
            .filter(|p| {
                p.storage_mode == StorageMode::Temporary
                    && !crate::window_lock::profile_is_live(&p.directory)
            })
            .cloned()
            .collect();
        if !ephemeral.is_empty() {
            for profile in &ephemeral {
                let _ = fs::remove_dir_all(&profile.directory);
            }
            self.index.profiles.retain(|p| {
                !ephemeral.iter().any(|removed| removed.id == p.id)
            });
            if self
                .index
                .profiles
                .iter()
                .all(|p| p.storage_mode != StorageMode::Temporary)
            {
                let _ = fs::remove_dir_all(self.root.join(".temporary"));
            }
            changed = true;
        }

        if self.index.profiles.is_empty() {
            let id = ProfileId::new();
            let directory = self.root.join("Default");
            fs::create_dir_all(&directory).map_err(|e| BrowserError::profile(e.to_string()))?;
            self.index.active = id;
            self.index.profiles.push(BrowserProfile {
                id,
                name: "Default".into(),
                directory,
                icon: ProfileIcon::Profile,
                color: Some(ContainerColor::Violet),
                storage_mode: StorageMode::Persistent,
            });
            changed = true;
        }

        if !self.index.profiles.iter().any(|p| p.id == self.index.active) {
            self.index.active = self.index.profiles[0].id;
            changed = true;
        }

        for (index, profile) in self.index.profiles.iter_mut().enumerate() {
            if profile.color.is_none() {
                profile.color = Some(ContainerColor::ALL[index % ContainerColor::ALL.len()]);
                changed = true;
            }
        }

        if changed {
            self.save_index()?;
        }
        Ok(())
    }

    pub fn default_root() -> PathBuf {
        if let Some(proj) = directories::ProjectDirs::from("org", "RustBrowser", "RustBrowser") {
            return proj.data_dir().join("profiles");
        }
        PathBuf::from("data/profiles")
    }

    fn save_index(&self) -> BrowserResult<()> {
        let data = serde_json::to_string_pretty(&self.index)
            .map_err(|e| BrowserError::profile(e.to_string()))?;
        fs::write(&self.index_path, data)?;
        Ok(())
    }

    pub fn list(&self) -> &[BrowserProfile] {
        &self.index.profiles
    }

    pub fn active(&self) -> BrowserResult<&BrowserProfile> {
        self.index
            .profiles
            .iter()
            .find(|p| p.id == self.index.active)
            .ok_or_else(|| BrowserError::profile("active profile missing"))
    }

    pub fn create(&mut self, name: impl Into<String>) -> BrowserResult<ProfileId> {
        self.create_with_options(name, ProfileIcon::Profile, None, StorageMode::Persistent)
    }

    /// Create a container with full metadata.
    pub fn create_with_options(
        &mut self,
        name: impl Into<String>,
        icon: ProfileIcon,
        color: Option<ContainerColor>,
        storage_mode: StorageMode,
    ) -> BrowserResult<ProfileId> {
        let name = name.into();
        let name = name.trim();
        if name.is_empty() {
            return Err(BrowserError::profile("container name must not be empty"));
        }
        let id = ProfileId::new();
        let directory = match storage_mode {
            StorageMode::Persistent => {
                let dir_name = sanitize_name(name);
                let directory = unique_dir(&self.root, &dir_name);
                fs::create_dir_all(&directory)
                    .map_err(|e| BrowserError::profile(e.to_string()))?;
                directory
            }
            StorageMode::Temporary => {
                let directory = self.root.join(".temporary").join(id.to_string());
                fs::create_dir_all(&directory)
                    .map_err(|e| BrowserError::profile(e.to_string()))?;
                directory
            }
        };
        let color = color.or_else(|| {
            Some(ContainerColor::ALL[self.index.profiles.len() % ContainerColor::ALL.len()])
        });
        info!(%id, %name, ?storage_mode, "container creation");
        self.index.profiles.push(BrowserProfile {
            id,
            name: name.to_string(),
            directory,
            icon,
            color,
            storage_mode,
        });
        self.save_index()?;
        Ok(id)
    }

    pub fn update_metadata(
        &mut self,
        id: ProfileId,
        name: impl Into<String>,
        icon: ProfileIcon,
        color: ContainerColor,
    ) -> BrowserResult<()> {
        let name = name.into();
        let name = name.trim();
        if name.is_empty() {
            return Err(BrowserError::profile("container name must not be empty"));
        }
        let profile = self
            .index
            .profiles
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))?;
        profile.name = name.to_string();
        profile.icon = icon;
        profile.color = Some(color);
        self.save_index()?;
        Ok(())
    }

    pub fn delete(&mut self, id: ProfileId) -> BrowserResult<()> {
        if self.index.profiles.len() == 1 {
            return Err(BrowserError::profile("cannot delete the last profile"));
        }
        let Some(idx) = self.index.profiles.iter().position(|p| p.id == id) else {
            return Err(BrowserError::profile(format!("profile {id} not found")));
        };
        let removed = self.index.profiles.remove(idx);
        if removed.directory.exists() {
            fs::remove_dir_all(&removed.directory)
                .map_err(|e| BrowserError::profile(e.to_string()))?;
        }
        if self.index.active == id {
            self.index.active = self.index.profiles[0].id;
        }
        self.save_index()?;
        Ok(())
    }

    /// Delete temporary containers and their data. Called on clean shutdown;
    /// [`Self::open`] also performs this at startup to cover crashes.
    pub fn cleanup_temporary(&mut self) -> BrowserResult<()> {
        let removable: Vec<BrowserProfile> = self
            .index
            .profiles
            .iter()
            .filter(|p| {
                p.storage_mode == StorageMode::Temporary
                    && !crate::window_lock::profile_is_live(&p.directory)
            })
            .cloned()
            .collect();
        if removable.is_empty() {
            return Ok(());
        }
        for profile in &removable {
            let _ = fs::remove_dir_all(&profile.directory);
        }
        self.index
            .profiles
            .retain(|p| !removable.iter().any(|removed| removed.id == p.id));
        if self.index.profiles.is_empty() {
            self.normalize_index()?;
            return Ok(());
        }
        if !self.index.profiles.iter().any(|p| p.id == self.index.active) {
            self.index.active = self.index.profiles[0].id;
        }
        if self
            .index
            .profiles
            .iter()
            .all(|p| p.storage_mode != StorageMode::Temporary)
        {
            let _ = fs::remove_dir_all(self.root.join(".temporary"));
        }
        self.save_index()
    }

    /// Read a container's preferences without opening its SQLite stores.
    pub fn read_settings(&self, id: ProfileId) -> BrowserResult<Settings> {
        let profile = self
            .index
            .profiles
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))?;
        let path = ProfilePaths::for_directory(&profile.directory).preferences;
        if !path.exists() {
            return Ok(Settings::default());
        }
        let data = fs::read_to_string(path)?;
        serde_json::from_str(&data).map_err(|e| BrowserError::Storage(e.to_string()))
    }

    /// Remove cookies, site storage, HTTP cache and the engine's content dir for
    /// one container. VPN policy/keys and history/bookmarks are preserved.
    pub fn clear_site_data(&self, id: ProfileId) -> BrowserResult<()> {
        let profile = self
            .index
            .profiles
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))?;
        for sub in ["content", "storage", "cache"] {
            let path = profile.directory.join(sub);
            if path.exists() {
                fs::remove_dir_all(&path)
                    .map_err(|e| BrowserError::profile(e.to_string()))?;
            }
        }
        Ok(())
    }

    pub fn rename(&mut self, id: ProfileId, name: impl Into<String>) -> BrowserResult<()> {
        let name = name.into();
        let profile = self
            .index
            .profiles
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))?;
        profile.name = name;
        self.save_index()?;
        Ok(())
    }

    pub fn switch(&mut self, id: ProfileId) -> BrowserResult<()> {
        if !self.index.profiles.iter().any(|p| p.id == id) {
            return Err(BrowserError::profile(format!("profile {id} not found")));
        }
        self.index.active = id;
        self.save_index()?;
        Ok(())
    }

    /// Select a profile for this running window without changing the persisted
    /// default. Used by `--profile` when opening parallel windows.
    pub fn select_runtime(&mut self, id: ProfileId) -> BrowserResult<()> {
        if !self.index.profiles.iter().any(|p| p.id == id) {
            return Err(BrowserError::profile(format!("profile {id} not found")));
        }
        self.index.active = id;
        Ok(())
    }

    pub fn open_active_store(&self) -> BrowserResult<ProfileStore> {
        let profile = self.active()?;
        ProfileStore::open(ProfilePaths::for_directory(&profile.directory))
    }

    /// Open a specific profile without changing the index's active profile.
    pub fn open_store(&self, id: ProfileId) -> BrowserResult<ProfileStore> {
        let profile = self
            .index
            .profiles
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))?;
        ProfileStore::open(ProfilePaths::for_directory(&profile.directory))
    }

    /// Session-only store for a profile (no SQLite handles).
    pub fn session_store(&self, id: ProfileId) -> BrowserResult<SessionStore> {
        let profile = self
            .index
            .profiles
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))?;
        Ok(SessionStore::new(
            ProfilePaths::for_directory(&profile.directory).session,
        ))
    }

    pub fn directory(&self, id: ProfileId) -> BrowserResult<PathBuf> {
        self.index
            .profiles
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.directory.clone())
            .ok_or_else(|| BrowserError::profile(format!("profile {id} not found")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

fn sanitize_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.is_empty() {
        "Profile".into()
    } else {
        s
    }
}

fn unique_dir(root: &Path, base: &str) -> PathBuf {
    let candidate = root.join(base);
    if !candidate.exists() {
        return candidate;
    }
    for i in 2..10_000 {
        let p = root.join(format!("{base}_{i}"));
        if !p.exists() {
            return p;
        }
    }
    root.join(format!("{base}_{}", Uuid::new_v4()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn first_open_persists_the_default_index() {
        let dir = tempdir().unwrap();
        let mgr = ProfileManager::open(dir.path()).unwrap();
        assert_eq!(mgr.list().len(), 1);
        assert!(dir.path().join("profiles.json").is_file());
    }

    #[test]
    fn create_switch_rename() {
        let dir = tempdir().unwrap();
        let mut mgr = ProfileManager::open(dir.path()).unwrap();
        assert_eq!(mgr.list().len(), 1);
        let work = mgr.create("Work").unwrap();
        mgr.switch(work).unwrap();
        assert_eq!(mgr.active().unwrap().name, "Work");
        mgr.rename(work, "Office").unwrap();
        assert_eq!(mgr.active().unwrap().name, "Office");
        let _ = mgr.open_active_store().unwrap();
    }

    #[test]
    fn container_metadata_and_distinct_directories_roundtrip() {
        let dir = tempdir().unwrap();
        let mut mgr = ProfileManager::open(dir.path()).unwrap();
        let work = mgr
            .create_with_options(
                "Work",
                ProfileIcon::Work,
                Some(ContainerColor::Blue),
                StorageMode::Persistent,
            )
            .unwrap();
        let bank = mgr
            .create_with_options(
                "Bank",
                ProfileIcon::Bank,
                Some(ContainerColor::Green),
                StorageMode::Persistent,
            )
            .unwrap();
        assert_ne!(mgr.directory(work).unwrap(), mgr.directory(bank).unwrap());

        mgr.update_metadata(bank, "Banking", ProfileIcon::Secure, ContainerColor::Teal)
            .unwrap();

        let reopened = ProfileManager::open(dir.path()).unwrap();
        let bank_profile = reopened
            .list()
            .iter()
            .find(|p| p.id == bank)
            .expect("bank container");
        assert_eq!(bank_profile.name, "Banking");
        assert_eq!(bank_profile.icon, ProfileIcon::Secure);
        assert_eq!(bank_profile.color, Some(ContainerColor::Teal));
        assert!(bank_profile.directory.exists());
    }

    #[test]
    fn delete_container_removes_its_directory() {
        let dir = tempdir().unwrap();
        let mut mgr = ProfileManager::open(dir.path()).unwrap();
        let work = mgr.create("Work").unwrap();
        let profile_dir = mgr.directory(work).unwrap();
        fs::write(profile_dir.join("marker"), "x").unwrap();
        mgr.delete(work).unwrap();
        assert!(!profile_dir.exists());
        assert!(mgr.list().iter().all(|p| p.id != work));
    }

    #[test]
    fn temporary_container_is_removed_on_next_open() {
        let dir = tempdir().unwrap();
        let mut mgr = ProfileManager::open(dir.path()).unwrap();
        let temp = mgr
            .create_with_options(
                "One-off",
                ProfileIcon::Shopping,
                Some(ContainerColor::Orange),
                StorageMode::Temporary,
            )
            .unwrap();
        let temp_dir = mgr.directory(temp).unwrap();
        assert!(temp_dir.exists());
        assert_eq!(
            mgr.list().iter().find(|p| p.id == temp).unwrap().storage_mode,
            StorageMode::Temporary
        );

        let reopened = ProfileManager::open(dir.path()).unwrap();
        assert!(reopened.list().iter().all(|p| p.id != temp));
        assert!(!temp_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn live_temporary_container_is_not_pruned_by_another_window() {
        let dir = tempdir().unwrap();
        let mut mgr = ProfileManager::open(dir.path()).unwrap();
        let temp = mgr
            .create_with_options(
                "Shared temp",
                ProfileIcon::Globe,
                Some(ContainerColor::Pink),
                StorageMode::Temporary,
            )
            .unwrap();
        let temp_dir = mgr.directory(temp).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        fs::write(temp_dir.join("window.lock"), child.id().to_string()).unwrap();

        let reopened = ProfileManager::open(dir.path()).unwrap();
        assert!(reopened.list().iter().any(|p| p.id == temp));
        assert!(temp_dir.exists());

        let _ = child.kill();
        let _ = child.wait();
        let cleaned = ProfileManager::open(dir.path()).unwrap();
        assert!(cleaned.list().iter().all(|p| p.id != temp));
    }

    #[test]
    fn clear_site_data_is_profile_scoped() {
        let dir = tempdir().unwrap();
        let mut mgr = ProfileManager::open(dir.path()).unwrap();
        let a = mgr.create("A").unwrap();
        let b = mgr.create("B").unwrap();
        for id in [a, b] {
            let profile = mgr.list().iter().find(|p| p.id == id).unwrap();
            for sub in ["content", "storage", "cache"] {
                fs::create_dir_all(profile.directory.join(sub)).unwrap();
                fs::write(profile.directory.join(sub).join("marker"), "x").unwrap();
            }
        }
        mgr.clear_site_data(a).unwrap();
        let a_dir = mgr.directory(a).unwrap();
        let b_dir = mgr.directory(b).unwrap();
        for sub in ["content", "storage", "cache"] {
            assert!(!a_dir.join(sub).exists());
            assert!(b_dir.join(sub).join("marker").exists());
        }
    }

    #[test]
    fn legacy_index_without_metadata_is_backfilled() {
        let dir = tempdir().unwrap();
        let id = ProfileId::new();
        let profile_dir = dir.path().join("Legacy");
        fs::create_dir_all(&profile_dir).unwrap();
        fs::write(
            dir.path().join("profiles.json"),
            format!(
                r#"{{"active":"{id}","profiles":[{{"id":"{id}","name":"Legacy","directory":"{}"}}]}}"#,
                profile_dir.display()
            ),
        )
        .unwrap();
        let mgr = ProfileManager::open(dir.path()).unwrap();
        let profile = &mgr.list()[0];
        assert_eq!(profile.icon, ProfileIcon::Profile);
        assert!(profile.color.is_some());
        assert_eq!(profile.storage_mode, StorageMode::Persistent);
    }
}
