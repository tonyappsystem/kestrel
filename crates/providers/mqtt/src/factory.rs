//! [`ProviderFactory`] for MQTT connections.

use std::sync::Arc;

use anvil_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, ProviderFactory, SecretStore,
    ServiceKind,
};
use async_trait::async_trait;

use crate::config::MqttEndpoint;
use crate::provider::MqttProvider;

/// Creates [`MqttProvider`] instances for [`ServiceKind::Mqtt`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct MqttProviderFactory;

impl MqttProviderFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for MqttProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Mqtt
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Mqtt
            && matches!(
                profile.auth,
                AuthMethod::Credentials { .. } | AuthMethod::None | AuthMethod::ApiToken { .. }
            )
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        // `from_profile` only validates and copies metadata: no network or secret-store I/O.
        // The provider resolves the secret and opens the MQTT session on first use.
        let endpoint = MqttEndpoint::from_profile(profile)?;
        Ok(Arc::new(MqttProvider::new(
            profile.id,
            profile.read_only,
            endpoint,
            secrets,
        )))
    }
}
