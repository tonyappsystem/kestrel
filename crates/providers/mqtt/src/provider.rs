//! Live MQTT 3.1.1 connection with queue-style browse and publish support.

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anvil_core::{
    ConnectionProvider, CoreError, CoreResult, ExchangeInfo, PeekedMessage, PublishOutcome,
    PublishRequest, QueueInfo, QueueProvider, SecretStore, ServiceKind, ensure_writable,
};
use async_trait::async_trait;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;
use uuid::Uuid;

use crate::codec::{
    ConnectPacket, MAX_PACKET_SIZE, PACKET_CONNACK, PACKET_PINGRESP, PACKET_PUBACK, PACKET_PUBLISH,
    PACKET_SUBACK, PACKET_UNSUBACK, PublishPacket, RawPacket, encode_connect, encode_disconnect,
    encode_pingreq, encode_puback, encode_publish, encode_subscribe, encode_unsubscribe,
    parse_connack, parse_frame, parse_publish, parse_suback, parse_unsuback,
};
use crate::config::{DEFAULT_VHOST, MqttEndpoint};
use crate::tls;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SUBACK_TIMEOUT: Duration = Duration::from_secs(5);
const UNSUBACK_TIMEOUT: Duration = Duration::from_secs(2);
const PING_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a peek waits for live PUBLISH packets after subscribing.
const PEEK_WINDOW: Duration = Duration::from_millis(450);
/// Keep-alive advertised in CONNECT.
const KEEP_ALIVE_SECS: u16 = 30;
/// Send a PINGREQ proactively once a session has been idle this long.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(15);

trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> IoStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

type BoxStream = Box<dyn IoStream>;

/// MQTT connection provider.
pub struct MqttProvider {
    id: Uuid,
    read_only: bool,
    endpoint: MqttEndpoint,
    secrets: Arc<dyn SecretStore>,
    session: AsyncMutex<Option<MqttSession>>,
    observed: StdMutex<HashSet<String>>,
}

struct MqttSession {
    stream: BoxStream,
    buffer: Vec<u8>,
    next_packet_id: u16,
    last_activity: Instant,
}

impl MqttSession {
    fn new(stream: BoxStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            next_packet_id: 1,
            last_activity: Instant::now(),
        }
    }

    fn next_packet_id(&mut self) -> u16 {
        let id = self.next_packet_id;
        self.next_packet_id = if id == u16::MAX { 1 } else { id + 1 };
        id
    }

    async fn send_bytes(&mut self, bytes: &[u8]) -> CoreResult<()> {
        self.stream
            .write_all(bytes)
            .await
            .map_err(|err| CoreError::Connection(format!("MQTT write failed: {err}")))?;
        self.stream
            .flush()
            .await
            .map_err(|err| CoreError::Connection(format!("MQTT flush failed: {err}")))?;
        self.last_activity = Instant::now();
        Ok(())
    }

    /// Reads one complete packet before `deadline`, preserving any partially buffered bytes when
    /// the deadline expires between frames.
    async fn read_until(&mut self, deadline: Instant) -> CoreResult<Option<RawPacket>> {
        loop {
            if let Some((packet, consumed)) = parse_frame(&self.buffer, MAX_PACKET_SIZE)? {
                self.buffer.drain(..consumed);
                return Ok(Some(packet));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let mut scratch = [0u8; 4096];
            match tokio::time::timeout(deadline - now, self.stream.read(&mut scratch)).await {
                Err(_) => return Ok(None),
                Ok(Err(err)) => {
                    return Err(CoreError::Connection(format!("MQTT read failed: {err}")));
                }
                Ok(Ok(0)) => {
                    return Err(CoreError::Connection(
                        "MQTT broker closed the connection".to_string(),
                    ));
                }
                Ok(Ok(n)) => {
                    self.buffer.extend_from_slice(&scratch[..n]);
                    self.last_activity = Instant::now();
                }
            }
        }
    }

    async fn wait_connack(&mut self) -> CoreResult<()> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let raw = self.read_until(deadline).await?.ok_or(CoreError::Timeout)?;
        if raw.packet_type != PACKET_CONNACK {
            return Err(CoreError::Connection(format!(
                "expected MQTT CONNACK, received packet type {}",
                raw.packet_type
            )));
        }
        let ack = parse_connack(&raw)?;
        if ack.return_code != 0 {
            return Err(connack_error(ack.return_code));
        }
        Ok(())
    }

    async fn ping(&mut self) -> CoreResult<()> {
        self.send_bytes(&encode_pingreq()).await?;
        let deadline = Instant::now() + PING_TIMEOUT;
        loop {
            let raw = self.read_until(deadline).await?.ok_or(CoreError::Timeout)?;
            if raw.packet_type == PACKET_PINGRESP {
                if raw.flags != 0 || !raw.body.is_empty() {
                    return Err(CoreError::Connection(
                        "malformed MQTT PINGRESP packet".to_string(),
                    ));
                }
                return Ok(());
            }
            // Keep the session alive and ignore stray packets while waiting for PINGRESP.
        }
    }

    async fn subscribe(&mut self, topic_filter: &str) -> CoreResult<Vec<PublishPacket>> {
        let packet_id = self.next_packet_id();
        let bytes = encode_subscribe(packet_id, topic_filter, 0)?;
        self.send_bytes(&bytes).await?;

        let deadline = Instant::now() + SUBACK_TIMEOUT;
        let mut early_messages = Vec::new();
        loop {
            let raw = self.read_until(deadline).await?.ok_or(CoreError::Timeout)?;
            match raw.packet_type {
                PACKET_SUBACK => {
                    let ack = parse_suback(&raw)?;
                    if ack.packet_id != packet_id {
                        return Err(CoreError::Provider(format!(
                            "MQTT SUBACK packet id {} did not match {packet_id}",
                            ack.packet_id
                        )));
                    }
                    if ack.return_codes.contains(&0x80) {
                        return Err(CoreError::Provider(format!(
                            "MQTT broker rejected subscription to `{topic_filter}`"
                        )));
                    }
                    return Ok(early_messages);
                }
                PACKET_PUBLISH => {
                    early_messages.push(parse_publish(&raw)?);
                }
                PACKET_PINGRESP | PACKET_PUBACK | PACKET_UNSUBACK => {}
                other => {
                    return Err(CoreError::Connection(format!(
                        "unexpected MQTT packet type {other} while waiting for SUBACK"
                    )));
                }
            }
        }
    }

    async fn unsubscribe(&mut self, topic_filter: &str) -> CoreResult<()> {
        let packet_id = self.next_packet_id();
        let bytes = encode_unsubscribe(packet_id, topic_filter)?;
        self.send_bytes(&bytes).await?;

        let deadline = Instant::now() + UNSUBACK_TIMEOUT;
        loop {
            let raw = self.read_until(deadline).await?.ok_or(CoreError::Timeout)?;
            match raw.packet_type {
                PACKET_UNSUBACK => {
                    parse_unsuback(&raw, packet_id)?;
                    return Ok(());
                }
                PACKET_PUBLISH | PACKET_SUBACK | PACKET_PINGRESP | PACKET_PUBACK => {}
                other => {
                    return Err(CoreError::Connection(format!(
                        "unexpected MQTT packet type {other} while waiting for UNSUBACK"
                    )));
                }
            }
        }
    }

    async fn ack_if_needed(&mut self, packet: &PublishPacket) -> CoreResult<()> {
        if packet.qos == 1
            && let Some(packet_id) = packet.packet_id
        {
            let ack = encode_puback(packet_id)?;
            self.send_bytes(&ack).await?;
        }
        Ok(())
    }

    async fn peek_messages(
        &mut self,
        topic_filter: &str,
        count: usize,
    ) -> CoreResult<Vec<PublishPacket>> {
        let early = self.subscribe(topic_filter).await?;
        let mut messages = Vec::with_capacity(count);
        for packet in early.into_iter().take(count) {
            self.ack_if_needed(&packet).await?;
            messages.push(packet);
        }

        if messages.len() < count {
            let deadline = Instant::now() + PEEK_WINDOW;
            while messages.len() < count {
                let Some(raw) = self.read_until(deadline).await? else {
                    break;
                };
                if raw.packet_type == PACKET_PUBLISH {
                    let packet = parse_publish(&raw)?;
                    self.ack_if_needed(&packet).await?;
                    messages.push(packet);
                }
                // Ignore stray control packets.
            }
        }

        self.unsubscribe(topic_filter).await?;
        Ok(messages)
    }
}

impl MqttProvider {
    /// Creates a provider for resolved endpoint settings.
    ///
    /// No network or secret-store I/O happens here; the session is opened and the secret is
    /// resolved only when an operation needs the broker connection.
    pub fn new(
        id: Uuid,
        read_only: bool,
        endpoint: MqttEndpoint,
        secrets: Arc<dyn SecretStore>,
    ) -> Self {
        Self {
            id,
            read_only,
            endpoint,
            secrets,
            session: AsyncMutex::new(None),
            observed: StdMutex::new(HashSet::new()),
        }
    }

    /// Resolved endpoint settings for this provider.
    pub fn endpoint(&self) -> &MqttEndpoint {
        &self.endpoint
    }

    fn observe_topic(&self, topic: &str) {
        let trimmed = topic.trim();
        if trimmed.is_empty() {
            return;
        }
        self.observed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(trimmed.to_string());
    }

    fn observed_topics(&self) -> Vec<String> {
        self.observed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    async fn open_session(&self) -> CoreResult<MqttSession> {
        let auth = self.endpoint.resolve_auth(self.secrets.as_ref())?;
        let host = self.endpoint.host();
        let port = self.endpoint.port();

        let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(|err| {
                CoreError::Connection(format!(
                    "failed to connect to MQTT broker {host}:{port}: {err}"
                ))
            })?;
        if let Err(err) = tcp.set_nodelay(true) {
            tracing::debug!("failed to enable TCP_NODELAY for MQTT connection: {err}");
        }

        let stream: BoxStream = match tls::client_config(self.endpoint.tls())? {
            None => Box::new(tcp),
            Some(config) => {
                let server_name = ServerName::try_from(host.to_string()).map_err(|err| {
                    CoreError::InvalidProfile(format!(
                        "invalid MQTT TLS server name `{host}`: {err}"
                    ))
                })?;
                let connector = TlsConnector::from(Arc::new(config));
                let tls_stream =
                    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
                        .await
                        .map_err(|_| CoreError::Timeout)?
                        .map_err(|err| {
                            CoreError::Connection(format!("MQTT TLS handshake failed: {err}"))
                        })?;
                Box::new(tls_stream)
            }
        };

        let mut session = MqttSession::new(stream);
        let (username, password) = match auth {
            Some((username, password)) => (Some(username), Some(password.into_bytes())),
            None => (None, None),
        };
        let connect = ConnectPacket {
            client_id: format!("anvil-{}", Uuid::new_v4()),
            username,
            password,
            keep_alive: KEEP_ALIVE_SECS,
            clean_session: true,
        };
        let bytes = encode_connect(&connect)?;
        session.send_bytes(&bytes).await?;
        session.wait_connack().await?;
        Ok(session)
    }

    async fn ensure_session<'a>(
        &self,
        guard: &'a mut Option<MqttSession>,
    ) -> CoreResult<&'a mut MqttSession> {
        if guard.is_none() {
            *guard = Some(self.open_session().await?);
        }
        let idle = guard
            .as_ref()
            .is_some_and(|session| session.last_activity.elapsed() >= KEEPALIVE_IDLE);
        if idle {
            let ping_result = match guard.as_mut() {
                Some(session) => session.ping().await,
                None => Ok(()),
            };
            if let Err(err) = ping_result {
                *guard = None;
                return Err(err);
            }
        }
        guard
            .as_mut()
            .ok_or_else(|| CoreError::Internal("MQTT session unavailable".to_string()))
    }

    fn resolve_topic(&self, exchange: &str, request: &PublishRequest) -> CoreResult<String> {
        let routing_key = request.routing_key.trim();
        if !routing_key.is_empty() {
            return Ok(routing_key.to_string());
        }
        let exchange = exchange.trim();
        if !exchange.is_empty() && !exchange.eq_ignore_ascii_case(DEFAULT_VHOST) {
            return Ok(exchange.to_string());
        }
        if let Some(topic) = self.endpoint.topics().first() {
            return Ok(topic.clone());
        }
        Err(CoreError::InvalidProfile(
            "MQTT publish requires a routing_key that names the topic, a non-default exchange, \
             or a topic configured in the profile database field"
                .to_string(),
        ))
    }
}

fn validate_vhost(vhost: &str) -> CoreResult<()> {
    if vhost.trim() == DEFAULT_VHOST {
        Ok(())
    } else {
        Err(CoreError::Provider(format!(
            "unknown MQTT virtual host `{vhost}`; only `{DEFAULT_VHOST}` exists"
        )))
    }
}

fn connack_error(return_code: u8) -> CoreError {
    match return_code {
        1 => CoreError::Connection(
            "MQTT broker rejected the protocol version (CONNACK return code 1)".to_string(),
        ),
        2 => CoreError::Connection(
            "MQTT broker rejected the client identifier (CONNACK return code 2)".to_string(),
        ),
        3 => {
            CoreError::Connection("MQTT broker is unavailable (CONNACK return code 3)".to_string())
        }
        4 => CoreError::Auth(
            "MQTT broker rejected the username or password (CONNACK return code 4)".to_string(),
        ),
        5 => CoreError::Auth(
            "MQTT broker did not authorize the connection (CONNACK return code 5)".to_string(),
        ),
        other => CoreError::Connection(format!(
            "MQTT broker refused the connection (CONNACK return code {other})"
        )),
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[usize::from(first >> 2)] as char);
        out.push(TABLE[usize::from(((first & 0x03) << 4) | (second >> 4))] as char);
        if chunk.len() > 1 {
            out.push(TABLE[usize::from(((second & 0x0f) << 2) | (third >> 6))] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[usize::from(third & 0x3f)] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn into_peeked_message(packet: PublishPacket) -> PeekedMessage {
    let PublishPacket {
        topic,
        payload,
        qos,
        dup,
        retain,
        packet_id: _,
    } = packet;
    let (payload, payload_encoding) = match String::from_utf8(payload) {
        Ok(text) => (text, "string"),
        Err(err) => (base64_encode(&err.into_bytes()), "base64"),
    };
    let mut properties = vec![("qos".to_string(), qos.to_string())];
    if retain {
        properties.push(("retain".to_string(), "true".to_string()));
    }
    if dup {
        properties.push(("dup".to_string(), "true".to_string()));
    }
    PeekedMessage {
        payload,
        payload_encoding: payload_encoding.to_string(),
        exchange: String::new(),
        routing_key: topic,
        redelivered: false,
        properties,
    }
}

#[async_trait]
impl ConnectionProvider for MqttProvider {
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
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            *guard = Some(self.open_session().await?);
        }
        let result = match guard.as_mut() {
            Some(session) => session.ping().await,
            None => Ok(()),
        };
        if let Err(err) = result {
            *guard = None;
            return Err(err);
        }
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        let mut guard = self.session.lock().await;
        if let Some(mut session) = guard.take()
            && let Err(err) = session.send_bytes(&encode_disconnect()).await
        {
            tracing::debug!("failed to send MQTT DISCONNECT: {err}");
        }
        Ok(())
    }

    fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
        Some(self)
    }
}

#[async_trait]
impl QueueProvider for MqttProvider {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        Ok(vec![DEFAULT_VHOST.to_string()])
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        validate_vhost(vhost)?;
        let configured = self.endpoint.topics();
        let mut names: Vec<String> = configured.to_vec();
        let mut seen: HashSet<String> = configured.iter().cloned().collect();
        let mut observed: Vec<String> = self
            .observed_topics()
            .into_iter()
            .filter(|topic| seen.insert(topic.clone()))
            .collect();
        observed.sort();
        names.extend(observed);

        Ok(names
            .into_iter()
            .map(|name| QueueInfo {
                name,
                vhost: DEFAULT_VHOST.to_string(),
                state: "topic".to_string(),
                durable: false,
                messages_ready: 0,
                messages_unacked: 0,
                consumers: 0,
                publish_rate: None,
                deliver_rate: None,
                queue_type: Some("topic".to_string()),
            })
            .collect())
    }

    async fn list_exchanges(&self, vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
        validate_vhost(vhost)?;
        Ok(Vec::new())
    }

    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>> {
        validate_vhost(vhost)?;
        let topic_filter = queue.trim();
        if topic_filter.is_empty() {
            return Err(CoreError::InvalidProfile(
                "MQTT topic filter must not be empty".to_string(),
            ));
        }
        if count == 0 {
            return Ok(Vec::new());
        }

        let mut guard = self.session.lock().await;
        let result = match self.ensure_session(&mut guard).await {
            Ok(session) => session.peek_messages(topic_filter, count).await,
            Err(err) => Err(err),
        };
        match result {
            Ok(messages) => {
                drop(guard);
                for message in &messages {
                    self.observe_topic(&message.topic);
                }
                Ok(messages.into_iter().map(into_peeked_message).collect())
            }
            Err(err) => {
                *guard = None;
                Err(err)
            }
        }
    }

    async fn publish_message(
        &self,
        vhost: &str,
        exchange: &str,
        request: PublishRequest,
    ) -> CoreResult<PublishOutcome> {
        // Enforce the read-only policy before validating or touching the network.
        ensure_writable(self.read_only)?;
        validate_vhost(vhost)?;
        let topic = self.resolve_topic(exchange, &request)?;
        let packet = PublishPacket {
            topic: topic.clone(),
            payload: request.payload.into_bytes(),
            qos: 0,
            dup: false,
            retain: false,
            packet_id: None,
        };
        let bytes = encode_publish(&packet)?;

        let mut guard = self.session.lock().await;
        let send_result = match self.ensure_session(&mut guard).await {
            Ok(session) => session.send_bytes(&bytes).await,
            Err(err) => Err(err),
        };
        if let Err(err) = send_result {
            *guard = None;
            return Err(err);
        }
        drop(guard);

        self.observe_topic(&topic);
        Ok(PublishOutcome { routed: true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{
        AuthMethod, ConnectionProfile, Environment, InMemorySecretStore, PublishRequest, SecretKey,
    };
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use crate::codec::{
        PACKET_CONNECT, PACKET_DISCONNECT, PACKET_PINGREQ, PACKET_SUBSCRIBE, PACKET_UNSUBSCRIBE,
        encode_connack, encode_pingresp, encode_suback, encode_unsuback, parse_connect,
        parse_subscribe, parse_unsubscribe,
    };
    use crate::factory::MqttProviderFactory;
    use anvil_core::ProviderFactory;

    struct BrokerEvents {
        connects: mpsc::UnboundedReceiver<ConnectPacket>,
        publishes: mpsc::UnboundedReceiver<PublishPacket>,
        subscriptions: mpsc::UnboundedReceiver<crate::codec::SubscribeRequest>,
        unsubscriptions: mpsc::UnboundedReceiver<crate::codec::UnsubscribeRequest>,
    }

    async fn read_client_packet(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<RawPacket> {
        loop {
            match parse_frame(buffer, MAX_PACKET_SIZE) {
                Ok(Some((packet, consumed))) => {
                    buffer.drain(..consumed);
                    return Some(packet);
                }
                Ok(None) => {}
                Err(_) => return None,
            }
            let mut scratch = [0u8; 1024];
            match stream.read(&mut scratch).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => buffer.extend_from_slice(&scratch[..n]),
            }
        }
    }

    async fn spawn_broker(
        peek_messages: Vec<PublishPacket>,
        reject_subscribe: bool,
    ) -> (std::net::SocketAddr, BrokerEvents) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connect_tx, connects) = mpsc::unbounded_channel();
        let (publish_tx, publishes) = mpsc::unbounded_channel();
        let (subscribe_tx, subscriptions) = mpsc::unbounded_channel();
        let (unsubscribe_tx, unsubscriptions) = mpsc::unbounded_channel();

        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = Vec::new();
            let Some(raw) = read_client_packet(&mut stream, &mut buffer).await else {
                return;
            };
            if raw.packet_type == PACKET_CONNECT
                && let Ok(connect) = parse_connect(&raw)
            {
                let _ = connect_tx.send(connect);
            }
            let _ = stream.write_all(&encode_connack(false, 0).unwrap()).await;
            let _ = stream.flush().await;

            while let Some(raw) = read_client_packet(&mut stream, &mut buffer).await {
                match raw.packet_type {
                    PACKET_PINGREQ => {
                        let _ = stream.write_all(&encode_pingresp()).await;
                        let _ = stream.flush().await;
                    }
                    PACKET_PUBLISH => {
                        if let Ok(packet) = parse_publish(&raw) {
                            let _ = publish_tx.send(packet);
                        }
                    }
                    PACKET_SUBSCRIBE => {
                        if let Ok(request) = parse_subscribe(&raw) {
                            let id = request.packet_id;
                            let _ = subscribe_tx.send(request);
                            if reject_subscribe {
                                let ack = encode_suback(id, &[0x80]).unwrap();
                                let _ = stream.write_all(&ack).await;
                            } else {
                                let ack = encode_suback(id, &[0x00]).unwrap();
                                let _ = stream.write_all(&ack).await;
                                for message in &peek_messages {
                                    let bytes = encode_publish(message).unwrap();
                                    let _ = stream.write_all(&bytes).await;
                                }
                            }
                            let _ = stream.flush().await;
                        }
                    }
                    PACKET_UNSUBSCRIBE => {
                        if let Ok(request) = parse_unsubscribe(&raw) {
                            let id = request.packet_id;
                            let _ = unsubscribe_tx.send(request);
                            let ack = encode_unsuback(id).unwrap();
                            let _ = stream.write_all(&ack).await;
                            let _ = stream.flush().await;
                        }
                    }
                    PACKET_DISCONNECT => break,
                    _ => {}
                }
            }
        });

        (
            addr,
            BrokerEvents {
                connects,
                publishes,
                subscriptions,
                unsubscriptions,
            },
        )
    }

    fn profile(addr: std::net::SocketAddr, auth: AuthMethod, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "mqtt",
            ServiceKind::Mqtt,
            Environment::Dev,
            "127.0.0.1",
            auth,
        );
        profile.port = Some(addr.port());
        profile.tls = anvil_core::TlsMode::Disable;
        profile.read_only = read_only;
        profile
    }

    async fn provider_for(
        profile: &ConnectionProfile,
        store: Arc<InMemorySecretStore>,
    ) -> Arc<MqttProvider> {
        let endpoint = MqttEndpoint::from_profile(profile).unwrap();
        Arc::new(MqttProvider::new(
            profile.id,
            profile.read_only,
            endpoint,
            store,
        ))
    }

    async fn expect_event<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for mock broker event")
            .expect("mock broker event channel closed")
    }

    #[test]
    fn base64_encodes_payloads_for_binary_peeks() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(&[0xff, 0xfe]), "//4=");
    }

    #[test]
    fn connack_codes_map_to_connection_or_auth_errors() {
        assert!(matches!(connack_error(1), CoreError::Connection(_)));
        assert!(matches!(connack_error(2), CoreError::Connection(_)));
        assert!(matches!(connack_error(3), CoreError::Connection(_)));
        assert!(matches!(connack_error(4), CoreError::Auth(_)));
        assert!(matches!(connack_error(5), CoreError::Auth(_)));
    }

    #[tokio::test]
    async fn lazy_credentials_are_resolved_when_connecting() {
        let (addr, mut events) = spawn_broker(Vec::new(), false).await;
        let key = SecretKey::for_profile(Uuid::new_v4());
        let profile = profile(
            addr,
            AuthMethod::Credentials {
                username: "alice".to_string(),
                secret_key: key.clone(),
            },
            false,
        );
        let store = Arc::new(InMemorySecretStore::new());
        let provider = provider_for(&profile, store.clone()).await;

        // The provider is constructed without touching the secret store or network.
        assert!(provider.endpoint().host() == "127.0.0.1");
        store.set(&key, "s3cr3t").unwrap();

        ConnectionProvider::test_connection(provider.as_ref())
            .await
            .unwrap();
        let connect = expect_event(&mut events.connects).await;
        assert!(connect.client_id.starts_with("anvil-"));
        assert!(connect.clean_session);
        assert_eq!(connect.keep_alive, 30);
        assert_eq!(connect.username.as_deref(), Some("alice"));
        assert_eq!(connect.password.as_deref(), Some(b"s3cr3t".as_slice()));
        provider.disconnect().await.unwrap();
    }

    #[tokio::test]
    async fn missing_secret_is_reported_when_connecting_not_when_constructed() {
        let mut profile = profile(
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            AuthMethod::Credentials {
                username: "alice".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
            false,
        );
        profile.database = None;
        let store = Arc::new(InMemorySecretStore::new());
        let provider = provider_for(&profile, store).await;
        let err = ConnectionProvider::test_connection(provider.as_ref())
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }

    #[tokio::test]
    async fn publish_sends_qos0_and_tracks_observed_topics() {
        let (addr, mut events) = spawn_broker(Vec::new(), false).await;
        let mut profile = profile(addr, AuthMethod::None, false);
        profile.database = Some("configured/topic, second/topic".to_string());
        let provider = provider_for(&profile, Arc::new(InMemorySecretStore::new())).await;

        assert_eq!(provider.list_vhosts().await.unwrap(), vec!["default"]);
        assert!(provider.list_exchanges("default").await.unwrap().is_empty());

        let outcome = provider
            .publish_message(
                "default",
                "default",
                PublishRequest {
                    routing_key: "devices/one".to_string(),
                    payload: "hello".to_string(),
                    headers: Vec::new(),
                    content_type: Some("text/plain".to_string()),
                },
            )
            .await
            .unwrap();
        assert!(outcome.routed);
        let published = expect_event(&mut events.publishes).await;
        assert_eq!(published.topic, "devices/one");
        assert_eq!(published.payload, b"hello");
        assert_eq!(published.qos, 0);
        assert!(!published.retain);

        // Empty routing key falls back to a non-default exchange name...
        provider
            .publish_message(
                "default",
                "custom/exchange",
                PublishRequest {
                    routing_key: "  ".to_string(),
                    payload: "one".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap();
        let published = expect_event(&mut events.publishes).await;
        assert_eq!(published.topic, "custom/exchange");

        // ...and otherwise to the first configured profile topic.
        provider
            .publish_message(
                "default",
                "default",
                PublishRequest {
                    routing_key: String::new(),
                    payload: "two".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap();
        let published = expect_event(&mut events.publishes).await;
        assert_eq!(published.topic, "configured/topic");

        let queues = provider.list_queues("default").await.unwrap();
        let names: Vec<&str> = queues.iter().map(|queue| queue.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "configured/topic",
                "second/topic",
                "custom/exchange",
                "devices/one",
            ]
        );
        assert!(queues.iter().all(|queue| {
            queue.vhost == "default"
                && queue.state == "topic"
                && !queue.durable
                && queue.messages_ready == 0
                && queue.messages_unacked == 0
                && queue.consumers == 0
                && queue.queue_type.as_deref() == Some("topic")
        }));
        assert!(matches!(
            provider.list_queues("other").await,
            Err(CoreError::Provider(_))
        ));
    }

    #[tokio::test]
    async fn publish_without_topic_or_exchange_reports_invalid_profile() {
        let mut profile = profile(
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            AuthMethod::None,
            false,
        );
        profile.database = None;
        let provider = provider_for(&profile, Arc::new(InMemorySecretStore::new())).await;
        let err = provider
            .publish_message(
                "default",
                "default",
                PublishRequest {
                    routing_key: String::new(),
                    payload: "payload".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn read_only_publish_is_rejected_before_network() {
        // Port 1 has no listener; rejection must happen before any connection attempt.
        let mut profile = profile(
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            AuthMethod::None,
            true,
        );
        profile.database = Some("topic".to_string());
        let provider = provider_for(&profile, Arc::new(InMemorySecretStore::new())).await;
        let err = provider
            .publish_message(
                "default",
                "default",
                PublishRequest {
                    routing_key: "topic".to_string(),
                    payload: "blocked".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        assert!(provider.observed_topics().is_empty());
    }

    #[tokio::test]
    async fn peek_subscribes_collects_text_and_binary_messages_and_unsubscribes() {
        let text_message = PublishPacket {
            topic: "sensors/temp".to_string(),
            payload: b"22.5".to_vec(),
            qos: 0,
            dup: false,
            retain: true,
            packet_id: None,
        };
        let binary_message = PublishPacket {
            topic: "sensors/raw".to_string(),
            payload: vec![0xff, 0xfe],
            qos: 0,
            dup: false,
            retain: false,
            packet_id: None,
        };
        let (addr, mut events) = spawn_broker(vec![text_message, binary_message], false).await;
        let mut profile = profile(addr, AuthMethod::None, false);
        profile.database = Some("sensors/#".to_string());
        let provider = provider_for(&profile, Arc::new(InMemorySecretStore::new())).await;

        let messages = provider
            .peek_messages("default", "sensors/#", 10)
            .await
            .unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].payload, "22.5");
        assert_eq!(messages[0].payload_encoding, "string");
        assert_eq!(messages[0].exchange, "");
        assert_eq!(messages[0].routing_key, "sensors/temp");
        assert!(!messages[0].redelivered);
        assert!(
            messages[0]
                .properties
                .contains(&("qos".to_string(), "0".to_string()))
        );
        assert!(
            messages[0]
                .properties
                .contains(&("retain".to_string(), "true".to_string()))
        );
        assert_eq!(messages[1].payload, "//4=");
        assert_eq!(messages[1].payload_encoding, "base64");
        assert_eq!(messages[1].routing_key, "sensors/raw");

        let subscription = expect_event(&mut events.subscriptions).await;
        assert_eq!(subscription.topic_filter, "sensors/#");
        assert_eq!(subscription.qos, 0);
        let unsubscription = expect_event(&mut events.unsubscriptions).await;
        assert_eq!(unsubscription.topic_filter, "sensors/#");

        // Peeking records observed topics for list_queues alongside configured topics.
        let queues = provider.list_queues("default").await.unwrap();
        let names: Vec<&str> = queues.iter().map(|queue| queue.name.as_str()).collect();
        assert_eq!(names, vec!["sensors/#", "sensors/raw", "sensors/temp"]);
    }

    #[tokio::test]
    async fn peek_reports_suback_failure() {
        let (addr, mut events) = spawn_broker(Vec::new(), true).await;
        let profile = profile(addr, AuthMethod::None, false);
        let provider = provider_for(&profile, Arc::new(InMemorySecretStore::new())).await;
        let err = provider
            .peek_messages("default", "forbidden/#", 5)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::Provider(ref message) if message.contains("rejected")),
            "{err:?}"
        );
        let subscription = expect_event(&mut events.subscriptions).await;
        assert_eq!(subscription.topic_filter, "forbidden/#");
    }

    #[tokio::test]
    async fn factory_uses_lazy_provider_and_supports_mqtt_auth_modes() {
        let factory = MqttProviderFactory::new();
        assert_eq!(factory.kind(), ServiceKind::Mqtt);

        let mut none = profile(
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            AuthMethod::None,
            false,
        );
        assert!(factory.supports(&none));
        let connection = factory
            .connect(&none, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        assert_eq!(connection.kind(), ServiceKind::Mqtt);
        assert_eq!(connection.id(), none.id);

        none.auth = AuthMethod::ApiToken {
            username: None,
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        assert!(factory.supports(&none));

        none.auth = AuthMethod::Credentials {
            username: "user".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        assert!(factory.supports(&none));

        none.auth = AuthMethod::None;
        none.kind = ServiceKind::RabbitMq;
        assert!(!factory.supports(&none));
    }
}
