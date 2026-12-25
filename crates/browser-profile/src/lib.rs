//! Persistent browser profile data: history, bookmarks, settings, session, downloads.

mod bookmarks;
mod detect;
mod downloads;
mod history;
mod import;
mod migrations;
mod passwords;
mod paths;
mod permissions;
mod profile;
mod session;
mod settings;
mod store;
mod window_lock;

pub use bookmarks::{Bookmark, BookmarkFolder, BookmarkId, BookmarkStore};
pub use detect::{discover_browsers, import_from_detected, BrowserKind, DetectedBrowser};
pub use downloads::{
    Download, DownloadId, DownloadManager, DownloadPostprocess, DownloadSpec, DownloadState,
    YtDlpFormat,
};
pub use history::{HistoryEntry, HistoryStore};
pub use import::{import_path, ImportSummary, ImportedTab};
pub use passwords::{
    credential_origin, Credential, CredentialId, CredentialStore, EncryptedFileSecretBackend,
    KeyringSecretBackend, MemorySecretBackend, SecretBackend,
};
pub use paths::ProfilePaths;
pub use permissions::{PermissionDecision, PermissionKind, PermissionManager, PermissionRecord};
pub use profile::{
    BrowserProfile, ContainerColor, ProfileIcon, ProfileId, ProfileManager, StorageMode,
};
pub use session::{atomic_write_json, SessionState, SessionStore, SessionTab, WindowState};
pub use settings::{
    apply_local_host_overrides, default_download_directory, format_hosts_file,
    resolve_download_directory, sync_local_hosts_file, ColorScheme, LocalHostEntry, NetworkMode,
    Settings, StartupBehavior, Theme, UiLanguage,
};
pub use store::ProfileStore;
pub use window_lock::ProfileLock;
