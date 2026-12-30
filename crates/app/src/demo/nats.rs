//! In-memory NATS demo broker with JetStream-style subjects.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anvil_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, Environment,
    ExchangeInfo, PeekedMessage, ProviderFactory, PublishOutcome, PublishRequest, QueueInfo,
    QueueProvider, SecretKey, SecretStore, ServiceKind, ensure_writable,
};
use async_trait::async_trait;
use uuid::Uuid;

fn message(subject: &str, payload: &str) -> PeekedMessage {
    PeekedMessage {
        payload: payload.to_string(),
        payload_encoding: "string".to_string(),
        exchange: String::new(),
        routing_key: subject.to_string(),
        redelivered: false,
        properties: vec![("content_type".to_string(), "application/json".to_string())],
    }
}

fn seeded_messages() -> BTreeMap<String, Vec<PeekedMessage>> {
    BTreeMap::from([
        (
            "orders.created".to_string(),
            vec![
                message("orders.created", r#"{"order_id":1001,"status":"created"}"#),
                message("orders.created", r#"{"order_id":1002,"status":"created"}"#),
                message("orders.created", r#"{"order_id":1003,"status":"created"}"#),
            ],
        ),
        (
            "payments.settled".to_string(),
            vec![
                message(
                    "payments.settled",
                    r#"{"order_id":1001,"amount":1299.0,"currency":"USD"}"#,
                ),
                message(
                    "payments.settled",
                    r#"{"order_id":1003,"amount":240.75,"currency":"USD"}"#,
                ),
            ],
        ),
        (
            "notifications.email".to_string(),
            vec![message(
                "notifications.email",
                r#"{"template":"welcome","to":"ops@example.test"}"#,
            )],
        ),
    ])
}

struct DemoNatsState {
    subjects: BTreeMap<String, Vec<PeekedMessage>>,
}

/// In-memory NATS broker used by the demo mode.
pub struct DemoNatsProvider {
    id: Uuid,
    read_only: bool,
    configured_subject: Option<String>,
    state: Mutex<DemoNatsState>,
}

impl DemoNatsProvider {
    fn new(id: Uuid, read_only: bool, configured_subject: Option<String>) -> Self {
        let mut subjects = seeded_messages();
        if let Some(subject) = configured_subject.as_deref() {
            subjects.entry(subject.to_string()).or_insert_with(|| {
                vec![message(
                    subject,
                    r#"{"source":"demo","subject":"configured"}"#,
                )]
            });
        }
        Self {
            id,
            read_only,
            configured_subject,
            state: Mutex::new(DemoNatsState { subjects }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DemoNatsState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check_vhost(vhost: &str) -> CoreResult<()> {
        if vhost == "default" {
            Ok(())
        } else {
            Err(CoreError::Provider(format!(
                "NATS does not expose virtual host `{vhost}`"
            )))
        }
    }
}

#[async_trait]
impl ConnectionProvider for DemoNatsProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Nats
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
        Some(self)
    }
}

#[async_trait]
impl QueueProvider for DemoNatsProvider {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        Ok(vec!["default".to_string()])
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        Self::check_vhost(vhost)?;
        let state = self.lock_state();
        let mut queues: Vec<QueueInfo> = state
            .subjects
            .iter()
            .map(|(subject, messages)| QueueInfo {
                name: subject.clone(),
                vhost: "default".to_string(),
                state: "active".to_string(),
                durable: true,
                messages_ready: messages.len() as u64,
                messages_unacked: 0,
                consumers: 1,
                publish_rate: None,
                deliver_rate: None,
                queue_type: Some("stream".to_string()),
            })
            .collect();
        queues.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(queues)
    }

    async fn list_exchanges(&self, vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
        Self::check_vhost(vhost)?;
        Ok(Vec::new())
    }

    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>> {
        Self::check_vhost(vhost)?;
        let state = self.lock_state();
        let messages = state
            .subjects
            .get(queue)
            .ok_or_else(|| CoreError::Provider(format!("NATS subject `{queue}` was not found")))?;
        Ok(messages.iter().take(count).cloned().collect())
    }

    async fn publish_message(
        &self,
        vhost: &str,
        exchange: &str,
        request: PublishRequest,
    ) -> CoreResult<PublishOutcome> {
        ensure_writable(self.read_only)?;
        Self::check_vhost(vhost)?;
        let subject = request.routing_key.trim();
        let subject = if !subject.is_empty() {
            subject.to_string()
        } else if !exchange.trim().is_empty() && exchange.trim() != "default" {
            exchange.trim().to_string()
        } else if let Some(subject) = self.configured_subject.as_deref() {
            subject.to_string()
        } else {
            return Err(CoreError::Provider(
                "a NATS subject is required to publish a message".to_string(),
            ));
        };
        let mut properties = request.headers;
        if let Some(content_type) = request.content_type {
            properties.push(("content_type".to_string(), content_type));
        }
        let message = PeekedMessage {
            payload: request.payload,
            payload_encoding: "string".to_string(),
            exchange: String::new(),
            routing_key: subject.clone(),
            redelivered: false,
            properties,
        };
        self.lock_state()
            .subjects
            .entry(subject)
            .or_default()
            .push(message);
        Ok(PublishOutcome { routed: true })
    }
}

/// Demo factory for the NATS service.
#[derive(Debug, Default, Clone, Copy)]
pub struct DemoNatsFactory;

#[async_trait]
impl ProviderFactory for DemoNatsFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Nats
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoNatsProvider::new(
            profile.id,
            profile.read_only,
            profile.database.clone(),
        )))
    }
}

/// The NATS profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "nats-dev",
        ServiceKind::Nats,
        Environment::Dev,
        "nats.dev.internal",
        AuthMethod::Credentials {
            username: "anvil".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "anvil".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some("orders.created".to_string());
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::InMemorySecretStore;

    #[tokio::test]
    async fn seeded_subjects_peek_and_publish() {
        let profile = profile();
        assert!(profile.validate().is_ok());
        let provider = DemoNatsFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        let queues = provider.clone().as_queue().expect("queue");
        assert_eq!(queues.list_vhosts().await.unwrap(), vec!["default"]);
        let list = queues.list_queues("default").await.unwrap();
        assert!(list.iter().any(|queue| queue.name == "orders.created"));
        let messages = queues
            .peek_messages("default", "orders.created", 2)
            .await
            .unwrap();
        assert_eq!(messages.len(), 2);
        let outcome = queues
            .publish_message(
                "default",
                "",
                PublishRequest {
                    routing_key: "orders.created".to_string(),
                    payload: r#"{"order_id":1004}"#.to_string(),
                    headers: Vec::new(),
                    content_type: Some("application/json".to_string()),
                },
            )
            .await
            .unwrap();
        assert!(outcome.routed);
    }
}
