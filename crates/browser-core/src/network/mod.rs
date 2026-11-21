//! Network routing decisions for navigations.
//!
//! Every navigation passes through [`NetworkRouter`]. A VPN route is only
//! valid when a tunnel backend exists — never a silent Direct fallback.

mod network;
mod vpn;

pub use network::{
    session_proxy, session_route, DirectNetworkPolicy, NetworkPolicy, NetworkRoute, NetworkRouter,
    ProxyConfig, RequestContext, Route, SessionNetworkRouter, SessionRoutePolicy,
    SettingsNetworkRouter, FAIL_CLOSED_PROXY_URI,
};
pub use vpn::{
    VpnBackend, VpnConnectionInfo, VpnError, VpnManager, VpnProfile, VpnProfileId, VpnProtocol,
    VpnState,
};
