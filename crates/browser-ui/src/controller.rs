use browser_core::{
    normalize_url, session_proxy, Browser, NetworkRoute, NetworkRouter, RequestContext, Route,
    SessionNetworkRouter, SessionRoutePolicy, TabId, FAIL_CLOSED_PROXY_URI,
};
use browser_engine::{EngineEvent, EngineViewId};
use browser_vpn::{BrowserVpnService, PolicyMode, ProfileVpnStore, VpnSessionSettings};
use crate::containers::{ContainerDraft, TabContextMenu, TabMenuEntry};
use crate::page_backend::PageBackend;
use crate::vpn::VpnUi;
use browser_profile::{
    discover_browsers, import_from_detected, import_path, BrowserProfile, DetectedBrowser,
    HistoryStore, NetworkMode, ProfileId, ProfileLock, ProfileManager, ProfilePaths, ProfileStore,
    SessionState, SessionTab, StartupBehavior, StorageMode, WindowState,
};
use tracing::{error, info, warn};
use url::Url;
use std::path::PathBuf;

pub const SETTINGS_URL: &str = "about:settings";
pub const NEWTAB_URL: &str = "about:newtab";

/// Discrete browser zoom levels (same idea as Chrome / Safari). Values are
/// clamped to this range; `1.0` is 100 %.
pub const ZOOM_STEPS: [f32; 13] = [
    0.25, 0.33, 0.5, 0.67, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 3.0,
];

pub fn normalize_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        return 1.0;
    }
    let lo = ZOOM_STEPS[0];
    let hi = ZOOM_STEPS[ZOOM_STEPS.len() - 1];
    let rounded = (zoom.clamp(lo, hi) * 100.0).round() / 100.0;
    // Legacy profiles stored 1.01; snap near-100% values to exactly 100 % so
    // page frames render at the native device pixel ratio.
    if (rounded - 1.0).abs() < 0.02 {
        1.0
    } else {
        rounded
    }
}

/// Next discrete step above (`dir > 0`) or below (`dir < 0`) `current`.
fn step_zoom(current: f32, dir: i8) -> f32 {
    let current = normalize_zoom(current);
    if dir > 0 {
        ZOOM_STEPS
            .iter()
            .copied()
            .find(|z| *z > current + 0.0001)
            .unwrap_or(current)
    } else if dir < 0 {
        ZOOM_STEPS
            .iter()
            .copied()
            .rev()
            .find(|z| *z < current - 0.0001)
            .unwrap_or(current)
    } else {
        current
    }
}

pub fn is_settings_url(url: Option<&Url>) -> bool {
    url.map(|u| u.as_str() == SETTINGS_URL).unwrap_or(false)
}

pub fn is_new_tab_url(url: Option<&Url>) -> bool {
    match url.map(|u| u.as_str()) {
        None => true,
        Some(s) => matches!(s, "about:blank" | "about:newtab" | "about:home" | ""),
    }
}

/// Text the address bar should show for a tab URL.
///
/// Built-in pages have no meaningful address, so they map to an empty field
/// instead of leaking `about:newtab` into the toolbar.
pub fn address_text_for_url(url: Option<&Url>) -> String {
    match url {
        Some(url) if !is_new_tab_url(Some(url)) => url.to_string(),
        _ => String::new(),
    }
}

/// Pages drawn by egui (Servo stays on about:blank).
pub fn is_chrome_ui_url(url: Option<&Url>) -> bool {
    is_settings_url(url)
        || matches!(
            url.map(|u| u.as_str()),
            Some("about:newtab" | "about:home")
        )
}

fn engine_url_for_tab(url: Option<Url>) -> Option<Url> {
    if is_chrome_ui_url(url.as_ref()) || url.is_none() {
        Some(Url::parse("about:blank").expect("about:blank"))
    } else {
        url
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Appearance,
    Privacy,
    Security,
    Network,
    Vpn,
    Profiles,
    Downloads,
    Bookmarks,
    History,
    Extensions,
    Advanced,
    About,
    Language,
    Import,
    Passwords,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VpnUiState {
    #[default]
    Off,
    Connecting,
    On,
    Error,
    Auto,
}

pub struct BrowserController {
    pub browser: Browser,
    pub store: ProfileStore,
    pub profiles: ProfileManager,
    pub address: String,
    pub address_dirty: bool,
    pub focus_address: bool,
    /// Separate query buffer for the home-page search field (not the tab URL).
    pub home_search: String,
    pub focus_home_search: bool,
    pub show_history: bool,
    pub show_bookmarks: bool,
    pub show_downloads: bool,
    pub show_settings: bool,
    pub show_restore_prompt: bool,
    pub show_command_palette: bool,
    pub show_vpn_popover: bool,
    pub show_profile_popover: bool,
    pub show_import_modal: bool,
    pub show_main_menu: bool,
    /// Tab-bar context menu (right-click on empty tab strip area).
    pub tab_context_menu: Option<TabContextMenu>,
    /// Draft editor for a container in Settings → Containers.
    pub container_draft: Option<ContainerDraft>,
    /// Pending destructive container actions, confirmed by a modal.
    pub pending_container_delete: Option<ProfileId>,
    pub pending_container_clear: Option<ProfileId>,
    pub settings_tab: SettingsTab,
    /// Draft fields for adding a local host mapping in Network settings.
    pub local_host_domain: String,
    pub local_host_ip: String,
    pub import_path_buf: String,
    pub import_status: String,
    pub import_bookmarks: bool,
    pub import_history: bool,
    pub import_passwords: bool,
    pub detected_browsers: Vec<DetectedBrowser>,
    pub browsers_discovered: bool,
    pub selected_import_source: Option<String>,
    pub command_query: String,
    pub vpn_state: VpnUiState,
    /// Per-profile VPN keys, policy and live SSC instance status.
    pub vpn: VpnUi,
    /// VPN state for profiles that are not currently focused.
    pub parked_vpns: std::collections::HashMap<browser_profile::ProfileId, VpnUi>,
    pub pending_session: Option<SessionState>,
    pub status: String,
    /// When set, the status toast auto-hides after this instant.
    pub status_expires_at: Option<std::time::Instant>,
    /// Cached library panel rows — refreshed on open / mutation, not every frame.
    pub history_cache: Option<Vec<browser_profile::HistoryEntry>>,
    pub bookmarks_cache: Option<Vec<browser_profile::Bookmark>>,
    pub downloads_cache: Option<Vec<browser_profile::Download>>,
    /// Cached wallpaper texture for the home / new-tab page.
    pub home_bg_texture: Option<egui::TextureHandle>,
    pub home_bg_path_loaded: Option<std::path::PathBuf>,
    pub browser_icons: crate::browser_icons::BrowserIconCache,
    /// Debounced session writer lives on the store; last window geometry for checkpoints.
    pub last_window: WindowState,
    /// One-window-per-profile locks held by this process.
    pub profile_locks: std::collections::HashMap<browser_profile::ProfileId, ProfileLock>,
    /// Profile → LRU activity counter for live Content Process selection.
    pub session_activity: std::collections::HashMap<String, u64>,
    pub session_clock: u64,
    pub unclean_exit_detected: bool,
    /// Auto-recover crashed tabs after a short delay.
    pub pending_tab_recoveries: Vec<(TabId, std::time::Instant)>,
    /// Per-tab page zoom. Tabs without an entry use `settings.default_zoom`.
    pub tab_zoom: std::collections::HashMap<TabId, f32>,
    /// Accumulated ⌘/Ctrl + wheel delta (in points) before applying a zoom step.
    pub zoom_wheel_accum: f32,
    /// When the current wheel-zoom gesture started (to decay the accumulator).
    pub zoom_wheel_last: Option<std::time::Instant>,
    /// Download menu for media that has started playing on the active tab.
    pub show_media_menu: bool,
    pub media_playback: crate::media_menu::MediaPlayback,
    pub media_quality: usize,
    pub media_format: crate::media_menu::MediaFormat,
    media_probe_at: Option<std::time::Instant>,
    media_probe: Option<(TabId, Option<u64>)>,
    pending_media_download: Option<PendingMediaDownload>,
    pending_media_blob: Option<PendingMediaBlob>,
}

struct PendingMediaDownload {
    cookie_rid: Option<u64>,
    cookie_header: Option<String>,
    choice: crate::media_menu::MediaChoice,
    format: crate::media_menu::MediaFormat,
}

struct PendingMediaBlob {
    tab: TabId,
    start_rid: Option<Option<u64>>,
    poll_rid: Option<Option<u64>>,
    filename: String,
    url: url::Url,
    postprocess: browser_profile::DownloadPostprocess,
    bytes: Vec<u8>,
    page_url: String,
    title: String,
    format: crate::media_menu::MediaFormat,
    cookie_header: Option<String>,
}

impl BrowserController {
    pub fn bootstrap(profiles_root: std::path::PathBuf) -> browser_core::BrowserResult<Self> {
        Self::bootstrap_with_profile(profiles_root, None)
    }

    /// Bootstrap, optionally selecting a profile by id or display name. Used by
    /// `--profile <id|name>` to open a parallel desktop session window.
    pub fn bootstrap_with_profile(
        profiles_root: std::path::PathBuf,
        profile_selector: Option<String>,
    ) -> browser_core::BrowserResult<Self> {
        let mut profiles = ProfileManager::open(profiles_root)?;
        if let Some(selector) = profile_selector.filter(|s| !s.trim().is_empty()) {
            let selector = selector.trim();
            let id = profiles
                .list()
                .iter()
                .find(|p| {
                    p.id.to_string() == selector || p.name.eq_ignore_ascii_case(selector)
                })
                .map(|p| p.id)
                .ok_or_else(|| {
                    browser_core::BrowserError::profile(format!(
                        "profile not found: {selector}"
                    ))
                })?;
            profiles.select_runtime(id)?;
        }
        let store = profiles.open_active_store()?;
        let vpn_session_id = profiles
            .active()
            .map(|p| p.id.to_string())
            .unwrap_or_else(|_| "default".into());
        let vpn_service = match BrowserVpnService::open_window() {
            Ok(service) => Some(std::sync::Arc::new(service)),
            Err(err) => {
                error!(%err, "VPN service unavailable");
                None
            }
        };
        let mut vpn = VpnUi::open(vpn_service.clone(), &store.paths.root, vpn_session_id.clone());
        vpn.required = vpn.settings.auto_connect
            || matches!(store.settings.network_mode, NetworkMode::Vpn);
        let force_full = wants_container_vpn(
            store.settings.network_mode,
            vpn.settings.auto_connect,
        ) && !vpn.has_saved_policy();
        ensure_full_vpn_policy(&mut vpn, force_full);
        let mut parked_vpns = std::collections::HashMap::new();
        let homepage = store.settings.homepage_url().unwrap_or_else(|_| {
            Url::parse("about:newtab").unwrap_or_else(|_| Url::parse("about:blank").unwrap())
        });

        let unclean = store.session.previous_session_unclean();
        let pending_session = store.session.load()?;
        let (mut browser, show_restore_prompt) = match (&store.settings.startup_behavior, &pending_session)
        {
            (StartupBehavior::RestorePreviousSession, Some(session)) if !session.tabs.is_empty() => {
                (browser_from_session(session, &homepage)?, false)
            }
            (StartupBehavior::AskToRestore, Some(session))
                if !session.tabs.is_empty()
                    && (store.settings.restore_previous_session || unclean) =>
            {
                (Browser::new(homepage.clone()), true)
            }
            _ if unclean && pending_session.as_ref().is_some_and(|s| !s.tabs.is_empty()) => {
                (Browser::new(homepage.clone()), true)
            }
            _ => (Browser::new(homepage), false),
        };

        // Tag active-profile tabs and merge persisted tabs from other profiles
        // into the same window (mixed-profile tab strip).
        let active_profile_key = vpn_session_id.clone();
        let mut profile_locks = std::collections::HashMap::new();
        if let Ok(active) = profiles.active() {
            let directory = profiles.directory(active.id)?;
            let lock = ProfileLock::acquire(&directory)
                .map_err(browser_core::BrowserError::profile)?;
            profile_locks.insert(active.id, lock);
        }
        for tab in &mut browser.tabs {
            if tab.profile_id.is_none() {
                tab.profile_id = Some(active_profile_key.clone());
            }
        }
        if !show_restore_prompt {
            for profile in profiles.list().to_vec() {
                let key = profile.id.to_string();
                if key == active_profile_key {
                    continue;
                }
                let Ok(directory) = profiles.directory(profile.id) else {
                    continue;
                };
                let Ok(other) = profiles.open_store(profile.id) else {
                    continue;
                };
                if !other.settings.restore_previous_session {
                    continue;
                }
                let Ok(Some(session)) = other.session.load() else {
                    continue;
                };
                if session.tabs.is_empty() {
                    continue;
                }
                let Ok(lock) = ProfileLock::acquire(&directory) else {
                    continue;
                };
                profile_locks.insert(profile.id, lock);
                let mut parked_vpn =
                    VpnUi::open(vpn_service.clone(), &other.paths.root, key.clone());
                parked_vpn.required = parked_vpn.settings.auto_connect
                    || matches!(other.settings.network_mode, NetworkMode::Vpn);
                let force_full = wants_container_vpn(
                    other.settings.network_mode,
                    parked_vpn.settings.auto_connect,
                ) && !parked_vpn.has_saved_policy();
                ensure_full_vpn_policy(&mut parked_vpn, force_full);
                let _ = parked_vpn.startup_proxy();
                parked_vpns.insert(profile.id, parked_vpn);
                for saved in session.tabs {
                    if browser.tabs.iter().any(|t| t.id == saved.id) {
                        continue;
                    }
                    let mut tab = match saved.url {
                        Some(url) => browser_core::Tab::with_url(url),
                        None => browser_core::Tab::new(None),
                    };
                    tab.id = saved.id;
                    tab.title = saved.title;
                    tab.profile_id = saved
                        .profile_id
                        .or_else(|| Some(key.clone()));
                    let _ = tab.transition(browser_core::TabState::Ready);
                    browser.tabs.push(tab);
                }
            }
        }

        let mut session_clock = 0u64;
        let mut session_activity = std::collections::HashMap::new();
        for key in browser
            .tabs
            .iter()
            .filter_map(|t| t.profile_id.clone())
        {
            if !session_activity.contains_key(&key) {
                session_clock += 1;
                session_activity.insert(key, session_clock);
            }
        }
        session_clock += 1;
        session_activity.insert(active_profile_key.clone(), session_clock);

        let address = address_text_for_url(browser.active().ok().and_then(|t| t.url.as_ref()));

        store.session.mark_running()?;

        info!(unclean_exit = unclean, "browser startup");
        Ok(Self {
            browser,
            store,
            profiles,
            address,
            address_dirty: false,
            focus_address: false,
            home_search: String::new(),
            focus_home_search: false,
            show_history: false,
            show_bookmarks: false,
            show_downloads: false,
            show_settings: false,
            show_restore_prompt,
            show_command_palette: false,
            show_vpn_popover: false,
            show_profile_popover: false,
            show_import_modal: false,
            show_main_menu: false,
            tab_context_menu: None,
            container_draft: None,
            pending_container_delete: None,
            pending_container_clear: None,
            settings_tab: SettingsTab::General,
            local_host_domain: String::new(),
            local_host_ip: String::new(),
            import_path_buf: String::new(),
            import_status: String::new(),
            import_bookmarks: true,
            import_history: true,
            import_passwords: false,
            detected_browsers: Vec::new(),
            browsers_discovered: false,
            selected_import_source: None,
            command_query: String::new(),
            vpn_state: VpnUiState::Off,
            vpn,
            parked_vpns,
            pending_session: if show_restore_prompt {
                pending_session
            } else {
                None
            },
            status: if unclean {
                "Previous session did not exit cleanly.".into()
            } else {
                String::new()
            },
            status_expires_at: if unclean {
                Some(std::time::Instant::now() + std::time::Duration::from_secs(6))
            } else {
                None
            },
            history_cache: None,
            bookmarks_cache: None,
            downloads_cache: None,
            home_bg_texture: None,
            home_bg_path_loaded: None,
            browser_icons: crate::browser_icons::BrowserIconCache::default(),
            last_window: WindowState::default(),
            profile_locks,
            session_activity,
            session_clock,
            unclean_exit_detected: unclean,
            pending_tab_recoveries: Vec::new(),
            tab_zoom: std::collections::HashMap::new(),
            zoom_wheel_accum: 0.0,
            zoom_wheel_last: None,
            show_media_menu: false,
            media_playback: crate::media_menu::MediaPlayback::default(),
            media_quality: 0,
            media_format: crate::media_menu::MediaFormat::Original,
            media_probe_at: None,
            media_probe: None,
            pending_media_download: None,
            pending_media_blob: None,
        })
    }

    /// Switch the active browser profile at runtime: flush the old session,
    /// load the new profile store/policy, reconnect its VPN and restart the
    /// Content Process with the new storage directory and proxy.
    pub fn switch_profile_runtime(
        &mut self,
        id: browser_profile::ProfileId,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        self.activate_profile(id, engine, None, true)
    }

    /// Activate a profile for this window. Keeps the global mixed-profile tab
    /// list; only the active profile's Content Process is live.
    fn activate_profile(
        &mut self,
        id: browser_profile::ProfileId,
        engine: &mut PageBackend,
        target_tab: Option<TabId>,
        persist_active: bool,
    ) -> browser_core::BrowserResult<()> {
        if self.vpn.busy {
            return Err(browser_core::BrowserError::Other(
                "wait for the VPN action to finish".into(),
            ));
        }
        let key = id.to_string();
        let current = self.active_profile_key();
        if current.as_deref() == Some(key.as_str()) {
            self.touch_session(&key);
            if let Some(tab) = target_tab {
                self.browser.switch_tab(tab)?;
                let _ = engine.focus_view(EngineViewId(tab));
                self.apply_active_zoom(engine);
                self.sync_address_from_active();
                self.show_settings = self.settings_tab_active();
            }
            return Ok(());
        }
        if !engine.is_isolated() {
            return Err(browser_core::BrowserError::Other(
                "runtime profile switching needs the isolated Content Process; \
                 open the profile in a new window instead"
                    .into(),
            ));
        }
        self.ensure_profile_lock(id)?;

        let new_name = self
            .profiles
            .list()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
            .ok_or_else(|| browser_core::BrowserError::profile("profile not found"))?;
        let new_store = self.profiles.open_store(id)?;
        let service = self.vpn.service.clone();
        let old_id = self
            .profiles
            .active()
            .map(|p| p.id)
            .unwrap_or(id);
        let mut new_vpn = self
            .parked_vpns
            .remove(&id)
            .unwrap_or_else(|| VpnUi::open(service, &new_store.paths.root, key.clone()));
        new_vpn.required = new_vpn.settings.auto_connect
            || matches!(new_store.settings.network_mode, NetworkMode::Vpn);
        let force_full = wants_container_vpn(
            new_store.settings.network_mode,
            new_vpn.settings.auto_connect,
        ) && !new_vpn.has_saved_policy();
        ensure_full_vpn_policy(&mut new_vpn, force_full);
        if new_vpn.applied_proxy.is_none() && new_vpn.settings.auto_connect {
            let proxy = new_vpn.startup_proxy();
            if new_vpn.applied_proxy.is_none() {
                new_vpn.applied_proxy = proxy;
            }
        }
        if new_vpn.required && new_vpn.applied_proxy.is_none() {
            new_vpn.applied_proxy = Some(FAIL_CLOSED_PROXY_URI.to_string());
            if new_vpn.error.is_none() {
                new_vpn.error = Some(
                    "This container requires VPN, but the tunnel is not connected — traffic is blocked"
                        .into(),
                );
            }
        }

        // Flush and close the old profile writer.
        self.schedule_session_checkpoint();
        self.flush_session_checkpoint();
        let _ = self.store.session.mark_clean_shutdown();
        if persist_active {
            self.profiles.switch(id)?;
        } else {
            self.profiles.select_runtime(id)?;
        }
        new_store
            .session
            .mark_running()
            .map_err(|e| browser_core::BrowserError::profile(e.to_string()))?;

        self.store = new_store;
        let old_vpn = std::mem::replace(&mut self.vpn, new_vpn);
        self.parked_vpns.insert(old_id, old_vpn);
        crate::theme::invalidate_applied();
        self.pending_session = None;
        self.show_restore_prompt = false;
        self.show_history = false;
        self.show_bookmarks = false;
        self.show_downloads = false;
        self.show_import_modal = false;
        self.show_command_palette = false;
        self.show_main_menu = false;
        self.show_profile_popover = false;
        self.show_vpn_popover = false;
        self.show_media_menu = false;
        self.tab_context_menu = None;
        self.home_search.clear();
        self.history_cache = None;
        self.bookmarks_cache = None;
        self.downloads_cache = None;
        self.home_bg_texture = None;
        self.home_bg_path_loaded = None;
        self.pending_tab_recoveries.clear();
        self.zoom_wheel_accum = 0.0;
        self.zoom_wheel_last = None;
        self.unclean_exit_detected = false;

        let target = target_tab
            .or_else(|| {
                self.browser
                    .tabs
                    .iter()
                    .find(|t| t.profile_id.as_deref() == Some(key.as_str()))
                    .map(|t| t.id)
            })
            .or_else(|| {
                let homepage = self
                    .store
                    .settings
                    .homepage_url()
                    .unwrap_or_else(|_| Url::parse("about:newtab").expect("about:newtab"));
                let id = self.browser.new_tab(Some(homepage));
                self.tag_tab_with_active_profile(id);
                Some(id)
            })
            .expect("new tab exists");
        self.browser.switch_tab(target)?;
        self.touch_session(&key);
        self.vpn.runtime_switch_ok = engine.is_isolated();
        self.vpn_state = self.vpn.ui_state();
        self.sync_engine_views(engine);
        engine.set_active_session(&key);
        let _ = engine.focus_view(EngineViewId(target));
        self.sync_address_from_active();
        self.show_settings = self.settings_tab_active();
        self.address_dirty = false;
        self.push_status(format!("Active profile: {new_name}"));
        self.schedule_session_checkpoint();
        Ok(())
    }

    pub fn sync_engine_views(&mut self, engine: &mut PageBackend) {
        if !engine.is_isolated() {
            return;
        }
        let active_key = self.active_profile_key().unwrap_or_else(|| "default".into());
        let dirs: std::collections::HashMap<String, PathBuf> = self
            .profiles
            .list()
            .iter()
            .map(|p| (p.id.to_string(), p.directory.clone()))
            .collect();

        // Ensure one Content Process per profile that has tabs.
        let mut keys: Vec<String> = self
            .browser
            .tabs
            .iter()
            .map(|t| {
                t.profile_id
                    .clone()
                    .unwrap_or_else(|| active_key.clone())
            })
            .collect();
        keys.sort();
        keys.dedup();
        for key in &keys {
            self.session_activity.entry(key.clone()).or_insert(0);
        }
        self.session_activity
            .entry(active_key.clone())
            .or_insert_with(|| {
                self.session_clock = self.session_clock.wrapping_add(1);
                self.session_clock
            });
        let live = crate::session_lru::select_live_sessions(
            &active_key,
            &self.session_activity,
            Self::max_live_sessions(),
        );
        for key in &keys {
            if !live.contains(key) {
                engine.remove_session(key);
            }
        }

        for key in &keys {
            if !live.contains(key) {
                continue;
            }
            let Some(directory) = dirs.get(key) else {
                continue;
            };
            let proxy = self.expected_session_proxy(key);
            let mut args = Vec::new();
            if let Some(proxy) = proxy.as_deref() {
                args.push("--content-proxy-url".to_string());
                args.push(proxy.to_string());
            }
            let content_dir = directory.join("content");
            let local_hosts = directory.join("local_hosts");
            let host_file = local_hosts.is_file().then_some(local_hosts);
            if let Err(err) = engine.ensure_session(key, content_dir, host_file, args) {
                error!(?err, session = %key, "ensure content session");
            }
        }
        engine.refresh_viewport();

        let tabs: Vec<(TabId, String, Option<Url>)> = self
            .browser
            .tabs
            .iter()
            .map(|t| {
                (
                    t.id,
                    t.profile_id
                        .clone()
                        .unwrap_or_else(|| active_key.clone()),
                    t.url.clone(),
                )
            })
            .collect();
        for (id, key, url) in tabs {
            if !live.contains(&key) {
                continue;
            }
            let view = EngineViewId(id);
            if !engine.has_view(view) {
                if let Err(err) = engine.create_view_in(&key, view, engine_url_for_tab(url)) {
                    error!(?err, session = %key, "engine errors");
                }
            }
            let zoom = self.zoom_for(id);
            engine.set_view_zoom(view, zoom);
        }
        engine.set_active_session(&active_key);
        if self
            .browser
            .tabs
            .iter()
            .any(|t| t.id == self.browser.active_tab)
        {
            let _ = engine.focus_view(EngineViewId(self.browser.active_tab));
            self.apply_active_zoom(engine);
        }
    }

    /// Called before the first content process starts. Connects auto-connect
    /// VPN and returns the loopback proxy endpoint.
    pub fn vpn_startup_proxy(&mut self) -> Option<String> {
        self.vpn.required = self.vpn.settings.auto_connect
            || matches!(self.store.settings.network_mode, NetworkMode::Vpn);
        let proxy = self.vpn.startup_proxy();
        let proxy = if self.vpn.required && proxy.is_none() {
            // Mandatory VPN could not be established. Give the Content Process a
            // dead loopback proxy instead of letting it start in Direct.
            if self.vpn.error.is_none() {
                self.vpn.error = Some(
                    "This container requires VPN, but the tunnel is not connected — traffic is blocked"
                        .into(),
                );
            }
            Some(FAIL_CLOSED_PROXY_URI.to_string())
        } else {
            proxy
        };
        self.vpn.applied_proxy = proxy.clone();
        self.vpn_state = self.vpn.ui_state();
        proxy
    }

    /// Poll background VPN actions and apply route changes by restarting the
    /// Content Process (Servo reads proxy preferences only at startup).
    /// Returns true when the UI should redraw.
    pub fn poll_vpn(&mut self, engine: &mut PageBackend) -> bool {
        let mut changed = false;
        if let Some(result) = self.vpn.poll() {
            changed = true;
            if let Err(err) = result {
                self.push_status(format!("VPN: {err}"));
            }
        }
        self.vpn.runtime_switch_ok = engine.is_isolated();
        self.vpn.refresh_status_periodically();
        self.vpn_state = self.vpn.ui_state();

        let active_key = self.active_profile_key().unwrap_or_else(|| "default".into());
        let desired = self.expected_session_proxy(&active_key);
        if desired != self.vpn.applied_proxy {
            match self.restart_engine_for_vpn(engine, desired) {
                Ok(()) => changed = true,
                Err(err) => {
                    self.push_status(format!("VPN route not applied: {err}"));
                    changed = true;
                }
            }
        }
        changed
    }

    fn restart_engine_for_vpn(
        &mut self,
        engine: &mut PageBackend,
        proxy: Option<String>,
    ) -> browser_core::BrowserResult<()> {
        if !engine.is_isolated() {
            // In-process Servo reads proxy preferences only at engine creation.
            let msg = "Runtime VPN changes require the isolated Content Process; \
                       restart with RUST_BROWSER_CONTENT=isolated (auto-connect already works)";
            self.vpn.applied_proxy = proxy;
            self.vpn.error = Some(msg.to_string());
            return Err(browser_core::BrowserError::engine(msg));
        }
        let mut args = Vec::new();
        if let Some(proxy) = proxy.as_deref() {
            args.push("--content-proxy-url".to_string());
            args.push(proxy.to_string());
        }
        if let Err(err) = engine.restart_isolated(args) {
            // Suppress a retry storm: the UI shows the error and the user can
            // retry an explicit Connect/Disconnect action.
            let msg = format!("VPN route could not be applied: {err}");
            self.vpn.applied_proxy = proxy;
            self.vpn.error = Some(msg);
            return Err(err);
        }
        let blocked = proxy.as_deref() == Some(FAIL_CLOSED_PROXY_URI);
        let connected = proxy.is_some() && !blocked;
        self.vpn.applied_proxy = proxy;
        self.sync_engine_views(engine);
        self.push_status(if blocked {
            "VPN unavailable — this container is blocked from Direct traffic"
        } else if connected {
            "VPN route applied — tabs reloaded"
        } else {
            "VPN disconnected — tabs reloaded in Direct mode"
        });
        Ok(())
    }

    fn touch_session(&mut self, key: &str) {
        self.session_clock = self.session_clock.wrapping_add(1);
        self.session_activity
            .insert(key.to_string(), self.session_clock);
    }

    fn max_live_sessions() -> usize {
        std::env::var("RUST_BROWSER_MAX_LIVE_SESSIONS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(6)
            .max(1)
    }

    pub fn active_profile_key(&self) -> Option<String> {
        self.profiles.active().ok().map(|p| p.id.to_string())
    }

    fn ensure_profile_lock(
        &mut self,
        id: browser_profile::ProfileId,
    ) -> browser_core::BrowserResult<()> {
        if self.profile_locks.contains_key(&id) {
            return Ok(());
        }
        let directory = self.profiles.directory(id)?;
        let lock = ProfileLock::acquire(&directory)
            .map_err(browser_core::BrowserError::profile)?;
        self.profile_locks.insert(id, lock);
        Ok(())
    }

    fn tag_tab_with_active_profile(&mut self, id: TabId) {        if let Some(key) = self.active_profile_key() {
            if let Ok(tab) = self.browser.tab_mut(id) {
                tab.profile_id = Some(key);
            }
        }
    }

    fn tag_active_tabs(&mut self) {
        let Some(key) = self.active_profile_key() else {
            return;
        };
        for tab in &mut self.browser.tabs {
            if tab.profile_id.is_none() {
                tab.profile_id = Some(key.clone());
            }
        }
    }

    /// Zoom stored for `id`, falling back to the profile default.
    pub fn zoom_for(&self, id: TabId) -> f32 {        normalize_zoom(
            self.tab_zoom
                .get(&id)
                .copied()
                .unwrap_or(self.store.settings.default_zoom),
        )
    }

    pub fn active_zoom(&self) -> f32 {
        self.zoom_for(self.browser.active_tab)
    }

    /// Apply the active tab's zoom to the engine (after tab switches / creation).
    pub fn apply_active_zoom(&mut self, engine: &mut PageBackend) {
        let id = self.browser.active_tab;
        let zoom = self.zoom_for(id);
        engine.set_view_zoom(EngineViewId(id), zoom);
    }

    /// Set the active tab's zoom (rounded to 2 decimals) and apply it now.
    pub fn set_active_zoom(&mut self, engine: &mut PageBackend, zoom: f32) {
        let id = self.browser.active_tab;
        let zoom = normalize_zoom(zoom);
        self.tab_zoom.insert(id, zoom);
        engine.set_view_zoom(EngineViewId(id), zoom);
    }

    /// Step the active tab zoom up one discrete level.
    pub fn zoom_in(&mut self, engine: &mut PageBackend) {
        let next = step_zoom(self.active_zoom(), 1);
        self.set_active_zoom(engine, next);
        self.announce_zoom();
    }

    /// Step the active tab zoom down one discrete level.
    pub fn zoom_out(&mut self, engine: &mut PageBackend) {
        let next = step_zoom(self.active_zoom(), -1);
        self.set_active_zoom(engine, next);
        self.announce_zoom();
    }

    /// Reset the active tab to 100 %.
    pub fn zoom_reset(&mut self, engine: &mut PageBackend) {
        self.set_active_zoom(engine, 1.0);
        self.announce_zoom();
    }

    fn announce_zoom(&mut self) {
        let percent = (self.active_zoom() * 100.0).round() as i32;
        self.push_status(format!("Zoom {percent}%"));
    }

    /// Feed a ⌘/Ctrl + wheel scroll delta; applies discrete zoom steps once the
    /// accumulated gesture crosses a threshold (`delta_y > 0` = zoom in).
    pub fn zoom_wheel(&mut self, engine: &mut PageBackend, delta_y: f32) {
        if !delta_y.is_finite() || delta_y == 0.0 {
            return;
        }
        let now = std::time::Instant::now();
        // New gesture after a pause — drop any leftover accumulation.
        if let Some(last) = self.zoom_wheel_last {
            if now.duration_since(last) > std::time::Duration::from_millis(350) {
                self.zoom_wheel_accum = 0.0;
            }
        }
        self.zoom_wheel_last = Some(now);
        self.zoom_wheel_accum += delta_y;
        // One step per ~40 points of accumulated scroll (a trackpad flick or a
        // couple of mouse-wheel notches).
        const THRESHOLD: f32 = 40.0;
        let mut steps = 0i32;
        while self.zoom_wheel_accum.abs() >= THRESHOLD {
            let dir = self.zoom_wheel_accum.signum();
            self.zoom_wheel_accum -= dir * THRESHOLD;
            steps += if dir > 0.0 { 1 } else { -1 };
            // Safety: never apply more than 3 steps from a single event.
            if steps.abs() >= 3 {
                self.zoom_wheel_accum = 0.0;
                break;
            }
        }
        if steps != 0 {
            let mut zoom = self.active_zoom();
            for _ in 0..steps.abs() {
                zoom = step_zoom(zoom, if steps > 0 { 1 } else { -1 });
            }
            self.set_active_zoom(engine, zoom);
        }
    }

    /// Record a visit in the tab's own container history, never the focused
    /// container's database.
    fn record_visit_for_tab(&mut self, tab: TabId, url: &Url, title: &str) {
        let key = self
            .browser
            .tab(tab)
            .ok()
            .and_then(|tab| tab.profile_id.clone());
        let active = self.active_profile_key();
        let Some(key) = key else {
            if let Err(err) = self.store.history.record_visit(url, title) {
                error!(?err, "database errors");
            }
            return;
        };
        if Some(key.as_str()) == active.as_deref() {
            if let Err(err) = self.store.history.record_visit(url, title) {
                error!(?err, "database errors");
            }
            return;
        }
        let Some(profile) = self
            .profiles
            .list()
            .iter()
            .find(|profile| profile.id.to_string() == key)
            .cloned()
        else {
            return;
        };
        let path = ProfilePaths::for_directory(&profile.directory).history_db;
        match HistoryStore::open(&path) {
            Ok(history) => {
                if let Err(err) = history.record_visit(url, title) {
                    error!(?err, "database errors");
                }
            }
            Err(err) => error!(?err, "open container history"),
        }
    }

    pub fn apply_engine_events(&mut self, events: Vec<EngineEvent>) {
        for event in events {
            match event {
                EngineEvent::UrlChanged { view, url } => {
                    // Never let Servo's about:blank overwrite chrome UI URLs.
                    if self
                        .browser
                        .tab(view.0)
                        .ok()
                        .map(|t| is_chrome_ui_url(t.url.as_ref()))
                        .unwrap_or(false)
                    {
                        if view.0 == self.browser.active_tab && !self.address_dirty {
                            let url = self.browser.tab(view.0).ok().and_then(|t| t.url.clone());
                            self.address = address_text_for_url(url.as_ref());
                        }
                        self.show_settings = self.settings_tab_active();
                        continue;
                    }
                    let _ = self.browser.update_tab_url(view.0, url.clone());
                    if view.0 == self.browser.active_tab && !self.address_dirty {
                        self.address = address_text_for_url(Some(&url));
                    }
                    self.show_settings = self.settings_tab_active();
                    if url.scheme() == "about" {
                        continue;
                    }
                    let title = self
                        .browser
                        .tab(view.0)
                        .map(|t| t.title.clone())
                        .unwrap_or_default();
                    self.record_visit_for_tab(view.0, &url, &title);
                }
                EngineEvent::TitleChanged { view, title } => {
                    if self
                        .browser
                        .tab(view.0)
                        .ok()
                        .map(|t| is_settings_url(t.url.as_ref()))
                        .unwrap_or(false)
                    {
                        let lang = self.store.settings.language;
                        let _ = self.browser.update_tab_title(
                            view.0,
                            crate::i18n::t(lang, "settings").to_string(),
                        );
                        continue;
                    }
                    if self
                        .browser
                        .tab(view.0)
                        .ok()
                        .map(|t| {
                            matches!(
                                t.url.as_ref().map(|u| u.as_str()),
                                Some("about:newtab" | "about:home")
                            )
                        })
                        .unwrap_or(false)
                    {
                        let lang = self.store.settings.language;
                        let _ = self.browser.update_tab_title(
                            view.0,
                            crate::i18n::t(lang, "new_tab").to_string(),
                        );
                        continue;
                    }
                    let title = title.unwrap_or_else(|| "New Tab".into());
                    let _ = self.browser.update_tab_title(view.0, title);
                }
                EngineEvent::LoadStatusChanged { view, loading } => {
                    let _ = self.browser.set_loading(view.0, loading);
                }
                EngineEvent::HistoryChanged {
                    view,
                    can_go_back,
                    can_go_forward,
                } => {
                    let _ = self
                        .browser
                        .set_nav_state(view.0, can_go_back, can_go_forward);
                }
                EngineEvent::NewFrameReady { .. } => {}
                EngineEvent::CursorChanged { .. } => {
                    // Applied in app.rs (window cursor icon).
                }
                EngineEvent::Crashed { view, reason } => {
                    error!(tab = %view.0, %reason, "engine crash");
                    let _ = self.browser.mark_tab_crashed(view.0, reason.clone());
                    self.push_status(format!("This tab crashed. Reloading… ({reason})"));
                    self.schedule_session_checkpoint();
                    // Auto-recover after a short delay so the user sees the crashed state.
                    self.pending_tab_recoveries.push((
                        view.0,
                        std::time::Instant::now() + std::time::Duration::from_millis(400),
                    ));
                }
                EngineEvent::PermissionRequested { view, feature } => {
                    warn!(tab = %view.0, %feature, "permission denied (Ask — change in Settings)");
                    self.push_status(format!(
                        "Permission '{feature}' denied — allow it in Settings → Privacy"
                    ));
                }
            }
        }
    }

    pub fn tick_recoveries(&mut self, engine: &mut PageBackend) {
        let now = std::time::Instant::now();
        let due: Vec<TabId> = self
            .pending_tab_recoveries
            .iter()
            .filter(|(_, at)| *at <= now)
            .map(|(id, _)| *id)
            .collect();
        self.pending_tab_recoveries
            .retain(|(id, at)| *at > now && !due.contains(id));
        for id in due {
            self.recover_tab(engine, id);
        }
    }

    /// Recreate the WebView for a crashed tab and restore its URL.
    pub fn recover_tab(&mut self, engine: &mut PageBackend, id: TabId) {
        let url = self.browser.tab(id).ok().and_then(|t| t.url.clone());
        let reason = self
            .browser
            .tab(id)
            .ok()
            .and_then(|t| t.last_crash_reason.clone())
            .unwrap_or_else(|| "unknown".into());
        if let Err(err) = self.browser.begin_tab_recovery(id) {
            warn!(?err, "begin recovery");
            return;
        }
        info!(tab = %id, %reason, "webview recreate after crash");
        if let Err(err) = engine.recreate_view(EngineViewId(id), engine_url_for_tab(url.clone())) {
            error!(?err, "recreate view failed");
            self.push_status(format!("Recovery failed: {err}"));
            return;
        }
        if let Some(url) = url {
            if !is_chrome_ui_url(Some(&url)) {
                if let Err(err) = self.navigate_engine(engine, id, url) {
                    error!(?err, "recovery navigate");
                }
            }
        }
        let _ = engine.focus_view(EngineViewId(id));
        let zoom = self.zoom_for(id);
        engine.set_view_zoom(EngineViewId(id), zoom);
        self.schedule_session_checkpoint();
        self.push_status("Tab recovered");
    }

    fn profile_by_key(&self, key: &str) -> Option<&BrowserProfile> {
        self.profiles
            .list()
            .iter()
            .find(|profile| profile.id.to_string() == key)
    }

    fn vpn_ui_for_key(&self, key: &str) -> Option<&VpnUi> {
        if self.active_profile_key().as_deref() == Some(key) {
            return Some(&self.vpn);
        }
        self.profile_by_key(key)
            .and_then(|profile| self.parked_vpns.get(&profile.id))
    }

    /// Build the route policy from the tab's own container, never from whichever
    /// container happens to be focused.
    pub fn session_route_policy(&self, key: &str) -> Option<SessionRoutePolicy> {
        let profile = self.profile_by_key(key)?;
        let settings = self
            .profiles
            .read_settings(profile.id)
            .unwrap_or_default();
        let vpn = self.vpn_ui_for_key(key);
        let vpn_connected = vpn.map(VpnUi::is_connected).unwrap_or(false);
        let vpn_tun = vpn.map(VpnUi::is_tun).unwrap_or(false);
        let vpn_intent = vpn.map(|v| v.intent).unwrap_or(false);
        let vpn_required = settings.network_mode == NetworkMode::Vpn
            || vpn.map(|v| v.required || v.intent).unwrap_or(false);
        let vpn_proxy = if vpn_tun {
            None
        } else {
            vpn.and_then(|vpn| {
                if vpn.intent || vpn.required {
                    vpn.desired_proxy()
                } else {
                    None
                }
            })
        };
        let proxy_uri = {
            let trimmed = settings.proxy_uri.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        Some(SessionRoutePolicy {
            mode: match settings.network_mode {
                NetworkMode::Direct => NetworkRoute::Direct,
                NetworkMode::Proxy => NetworkRoute::Proxy,
                NetworkMode::Vpn => NetworkRoute::Vpn,
            },
            proxy_uri,
            vpn_intent,
            vpn_required,
            vpn_tun,
            vpn_connected,
            vpn_proxy,
        })
    }

    /// Proxy a container's Content Process must be launched with.
    pub fn expected_session_proxy(&self, key: &str) -> Option<String> {
        self.session_route_policy(key)
            .and_then(|policy| session_proxy(&policy))
    }

    /// Router bound to one container (active or background).
    pub fn network_router_for(&self, key: &str) -> SessionNetworkRouter {
        let policy = self.session_route_policy(key).unwrap_or(SessionRoutePolicy {
            mode: NetworkRoute::Direct,
            proxy_uri: None,
            vpn_intent: false,
            vpn_required: false,
            vpn_tun: false,
            vpn_connected: false,
            vpn_proxy: None,
        });
        SessionNetworkRouter { policy }
    }

    pub fn network_router(&self) -> SessionNetworkRouter {
        let key = self.active_profile_key().unwrap_or_else(|| "default".into());
        self.network_router_for(&key)
    }

    fn navigate_engine(
        &mut self,
        engine: &mut PageBackend,
        id: TabId,
        url: Url,
    ) -> browser_core::BrowserResult<()> {
        let key = self
            .browser
            .tab(id)
            .ok()
            .and_then(|tab| tab.profile_id.clone())
            .or_else(|| self.active_profile_key())
            .unwrap_or_else(|| "default".into());
        let ctx = RequestContext {
            url: url.clone(),
            tab_id: Some(id.to_string()),
            profile_id: Some(key.clone()),
        };
        let route = self.network_router_for(&key).route(&ctx);
        match &route {
            Route::Unavailable { reason } | Route::Block { reason } => {
                self.push_status(reason.clone());
                return Err(browser_core::BrowserError::Other(reason.clone()));
            }
            Route::Vpn(_) => {
                let reason = "VPN selected but no tunnel backend is available".to_string();
                self.push_status(reason.clone());
                return Err(browser_core::BrowserError::Other(reason));
            }
            Route::Direct | Route::Proxy(_) => {}
        }
        engine.apply_route(&route)?;
        engine.navigate(EngineViewId(id), url)?;
        self.schedule_session_checkpoint();
        Ok(())
    }

    pub fn navigate_address(&mut self, engine: &mut PageBackend) {
        if self.address.trim().is_empty() {
            return;
        }
        let template = self.store.settings.search_engine.clone();
        let bare_host_input = !self.address.trim().contains("://");
        match normalize_url(&self.address, &template) {
            Ok(mut url) => {
                browser_profile::apply_local_host_overrides(
                    &mut url,
                    &self.store.settings.local_hosts,
                    bare_host_input,
                );
                if url.as_str() == SETTINGS_URL {
                    self.open_settings(engine);
                    return;
                }
                if matches!(url.as_str(), NEWTAB_URL | "about:home") {
                    let id = self.browser.active_tab;
                    let lang = self.store.settings.language;
                    let _ = self.browser.navigate_active(url.clone());
                    let _ = self
                        .browser
                        .update_tab_title(id, crate::i18n::t(lang, "new_tab").to_string());
                    self.address.clear();
                    self.address_dirty = false;
                    self.show_settings = false;
                    return;
                }
                self.address = url.to_string();
                self.address_dirty = false;
                self.show_settings = false;
                info!(%url, "navigation");
                let id = self.browser.active_tab;
                if let Err(err) = self.browser.navigate_active(url.clone()) {
                    warn!(?err, "navigate state");
                }
                if let Err(err) = self.navigate_engine(engine, id, url) {
                    error!(?err, "engine errors");
                }
            }
            Err(err) => {
                self.push_status(err.to_string());
            }
        }
    }

    /// Open Settings as a top-level browser tab (`about:settings`).
    pub fn open_settings(&mut self, engine: &mut PageBackend) {
        let lang = self.store.settings.language;
        let title = crate::i18n::t(lang, "settings").to_string();
        let settings_url = Url::parse(SETTINGS_URL).expect("about:settings");

        let active_key = self.active_profile_key();
        if let Some(existing) = self
            .browser
            .tabs
            .iter()
            .find(|t| {
                is_settings_url(t.url.as_ref())
                    && t.profile_id.as_deref() == active_key.as_deref()
            })
            .map(|t| t.id)
        {
            self.switch_tab(engine, existing);
            self.show_settings = true;
            self.address = SETTINGS_URL.into();
            return;
        }

        let id = self.browser.new_tab(Some(settings_url));
        self.tag_tab_with_active_profile(id);
        let _ = self.browser.update_tab_title(id, title);
        // Keep Servo on a blank document — settings UI is drawn by egui.
        if let Err(err) = engine.create_view(
            EngineViewId(id),
            Some(Url::parse("about:blank").unwrap()),
        ) {
            error!(?err, "engine errors");
        }
        let _ = engine.focus_view(EngineViewId(id));
        self.show_settings = true;
        self.address = SETTINGS_URL.into();
        self.address_dirty = false;
    }

    pub fn settings_tab_active(&self) -> bool {
        self.browser
            .active()
            .ok()
            .map(|t| is_settings_url(t.url.as_ref()))
            .unwrap_or(false)
    }

    /// Close the settings tab if it is open (does nothing otherwise).
    pub fn close_settings_tab(&mut self, engine: &mut PageBackend) {
        let active_key = self.active_profile_key();
        let Some(id) = self
            .browser
            .tabs
            .iter()
            .find(|t| {
                is_settings_url(t.url.as_ref())
                    && t.profile_id.as_deref() == active_key.as_deref()
            })
            .map(|t| t.id)
        else {
            self.show_settings = false;
            return;
        };
        if self.browser.active_tab == id {
            self.close_active_tab(engine);
        } else {
            self.close_tab(engine, id);
            self.show_settings = self.settings_tab_active();
        }
    }

    /// Before the engine starts: make `url` the active tab and skip the restore prompt.
    pub fn open_startup_url(&mut self, url: Url) {
        self.address = address_text_for_url(Some(&url));
        let id = self.browser.new_tab(Some(url));
        self.tag_tab_with_active_profile(id);
        self.show_restore_prompt = false;
    }

    /// Open a new tab in the given profile, switching the active profile first
    /// if necessary. The previous profile's tabs remain in the tab strip.
    pub fn new_tab_in_profile(
        &mut self,
        id: browser_profile::ProfileId,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        let key = id.to_string();
        if self.active_profile_key().as_deref() != Some(key.as_str()) {
            let had_tabs = self
                .browser
                .tabs
                .iter()
                .any(|t| t.profile_id.as_deref() == Some(key.as_str()));
            self.activate_profile(id, engine, None, false)?;
            if !had_tabs {
                return Ok(());
            }
        }
        self.new_tab(engine);
        Ok(())
    }

    fn read_vpn_auto_connect(&self, profile: &BrowserProfile) -> bool {
        let path = profile.directory.join("vpn").join("session.json");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<VpnSessionSettings>(&text).ok())
            .map(|settings| settings.auto_connect)
            .unwrap_or(false)
    }

    fn tab_menu_entries(&self) -> Vec<TabMenuEntry> {
        let active_key = self.active_profile_key();
        self.profiles
            .list()
            .iter()
            .map(|profile| {
                let key = profile.id.to_string();
                let settings = self.profiles.read_settings(profile.id).unwrap_or_default();
                let vpn_auto = self.read_vpn_auto_connect(profile);
                let vpn_live = self
                    .vpn_ui_for_key(&key)
                    .map(|vpn| vpn.intent || vpn.required || vpn.is_connected())
                    .unwrap_or(false);
                TabMenuEntry {
                    id: profile.id,
                    name: profile.name.clone(),
                    icon: profile.icon,
                    color: profile.color.unwrap_or(browser_profile::ContainerColor::Violet),
                    network: settings.network_mode,
                    vpn: vpn_auto || vpn_live,
                    tabs: self
                        .browser
                        .tabs
                        .iter()
                        .filter(|tab| tab.profile_id.as_deref() == Some(key.as_str()))
                        .count(),
                    active: active_key.as_deref() == Some(key.as_str()),
                }
            })
            .collect()
    }

    pub fn open_tab_context_menu(&mut self, pos: egui::Pos2) {
        self.show_vpn_popover = false;
        self.show_profile_popover = false;
        self.show_main_menu = false;
        self.tab_context_menu = Some(TabContextMenu::new(pos, self.tab_menu_entries()));
    }

    pub fn open_container_manager(&mut self, engine: &mut PageBackend) {
        self.settings_tab = SettingsTab::Profiles;
        self.open_settings(engine);
    }

    pub fn begin_new_container(&mut self, engine: &mut PageBackend) {
        self.container_draft = Some(ContainerDraft::new(self.profiles.list().len()));
        self.settings_tab = SettingsTab::Profiles;
        self.open_settings(engine);
    }

    pub fn begin_edit_container(&mut self, id: ProfileId) {
        let Some(profile) = self
            .profiles
            .list()
            .iter()
            .find(|profile| profile.id == id)
            .cloned()
        else {
            return;
        };
        let settings = self.profiles.read_settings(id).unwrap_or_default();
        let vpn_auto = self.read_vpn_auto_connect(&profile);
        self.container_draft = Some(ContainerDraft::from_profile(&profile, &settings, vpn_auto));
    }

    /// Create or update a container. The container's preferences and VPN policy
    /// are written before any tab can be opened in it.
    pub fn save_container_draft(
        &mut self,
        draft: ContainerDraft,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        let name = draft.name.trim();
        if name.is_empty() {
            return Err(browser_core::BrowserError::profile(
                "container name must not be empty",
            ));
        }
        if draft.network_mode == NetworkMode::Proxy
            && draft.proxy_uri.trim().is_empty()
        {
            return Err(browser_core::BrowserError::profile(
                "Proxy mode requires a proxy URI",
            ));
        }
        let editing = draft.editing;
        let id = match editing {
            Some(id) => {
                self.profiles
                    .update_metadata(id, name, draft.icon, draft.color)?;
                id
            }
            None => self.profiles.create_with_options(
                name,
                draft.icon,
                Some(draft.color),
                draft.storage_mode,
            )?,
        };

        let store = self.profiles.open_store(id)?;
        let mut settings = store.settings.clone();
        settings.network_mode = draft.network_mode;
        settings.proxy_uri = draft.proxy_uri.trim().to_string();
        settings.save(&store.paths.preferences)?;

        let directory = self.profiles.directory(id)?;
        let vpn_store = ProfileVpnStore::open(directory.join("vpn"))
            .map_err(browser_core::BrowserError::profile)?;
        let mut vpn_settings = vpn_store.load_settings();
        vpn_settings.auto_connect = draft.auto_connect_vpn
            || draft.network_mode == NetworkMode::Vpn;
        vpn_store
            .save_settings(&vpn_settings)
            .map_err(browser_core::BrowserError::profile)?;

        // A new VPN-enabled container must not keep the library's Selective
        // default: with no rules it sends unmatched traffic Direct while the
        // tunnel looks connected. Only fill in a *missing* policy; a policy the
        // user saved explicitly is respected.
        let policy_missing = !vpn_store.has_policy();
        let wants_vpn = wants_container_vpn(draft.network_mode, vpn_settings.auto_connect);
        seed_full_vpn_policy(&vpn_store, wants_vpn)
            .map_err(browser_core::BrowserError::profile)?;

        let key = id.to_string();
        if self.active_profile_key().as_deref() == Some(key.as_str()) {
            self.store.settings.network_mode = settings.network_mode;
            self.store.settings.proxy_uri = settings.proxy_uri.clone();
            self.store.save_settings()?;
            self.vpn.settings.auto_connect = vpn_settings.auto_connect;
            self.vpn.required = vpn_settings.auto_connect
                || settings.network_mode == NetworkMode::Vpn;
            ensure_full_vpn_policy(&mut self.vpn, wants_vpn && policy_missing);
            self.vpn.persist_settings();
            if self.vpn.required && !self.vpn.is_connected() && !self.vpn.busy {
                self.vpn.connect();
            } else if !self.vpn.required && self.vpn.intent && !self.vpn.busy {
                self.vpn.disconnect();
            }
        } else if let Some(parked) = self.parked_vpns.get_mut(&id) {
            parked.settings.auto_connect = vpn_settings.auto_connect;
            parked.required =
                vpn_settings.auto_connect || settings.network_mode == NetworkMode::Vpn;
            ensure_full_vpn_policy(parked, wants_vpn && policy_missing);
            parked.persist_settings();
        }

        self.sync_engine_views(engine);
        self.container_draft = None;
        self.push_status(if editing.is_some() {
            "Container updated"
        } else {
            "Container created"
        });
        self.schedule_session_checkpoint();
        Ok(())
    }

    /// Delete a container, its tabs, its Content Process, its VPN instance and
    /// all files under its profile directory.
    pub fn delete_container(
        &mut self,
        id: ProfileId,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        if self.profiles.list().len() <= 1 {
            return Err(browser_core::BrowserError::profile(
                "cannot delete the last container",
            ));
        }
        let key = id.to_string();
        let is_active = self.active_profile_key().as_deref() == Some(key.as_str());
        if is_active {
            let other = self
                .profiles
                .list()
                .iter()
                .find(|profile| profile.id != id)
                .map(|profile| profile.id)
                .ok_or_else(|| {
                    browser_core::BrowserError::profile("no other container to activate")
                })?;
            self.activate_profile(other, engine, None, true)?;
        }

        // Refuse to delete a container that another browser window is using.
        let directory = self.profiles.directory(id)?;
        if !self.profile_locks.contains_key(&id) {
            let lock = ProfileLock::acquire(&directory)
                .map_err(browser_core::BrowserError::profile)?;
            self.profile_locks.insert(id, lock);
        }

        let tab_ids: Vec<TabId> = self
            .browser
            .tabs
            .iter()
            .filter(|tab| tab.profile_id.as_deref() == Some(key.as_str()))
            .map(|tab| tab.id)
            .collect();
        for tab_id in tab_ids {
            self.close_tab(engine, tab_id);
        }
        engine.remove_session(&key);
        if let Some(service) = &self.vpn.service {
            let _ = service.remove(&key);
        }
        self.parked_vpns.remove(&id);
        self.session_activity.remove(&key);
        let live_tabs: std::collections::HashSet<TabId> =
            self.browser.tabs.iter().map(|tab| tab.id).collect();
        self.pending_tab_recoveries
            .retain(|(tab, _)| live_tabs.contains(tab));
        self.profiles.delete(id)?;
        // Drop the lock after the directory (and its lock file) is gone.
        self.profile_locks.remove(&id);
        self.tab_context_menu = None;
        self.sync_engine_views(engine);
        self.save_all_sessions(self.last_window.clone());
        self.push_status("Container deleted");
        Ok(())
    }

    /// Clear cookies, site storage, cache and the engine content dir for one
    /// container, then restart its Content Process so open tabs are logged out.
    pub fn clear_container_data(
        &mut self,
        id: ProfileId,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        let key = id.to_string();
        engine.remove_session(&key);
        self.profiles.clear_site_data(id)?;
        self.sync_engine_views(engine);
        self.push_status("Container site data cleared");
        Ok(())
    }

    pub fn open_container_vpn_settings(
        &mut self,
        id: ProfileId,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        if self.active_profile_key().as_deref() != Some(id.to_string().as_str()) {
            self.switch_profile_runtime(id, engine)?;
        }
        self.settings_tab = SettingsTab::Vpn;
        self.open_settings(engine);
        Ok(())
    }

    pub fn open_container_network_settings(
        &mut self,
        id: ProfileId,
        engine: &mut PageBackend,
    ) -> browser_core::BrowserResult<()> {
        if self.active_profile_key().as_deref() != Some(id.to_string().as_str()) {
            self.switch_profile_runtime(id, engine)?;
        }
        self.settings_tab = SettingsTab::Network;
        self.open_settings(engine);
        Ok(())
    }

    pub fn new_tab(&mut self, engine: &mut PageBackend) {
        self.show_settings = false;
        self.home_search.clear();
        let newtab = Url::parse(NEWTAB_URL).expect("about:newtab");
        let id = self.browser.new_tab(Some(newtab.clone()));
        self.tag_tab_with_active_profile(id);
        let lang = self.store.settings.language;
        let _ = self
            .browser
            .update_tab_title(id, crate::i18n::t(lang, "new_tab").to_string());
        if let Err(err) = engine.create_view(
            EngineViewId(id),
            Some(Url::parse("about:blank").expect("about:blank")),
        ) {
            error!(?err, "engine errors");
        }
        let zoom = normalize_zoom(self.store.settings.default_zoom);
        self.tab_zoom.insert(id, zoom);
        engine.set_view_zoom(EngineViewId(id), zoom);
        self.sync_address_from_active();
        self.schedule_session_checkpoint();
    }

    /// Apply the profile's default zoom to every open tab (Settings slider).
    pub fn apply_page_zoom(&mut self, engine: &mut PageBackend) {
        let zoom = normalize_zoom(self.store.settings.default_zoom);
        self.store.settings.default_zoom = zoom;
        let ids: Vec<TabId> = self.browser.tabs.iter().map(|t| t.id).collect();
        for id in ids {
            self.tab_zoom.insert(id, zoom);
            engine.set_view_zoom(EngineViewId(id), zoom);
        }
    }

    pub fn set_home_background_from_path(&mut self, path: std::path::PathBuf) {
        let dest = self
            .store
            .paths
            .cache
            .join(format!(
                "home_background{}",
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| format!(".{e}"))
                    .unwrap_or_default()
            ));
        match std::fs::copy(&path, &dest) {
            Ok(_) => {
                self.store.settings.home_background = Some(dest);
                self.home_bg_texture = None;
                self.home_bg_path_loaded = None;
                let _ = self.store.save_settings();
                self.push_status("Background updated");
            }
            Err(err) => self.push_status(err.to_string()),
        }
    }

    pub fn clear_home_background(&mut self) {
        if let Some(path) = self.store.settings.home_background.take() {
            let _ = std::fs::remove_file(path);
        }
        self.home_bg_texture = None;
        self.home_bg_path_loaded = None;
        let _ = self.store.save_settings();
    }

    pub fn ensure_home_background_texture(&mut self, ctx: &egui::Context) {
        let Some(path) = self.store.settings.home_background.clone() else {
            self.home_bg_texture = None;
            self.home_bg_path_loaded = None;
            return;
        };
        if self.home_bg_path_loaded.as_ref() == Some(&path) && self.home_bg_texture.is_some() {
            return;
        }
        self.home_bg_texture = None;
        self.home_bg_path_loaded = None;
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let Ok(img) = image::load_from_memory(&bytes) else {
            return;
        };
        let rgba = img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        self.home_bg_texture =
            Some(ctx.load_texture("home_background", color, egui::TextureOptions::LINEAR));
        self.home_bg_path_loaded = Some(path);
    }

    pub fn switch_tab(&mut self, engine: &mut PageBackend, id: TabId) {
        let tab_profile = self
            .browser
            .tab(id)
            .ok()
            .and_then(|t| t.profile_id.clone())
            .or_else(|| self.active_profile_key());
        let active = self.active_profile_key();
        if tab_profile.is_some() && tab_profile != active {
            let key = tab_profile.unwrap();
            if let Some(pid) = self
                .profiles
                .list()
                .iter()
                .find(|p| p.id.to_string() == key)
                .map(|p| p.id)
            {
                if let Err(err) = self.activate_profile(pid, engine, Some(id), false) {
                    self.push_status(format!("Cannot switch profile: {err}"));
                }
                return;
            }
        }
        if let Err(err) = self.browser.switch_tab(id) {
            warn!(?err, "switch tab");
            return;
        }
        self.touch_session(&self.active_profile_key().unwrap_or_default());
        let _ = engine.focus_view(EngineViewId(id));
        self.apply_active_zoom(engine);
        self.sync_address_from_active();
        self.show_settings = self.settings_tab_active();
        self.schedule_session_checkpoint();
    }

    /// Close any tab, including one belonging to a background profile.
    pub fn close_tab(&mut self, engine: &mut PageBackend, id: TabId) {
        let key = self
            .browser
            .tab(id)
            .ok()
            .and_then(|t| t.profile_id.clone())
            .or_else(|| self.active_profile_key());
        let active = self.active_profile_key();
        if key == active {
            if self.browser.active_tab == id {
                self.close_active_tab(engine);
            } else {
                let _ = self.browser.close_tab(id);
                self.tab_zoom.remove(&id);
                let _ = engine.destroy_view(EngineViewId(id));
                self.show_settings = self.settings_tab_active();
                self.schedule_session_checkpoint();
            }
            return;
        }
        let _ = self.browser.close_tab(id);
        self.tab_zoom.remove(&id);
        let _ = engine.destroy_view(EngineViewId(id));
        if let Some(key) = key {
            if let Some(pid) = self
                .profiles
                .list()
                .iter()
                .find(|p| p.id.to_string() == key)
                .map(|p| p.id)
            {
                if let Ok(store) = self.profiles.session_store(pid) {
                    self.save_profile_session(Some(&key), &store, &self.last_window);
                }
            }
        }
    }

    pub fn close_active_tab(&mut self, engine: &mut PageBackend) {        let id = self.browser.active_tab;
        if let Err(err) = self.browser.close_tab(id) {
            warn!(?err, "close tab");
            return;
        }
        self.tab_zoom.remove(&id);
        let _ = engine.destroy_view(EngineViewId(id));
        // If last tab was reset, recreate engine view for new id.
        let active = self.browser.active_tab;
        self.tag_tab_with_active_profile(active);
        let url = self.browser.active().ok().and_then(|t| t.url.clone());
        let _ = engine.create_view(EngineViewId(active), engine_url_for_tab(url.clone()));
        let _ = engine.focus_view(EngineViewId(active));
        self.apply_active_zoom(engine);
        // Chrome new-tab UI: don't leave TabState::Creating (spinner) forever waiting
        // for Servo Complete on an empty / about:blank document.
        if is_new_tab_url(url.as_ref()) {
            let _ = self.browser.set_loading(active, false);
            if url.is_none() {
                let newtab = Url::parse(NEWTAB_URL).expect("about:newtab");
                let _ = self.browser.navigate_active(newtab.clone());
                let _ = self.browser.set_loading(active, false);
                let lang = self.store.settings.language;
                let _ = self
                    .browser
                    .update_tab_title(active, crate::i18n::t(lang, "new_tab").to_string());
            }
        }
        self.sync_address_from_active();
        self.show_settings = self.settings_tab_active();
        self.schedule_session_checkpoint();
    }

    pub fn restore_closed(&mut self, engine: &mut PageBackend) {
        if let Some(id) = self.browser.restore_closed_tab() {
            self.tag_tab_with_active_profile(id);
            let url = self.browser.tab(id).ok().and_then(|t| t.url.clone());
            let _ = engine.create_view(EngineViewId(id), engine_url_for_tab(url));
            let _ = engine.focus_view(EngineViewId(id));
            self.apply_active_zoom(engine);
            self.sync_address_from_active();
            self.show_settings = self.settings_tab_active();
        }
    }

    pub fn bookmark_active(&mut self) {
        let Ok(tab) = self.browser.active() else {
            return;
        };
        let Some(url) = tab.url.clone() else {
            return;
        };
        let title = tab.title.clone();
        match self.store.bookmarks.add(&url, &title, None, true) {
            Ok(_) => {
                self.bookmarks_cache = None;
                self.push_status("Bookmark added");
            }
            Err(err) => {
                error!(?err, "database errors");
                self.push_status(err.to_string());
            }
        }
    }

    /// True while a media probe or cookie lookup still needs another UI tick.
    pub fn media_tick_pending(&self) -> bool {
        self.media_probe.is_some()
            || self.pending_media_download.is_some()
            || self.pending_media_blob.is_some()
    }

    /// Poll started media on the active tab and finish a pending media download.
    pub fn tick_media(&mut self, engine: &mut PageBackend) -> bool {
        let mut dirty = false;
        if self.finish_pending_media_download(engine) {
            dirty = true;
        }
        if self.finish_pending_media_blob(engine) {
            dirty = true;
        }
        if self.pending_media_blob.is_some() {
            return dirty;
        }
        if let Some((tab, rid)) = self.media_probe {
            if let Some(result) = engine.take_script_result(rid, EngineViewId(tab)) {
                self.media_probe = None;
                match result {
                    Ok(value) => {
                        let next = crate::media_menu::parse_playback(&value);
                        if next.active != self.media_playback.active
                            || next.choices.len() != self.media_playback.choices.len()
                        {
                            dirty = true;
                        }
                        if !next.active {
                            self.show_media_menu = false;
                        }
                        if self.media_quality >= next.choices.len() {
                            self.media_quality = 0;
                        }
                        self.media_playback = next;
                    }
                    Err(_) => {}
                }
            } else if self
                .media_probe_at
                .map(|at| at.elapsed() >= std::time::Duration::from_secs(3))
                .unwrap_or(false)
            {
                self.media_probe = None;
            }
            return dirty;
        }
        let due = self
            .media_probe_at
            .map(|at| at.elapsed() >= std::time::Duration::from_millis(700))
            .unwrap_or(true);
        if !due {
            return dirty;
        }
        let tab = self.browser.active_tab;
        let settings = is_settings_url(self.browser.active().ok().and_then(|t| t.url.as_ref()))
            || is_new_tab_url(self.browser.active().ok().and_then(|t| t.url.as_ref()));
        if settings {
            if self.media_playback.active {
                self.media_playback = crate::media_menu::MediaPlayback::default();
                self.show_media_menu = false;
                dirty = true;
            }
            self.media_probe_at = Some(std::time::Instant::now());
            return dirty;
        }
        match engine.evaluate_script(
            EngineViewId(tab),
            crate::media_menu::MEDIA_PROBE_SCRIPT.to_string(),
        ) {
            Ok(rid) => {
                self.media_probe = Some((tab, rid));
                self.media_probe_at = Some(std::time::Instant::now());
            }
            Err(_) => {
                self.media_probe_at = Some(std::time::Instant::now());
            }
        }
        dirty
    }

    pub fn start_media_download(&mut self, engine: &mut PageBackend) {
        let Some(choice) = self.media_playback.choices.get(self.media_quality).cloned() else {
            return;
        };
        let format = self.media_format;
        let cookie_source = if choice.via_blob || choice.via_ytdlp {
            self.media_playback.page_url.as_str()
        } else {
            choice.url.as_str()
        };
        let cookie_url = url::Url::parse(cookie_source)
            .or_else(|_| url::Url::parse(&self.media_playback.page_url))
            .unwrap_or_else(|_| url::Url::parse("https://localhost/").expect("localhost url"));
        match engine.request_cookie_header(EngineViewId(self.browser.active_tab), cookie_url) {
            Ok(Some((0, header))) => {
                self.pending_media_download = Some(PendingMediaDownload {
                    cookie_rid: None,
                    cookie_header: Some(header),
                    choice,
                    format,
                });
                let _ = self.finish_pending_media_download(engine);
            }
            Ok(Some((rid, _))) => {
                self.pending_media_download = Some(PendingMediaDownload {
                    cookie_rid: Some(rid),
                    cookie_header: None,
                    choice,
                    format,
                });
            }
            Ok(None) | Err(_) => {
                self.pending_media_download = Some(PendingMediaDownload {
                    cookie_rid: None,
                    cookie_header: Some(String::new()),
                    choice,
                    format,
                });
                let _ = self.finish_pending_media_download(engine);
            }
        }
        self.show_media_menu = false;
    }

    fn finish_pending_media_download(&mut self, engine: &mut PageBackend) -> bool {
        let Some(pending) = self.pending_media_download.as_mut() else {
            return false;
        };
        if pending.cookie_header.is_none() {
            let Some(rid) = pending.cookie_rid else {
                return false;
            };
            let Some(header) = engine.take_cookie_header(rid) else {
                return false;
            };
            pending.cookie_header = Some(header);
        }
        let pending = self.pending_media_download.take().expect("pending media download");
        let header = pending.cookie_header.filter(|value| !value.is_empty());
        match crate::media_menu::download_spec(
            &self.media_playback,
            &pending.choice,
            pending.format,
            header.clone(),
        ) {
            Ok(spec) if pending.choice.via_blob => {
                let filename = spec
                    .filename
                    .clone()
                    .unwrap_or_else(|| "media.mp4".into());
                match engine.evaluate_script(
                    EngineViewId(self.browser.active_tab),
                    crate::media_menu::media_export_start_script(&pending.choice.url),
                ) {
                    Ok(rid) => {
                        self.pending_media_blob = Some(PendingMediaBlob {
                            tab: self.browser.active_tab,
                            start_rid: Some(rid),
                            poll_rid: None,
                            filename,
                            url: spec.url,
                            postprocess: spec.postprocess,
                            bytes: Vec::new(),
                            page_url: self.media_playback.page_url.clone(),
                            title: self.media_playback.title.clone(),
                            format: pending.format,
                            cookie_header: header,
                        });
                        self.push_status("Download started");
                    }
                    Err(err) => {
                        error!(?err, "media blob export errors");
                        let page_url = self.media_playback.page_url.clone();
                        let title = self.media_playback.title.clone();
                        if !self.start_page_ytdlp_download(
                            &page_url,
                            &title,
                            pending.format,
                            header,
                        ) {
                            self.push_status(err.to_string());
                        }
                    }
                }
            }
            Ok(spec) => match self.store.downloads.start_with(spec) {
                Ok(_) => {
                    self.downloads_cache = None;
                    self.show_downloads = true;
                    self.push_status("Download started");
                }
                Err(err) => {
                    error!(?err, "media download errors");
                    self.push_status(err.to_string());
                }
            },
            Err(err) => self.push_status(err),
        }
        true
    }

    fn finish_pending_media_blob(&mut self, engine: &mut PageBackend) -> bool {
        let Some(pending) = self.pending_media_blob.as_mut() else {
            return false;
        };
        if let Some(rid) = pending.start_rid {
            let Some(result) = engine.take_script_result(rid, EngineViewId(pending.tab)) else {
                return false;
            };
            pending.start_rid = None;
            if let Err(err) = result {
                let pending = self.pending_media_blob.take().expect("pending media blob");
                if !self.start_page_ytdlp_download(
                    &pending.page_url,
                    &pending.title,
                    pending.format,
                    pending.cookie_header,
                ) {
                    self.push_status(err);
                }
                return true;
            }
        }
        if pending.poll_rid.is_none() {
            match engine.evaluate_script(
                EngineViewId(pending.tab),
                crate::media_menu::MEDIA_EXPORT_POLL_SCRIPT.to_string(),
            ) {
                Ok(rid) => pending.poll_rid = Some(rid),
                Err(err) => {
                    let pending = self.pending_media_blob.take().expect("pending media blob");
                    if !self.start_page_ytdlp_download(
                        &pending.page_url,
                        &pending.title,
                        pending.format,
                        pending.cookie_header,
                    ) {
                        self.push_status(err.to_string());
                    }
                    return true;
                }
            }
            return false;
        }
        let rid = pending.poll_rid.expect("blob poll rid");
        let Some(result) = engine.take_script_result(rid, EngineViewId(pending.tab)) else {
            return false;
        };
        pending.poll_rid = None;
        let value = match result {
            Ok(value) => value,
            Err(err) => {
                let pending = self.pending_media_blob.take().expect("pending media blob");
                if !self.start_page_ytdlp_download(
                    &pending.page_url,
                    &pending.title,
                    pending.format,
                    pending.cookie_header,
                ) {
                    self.push_status(err);
                }
                return true;
            }
        };
        let status = value.get("status").and_then(|v| v.as_str()).unwrap_or("idle");
        if status == "pending" {
            return false;
        }
        if status != "ready" {
            let err = value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("media export failed")
                .to_string();
            let pending = self.pending_media_blob.take().expect("pending media blob");
            if !self.start_page_ytdlp_download(
                &pending.page_url,
                &pending.title,
                pending.format,
                pending.cookie_header,
            ) {
                self.push_status(err);
            }
            return true;
        }
        if let Some(chunk) = value.get("chunk").and_then(|v| v.as_str()) {
            match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, chunk) {
                Ok(bytes) => pending.bytes.extend_from_slice(&bytes),
                Err(err) => {
                    let pending = self.pending_media_blob.take().expect("pending media blob");
                    if !self.start_page_ytdlp_download(
                        &pending.page_url,
                        &pending.title,
                        pending.format,
                        pending.cookie_header,
                    ) {
                        self.push_status(err.to_string());
                    }
                    return true;
                }
            }
        }
        let done = value.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
        if !done {
            return false;
        }
        let pending = self.pending_media_blob.take().expect("pending media blob");
        match self.store.downloads.save_bytes(
            pending.url,
            pending.filename,
            pending.bytes,
            pending.postprocess,
        ) {
            Ok(_) => {
                self.downloads_cache = None;
                self.show_downloads = true;
                self.push_status("Download started");
            }
            Err(err) => {
                error!(?err, "media blob save errors");
                self.push_status(err.to_string());
            }
        }
        true
    }

    fn start_page_ytdlp_download(
        &mut self,
        page_url: &str,
        title: &str,
        format: crate::media_menu::MediaFormat,
        cookie_header: Option<String>,
    ) -> bool {
        let page_url = page_url.to_string();
        let Ok(url) = url::Url::parse(&page_url) else {
            return false;
        };
        if url.scheme() != "http" && url.scheme() != "https" {
            return false;
        }
        let playback = crate::media_menu::MediaPlayback {
            active: true,
            page_url: page_url.clone(),
            title: title.to_string(),
            choices: Vec::new(),
        };
        let choice = crate::media_menu::MediaChoice {
            label: "Page".into(),
            kind: crate::media_menu::MediaChoiceKind::Video,
            url: page_url,
            audio_url: None,
            height: None,
            via_blob: false,
            via_ytdlp: true,
        };
        match crate::media_menu::download_spec(&playback, &choice, format, cookie_header) {
            Ok(spec) => match self.store.downloads.start_with(spec) {
                Ok(_) => {
                    self.downloads_cache = None;
                    self.show_downloads = true;
                    self.push_status("Download started");
                    true
                }
                Err(err) => {
                    error!(?err, "media yt-dlp fallback errors");
                    false
                }
            },
            Err(_) => false,
        }
    }

    pub fn download_active(&mut self) {
        let Ok(tab) = self.browser.active() else {
            return;
        };
        let Some(url) = tab.url.clone() else {
            return;
        };
        match self.store.downloads.start(url) {
            Ok(_) => {
                self.push_status("Download started");
                self.show_downloads = true;
            }
            Err(err) => {
                error!(?err, "download errors");
                self.push_status(err.to_string());
            }
        }
    }

    pub fn save_session(&mut self, window: WindowState) {
        self.save_profile_session(
            self.active_profile_key().as_deref(),
            &self.store.session,
            &window,
        );
        if let Err(err) = self.store.save_settings() {
            error!(?err, "settings save");
        }
    }

    fn save_profile_session(
        &self,
        profile_key: Option<&str>,
        store: &browser_profile::SessionStore,
        window: &WindowState,
    ) {
        let tabs: Vec<SessionTab> = self
            .browser
            .tabs
            .iter()
            .filter(|t| match profile_key {
                Some(key) => t.profile_id.is_none() || t.profile_id.as_deref() == Some(key),
                None => t.profile_id.is_none(),
            })
            .map(SessionTab::from)
            .collect();
        let Some(active_tab) = tabs
            .iter()
            .find(|t| t.id == self.browser.active_tab)
            .map(|t| t.id)
            .or_else(|| tabs.first().map(|t| t.id))
        else {
            // No tabs left in this container: remove the snapshot so a restart
            // does not resurrect tabs the user explicitly closed.
            if let Err(err) = store.clear() {
                error!(?err, "clear empty session");
            }
            return;
        };
        let state = SessionState {
            tabs,
            active_tab,
            window: window.clone(),
        };
        if let Err(err) = store.save(&state) {
            error!(?err, "session save");
        }
    }

    /// Persist every profile's tabs in a mixed-profile window.
    pub fn save_all_sessions(&mut self, window: WindowState) {
        self.save_session(window.clone());
        for profile in self.profiles.list().to_vec() {
            let key = profile.id.to_string();
            if self.active_profile_key().as_deref() == Some(key.as_str()) {
                continue;
            }
            let Ok(store) = self.profiles.session_store(profile.id) else {
                continue;
            };
            self.save_profile_session(Some(&key), &store, &window);
        }
    }

    pub fn schedule_session_checkpoint(&mut self) {
        let key = self.active_profile_key();
        let tabs: Vec<SessionTab> = self
            .browser
            .tabs
            .iter()
            .filter(|t| match key.as_deref() {
                Some(key) => t.profile_id.is_none() || t.profile_id.as_deref() == Some(key),
                None => t.profile_id.is_none(),
            })
            .map(SessionTab::from)
            .collect();
        let Some(active_tab) = tabs
            .iter()
            .find(|t| t.id == self.browser.active_tab)
            .map(|t| t.id)
            .or_else(|| tabs.first().map(|t| t.id))
        else {
            return;
        };
        let state = SessionState {
            tabs,
            active_tab,
            window: self.last_window.clone(),
        };
        self.store.session.schedule(state);
    }

    pub fn flush_session_checkpoint(&mut self) {
        let _ = self.store.session.flush();
    }

    pub fn clean_shutdown(&mut self, window: WindowState) {
        self.last_window = window.clone();
        self.save_all_sessions(window);
        if let Err(err) = self.store.session.mark_clean_shutdown() {
            error!(?err, "clear running.lock");
        }
        // Ephemeral containers never survive a restart. Do not unlink the active
        // temporary profile while its SQLite handles are still open; startup
        // pruning removes it before the next run touches it.
        let active_is_temporary = self
            .profiles
            .active()
            .map(|profile| profile.storage_mode == StorageMode::Temporary)
            .unwrap_or(false);
        if !active_is_temporary {
            if let Err(err) = self.profiles.cleanup_temporary() {
                warn!(?err, "cleanup temporary containers");
            }
        }
    }

    pub fn accept_restore(&mut self, engine: &mut PageBackend) {
        let Some(session) = self.pending_session.take() else {
            self.show_restore_prompt = false;
            return;
        };
        self.show_restore_prompt = false;
        match browser_from_session(&session, &Url::parse("https://example.com").unwrap()) {
            Ok(browser) => {
                self.browser = browser;
                self.tag_active_tabs();
                self.sync_engine_views(engine);
                self.sync_address_from_active();
            }
            Err(err) => warn!(?err, "restore session"),
        }
    }

    pub fn decline_restore(&mut self) {
        self.pending_session = None;
        self.show_restore_prompt = false;
    }

    pub fn refresh_detected_browsers(&mut self) {
        self.detected_browsers = discover_browsers();
        self.browsers_discovered = true;
    }

    /// Discover installed browsers once (or after an explicit refresh).
    pub fn ensure_detected_browsers(&mut self) {
        if !self.browsers_discovered {
            self.refresh_detected_browsers();
        }
    }

    pub fn invalidate_library_caches(&mut self) {
        self.history_cache = None;
        self.bookmarks_cache = None;
        self.downloads_cache = None;
    }

    pub fn ensure_history_cache(&mut self) {
        if self.history_cache.is_none() {
            self.history_cache = self.store.history.list_recent(100).ok();
        }
    }

    pub fn ensure_bookmarks_cache(&mut self) {
        if self.bookmarks_cache.is_none() {
            self.bookmarks_cache = self.store.bookmarks.list_all().ok();
        }
    }

    pub fn ensure_downloads_cache(&mut self) {
        if self.downloads_cache.is_none() {
            self.downloads_cache = self.store.downloads.list().ok();
        }
    }

    pub fn run_import_detected(&mut self, engine: &mut PageBackend, source_id: &str) {
        let Some(source) = self
            .detected_browsers
            .iter()
            .find(|b| b.id == source_id)
            .cloned()
        else {
            self.import_status = "Browser profile not found — try Refresh".into();
            return;
        };
        match import_from_detected(&source, &self.store.bookmarks, &self.store.credentials) {
            Ok((summary, tabs)) => self.apply_import_result(engine, summary, tabs),
            Err(err) => {
                self.import_status = err.to_string();
                self.push_status(err.to_string());
            }
        }
    }

    pub fn run_import(&mut self, engine: &mut PageBackend) {
        let path = std::path::PathBuf::from(self.import_path_buf.trim());
        if path.as_os_str().is_empty() {
            self.import_status = "Choose a file or folder first".into();
            return;
        }
        match import_path(&path, &self.store.bookmarks, &self.store.credentials) {
            Ok((summary, tabs)) => self.apply_import_result(engine, summary, tabs),
            Err(err) => {
                self.import_status = err.to_string();
                self.push_status(err.to_string());
            }
        }
    }

    fn apply_import_result(
        &mut self,
        engine: &mut PageBackend,
        summary: browser_profile::ImportSummary,
        tabs: Vec<browser_profile::ImportedTab>,
    ) {
        for tab in &tabs {
            let id = self.browser.new_tab(Some(tab.url.clone()));
            self.tag_tab_with_active_profile(id);
            let _ = self.browser.update_tab_title(id, tab.title.clone());
            if let Err(err) = engine.create_view(EngineViewId(id), Some(tab.url.clone())) {
                error!(?err, "engine errors");
            }
        }
        if !tabs.is_empty() {
            let id = self.browser.active_tab;
            let _ = engine.focus_view(EngineViewId(id));
            self.sync_address_from_active();
        }
        let mut msg = summary.describe();
        for note in &summary.notes {
            msg.push_str("\n");
            msg.push_str(note);
        }
        self.import_status = msg.clone();
        self.push_status(summary.describe());
    }

    pub fn sync_address_from_active(&mut self) {
        self.address =
            address_text_for_url(self.browser.active().ok().and_then(|t| t.url.as_ref()));
        self.address_dirty = false;
    }

    /// Show a toast that auto-dismisses after a few seconds.
    pub fn push_status(&mut self, message: impl Into<String>) {
        self.status = message.into();
        self.status_expires_at =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
    }

    pub fn dismiss_status(&mut self) {
        self.status.clear();
        self.status_expires_at = None;
    }

    /// Hide expired toasts; returns true if a repaint should be scheduled.
    pub fn tick_status(&mut self) -> bool {
        if self.status.is_empty() {
            return false;
        }
        if let Some(until) = self.status_expires_at {
            if std::time::Instant::now() >= until {
                self.dismiss_status();
                return true;
            }
            return true; // still visible — keep ticking
        }
        // Legacy assignment without expiry — start the timer now.
        self.status_expires_at =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
        true
    }
}

/// A container that is configured for VPN (network mode VPN or auto-connect)
/// means "all traffic through the tunnel" until the user saves an explicit
/// policy. A missing `policy.json` loads the library default (Selective, no
/// rules), which would route unmatched traffic Direct even though the tunnel is
/// connected. Existing user policies are never overwritten here.
fn ensure_full_vpn_policy(vpn: &mut VpnUi, force: bool) {
    if force && vpn.policy.settings.mode != PolicyMode::Full {
        vpn.set_mode(PolicyMode::Full);
    }
}

fn wants_container_vpn(mode: NetworkMode, auto_connect: bool) -> bool {
    mode == NetworkMode::Vpn || auto_connect
}

/// Persist a Full policy for a VPN-enabled container that has never had one.
/// An explicitly saved policy (including Selective split tunneling) is kept.
fn seed_full_vpn_policy(store: &ProfileVpnStore, wants_vpn: bool) -> Result<(), String> {
    if !wants_vpn || store.has_policy() {
        return Ok(());
    }
    let mut policy = store.load_policy();
    policy.settings.mode = PolicyMode::Full;
    store.save_policy(&policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_profile_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rb-container-policy-{}-{name}",
            std::process::id()
        ))
    }

    #[test]
    fn new_tab_pages_have_an_empty_address_field() {
        for raw in ["about:newtab", "about:home", "about:blank"] {
            let url = Url::parse(raw).unwrap();
            assert_eq!(address_text_for_url(Some(&url)), "", "{raw}");
        }
        assert_eq!(address_text_for_url(None), "");
        let url = Url::parse("https://example.com/").unwrap();
        assert_eq!(address_text_for_url(Some(&url)), "https://example.com/");
    }

    #[test]
    fn vpn_network_mode_forces_full_policy_and_persists_it() {
        let dir = temp_profile_dir("vpn");
        let _ = std::fs::remove_dir_all(&dir);
        let mut vpn = VpnUi::open(None, &dir, "container".into());
        assert_eq!(vpn.policy.settings.mode, PolicyMode::Selective);

        let force = wants_container_vpn(NetworkMode::Vpn, vpn.settings.auto_connect)
            && !vpn.has_saved_policy();
        ensure_full_vpn_policy(&mut vpn, force);
        assert_eq!(vpn.policy.settings.mode, PolicyMode::Full);
        let loaded = ProfileVpnStore::open(dir.join("vpn"))
            .unwrap()
            .load_policy();
        assert_eq!(loaded.settings.mode, PolicyMode::Full);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_network_mode_leaves_container_policy_alone() {
        let dir = temp_profile_dir("direct");
        let _ = std::fs::remove_dir_all(&dir);
        let mut vpn = VpnUi::open(None, &dir, "container".into());
        let force = wants_container_vpn(NetworkMode::Direct, vpn.settings.auto_connect)
            && !vpn.has_saved_policy();
        ensure_full_vpn_policy(&mut vpn, force);
        assert_eq!(vpn.policy.settings.mode, PolicyMode::Selective);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_vpn_container_gets_full_policy_file() {
        let dir = temp_profile_dir("seed");
        let _ = std::fs::remove_dir_all(&dir);
        let store = ProfileVpnStore::open(dir.join("vpn")).unwrap();
        assert!(!store.has_policy());
        seed_full_vpn_policy(&store, true).unwrap();
        assert!(store.has_policy());
        assert_eq!(store.load_policy().settings.mode, PolicyMode::Full);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_selective_policy_is_not_overwritten() {
        let dir = temp_profile_dir("selective");
        let _ = std::fs::remove_dir_all(&dir);
        let store = ProfileVpnStore::open(dir.join("vpn")).unwrap();
        let mut policy = browser_vpn::default_policy();
        policy.settings.mode = PolicyMode::Selective;
        store.save_policy(&policy).unwrap();

        let mut vpn = VpnUi::open(None, &dir, "container".into());
        assert!(vpn.has_saved_policy());
        let force = wants_container_vpn(NetworkMode::Vpn, true) && !vpn.has_saved_policy();
        ensure_full_vpn_policy(&mut vpn, force);
        assert_eq!(vpn.policy.settings.mode, PolicyMode::Selective);
        assert_eq!(store.load_policy().settings.mode, PolicyMode::Selective);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn browser_from_session(
    session: &SessionState,
    fallback: &Url,
) -> browser_core::BrowserResult<Browser> {
    let mut tabs = Vec::new();
    for t in &session.tabs {
        let mut tab = match &t.url {
            Some(u) => browser_core::Tab::with_url(u.clone()),
            None => browser_core::Tab::new(None),
        };
        tab.id = t.id;
        tab.title = t.title.clone();
        tab.profile_id = t.profile_id.clone();
        let _ = tab.transition(browser_core::TabState::Ready);
        tabs.push(tab);
    }
    if tabs.is_empty() {
        tabs.push(browser_core::Tab::with_url(fallback.clone()));
    }
    let active = if tabs.iter().any(|t| t.id == session.active_tab) {
        session.active_tab
    } else {
        tabs[0].id
    };
    Browser::from_tabs(tabs, active)
}
