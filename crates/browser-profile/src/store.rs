use crate::bookmarks::BookmarkStore;
use crate::downloads::DownloadManager;
use crate::history::HistoryStore;
use crate::passwords::CredentialStore;
use crate::paths::ProfilePaths;
use crate::permissions::PermissionManager;
use crate::session::SessionStore;
use crate::settings::{sync_local_hosts_file, Settings};
use browser_core::{BrowserError, BrowserResult};
use tracing::{info, warn};

/// Open stores for a single profile directory.
pub struct ProfileStore {
    pub paths: ProfilePaths,
    pub history: HistoryStore,
    pub bookmarks: BookmarkStore,
    pub credentials: CredentialStore,
    pub permissions: PermissionManager,
    pub settings: Settings,
    pub session: SessionStore,
    pub downloads: DownloadManager,
}

impl ProfileStore {
    pub fn open(paths: ProfilePaths) -> BrowserResult<Self> {
        paths
            .ensure_dirs()
            .map_err(|e| BrowserError::profile(e.to_string()))?;
        info!(path = %paths.root.display(), "profile loading");

        let history = HistoryStore::open(&paths.history_db)?;
        let bookmarks = BookmarkStore::open(&paths.bookmarks_db)?;
        let credentials = CredentialStore::open(&paths.passwords_db)?;
        let permissions = PermissionManager::open(&paths.permissions_db)?;
        let mut settings = Settings::load_or_default(&paths.preferences)?;
        if let Err(err) = sync_local_hosts_file(&paths.local_hosts, &settings.local_hosts) {
            warn!(?err, "could not sync local hosts file on profile open");
        }
        let download_dir = settings.resolved_download_directory(&paths.root);
        if settings.download_directory != download_dir {
            settings.download_directory = download_dir.clone();
            if let Err(err) = settings.save(&paths.preferences) {
                warn!(?err, "could not persist migrated download directory");
            }
        }
        let session = SessionStore::new(paths.session.clone());
        let downloads = DownloadManager::open(&paths.downloads_db, download_dir)?;

        Ok(Self {
            paths,
            history,
            bookmarks,
            credentials,
            permissions,
            settings,
            session,
            downloads,
        })
    }

    pub fn save_settings(&mut self) -> BrowserResult<()> {
        let download_dir = self.settings.resolved_download_directory(&self.paths.root);
        self.settings.download_directory = download_dir.clone();
        self.settings.save(&self.paths.preferences)?;
        sync_local_hosts_file(&self.paths.local_hosts, &self.settings.local_hosts)?;
        self.downloads.set_download_dir(download_dir)?;
        Ok(())
    }
}
