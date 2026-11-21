//! Network routing decisions for navigations.
//!
//! Every navigation must pass through [`NetworkRouter`]. VPN without a tunnel
//! backend returns [`Route::Unavailable`] — never a silent Direct fallback.

use url::Url;
use super::vpn::VpnProfileId;

/// How traffic for a URL should be routed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkRoute {
    Direct,
    Proxy,
    Vpn,
}

/// Concrete route decision including configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Direct,
    Proxy(ProxyConfig),
    /// Real VPN profile selected — only valid when a tunnel backend exists.
    Vpn(VpnProfileId),
    /// Policy asked for VPN/proxy that cannot be satisfied. Must not fall back silently.
    Unavailable { reason: String },
    Block { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub http_proxy_uri: String,
    pub https_proxy_uri: String,
    pub no_proxy: String,
}

impl ProxyConfig {
    pub fn from_uri(uri: impl Into<String>) -> Self {
        let uri = uri.into();
        Self {
            http_proxy_uri: uri.clone(),
            https_proxy_uri: uri,
            no_proxy: String::new(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.http_proxy_uri.trim().is_empty() || !self.https_proxy_uri.trim().is_empty()
    }
}

/// Context for a single navigation / network decision.
#[derive(Debug, Clone)]
pub struct RequestContext {
    pub url: Url,
    pub tab_id: Option<String>,
    pub profile_id: Option<String>,
}

/// Legacy trait kept for compatibility; prefer [`NetworkRouter`].
pub trait NetworkPolicy: Send + Sync {
    fn route(&self, url: &Url) -> NetworkRoute;
}

/// MVP policy: everything is direct. Certificate validation stays with the engine.
#[derive(Debug, Default, Clone, Copy)]
pub struct DirectNetworkPolicy;

impl NetworkPolicy for DirectNetworkPolicy {
    fn route(&self, _url: &Url) -> NetworkRoute {
        NetworkRoute::Direct
    }
}

/// Decides how a request leaves the host.
pub trait NetworkRouter: Send + Sync {
    fn route(&self, request: &RequestContext) -> Route;
}

/// Profile/settings-driven router.
#[derive(Debug, Clone)]
pub struct SettingsNetworkRouter {
    pub preferred: NetworkRoute,
    pub proxy: Option<ProxyConfig>,
    /// When true, selecting Vpn yields Unavailable instead of pretending to connect.
    pub vpn_available: bool,
    pub vpn_profile: Option<VpnProfileId>,
}

impl Default for SettingsNetworkRouter {
    fn default() -> Self {
        Self {
            preferred: NetworkRoute::Direct,
            proxy: None,
            vpn_available: false,
            vpn_profile: None,
        }
    }
}

impl NetworkRouter for SettingsNetworkRouter {
    fn route(&self, _request: &RequestContext) -> Route {
        match self.preferred {
            NetworkRoute::Direct => Route::Direct,
            NetworkRoute::Proxy => match &self.proxy {
                Some(cfg) if cfg.is_configured() => Route::Proxy(cfg.clone()),
                _ => Route::Unavailable {
                    reason: "Proxy selected but no proxy URI configured".into(),
                },
            },
            NetworkRoute::Vpn => {
                if self.vpn_available {
                    if let Some(id) = &self.vpn_profile {
                        return Route::Vpn(id.clone());
                    }
                }
                Route::Unavailable {
                    reason: "VPN selected but no tunnel backend is available".into(),
                }
            }
        }
    }
}

impl NetworkRouter for DirectNetworkPolicy {
    fn route(&self, _request: &RequestContext) -> Route {
        Route::Direct
    }
}

/// Loopback port that is expected to refuse connections. It is passed to a
/// Content Process when the session requires a VPN but no tunnel is available,
/// so traffic can never fall back to a real Direct connection.
pub const FAIL_CLOSED_PROXY_URI: &str = "http://127.0.0.1:9";

/// Everything the network layer needs to decide one container session's route.
///
/// This is assembled by the UI from the session's own settings and its own
/// `VpnUi`; it deliberately carries no global state so two sessions can never
/// borrow each other's route.
#[derive(Debug, Clone)]
pub struct SessionRoutePolicy {
    pub mode: NetworkRoute,
    pub proxy_uri: Option<String>,
    /// The user asked this session to use the tunnel.
    pub vpn_intent: bool,
    /// The session policy requires a tunnel even if connect was not attempted
    /// (e.g. container network mode is VPN or fail-closed auto-connect).
    pub vpn_required: bool,
    pub vpn_tun: bool,
    pub vpn_connected: bool,
    /// Loopback proxy endpoint of the connected VPN, if it is proxy-mode.
    pub vpn_proxy: Option<String>,
}

/// Proxy the session's Content Process must be launched with.
///
/// `None` means "direct / OS tunnel". Any required-but-unavailable route
/// returns [`FAIL_CLOSED_PROXY_URI`] instead of `None`.
pub fn session_proxy(policy: &SessionRoutePolicy) -> Option<String> {
    if policy.vpn_intent || policy.vpn_required {
        if policy.vpn_connected {
            if policy.vpn_tun {
                // The tunnel routes at OS level; the engine must stay direct.
                return None;
            }
            return Some(
                policy
                    .vpn_proxy
                    .clone()
                    .filter(|p| !p.trim().is_empty())
                    .unwrap_or_else(|| FAIL_CLOSED_PROXY_URI.to_string()),
            );
        }
        // Tunnel is down. Never silently use Direct: keep the last proxy if one
        // exists, otherwise point the engine at a dead loopback port.
        return Some(
            policy
                .vpn_proxy
                .clone()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| FAIL_CLOSED_PROXY_URI.to_string()),
        );
    }

    match policy.mode {
        NetworkRoute::Direct => None,
        NetworkRoute::Proxy => Some(
            policy
                .proxy_uri
                .clone()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| FAIL_CLOSED_PROXY_URI.to_string()),
        ),
        NetworkRoute::Vpn => Some(FAIL_CLOSED_PROXY_URI.to_string()),
    }
}

/// Route decision for one session. Mirrors [`session_proxy`] exactly.
pub fn session_route(policy: &SessionRoutePolicy) -> Route {
    if policy.vpn_intent || policy.vpn_required {
        if policy.vpn_connected {
            if policy.vpn_tun {
                return Route::Direct;
            }
            if let Some(uri) = policy.vpn_proxy.clone().filter(|p| !p.trim().is_empty()) {
                return Route::Proxy(ProxyConfig::from_uri(uri));
            }
        }
        return Route::Unavailable {
            reason: if policy.vpn_required {
                "This session requires VPN, but the tunnel is not available — traffic is blocked"
                    .into()
            } else {
                "VPN tunnel is not available — traffic is blocked".into()
            },
        };
    }

    match policy.mode {
        NetworkRoute::Direct => Route::Direct,
        NetworkRoute::Proxy => match policy.proxy_uri.clone().filter(|p| !p.trim().is_empty()) {
            Some(uri) => Route::Proxy(ProxyConfig::from_uri(uri)),
            None => Route::Unavailable {
                reason: "Proxy selected but no proxy URI configured".into(),
            },
        },
        NetworkRoute::Vpn => Route::Unavailable {
            reason: "VPN selected but no tunnel backend is available".into(),
        },
    }
}

/// Router adapter bound to one container session's policy.
#[derive(Debug, Clone)]
pub struct SessionNetworkRouter {
    pub policy: SessionRoutePolicy,
}

impl NetworkRouter for SessionNetworkRouter {
    fn route(&self, _request: &RequestContext) -> Route {
        session_route(&self.policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_policy_always_direct() {
        let policy = DirectNetworkPolicy;
        let url = Url::parse("https://example.com").unwrap();
        assert_eq!(NetworkPolicy::route(&policy, &url), NetworkRoute::Direct);
        let route = NetworkRouter::route(
            &policy,
            &RequestContext {
                url,
                tab_id: None,
                profile_id: None,
            },
        );
        assert_eq!(route, Route::Direct);
    }

    #[test]
    fn vpn_without_backend_is_unavailable() {
        let router = SettingsNetworkRouter {
            preferred: NetworkRoute::Vpn,
            vpn_available: false,
            ..Default::default()
        };
        let route = router.route(&RequestContext {
            url: Url::parse("https://example.com").unwrap(),
            tab_id: None,
            profile_id: None,
        });
        assert!(matches!(route, Route::Unavailable { .. }));
    }

    #[test]
    fn proxy_requires_uri() {
        let router = SettingsNetworkRouter {
            preferred: NetworkRoute::Proxy,
            proxy: None,
            ..Default::default()
        };
        assert!(matches!(
            router.route(&RequestContext {
                url: Url::parse("https://example.com").unwrap(),
                tab_id: None,
                profile_id: None,
            }),
            Route::Unavailable { .. }
        ));
    }

    fn policy(mode: NetworkRoute) -> SessionRoutePolicy {
        SessionRoutePolicy {
            mode,
            proxy_uri: None,
            vpn_intent: false,
            vpn_required: false,
            vpn_tun: false,
            vpn_connected: false,
            vpn_proxy: None,
        }
    }

    #[test]
    fn required_vpn_down_fails_closed() {
        let p = SessionRoutePolicy {
            mode: NetworkRoute::Vpn,
            vpn_required: true,
            ..policy(NetworkRoute::Vpn)
        };
        assert_eq!(session_proxy(&p).as_deref(), Some(FAIL_CLOSED_PROXY_URI));
        assert!(matches!(session_route(&p), Route::Unavailable { .. }));
    }

    #[test]
    fn required_vpn_proxy_connected_uses_its_proxy() {
        let p = SessionRoutePolicy {
            mode: NetworkRoute::Vpn,
            vpn_intent: true,
            vpn_required: true,
            vpn_connected: true,
            vpn_proxy: Some("http://127.0.0.1:18080".into()),
            ..policy(NetworkRoute::Vpn)
        };
        assert_eq!(
            session_proxy(&p).as_deref(),
            Some("http://127.0.0.1:18080")
        );
        assert_eq!(
            session_route(&p),
            Route::Proxy(ProxyConfig::from_uri("http://127.0.0.1:18080"))
        );
    }

    #[test]
    fn required_tun_connected_is_direct_at_engine_level() {
        let p = SessionRoutePolicy {
            mode: NetworkRoute::Vpn,
            vpn_intent: true,
            vpn_required: true,
            vpn_tun: true,
            vpn_connected: true,
            ..policy(NetworkRoute::Vpn)
        };
        assert_eq!(session_proxy(&p), None);
        assert_eq!(session_route(&p), Route::Direct);
    }

    #[test]
    fn required_tun_down_still_fails_closed() {
        let p = SessionRoutePolicy {
            mode: NetworkRoute::Vpn,
            vpn_required: true,
            vpn_tun: true,
            ..policy(NetworkRoute::Vpn)
        };
        assert_eq!(session_proxy(&p).as_deref(), Some(FAIL_CLOSED_PROXY_URI));
        assert!(matches!(session_route(&p), Route::Unavailable { .. }));
    }

    #[test]
    fn direct_and_proxy_modes() {
        let mut p = policy(NetworkRoute::Direct);
        assert_eq!(session_proxy(&p), None);
        assert_eq!(session_route(&p), Route::Direct);

        p.mode = NetworkRoute::Proxy;
        p.proxy_uri = Some("http://127.0.0.1:8080".into());
        assert_eq!(session_proxy(&p).as_deref(), Some("http://127.0.0.1:8080"));
        assert!(matches!(session_route(&p), Route::Proxy(_)));

        p.proxy_uri = None;
        assert_eq!(session_proxy(&p).as_deref(), Some(FAIL_CLOSED_PROXY_URI));
        assert!(matches!(session_route(&p), Route::Unavailable { .. }));
    }
}
