use std::sync::Arc;

use super::error::{FbResult, FirebirdError};
use super::loader::{FbClientBundle, LoadedFbClient};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportMode {
    /// Pure Rust wire protocol (no fbclient). Good for FB3+; limited for old auth/plugins.
    PureRust,
    /// Dynamic fbclient.dll/libfbclient.so (supports legacy FB2.5 servers and server plugins).
    DynamicFbClient,
}

#[derive(Debug, Clone)]
pub struct FbConnectionConfig {
    pub host: String,
    pub port: u16,
    pub database: String, // path or alias on server
    pub username: String,
    pub password: String,
    pub role: Option<String>,
    pub charset: String,
    pub mode: TransportMode,
    pub client_bundle: Option<FbClientBundle>,
}

impl FbConnectionConfig {
    pub fn validate(&self) -> FbResult<()> {
        if self.host.trim().is_empty() {
            return Err(FirebirdError::new(
                super::error::FirebirdErrorKind::Connection,
                "host is empty",
            ));
        }
        if self.database.trim().is_empty() {
            return Err(FirebirdError::new(
                super::error::FirebirdErrorKind::Connection,
                "database is empty",
            ));
        }
        if self.username.trim().is_empty() {
            return Err(FirebirdError::new(
                super::error::FirebirdErrorKind::Auth,
                "username is empty",
            ));
        }
        if matches!(self.mode, TransportMode::DynamicFbClient) && self.client_bundle.is_none() {
            return Err(FirebirdError::unsupported(
                "dynamic fbclient mode requires client_bundle",
            ));
        }
        Ok(())
    }
}

/// Loaded client selected for a connection.
pub enum FbClientHandle {
    PureRust,
    Dynamic(Arc<LoadedFbClient>),
}

pub struct FbConnection {
    pub config: FbConnectionConfig,
    pub client: FbClientHandle,
    // Real query execution in this codebase currently uses rsfbclient SimpleConnection.
    // Keep this as the FFI-ready seam: attach/detach state can be added here.
    attached: bool,
}

impl FbConnection {
    pub fn new(config: FbConnectionConfig, client: FbClientHandle) -> FbResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            client,
            attached: false,
        })
    }

    pub fn mark_attached(&mut self) {
        self.attached = true;
    }
    pub fn mark_detached(&mut self) {
        self.attached = false;
    }
    pub fn attached(&self) -> bool {
        self.attached
    }
}
