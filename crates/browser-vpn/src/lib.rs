//! Per-session VPN integration for Rust Browser.
//!
//! Uses SSC's independent instance manager: every browser session can run its
//! own Local Proxy sing-box instance with its own key and policy. No TUN and no
//! root privileges are required for this mode.
//!
//! - [`KeyStore`] — browser-owned share-URI keys (metadata in JSON, secrets in
//!   the OS keychain).
//! - [`BrowserVpnService`] — create/start/stop per-session SSC instances.
//! - [`run_tunnel_worker`] — hidden `__tunnel-worker` entry for the browser
//!   binary, required by SSC's detached process backend.

pub mod keys;
mod profile;
mod service;
mod tun_lock;
mod worker;

pub use keys::{KeyStore, VpnKey};
pub use profile::{ProfileVpnStore, VpnSessionSettings};
pub use service::{
    default_root, instance_id_for, BrowserVpnService, VpnMode, VpnSessionStatus,
};
pub use ssc::policy::{
    Action, MatchKind, PolicyMode, PolicyRule, PolicySnapshot, RuleGroup, Settings,
};
pub use worker::run_tunnel_worker;

/// Build a policy snapshot with a given mode and no rules.
pub fn policy_with_mode(mode: PolicyMode) -> PolicySnapshot {
    PolicySnapshot {
        settings: Settings {
            mode,
            ..Settings::default()
        },
        ..PolicySnapshot::default()
    }
}

/// Human-readable default policy for a new session.
pub fn default_policy() -> PolicySnapshot {
    policy_with_mode(PolicyMode::Selective)
}
