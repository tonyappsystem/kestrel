//! In-memory MQTT demo broker with configurable topics.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use anvil_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, Environment,
    ExchangeInfo, PeekedMessage, ProviderFactory, PublishOutcome, PublishRequest, QueueInfo,
    QueueProvider, SecretKey, SecretStore, ServiceKind, ensure_writable,
};
use async_trait::async_trait;
use uuid::Uuid;

fn message(topic: &str, payload: &str, qos: &str) -> PeekedMessage {
    PeekedMessage {
        payload: payload.to_string(),
        payload_encoding: "string".to_string(),
        exchange: String::new(),
        routing_key: topic.to_string(),
        redelivered: false,
        properties: vec![
            ("qos".to_string(), qos.to_string()),
            ("retain".to_string(), "false".to_string()),
        ],
    }
}

struct DemoMqttState {
    topics: BTreeMap<String, Vec<PeekedMessage>>,
    observed: BTreeSet<String>,
}

/// In-memory MQTT broker used by the demo mode.
pub struct DemoMqttProvider {
    id: Uuid,
    read_only: bool,
    configured_topics: Vec<String>,
    state: Mutex<DemoMqttState>,
}

impl DemoMqttProvider {
    fn new(id: Uuid, read_only: bool, configured_topics: Vec<String>) -> Self {
        let mut topics = BTreeMap::from([
            (
                "iot/telemetry".to_string(),
                vec![
                    message(
                        "iot/telemetry",
                        r#"{"device":"sensor-17","temp":21.4}"#,
                        "0",
                    ),
                    message(
                        "iot/telemetry",
                        r#"{"device":"sensor-42","temp":19.8}"#,
                        "0",
                    ),
                ],
            ),
            (
                "devices/status".to_string(),
                vec![message(
                    "devices/status",
                    r#"{"device":"gateway-3","online":true}"#,
                    "1",
                )],
            ),
            (
                "alerts/critical".to_string(),
                vec![message(
                    "alerts/critical",
                    r#"{"code":"OVERHEAT","device":"sensor-17"}"#,
                    "1",
                )],
            ),
        ]);
        for topic in &configured_topics {
            topics.entry(topic.clone()).or_insert_with(|| {
                vec![message(
                    topic,
                    r#"{"source":"demo","topic":"configured"}"#,
                    "0",
                )]
            });
        }
        Self {
            id,
            read_only,
            configured_topics,
            state: Mutex::new(DemoMqttState {
                topics,
                observed: BTreeSet::new(),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DemoMqttState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check_vhost(vhost: &str) -> CoreResult<()> {
        if vhost == "default" {
            Ok(())
        } else {
            Err(CoreError::Provider(format!(
                "MQTT does not expose virtual host `{vhost}`"
            )))
        }
    }
}

#[async_trait]
impl ConnectionProvider for DemoMqttProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Mqtt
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
impl QueueProvider for DemoMqttProvider {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        Ok(vec!["default".to_string()])
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        Self::check_vhost(vhost)?;
        let state = self.lock_state();
        let mut names: BTreeSet<String> = state.topics.keys().cloned().collect();
        names.extend(self.configured_topics.iter().cloned());
        names.extend(state.observed.iter().cloned());
        Ok(names
            .into_iter()
            .map(|topic| {
                let messages = state.topics.get(&topic).map_or(0, Vec::len) as u64;
                QueueInfo {
                    name: topic,
                    vhost: "default".to_string(),
                    state: if messages > 0 { "active" } else { "idle" }.to_string(),
                    durable: false,
                    messages_ready: messages,
                    messages_unacked: 0,
                    consumers: 0,
                    publish_rate: None,
                    deliver_rate: None,
                    queue_type: Some("topic".to_string()),
                }
            })
            .collect())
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
            .topics
            .get(queue)
            .ok_or_else(|| CoreError::Provider(format!("MQTT topic `{queue}` was not found")))?;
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
        let topic = request.routing_key.trim();
        let topic = if !topic.is_empty() {
            topic.to_string()
        } else if !exchange.trim().is_empty() && exchange.trim() != "default" {
            exchange.trim().to_string()
        } else if let Some(topic) = self.configured_topics.first() {
            topic.clone()
        } else {
            return Err(CoreError::Provider(
                "an MQTT topic is required to publish a message".to_string(),
            ));
        };
        let mut properties = request.headers;
        properties.push(("qos".to_string(), "0".to_string()));
        properties.push(("retain".to_string(), "false".to_string()));
        if let Some(content_type) = request.content_type {
            properties.push(("content_type".to_string(), content_type));
        }
        let message = PeekedMessage {
            payload: request.payload,
            payload_encoding: "string".to_string(),
            exchange: String::new(),
            routing_key: topic.clone(),
            redelivered: false,
            properties,
        };
        let mut state = self.lock_state();
        state.topics.entry(topic.clone()).or_default().push(message);
        state.observed.insert(topic);
        Ok(PublishOutcome { routed: true })
    }
}

/// Demo factory for the MQTT service.
#[derive(Debug, Default, Clone, Copy)]
pub struct DemoMqttFactory;

#[async_trait]
impl ProviderFactory for DemoMqttFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Mqtt
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let configured_topics = profile
            .database
            .as_deref()
            .map(|topics| {
                topics
                    .split(|character: char| character == ',' || character.is_whitespace())
                    .map(str::trim)
                    .filter(|topic| !topic.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Arc::new(DemoMqttProvider::new(
            profile.id,
            profile.read_only,
            configured_topics,
        )))
    }
}

/// The MQTT profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "mqtt-iot",
        ServiceKind::Mqtt,
        Environment::Dev,
        "mqtt.iot.internal",
        AuthMethod::Credentials {
            username: "anvil".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "anvil".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some("iot/telemetry, devices/status".to_string());
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::InMemorySecretStore;

    #[tokio::test]
    async fn seeded_topics_peek_and_publish() {
        let profile = profile();
        assert!(profile.validate().is_ok());
        let provider = DemoMqttFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        let queues = provider.clone().as_queue().expect("queue");
        let list = queues.list_queues("default").await.unwrap();
        assert!(list.iter().any(|queue| queue.name == "iot/telemetry"));
        assert!(list.iter().any(|queue| queue.name == "devices/status"));
        let messages = queues
            .peek_messages("default", "iot/telemetry", 5)
            .await
            .unwrap();
        assert_eq!(messages.len(), 2);
        let outcome = queues
            .publish_message(
                "default",
                "",
                PublishRequest {
                    routing_key: "devices/status".to_string(),
                    payload: r#"{"device":"gateway-3","online":false}"#.to_string(),
                    headers: Vec::new(),
                    content_type: Some("application/json".to_string()),
                },
            )
            .await
            .unwrap();
        assert!(outcome.routed);
    }
}
