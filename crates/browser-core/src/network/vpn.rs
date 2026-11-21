//! Backend-agnostic VPN models.
//!
//! This module contains **no tunnel implementation**. Concrete backends
//! (sing-box/SSC, WireGuard, …) live outside `browser-core` and implement
//! [`VpnBackend`]. Keeping the models here lets the UI, router and IPC share a
//! single vocabulary without pulling a native VPN runtime into the core crate.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VpnProfileId(pub String);

impl VpnProfileId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for VpnProfileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VpnState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Disconnecting,
    Failed {
        reason: String,
    },
}

impl VpnState {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Connecting | Self::Connected | Self::Reconnecting
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VpnProtocol {
    /// VLESS / VMess / Trojan share links handled by the bundled sing-box runtime.
    #[default]
    SingBox,
    WireGuard,
    OpenVpn,
    Ikev2,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnProfile {
    pub id: VpnProfileId,
    pub name: String,
    pub protocol: VpnProtocol,
    /// Public endpoint (host:port). Secrets are never stored here.
    pub endpoint: String,
    pub enabled: bool,
}

impl VpnProfile {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        protocol: VpnProtocol,
        endpoint: impl Into<String>,
    ) -> Self {
        Self {
            id: VpnProfileId::new(id),
            name: name.into(),
            protocol,
            endpoint: endpoint.into(),
            enabled: true,
        }
    }
}

/// Non-secret description of an established connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnConnectionInfo {
    pub profile_id: VpnProfileId,
    pub profile_name: String,
    /// OS interface (`utun*`) when a TUN backend is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    /// Public server host (no credentials).
    pub server: String,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum VpnError {
    #[error("VPN backend error: {0}")]
    Backend(String),
    #[error("no active VPN connection")]
    NotConnected,
    #[error("VPN state lock poisoned")]
    StatePoisoned,
    #[error("VPN backend is not available")]
    Unavailable,
}

/// Implemented by concrete tunnel backends (SSC/sing-box, WireGuard, …).
pub trait VpnBackend: Send + Sync {
    fn connect(&self, profile: &VpnProfile) -> Result<VpnConnectionInfo, VpnError>;

    fn disconnect(&self) -> Result<(), VpnError>;

    fn state(&self) -> Result<VpnState, VpnError>;

    fn is_connected(&self) -> bool;
}

#[derive(Debug, Clone, Default)]
struct ManagerInner {
    state: VpnState,
    active: Option<VpnConnectionInfo>,
}

/// State machine shared by all VPN backends.
pub struct VpnManager<B: VpnBackend> {
    backend: B,
    inner: std::sync::Mutex<ManagerInner>,
}

impl<B: VpnBackend> VpnManager<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            inner: std::sync::Mutex::new(ManagerInner::default()),
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn connect(&self, profile: &VpnProfile) -> Result<VpnConnectionInfo, VpnError> {
        {
            let mut inner = self.inner.lock().map_err(|_| VpnError::StatePoisoned)?;
            inner.state = VpnState::Connecting;
        }

        match self.backend.connect(profile) {
            Ok(info) => {
                let mut inner = self.inner.lock().map_err(|_| VpnError::StatePoisoned)?;
                inner.state = VpnState::Connected;
                inner.active = Some(info.clone());
                Ok(info)
            }
            Err(err) => {
                let mut inner = self.inner.lock().map_err(|_| VpnError::StatePoisoned)?;
                inner.state = VpnState::Failed {
                    reason: err.to_string(),
                };
                inner.active = None;
                Err(err)
            }
        }
    }

    pub fn disconnect(&self) -> Result<(), VpnError> {
        {
            let mut inner = self.inner.lock().map_err(|_| VpnError::StatePoisoned)?;
            inner.state = VpnState::Disconnecting;
        }
        let result = self.backend.disconnect();
        let mut inner = self.inner.lock().map_err(|_| VpnError::StatePoisoned)?;
        inner.active = None;
        inner.state = match &result {
            Ok(()) => VpnState::Disconnected,
            Err(err) => VpnState::Failed {
                reason: err.to_string(),
            },
        };
        result
    }

    pub fn state(&self) -> VpnState {
        self.inner
            .lock()
            .map(|inner| inner.state.clone())
            .unwrap_or(VpnState::Failed {
                reason: "VPN state lock poisoned".into(),
            })
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state(), VpnState::Connected) || self.backend.is_connected()
    }

    pub fn active_connection(&self) -> Option<VpnConnectionInfo> {
        self.inner.lock().ok().and_then(|inner| inner.active.clone())
    }
}
