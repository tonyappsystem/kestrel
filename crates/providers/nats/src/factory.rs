//! [`ProviderFactory`] for NATS connections.

use std::sync::Arc;

use anvil_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, ProviderFactory, SecretStore,
    ServiceKind,
};
use async_trait::async_trait;

use crate::provider::NatsProvider;
use crate::target::NatsTarget;

/// Creates lazy [`NatsProvider`] instances for [`ServiceKind::Nats`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct NatsProviderFactory;

impl NatsProviderFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for NatsProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Nats
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Nats
            && matches!(
                profile.auth,
                AuthMethod::Credentials { .. } | AuthMethod::ApiToken { .. } | AuthMethod::None
            )
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        // Resolve credentials from the secret store now, but perform no network I/O until the
        // first operation on the provider.
        let target = NatsTarget::from_profile(profile, secrets.as_ref())?;
        Ok(Arc::new(NatsProvider::new(
            profile.id,
            profile.read_only,
            target,
        )))
    }
}
