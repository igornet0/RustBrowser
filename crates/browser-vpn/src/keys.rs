//! Browser-owned VPN key store.
//!
//! Public metadata lives in `keys.json`; the share URI itself is a secret and
//! is stored in the OS keychain (macOS) or a `0600` file fallback. Nothing in
//! this module ever logs a URI.

use serde::{Deserialize, Serialize};
use ssc::core::{delete_secret, load_secret, parse_share_uri, store_secret};
use ssc::service::ResolvedProfile;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uuid::Uuid;

const ACCOUNT_PREFIX: &str = "rb-vpn-";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VpnKey {
    pub id: String,
    pub name: String,
    /// `vless` / `vmess` / `trojan`.
    pub protocol: String,
    /// Public server host (no credentials).
    pub server: String,
    pub port: u16,
    pub created_at_ms: i64,
    /// Keychain / secrets account. Kept in metadata so it survives migrations.
    pub secret_account: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct KeysFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    keys: Vec<VpnKey>,
    #[serde(default)]
    active_id: Option<String>,
}

#[derive(Debug, Clone)]
enum SecretBackend {
    /// macOS Keychain through SSC (`security` CLI).
    Keychain,
    /// `0600` files below `<root>/secrets` for tests and non-macOS hosts.
    Files(PathBuf),
}

pub struct KeyStore {
    root: PathBuf,
    file: PathBuf,
    backend: SecretBackend,
    /// Serializes metadata writes inside this process.
    write_lock: Mutex<()>,
}

impl KeyStore {
    /// Open (or create) a key store rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|e| format!("create vpn dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        let backend = if let Ok(dir) = std::env::var("RUST_BROWSER_VPN_SECRETS_DIR") {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).map_err(|e| format!("create secrets dir: {e}"))?;
            SecretBackend::Files(dir)
        } else if cfg!(target_os = "macos") {
            SecretBackend::Keychain
        } else {
            let dir = root.join("secrets");
            std::fs::create_dir_all(&dir).map_err(|e| format!("create secrets dir: {e}"))?;
            SecretBackend::Files(dir)
        };
        Ok(Self::with_backend(root, backend))
    }

    /// Open with file-backed secrets. Tests use this to avoid Keychain prompts.
    pub fn open_with_file_secrets(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        let dir = root.join("secrets");
        std::fs::create_dir_all(&dir).map_err(|e| format!("create secrets dir: {e}"))?;
        Ok(Self::with_backend(root, SecretBackend::Files(dir)))
    }

    fn with_backend(root: PathBuf, backend: SecretBackend) -> Self {
        let file = root.join("keys.json");
        Self {
            root,
            file,
            backend,
            write_lock: Mutex::new(()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn load(&self) -> Result<KeysFile, String> {
        if !self.file.is_file() {
            return Ok(KeysFile {
                version: 1,
                ..Default::default()
            });
        }
        let text = std::fs::read_to_string(&self.file)
            .map_err(|e| format!("read vpn keys: {e}"))?;
        let mut file: KeysFile =
            serde_json::from_str(&text).map_err(|e| format!("parse vpn keys: {e}"))?;
        if file.version == 0 {
            file.version = 1;
        }
        Ok(file)
    }

    fn save(&self, file: &KeysFile) -> Result<(), String> {
        let text = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
        let tmp = self.file.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| format!("write vpn keys: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            f.write_all(text.as_bytes())
                .map_err(|e| format!("write vpn keys: {e}"))?;
            f.sync_all().ok();
        }
        std::fs::rename(&tmp, &self.file).map_err(|e| format!("replace vpn keys: {e}"))
    }

    pub fn list(&self) -> Result<Vec<VpnKey>, String> {
        Ok(self.load()?.keys)
    }

    pub fn active_id(&self) -> Result<Option<String>, String> {
        let file = self.load()?;
        Ok(file
            .active_id
            .filter(|id| file.keys.iter().any(|k| &k.id == id))
            .or_else(|| file.keys.first().map(|k| k.id.clone())))
    }

    pub fn set_active(&self, id: &str) -> Result<(), String> {
        let _guard = self.write_lock.lock().map_err(|_| "vpn key lock poisoned")?;
        let mut file = self.load()?;
        if !file.keys.iter().any(|k| k.id == id) {
            return Err(format!("vpn key not found: {id}"));
        }
        file.active_id = Some(id.to_string());
        self.save(&file)
    }

    /// Parse a share URI, persist the secret, then add public metadata.
    pub fn add_uri(&self, uri: &str) -> Result<VpnKey, String> {
        let uri = uri.trim();
        if uri.is_empty() {
            return Err("empty VPN key".into());
        }
        let parsed = parse_share_uri(uri).map_err(|e| e.to_string())?;
        let id = Uuid::new_v4().to_string();
        let account = format!("{ACCOUNT_PREFIX}{id}");
        let name = {
            let n = parsed.name.trim();
            if n.is_empty() {
                parsed.server.clone()
            } else {
                n.to_string()
            }
        };
        let record = VpnKey {
            id: id.clone(),
            name,
            protocol: parsed.protocol.as_str().to_string(),
            server: parsed.server.clone(),
            port: parsed.server_port,
            created_at_ms: now_ms(),
            secret_account: account.clone(),
        };

        self.write_secret(&account, uri)?;
        let saved = (|| {
            let _guard = self.write_lock.lock().map_err(|_| "vpn key lock poisoned")?;
            let mut file = self.load()?;
            file.keys.push(record.clone());
            if file.active_id.is_none() {
                file.active_id = Some(record.id.clone());
            }
            self.save(&file)
        })();
        if let Err(err) = saved {
            let _ = self.delete_secret(&account);
            return Err(err);
        }
        Ok(record)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let _guard = self.write_lock.lock().map_err(|_| "vpn key lock poisoned")?;
        let mut file = self.load()?;
        let Some(pos) = file.keys.iter().position(|k| k.id == id) else {
            return Err(format!("vpn key not found: {id}"));
        };
        let removed = file.keys.remove(pos);
        if file.active_id.as_deref() == Some(id) {
            file.active_id = file.keys.first().map(|k| k.id.clone());
        }
        self.save(&file)?;
        let _ = self.delete_secret(&removed.secret_account);
        Ok(())
    }

    /// Resolve a key id or display name to SSC's credential type.
    pub fn resolve(&self, id_or_name: &str) -> Result<ResolvedProfile, String> {
        let file = self.load()?;
        let key = file
            .keys
            .iter()
            .find(|k| k.id == id_or_name || k.name == id_or_name)
            .ok_or_else(|| format!("vpn key not found: {id_or_name}"))?
            .clone();
        let uri = self.read_secret(&key.secret_account)?;
        let parsed = parse_share_uri(&uri).map_err(|e| e.to_string())?;
        Ok(ResolvedProfile {
            id: key.id,
            name: key.name,
            server: key.server,
            server_port: parsed.server_port,
            uri,
        })
    }

    pub fn resolve_active(&self) -> Result<ResolvedProfile, String> {
        let id = self
            .active_id()?
            .ok_or_else(|| "no VPN key configured".to_string())?;
        self.resolve(&id)
    }

    fn write_secret(&self, account: &str, uri: &str) -> Result<(), String> {
        match &self.backend {
            SecretBackend::Keychain => store_secret(account, uri),
            SecretBackend::Files(dir) => {
                let path = dir.join(format!("{account}.uri"));
                let tmp = path.with_extension("tmp");
                {
                    let mut f = std::fs::File::create(&tmp)
                        .map_err(|e| format!("write vpn secret: {e}"))?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
                    }
                    f.write_all(uri.as_bytes())
                        .map_err(|e| format!("write vpn secret: {e}"))?;
                }
                std::fs::rename(&tmp, &path).map_err(|e| format!("replace vpn secret: {e}"))
            }
        }
    }

    fn read_secret(&self, account: &str) -> Result<String, String> {
        match &self.backend {
            SecretBackend::Keychain => load_secret(account),
            SecretBackend::Files(dir) => {
                let path = dir.join(format!("{account}.uri"));
                let uri = std::fs::read_to_string(&path)
                    .map_err(|e| format!("read vpn secret: {e}"))?;
                Ok(uri.trim().to_string())
            }
        }
    }

    fn delete_secret(&self, account: &str) -> Result<(), String> {
        match &self.backend {
            SecretBackend::Keychain => delete_secret(account),
            SecretBackend::Files(dir) => {
                let path = dir.join(format!("{account}.uri"));
                if path.exists() {
                    std::fs::remove_file(&path).map_err(|e| format!("delete vpn secret: {e}"))?;
                }
                Ok(())
            }
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VLESS: &str = "vless://11111111-1111-1111-1111-111111111111@vpn.example.com:443?security=tls&type=ws&path=%2Fws&sni=vpn.example.com#Amsterdam";

    #[test]
    fn add_list_resolve_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = KeyStore::open_with_file_secrets(dir.path()).unwrap();
        let key = store.add_uri(VLESS).unwrap();
        assert_eq!(key.name, "Amsterdam");
        assert_eq!(key.protocol, "vless");
        assert_eq!(key.server, "vpn.example.com");
        assert_eq!(key.port, 443);

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(store.active_id().unwrap().as_deref(), Some(key.id.as_str()));

        let resolved = store.resolve(&key.id).unwrap();
        assert_eq!(resolved.server, "vpn.example.com");
        assert!(resolved.uri.starts_with("vless://"));

        // Metadata must not contain the share URI.
        let raw = std::fs::read_to_string(dir.path().join("keys.json")).unwrap();
        assert!(!raw.contains("vless://"));
        assert!(!raw.contains("11111111-1111"));

        store.remove(&key.id).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(store.resolve(&key.id).is_err());
    }

    #[test]
    fn rejects_unsupported_uri() {
        let dir = tempfile::tempdir().unwrap();
        let store = KeyStore::open_with_file_secrets(dir.path()).unwrap();
        assert!(store.add_uri("https://example.com").is_err());
    }
}
