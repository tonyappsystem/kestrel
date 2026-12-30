//! NATS [`QueueProvider`] implementation.
//!
//! NATS exposes a single namespace (`default`). Streams are discovered through the JetStream API
//! (`$JS.API.STREAM.LIST`), while the optional configured subject from `profile.database` is
//! always listed as a core NATS subject. Peeking uses a short-lived core subscription; publishing
//! uses `PUB` or `HMSG` depending on whether headers are present.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anvil_core::{
    ConnectionProvider, CoreError, CoreResult, ExchangeInfo, PeekedMessage, PublishOutcome,
    PublishRequest, QueueInfo, QueueProvider, ServiceKind, ensure_writable,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::protocol::{
    base64_encode, validate_headers, validate_publish_subject, validate_subscribe_subject,
};
use crate::session::{PeekMessage, Session};
use crate::target::NatsTarget;

/// The only virtual host / namespace NATS exposes.
pub const DEFAULT_VHOST: &str = "default";

/// JetStream API subject used to list streams.
pub const STREAM_LIST_SUBJECT: &str = "$JS.API.STREAM.LIST";

/// Upper bound on JetStream API request duration before treating JetStream as unavailable.
const JETSTREAM_TIMEOUT: Duration = Duration::from_secs(2);

/// Timeout waiting for a publish flush acknowledgement.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);

/// Collection window for one best-effort core NATS subscription peek.
const PEEK_WINDOW: Duration = Duration::from_millis(400);

/// Maximum number of messages collected by a single peek call.
const PEEK_LIMIT: usize = 100;

/// NATS queue and subject provider.
pub struct NatsProvider {
    id: Uuid,
    read_only: bool,
    target: NatsTarget,
    session: Mutex<Option<Session>>,
}

impl NatsProvider {
    /// Creates a lazy provider. No network I/O happens until the first operation.
    pub fn new(id: Uuid, read_only: bool, target: NatsTarget) -> Self {
        Self {
            id,
            read_only,
            target,
            session: Mutex::new(None),
        }
    }

    async fn ensure_open<'a>(&self, guard: &'a mut Option<Session>) -> CoreResult<&'a mut Session> {
        if guard.is_none() {
            *guard = Some(Session::open(&self.target).await?);
        }
        Ok(guard.as_mut().expect("session was just opened"))
    }

    async fn jetstream_streams(&self) -> CoreResult<Vec<QueueInfo>> {
        let mut guard = self.session.lock().await;
        let result = async {
            let session = self.ensure_open(&mut guard).await?;
            let response = session
                .request(STREAM_LIST_SUBJECT, b"{}", JETSTREAM_TIMEOUT)
                .await?;
            parse_stream_list(&response)
        }
        .await;
        if result.as_ref().err().is_some_and(resets_session) {
            *guard = None;
        }
        result
    }

    fn resolve_publish_subject(&self, exchange: &str, routing_key: &str) -> CoreResult<String> {
        let routing_key = routing_key.trim();
        if !routing_key.is_empty() {
            return Ok(routing_key.to_string());
        }
        let exchange = exchange.trim();
        if !exchange.is_empty() && !exchange.eq_ignore_ascii_case("default") {
            return Ok(exchange.to_string());
        }
        if let Some(subject) = self.target.default_subject.as_deref() {
            let subject = subject.trim();
            if !subject.is_empty() {
                return Ok(subject.to_string());
            }
        }
        Err(CoreError::InvalidProfile(
            "NATS publish requires a routing key (subject) or a configured subject".to_string(),
        ))
    }
}

impl fmt::Debug for NatsProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NatsProvider")
            .field("id", &self.id)
            .field("read_only", &self.read_only)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

fn resets_session(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::Connection(_) | CoreError::Io(_) | CoreError::Auth(_)
    )
}

fn validate_vhost(vhost: &str) -> CoreResult<()> {
    if vhost == DEFAULT_VHOST {
        Ok(())
    } else {
        Err(CoreError::InvalidProfile(format!(
            "unknown NATS namespace `{vhost}`; only `{DEFAULT_VHOST}` is available"
        )))
    }
}

fn parse_stream_list(value: &Value) -> CoreResult<Vec<QueueInfo>> {
    if let Some(error) = jetstream_error(value) {
        return Err(error);
    }
    let mut queues = Vec::new();
    let Some(streams) = value.get("streams").and_then(Value::as_array) else {
        return Ok(queues);
    };
    for stream in streams {
        let name = stream
            .pointer("/config/name")
            .and_then(Value::as_str)
            .or_else(|| stream.get("name").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            continue;
        }
        let state = stream.get("state");
        let messages_ready = state
            .and_then(|state| state.get("messages"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let consumers = state
            .and_then(|state| state.get("consumer_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        queues.push(QueueInfo {
            name: name.to_string(),
            vhost: DEFAULT_VHOST.to_string(),
            state: "stream".to_string(),
            durable: true,
            messages_ready,
            messages_unacked: 0,
            consumers,
            publish_rate: None,
            deliver_rate: None,
            queue_type: Some("stream".to_string()),
        });
    }
    Ok(queues)
}

fn jetstream_error(value: &Value) -> Option<CoreError> {
    let error = value.get("error")?;
    if error.is_null() {
        return None;
    }
    let code = error.get("code").and_then(Value::as_u64).unwrap_or(0);
    let description = error
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("JetStream request failed");
    if matches!(code, 401 | 403) {
        Some(CoreError::Auth(format!("NATS JetStream: {description}")))
    } else {
        Some(CoreError::Provider(format!(
            "NATS JetStream error ({code}): {description}"
        )))
    }
}

fn subject_queue_info(subject: &str) -> QueueInfo {
    QueueInfo {
        name: subject.to_string(),
        vhost: DEFAULT_VHOST.to_string(),
        state: "subject".to_string(),
        durable: false,
        messages_ready: 0,
        messages_unacked: 0,
        consumers: 0,
        publish_rate: None,
        deliver_rate: None,
        queue_type: Some("subject".to_string()),
    }
}

fn to_peeked_message(message: PeekMessage) -> PeekedMessage {
    let (payload, payload_encoding) = match String::from_utf8(message.payload) {
        Ok(text) => (text, "string".to_string()),
        Err(err) => (base64_encode(err.as_bytes()), "base64".to_string()),
    };
    PeekedMessage {
        payload,
        payload_encoding,
        exchange: DEFAULT_VHOST.to_string(),
        routing_key: message.subject,
        redelivered: false,
        properties: message.headers,
    }
}

#[async_trait]
impl ConnectionProvider for NatsProvider {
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
        let mut guard = self.session.lock().await;
        if let Some(existing) = guard.take() {
            existing.close().await;
        }
        let session = Session::open(&self.target).await?;
        // The handshake already sent CONNECT and verified PING/PONG; close cleanly afterwards.
        session.close().await;
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        let mut guard = self.session.lock().await;
        if let Some(session) = guard.take() {
            session.close().await;
        }
        Ok(())
    }

    fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
        Some(self)
    }
}

#[async_trait]
impl QueueProvider for NatsProvider {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        Ok(vec![DEFAULT_VHOST.to_string()])
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        if vhost != DEFAULT_VHOST {
            return Ok(Vec::new());
        }

        let mut queues = match self.jetstream_streams().await {
            Ok(streams) => streams,
            // Never hide credential or transport failures.
            Err(err @ (CoreError::Auth(_) | CoreError::Connection(_) | CoreError::Io(_))) => {
                return Err(err);
            }
            Err(err) => {
                tracing::debug!(
                    "NATS JetStream stream listing unavailable; falling back to configured \
                     subject: {err}"
                );
                Vec::new()
            }
        };

        if let Some(subject) = self.target.default_subject.as_deref() {
            let subject = subject.trim();
            if !subject.is_empty() && !queues.iter().any(|queue| queue.name == subject) {
                queues.push(subject_queue_info(subject));
            }
        }
        Ok(queues)
    }

    async fn list_exchanges(&self, _vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
        // NATS has no exchanges; publishing targets subjects directly.
        Ok(Vec::new())
    }

    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>> {
        validate_vhost(vhost)?;
        validate_subscribe_subject(queue)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let limit = count.min(PEEK_LIMIT);

        let mut guard = self.session.lock().await;
        let result = async {
            let session = self.ensure_open(&mut guard).await?;
            let messages = session.peek(queue, limit, PEEK_WINDOW).await?;
            Ok(messages.into_iter().map(to_peeked_message).collect())
        }
        .await;
        if result.as_ref().err().is_some_and(resets_session) {
            *guard = None;
        }
        result
    }

    async fn publish_message(
        &self,
        vhost: &str,
        exchange: &str,
        request: PublishRequest,
    ) -> CoreResult<PublishOutcome> {
        // Enforce the read-only policy before any network I/O or session work.
        ensure_writable(self.read_only)?;
        validate_vhost(vhost)?;
        let subject = self.resolve_publish_subject(exchange, &request.routing_key)?;
        validate_publish_subject(&subject)?;
        validate_headers(&request.headers)?;

        let mut guard = self.session.lock().await;
        let result = async {
            let session = self.ensure_open(&mut guard).await?;
            session
                .publish(
                    &subject,
                    request.payload.as_bytes(),
                    &request.headers,
                    PUBLISH_TIMEOUT,
                )
                .await?;
            Ok(PublishOutcome { routed: true })
        }
        .await;
        if result.as_ref().err().is_some_and(resets_session) {
            *guard = None;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};

    use anvil_core::{
        AuthMethod, ConnectionProfile, Environment, InMemorySecretStore, ProviderFactory,
        SecretKey, SecretStore, TlsMode,
    };
    use serde_json::json;
    use tokio::io::AsyncWriteExt;
    use tokio::net::tcp::OwnedWriteHalf;
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::factory::NatsProviderFactory;
    use crate::protocol::{Frame, FrameReader};
    use crate::target::NatsAuth;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct MockPublished {
        subject: String,
        reply: Option<String>,
        payload: Vec<u8>,
        headers: Vec<(String, String)>,
    }

    #[derive(Default)]
    struct MockState {
        connects: Vec<Value>,
        published: Vec<MockPublished>,
    }

    async fn mock_send(writer: &mut OwnedWriteHalf, bytes: &[u8]) {
        writer.write_all(bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn spawn_mock_nats(
        js_enabled: bool,
    ) -> (u16, Arc<StdMutex<MockState>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(StdMutex::new(MockState::default()));
        let shared = state.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = shared.clone();
                tokio::spawn(async move {
                    let _ = handle_mock_connection(stream, state, js_enabled).await;
                });
            }
        });
        (port, state, handle)
    }

    async fn handle_mock_connection(
        stream: TcpStream,
        state: Arc<StdMutex<MockState>>,
        js_enabled: bool,
    ) -> CoreResult<()> {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = FrameReader::new(read_half);
        mock_send(
            &mut write_half,
            b"INFO {\"server_id\":\"mock\",\"server_name\":\"mock\",\"version\":\"2.10.0\",\
              \"proto\":1,\"max_payload\":1048576,\"tls_required\":false,\"headers\":true}\r\n",
        )
        .await;

        let mut subscriptions: HashMap<String, String> = HashMap::new();
        loop {
            let frame = match reader.read_frame().await {
                Ok(frame) => frame,
                Err(_) => return Ok(()),
            };
            match frame {
                Frame::Connect(value) => state.lock().unwrap().connects.push(value),
                Frame::Ping => mock_send(&mut write_half, b"PONG\r\n").await,
                Frame::Pong => {}
                Frame::Sub { subject, sid } => {
                    subscriptions.insert(sid.clone(), subject.clone());
                    if subject == "events" {
                        mock_send(
                            &mut write_half,
                            format!("MSG events {sid} 5\r\nhello\r\n").as_bytes(),
                        )
                        .await;
                        let header = b"NATS/1.0\r\nX-Test: one\r\n\r\n";
                        let mut delivery = format!(
                            "HMSG events {sid} {} {}\r\n",
                            header.len(),
                            header.len() + 5
                        )
                        .into_bytes();
                        delivery.extend_from_slice(header);
                        delivery.extend_from_slice(b"world\r\n");
                        mock_send(&mut write_half, &delivery).await;
                    } else if subject == "bin" {
                        let mut delivery = format!("MSG bin {sid} 3\r\n").into_bytes();
                        delivery.extend_from_slice(&[0xff, 0x00, 0x01]);
                        delivery.extend_from_slice(b"\r\n");
                        mock_send(&mut write_half, &delivery).await;
                    }
                }
                Frame::Unsub { .. } => {}
                Frame::Pub {
                    subject,
                    reply,
                    payload,
                } => {
                    state.lock().unwrap().published.push(MockPublished {
                        subject: subject.clone(),
                        reply: reply.clone(),
                        payload: payload.clone(),
                        headers: Vec::new(),
                    });
                    if subject == STREAM_LIST_SUBJECT
                        && let Some(reply) = reply
                    {
                        let sid = subscriptions.iter().find_map(|(sid, subscribed)| {
                            (subscribed == &reply).then(|| sid.clone())
                        });
                        if let Some(sid) = sid {
                            if js_enabled {
                                let response = json!({
                                    "type": "io.nats.jetstream.api.v1.stream_list_response",
                                    "total": 1,
                                    "limit": 1024,
                                    "offset": 0,
                                    "streams": [{
                                        "config": { "name": "ORDERS" },
                                        "state": { "messages": 7, "consumer_count": 2 }
                                    }]
                                })
                                .to_string();
                                let mut line = format!("MSG {reply} {sid} {}\r\n", response.len())
                                    .into_bytes();
                                line.extend_from_slice(response.as_bytes());
                                line.extend_from_slice(b"\r\n");
                                mock_send(&mut write_half, &line).await;
                            } else {
                                let header = b"NATS/1.0 503\r\n\r\n";
                                let mut delivery = format!(
                                    "HMSG {reply} {sid} {} {}\r\n",
                                    header.len(),
                                    header.len()
                                )
                                .into_bytes();
                                delivery.extend_from_slice(header);
                                delivery.extend_from_slice(b"\r\n");
                                mock_send(&mut write_half, &delivery).await;
                            }
                        }
                    }
                }
                Frame::HMsgPublish {
                    subject,
                    headers,
                    payload,
                } => {
                    state.lock().unwrap().published.push(MockPublished {
                        subject,
                        reply: None,
                        payload,
                        headers,
                    });
                }
                _ => {}
            }
        }
    }

    fn profile(port: u16, auth: AuthMethod) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "nats",
            ServiceKind::Nats,
            Environment::Dev,
            "127.0.0.1",
            auth,
        );
        profile.port = Some(port);
        profile.database = Some("events".to_string());
        profile
    }

    fn offline_provider(read_only: bool) -> NatsProvider {
        NatsProvider::new(
            Uuid::new_v4(),
            read_only,
            NatsTarget {
                host: "127.0.0.1".to_string(),
                port: 1,
                auth: NatsAuth::None,
                tls: TlsMode::Disable,
                default_subject: Some("events".to_string()),
            },
        )
    }

    #[tokio::test]
    async fn mock_server_supports_full_lifecycle() {
        let (port, state, server) = spawn_mock_nats(true).await;
        let secrets = Arc::new(InMemorySecretStore::new());
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        secrets.set(&secret_key, "s3cret").unwrap();
        let profile = profile(
            port,
            AuthMethod::Credentials {
                username: "nats-user".to_string(),
                secret_key,
            },
        );

        let factory = NatsProviderFactory;
        assert!(factory.supports(&profile));
        let provider = factory.connect(&profile, secrets.clone()).await.unwrap();

        provider.test_connection().await.unwrap();
        {
            let recorded = state.lock().unwrap();
            let connect = recorded.connects.first().expect("CONNECT recorded");
            assert_eq!(connect["user"], "nats-user");
            assert_eq!(connect["pass"], "s3cret");
            assert_eq!(connect["verbose"], false);
            assert_eq!(connect["pedantic"], false);
            assert_eq!(connect["protocol"], 1);
            assert!(
                connect["name"]
                    .as_str()
                    .is_some_and(|name| !name.is_empty())
            );
            assert_eq!(connect["tls_required"], false);
        }

        assert_eq!(provider.kind(), ServiceKind::Nats);
        assert_eq!(provider.id(), profile.id);
        assert!(!provider.read_only());
        let queue = provider.clone().as_queue().expect("queue capability");
        assert_eq!(queue.list_vhosts().await.unwrap(), vec!["default"]);

        let queues = queue.list_queues("default").await.unwrap();
        assert_eq!(queues.len(), 2);
        assert_eq!(queues[0].name, "ORDERS");
        assert_eq!(queues[0].state, "stream");
        assert!(queues[0].durable);
        assert_eq!(queues[0].messages_ready, 7);
        assert_eq!(queues[0].consumers, 2);
        assert_eq!(queues[0].queue_type.as_deref(), Some("stream"));
        assert_eq!(queues[1].name, "events");
        assert_eq!(queues[1].state, "subject");
        assert!(!queues[1].durable);
        assert_eq!(queues[1].queue_type.as_deref(), Some("subject"));

        assert!(queue.list_queues("other").await.unwrap().is_empty());
        assert!(queue.list_exchanges("default").await.unwrap().is_empty());

        let outcome = queue
            .publish_message(
                "default",
                "",
                PublishRequest {
                    routing_key: "orders.created".to_string(),
                    payload: "hello".to_string(),
                    headers: vec![("X-Test".to_string(), "1".to_string())],
                    content_type: Some("text/plain".to_string()),
                },
            )
            .await
            .unwrap();
        assert!(outcome.routed);
        {
            let recorded = state.lock().unwrap();
            let published = recorded
                .published
                .iter()
                .find(|message| message.subject == "orders.created")
                .expect("HMSG publish recorded");
            assert_eq!(published.payload, b"hello");
            assert_eq!(
                published.headers,
                vec![("X-Test".to_string(), "1".to_string())]
            );
        }

        // Empty routing key + exchange falls back to the configured subject.
        queue
            .publish_message(
                "default",
                "default",
                PublishRequest {
                    routing_key: String::new(),
                    payload: "plain".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap();
        {
            let recorded = state.lock().unwrap();
            assert!(recorded.published.iter().any(|message| {
                message.subject == "events"
                    && message.payload == b"plain"
                    && message.headers.is_empty()
            }));
        }

        let peeked = queue.peek_messages("default", "events", 2).await.unwrap();
        assert_eq!(peeked.len(), 2);
        assert_eq!(peeked[0].payload, "hello");
        assert_eq!(peeked[0].payload_encoding, "string");
        assert_eq!(peeked[0].routing_key, "events");
        assert!(peeked[0].properties.is_empty());
        assert_eq!(peeked[1].payload, "world");
        assert_eq!(
            peeked[1].properties,
            vec![("X-Test".to_string(), "one".to_string())]
        );

        let binary = queue.peek_messages("default", "bin", 1).await.unwrap();
        assert_eq!(binary.len(), 1);
        assert_eq!(binary[0].payload, "/wAB");
        assert_eq!(binary[0].payload_encoding, "base64");

        // Debug output must redact credentials.
        let direct = NatsProvider::new(
            profile.id,
            false,
            NatsTarget::from_profile(&profile, secrets.as_ref()).unwrap(),
        );
        let debug = format!("{direct:?}");
        assert!(!debug.contains("s3cret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");

        provider.disconnect().await.unwrap();
        provider.test_connection().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn mock_server_token_auth_is_sent_as_auth_token() {
        let (port, state, server) = spawn_mock_nats(true).await;
        let secrets = Arc::new(InMemorySecretStore::new());
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        secrets.set(&secret_key, "t0ken").unwrap();
        let profile = profile(
            port,
            AuthMethod::ApiToken {
                username: None,
                secret_key,
            },
        );
        let target = NatsTarget::from_profile(&profile, secrets.as_ref()).unwrap();
        let direct = NatsProvider::new(profile.id, false, target);
        assert!(!format!("{direct:?}").contains("t0ken"));
        let provider = NatsProviderFactory
            .connect(&profile, secrets)
            .await
            .unwrap();
        provider.test_connection().await.unwrap();
        {
            let recorded = state.lock().unwrap();
            let connect = recorded.connects.first().expect("CONNECT recorded");
            assert_eq!(connect["auth_token"], "t0ken");
            assert!(connect.get("user").is_none());
            assert!(connect.get("pass").is_none());
        }
        server.abort();
    }

    #[tokio::test]
    async fn mock_server_jetstream_unavailable_falls_back_to_subject() {
        let (port, _state, server) = spawn_mock_nats(false).await;
        let secrets = Arc::new(InMemorySecretStore::new());
        let mut profile = profile(port, AuthMethod::None);
        profile.database = Some("jobs".to_string());
        let provider = NatsProviderFactory
            .connect(&profile, secrets)
            .await
            .unwrap();
        let queue = provider.clone().as_queue().expect("queue capability");

        let queues = queue.list_queues("default").await.unwrap();
        assert_eq!(queues.len(), 1);
        assert_eq!(queues[0].name, "jobs");
        assert_eq!(queues[0].queue_type.as_deref(), Some("subject"));

        let no_subject = NatsProvider::new(
            Uuid::new_v4(),
            false,
            NatsTarget {
                host: "127.0.0.1".to_string(),
                port,
                auth: NatsAuth::None,
                tls: TlsMode::Disable,
                default_subject: None,
            },
        );
        assert!(no_subject.list_queues("default").await.unwrap().is_empty());
        provider.disconnect().await.unwrap();
        server.abort();
    }

    #[test]
    fn parses_stream_list_and_errors() {
        let value = json!({
            "streams": [{
                "config": { "name": "ORDERS" },
                "state": { "messages": 12, "consumer_count": 3 }
            }]
        });
        let queues = parse_stream_list(&value).unwrap();
        assert_eq!(queues.len(), 1);
        assert_eq!(queues[0].name, "ORDERS");
        assert_eq!(queues[0].messages_ready, 12);
        assert_eq!(queues[0].consumers, 3);

        let error = json!({ "error": { "code": 503, "description": "JetStream not enabled" } });
        assert!(matches!(
            parse_stream_list(&error).unwrap_err(),
            CoreError::Provider(_)
        ));
        let denied = json!({ "error": { "code": 403, "description": "permission denied" } });
        assert!(matches!(
            parse_stream_list(&denied).unwrap_err(),
            CoreError::Auth(_)
        ));
    }

    #[test]
    fn resolves_publish_subjects() {
        let target = NatsTarget {
            host: "127.0.0.1".to_string(),
            port: 4222,
            auth: NatsAuth::None,
            tls: TlsMode::Disable,
            default_subject: Some("events".to_string()),
        };
        let provider = NatsProvider::new(Uuid::new_v4(), false, target);
        assert_eq!(
            provider
                .resolve_publish_subject("default", "orders.created")
                .unwrap(),
            "orders.created"
        );
        assert_eq!(
            provider
                .resolve_publish_subject("custom.exchange", "")
                .unwrap(),
            "custom.exchange"
        );
        assert_eq!(
            provider.resolve_publish_subject("default", "").unwrap(),
            "events"
        );

        let no_default = NatsProvider::new(
            Uuid::new_v4(),
            false,
            NatsTarget {
                host: "127.0.0.1".to_string(),
                port: 4222,
                auth: NatsAuth::None,
                tls: TlsMode::Disable,
                default_subject: None,
            },
        );
        assert!(matches!(
            no_default
                .resolve_publish_subject("default", "")
                .unwrap_err(),
            CoreError::InvalidProfile(_)
        ));
    }

    #[tokio::test]
    async fn read_only_publish_is_rejected_before_network() {
        let provider = offline_provider(true);
        let err = provider
            .publish_message(
                "default",
                "",
                PublishRequest {
                    routing_key: "events".to_string(),
                    payload: "{}".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        assert_eq!(
            err.to_string(),
            "operation blocked: Connection is read-only"
        );
    }

    #[tokio::test]
    async fn invalid_inputs_fail_before_network() {
        let provider = offline_provider(false);
        let err = provider
            .publish_message(
                "default",
                "",
                PublishRequest {
                    routing_key: "bad subject".to_string(),
                    payload: "x".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::InvalidProfile(_)), "{err:?}");

        let err = provider
            .publish_message(
                "default",
                "",
                PublishRequest {
                    routing_key: "events".to_string(),
                    payload: "x".to_string(),
                    headers: vec![("X-Bad".to_string(), "a\r\nInjected: b".to_string())],
                    content_type: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::InvalidProfile(_)), "{err:?}");

        assert!(provider.list_exchanges("default").await.unwrap().is_empty());
        assert!(provider.list_queues("other").await.unwrap().is_empty());
        assert_eq!(provider.list_vhosts().await.unwrap(), vec!["default"]);
        assert!(
            provider
                .peek_messages("default", "events", 0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            provider
                .peek_messages("other", "events", 1)
                .await
                .unwrap_err(),
            CoreError::InvalidProfile(_)
        ));
        assert!(matches!(
            provider
                .peek_messages("default", "bad subject", 1)
                .await
                .unwrap_err(),
            CoreError::InvalidProfile(_)
        ));
    }

    #[test]
    fn factory_supports_credentials_token_and_none() {
        let factory = NatsProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::Nats);
        assert!(factory.supports(&profile(4222, AuthMethod::None)));
        assert!(factory.supports(&profile(
            4222,
            AuthMethod::Credentials {
                username: "u".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            }
        )));
        assert!(factory.supports(&profile(
            4222,
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            }
        )));
        assert!(factory.supports(&profile(4222, AuthMethod::None)));

        let mut other = profile(4222, AuthMethod::None);
        other.kind = ServiceKind::RabbitMq;
        assert!(!factory.supports(&other));
    }

    #[tokio::test]
    async fn factory_requires_stored_secrets_without_networking() {
        let factory = NatsProviderFactory;
        let missing_creds = profile(
            1,
            AuthMethod::Credentials {
                username: "u".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let err = match factory
            .connect(&missing_creds, Arc::new(InMemorySecretStore::new()))
            .await
        {
            Ok(_) => panic!("missing password must be reported at connect time"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::SecretNotFound(_)));

        let missing_token = profile(
            1,
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let err = match factory
            .connect(&missing_token, Arc::new(InMemorySecretStore::new()))
            .await
        {
            Ok(_) => panic!("missing token must be reported at connect time"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }

    #[tokio::test]
    async fn factory_connect_is_lazy_and_disconnect_is_safe() {
        let factory = NatsProviderFactory;
        let profile = profile(1, AuthMethod::None);
        let provider = factory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        assert_eq!(provider.kind(), ServiceKind::Nats);
        assert!(provider.clone().as_queue().is_some());
        assert!(provider.clone().as_sql().is_none());
        assert!(provider.clone().as_kv().is_none());
        provider.disconnect().await.unwrap();
    }
}
