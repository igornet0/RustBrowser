//! Network identity for outbound HTTP requests.
//!
//! Servo's default User-Agent includes a `Servo/…` token. Many sites (Google in
//! particular) treat that as unusual traffic and send `/sorry` / reCAPTCHA pages.
//! We present as a mainstream desktop Firefox build so Accept / UA negotiation
//! matches what sites expect from a real browser.

use browser_core::FAIL_CLOSED_PROXY_URI;
use servo::{Preferences, UserAgentPlatform};

/// Firefox ESR-aligned major version — keep in sync with Servo's Gecko claim.
const FIREFOX_MAJOR: &str = "140";

/// Build Servo preferences used for every navigation / fetch.
///
/// Servo's compiled-in defaults target the engine's test suite, not real websites:
/// CSS Grid, `@font-face`, IndexedDB, Container Queries and variable fonts are all
/// disabled out of the box. Browsing a modern site with those off produces broken
/// layouts, so the web-platform features that are usable in Servo 0.5 are enabled
/// here. Anything still marked experimental in Servo (Service Workers, WebGPU,
/// WebRTC) stays off — it is the usual source of wedged pages.
pub fn build_preferences(locale_override: Option<&str>) -> Preferences {
    build_preferences_with_proxy(locale_override, None)
}

/// Build Servo preferences, optionally routing HTTP(S) through a local proxy.
///
/// Servo reads proxy prefs while constructing its network client, so this must
/// be decided before `ServoBuilder::build()`. Changing it later requires a new
/// content process.
pub fn build_preferences_with_proxy(
    locale_override: Option<&str>,
    proxy_url: Option<&str>,
) -> Preferences {
    let mut preferences = Preferences::default();
    preferences.user_agent = desktop_user_agent();
    if let Some(locale) = locale_override.map(str::trim).filter(|s| !s.is_empty()) {
        preferences.intl_locale_override = locale.to_string();
    }

    // ── CSS ────────────────────────────────────────────────────────────────
    // Without Grid a large fraction of 2020s sites collapses into a single column.
    preferences.layout_grid_enabled = true;
    preferences.layout_container_queries_enabled = true;
    preferences.layout_columns_enabled = true;
    preferences.layout_variable_fonts_enabled = true;

    // ── Web fonts ──────────────────────────────────────────────────────────
    // `@font-face` is off by default, so sites silently fall back to system fonts.
    preferences.dom_fontface_enabled = true;

    // ── Web platform APIs commonly required by sites ───────────────────────
    preferences.dom_indexeddb_enabled = true;
    preferences.dom_adoptedstylesheet_enabled = true;
    preferences.dom_intersection_observer_enabled = true;
    preferences.dom_async_clipboard_enabled = true;
    preferences.dom_web_animations_enabled = true;
    preferences.dom_offscreen_canvas_enabled = true;
    preferences.dom_webgl2_enabled = true;
    preferences.dom_entries_api_enabled = true;

    // ── Navigation / network ──────────────────────────────────────────────
    // 5 MiB default caps out on large documents and downloads.
    preferences.network_max_content_length = 128 * 1024 * 1024;
    // Keep a usable Back history (Servo defaults to 20 entries).
    preferences.session_history_max_length = 100;

    if let Some(proxy) = proxy_url.map(str::trim).filter(|p| !p.is_empty()) {
        preferences.network_http_proxy_uri = proxy.to_string();
        preferences.network_https_proxy_uri = proxy.to_string();
        if proxy == FAIL_CLOSED_PROXY_URI {
            // This session is blocked. Do not exclude localhost/loopback from
            // the (dead) proxy, or local targets would escape in Direct mode.
            preferences.network_http_no_proxy.clear();
        } else if preferences.network_http_no_proxy.trim().is_empty() {
            preferences.network_http_no_proxy = "localhost,127.0.0.1,::1".into();
        }
    }

    preferences
}

/// Platform-appropriate Firefox desktop User-Agent (no Servo token).
pub fn desktop_user_agent() -> String {
    match UserAgentPlatform::default() {
        UserAgentPlatform::Desktop if cfg!(all(target_os = "windows", target_arch = "x86_64")) => {
            format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:{FIREFOX_MAJOR}.0) Gecko/20100101 Firefox/{FIREFOX_MAJOR}.0"
            )
        }
        UserAgentPlatform::Desktop if cfg!(target_os = "macos") => {
            format!(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:{FIREFOX_MAJOR}.0) Gecko/20100101 Firefox/{FIREFOX_MAJOR}.0"
            )
        }
        UserAgentPlatform::Desktop => {
            format!(
                "Mozilla/5.0 (X11; Linux x86_64; rv:{FIREFOX_MAJOR}.0) Gecko/20100101 Firefox/{FIREFOX_MAJOR}.0"
            )
        }
        UserAgentPlatform::Android => {
            format!(
                "Mozilla/5.0 (Android 14; Mobile; rv:{FIREFOX_MAJOR}.0) Gecko/{FIREFOX_MAJOR}.0 Firefox/{FIREFOX_MAJOR}.0"
            )
        }
        UserAgentPlatform::Ios => {
            format!(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) FxiOS/{FIREFOX_MAJOR}.0 Mobile/15E148"
            )
        }
        UserAgentPlatform::OpenHarmony => {
            format!(
                "Mozilla/5.0 (X11; Linux x86_64; rv:{FIREFOX_MAJOR}.0) Gecko/20100101 Firefox/{FIREFOX_MAJOR}.0"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_preferences_apply_to_http_and_https() {
        let prefs = build_preferences_with_proxy(None, Some("http://127.0.0.1:19001"));
        assert_eq!(prefs.network_http_proxy_uri, "http://127.0.0.1:19001");
        assert_eq!(prefs.network_https_proxy_uri, "http://127.0.0.1:19001");
        assert!(prefs.network_http_no_proxy.contains("127.0.0.1"));
    }

    #[test]
    fn empty_proxy_keeps_direct() {
        let prefs = build_preferences_with_proxy(None, Some("   "));
        assert!(prefs.network_http_proxy_uri.is_empty());
        assert!(prefs.network_https_proxy_uri.is_empty());
    }

    #[test]
    fn fail_closed_proxy_does_not_exempt_loopback() {
        let prefs = build_preferences_with_proxy(None, Some(FAIL_CLOSED_PROXY_URI));
        assert_eq!(prefs.network_http_proxy_uri, FAIL_CLOSED_PROXY_URI);
        assert_eq!(prefs.network_https_proxy_uri, FAIL_CLOSED_PROXY_URI);
        assert!(prefs.network_http_no_proxy.is_empty());
    }
}
