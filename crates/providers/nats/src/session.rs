//! NATS client session: TCP/TLS negotiation, CONNECT handshake and request/reply helpers.
//!
//! A [`Session`] owns one framed connection. It is intentionally small: the provider keeps a
//! single session behind an async mutex and drives it sequentially.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anvil_core::{CoreError, CoreResult, TlsMode};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use uuid::Uuid;

use crate::protocol::{
    Frame, FrameReader, MAX_LINE_BYTES, encode_connect, encode_hmsg_publish, encode_pub,
    encode_sub, encode_unsub, map_server_error,
};
use crate::target::NatsTarget;

/// Timeout applied while opening the TCP or TLS connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout applied to the INFO/CONNECT/PING handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout applied to a single write/flush.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

type BoxedRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxedWrite = Box<dyn AsyncWrite + Unpin + Send>;

/// One message captured from a core NATS subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekMessage {
    /// Subject of the delivered message.
    pub subject: String,
    /// Header pairs (empty for plain `MSG` deliveries).
    pub headers: Vec<(String, String)>,
    /// Raw payload bytes.
    pub payload: Vec<u8>,
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlsPlan {
    Plain,
    Tls { verify: bool },
}

/// Active framed connection with handshake already completed.
pub struct Session {
    reader: FrameReader<BoxedRead>,
    writer: BoxedWrite,
    next_sid: u64,
}

impl Session {
    /// Opens TCP (and TLS when negotiated), reads `INFO` and completes `CONNECT` + `PING`/`PONG`.
    pub async fn open(target: &NatsTarget) -> CoreResult<Self> {
        let (transport, tls_used) = negotiate(target).await?;
        let (reader, writer) = split_transport(transport);
        let mut session = Self {
            reader: FrameReader::new(reader),
            writer,
            next_sid: 1,
        };

        let connect = encode_connect(&target.auth, tls_used, Uuid::new_v4())?;
        let mut handshake = connect.into_bytes();
        handshake.extend_from_slice(b"PING\r\n");
        session.write_bytes(&handshake).await?;
        session.wait_for_pong(HANDSHAKE_TIMEOUT).await?;
        Ok(session)
    }

    /// Sends a request to `subject` and waits for the reply delivered to a fresh inbox.
    ///
    /// The returned value is the parsed JSON payload. A NATS status header (`>= 300`) or a JSON
    /// error envelope is returned as an error so callers can decide whether to fall back.
    pub async fn request(
        &mut self,
        subject: &str,
        payload: &[u8],
        wait: Duration,
    ) -> CoreResult<Value> {
        let inbox = format!("_INBOX.{}", Uuid::new_v4().simple());
        let sid = self.alloc_sid();
        let mut out = encode_sub(&inbox, &sid)?.into_bytes();
        out.extend_from_slice(format!("UNSUB {sid} 1\r\n").as_bytes());
        out.extend_from_slice(&encode_pub(subject, Some(&inbox), payload)?);
        // SUB/UNSUB/PUB are flushed in one write; TCP ordering guarantees the subscription is
        // active before the server processes the request. No extra PING is sent, so no stale PONG
        // can be left on the connection for a later publish to consume.
        self.write_bytes(&out).await?;

        let deadline = Instant::now() + wait;
        loop {
            match self.read_frame_within(deadline).await? {
                Frame::Msg {
                    subject: delivered,
                    payload,
                    ..
                } if delivered == inbox => return parse_json_response(&payload),
                Frame::HMsg {
                    subject: delivered,
                    headers: _,
                    status,
                    payload,
                    ..
                } if delivered == inbox => {
                    if let Some(status) = status
                        && status.code >= 300
                    {
                        return Err(status_error(&status));
                    }
                    if payload.is_empty() {
                        return Err(CoreError::Provider(
                            "NATS request returned an empty response".to_string(),
                        ));
                    }
                    return parse_json_response(&payload);
                }
                Frame::Ping => self.write_bytes(b"PONG\r\n").await?,
                Frame::Err(message) => return Err(map_server_error(&message)),
                _ => {}
            }
        }
    }

    /// Subscribes to `subject`, collects up to `count` messages within `wait`, then unsubscribes.
    ///
    /// Core NATS has no acknowledgements, so this is a read-only, best-effort peek. Messages
    /// delivered before the deadline are returned; when nothing arrives it returns an empty list.
    pub async fn peek(
        &mut self,
        subject: &str,
        count: usize,
        wait: Duration,
    ) -> CoreResult<Vec<PeekMessage>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let sid = self.alloc_sid();
        let out = encode_sub(subject, &sid)?.into_bytes();
        self.write_bytes(&out).await?;

        let deadline = Instant::now() + wait;
        let mut messages = Vec::new();
        let mut failure: Option<CoreError> = None;
        while messages.len() < count {
            match self.read_frame_within(deadline).await {
                Ok(Frame::Msg {
                    subject,
                    sid: frame_sid,
                    payload,
                    ..
                }) if frame_sid == sid => {
                    messages.push(PeekMessage {
                        subject,
                        headers: Vec::new(),
                        payload,
                    });
                }
                Ok(Frame::HMsg {
                    subject,
                    sid: frame_sid,
                    headers,
                    payload,
                    ..
                }) if frame_sid == sid => {
                    messages.push(PeekMessage {
                        subject,
                        headers,
                        payload,
                    });
                }
                Ok(Frame::Ping) => {
                    if let Err(err) = self.write_bytes(b"PONG\r\n").await {
                        failure = Some(err);
                        break;
                    }
                }
                Ok(Frame::Err(message)) => {
                    failure = Some(map_server_error(&message));
                    break;
                }
                Ok(_) => {}
                Err(CoreError::Timeout) => break,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }

        let _ = self.write_bytes(encode_unsub(&sid).as_bytes()).await;
        if let Some(err) = failure {
            return Err(err);
        }
        Ok(messages)
    }

    /// Publishes a message (`PUB` or, with headers, `HMSG`) and waits for the flush `PONG`.
    pub async fn publish(
        &mut self,
        subject: &str,
        payload: &[u8],
        headers: &[(String, String)],
        wait: Duration,
    ) -> CoreResult<()> {
        let frame = if headers.is_empty() {
            encode_pub(subject, None, payload)?
        } else {
            encode_hmsg_publish(subject, headers, payload)?
        };
        let mut out = frame;
        out.extend_from_slice(b"PING\r\n");
        self.write_bytes(&out).await?;
        self.wait_for_pong(wait).await
    }

    /// Best-effort orderly shutdown of the connection.
    pub async fn close(mut self) {
        let _ = timeout(Duration::from_secs(1), self.writer.shutdown()).await;
    }

    fn alloc_sid(&mut self) -> String {
        let sid = self.next_sid;
        self.next_sid = self.next_sid.wrapping_add(1).max(1);
        sid.to_string()
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> CoreResult<()> {
        let write = async {
            self.writer.write_all(bytes).await?;
            self.writer.flush().await?;
            Ok::<(), std::io::Error>(())
        };
        match timeout(WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(CoreError::Connection(format!(
                "failed to write to NATS: {err}"
            ))),
            Err(_) => Err(CoreError::Timeout),
        }
    }

    async fn read_frame_within(&mut self, deadline: Instant) -> CoreResult<Frame> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CoreError::Timeout);
        }
        match timeout(remaining, self.reader.read_frame()).await {
            Ok(result) => result,
            Err(_) => Err(CoreError::Timeout),
        }
    }

    async fn wait_for_pong(&mut self, wait: Duration) -> CoreResult<()> {
        let deadline = Instant::now() + wait;
        loop {
            match self.read_frame_within(deadline).await? {
                Frame::Pong => return Ok(()),
                Frame::Ping => self.write_bytes(b"PONG\r\n").await?,
                Frame::Err(message) => return Err(map_server_error(&message)),
                _ => {}
            }
        }
    }
}

fn parse_json_response(payload: &[u8]) -> CoreResult<Value> {
    serde_json::from_slice(payload)
        .map_err(|err| CoreError::Provider(format!("invalid JSON response from NATS: {err}")))
}

fn status_error(status: &crate::protocol::HeaderStatus) -> CoreError {
    let message = if status.description.is_empty() {
        format!("NATS request failed with status {}", status.code)
    } else {
        format!(
            "NATS request failed with status {} {}",
            status.code, status.description
        )
    };
    if matches!(status.code, 401 | 403) {
        CoreError::Auth(message)
    } else {
        CoreError::Provider(message)
    }
}

fn split_transport(transport: Transport) -> (BoxedRead, BoxedWrite) {
    match transport {
        Transport::Plain(stream) => {
            let (read_half, write_half) = tokio::io::split(stream);
            (Box::new(read_half), Box::new(write_half))
        }
        Transport::Tls(stream) => {
            let (read_half, write_half) = tokio::io::split(*stream);
            (Box::new(read_half), Box::new(write_half))
        }
    }
}

async fn negotiate(target: &NatsTarget) -> CoreResult<(Transport, bool)> {
    let (tcp, info) = open_tcp(target).await?;
    let required = info_flag(&info, "tls_required");
    let available = info_flag(&info, "tls_available");

    match plan_tls(target.tls, required, available)? {
        TlsPlan::Plain => Ok((Transport::Plain(tcp), false)),
        TlsPlan::Tls { verify } => match tls_upgrade(tcp, target, verify).await {
            Ok(stream) => Ok((Transport::Tls(Box::new(stream)), true)),
            Err(err) => {
                // Prefer may fall back to plaintext only when the server did not demand TLS.
                if target.tls == TlsMode::Prefer && !required {
                    tracing::debug!(
                        "TLS upgrade failed in Prefer mode ({err}); retrying NATS connection in plaintext"
                    );
                    let (tcp, info) = open_tcp(target).await?;
                    if info_flag(&info, "tls_required") {
                        return Err(CoreError::Connection(
                            "NATS server requires TLS; enable TLS in the connection profile"
                                .to_string(),
                        ));
                    }
                    Ok((Transport::Plain(tcp), false))
                } else {
                    Err(err)
                }
            }
        },
    }
}

fn plan_tls(mode: TlsMode, tls_required: bool, tls_available: bool) -> CoreResult<TlsPlan> {
    match mode {
        TlsMode::Disable => {
            if tls_required {
                Err(CoreError::Connection(
                    "NATS server requires TLS; enable TLS in the connection profile".to_string(),
                ))
            } else {
                Ok(TlsPlan::Plain)
            }
        }
        // Prefer and Require encrypt when TLS is offered, accepting self-signed certificates like
        // libpq's `sslmode=prefer`/`require` does elsewhere in Anvil.
        TlsMode::Prefer => {
            if tls_required || tls_available {
                Ok(TlsPlan::Tls { verify: false })
            } else {
                Ok(TlsPlan::Plain)
            }
        }
        TlsMode::Require => Ok(TlsPlan::Tls { verify: false }),
        TlsMode::VerifyFull => Ok(TlsPlan::Tls { verify: true }),
    }
}

fn info_flag(info: &Value, key: &str) -> bool {
    info.get(key).and_then(Value::as_bool).unwrap_or(false)
}

async fn open_tcp(target: &NatsTarget) -> CoreResult<(TcpStream, Value)> {
    let connect = TcpStream::connect((target.connect_host(), target.port));
    let mut stream = timeout(CONNECT_TIMEOUT, connect)
        .await
        .map_err(|_| CoreError::Timeout)?
        .map_err(|err| {
            CoreError::Connection(format!(
                "could not connect to NATS at {}:{}: {err}",
                target.host, target.port
            ))
        })?;
    let _ = stream.set_nodelay(true);
    let info = timeout(HANDSHAKE_TIMEOUT, read_initial_info(&mut stream))
        .await
        .map_err(|_| CoreError::Timeout)??;
    Ok((stream, info))
}

async fn read_initial_info(stream: &mut TcpStream) -> CoreResult<Value> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = stream
            .read(&mut byte)
            .await
            .map_err(|err| CoreError::Connection(format!("failed to read NATS INFO: {err}")))?;
        if read == 0 {
            return Err(CoreError::Connection(
                "NATS server closed the connection before sending INFO".to_string(),
            ));
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(CoreError::Provider(
                "NATS INFO line exceeds maximum length".to_string(),
            ));
        }
    }
    let text = String::from_utf8(line)
        .map_err(|_| CoreError::Provider("NATS INFO line is not valid UTF-8".to_string()))?;
    let text = text.trim();
    let json = text.strip_prefix("INFO ").ok_or_else(|| {
        CoreError::Provider("unexpected NATS greeting (expected INFO)".to_string())
    })?;
    serde_json::from_str::<Value>(json)
        .map_err(|err| CoreError::Provider(format!("invalid JSON in NATS INFO: {err}")))
}

async fn tls_upgrade(
    tcp: TcpStream,
    target: &NatsTarget,
    verify: bool,
) -> CoreResult<TlsStream<TcpStream>> {
    let config = tls_config(verify)?;
    let server_name = server_name(target.connect_host())?;
    let connector = TlsConnector::from(config);
    match timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) => Err(CoreError::Connection(format!(
            "TLS handshake with NATS at {}:{} failed: {err}",
            target.host, target.port
        ))),
        Err(_) => Err(CoreError::Timeout),
    }
}

fn server_name(host: &str) -> CoreResult<ServerName<'static>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(host.to_string()).map_err(|err| {
        CoreError::InvalidProfile(format!("invalid TLS server name `{host}`: {err}"))
    })
}

fn tls_config(verify: bool) -> CoreResult<Arc<ClientConfig>> {
    // Pin ring explicitly: Anvil never links OpenSSL or aws-lc.
    #[allow(deprecated)]
    let provider: Arc<CryptoProvider> = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| CoreError::Internal(format!("TLS setup failed: {err}")))?;

    let config = if verify {
        let native = rustls_native_certs::load_native_certs();
        for error in &native.errors {
            tracing::warn!("failed to load a platform root certificate: {error}");
        }
        let mut roots = RootCertStore::empty();
        let (added, ignored) = roots.add_parsable_certificates(native.certs);
        if added == 0 {
            return Err(CoreError::Internal(
                "no trusted root certificates were loaded from the platform certificate store"
                    .to_string(),
            ));
        }
        if ignored > 0 {
            tracing::warn!("ignored {ignored} unparsable platform root certificate(s)");
        }
        tracing::debug!(
            "NATS TLS enabled (rustls/ring, {added} platform root certificate(s), host name \
             verification on)"
        );
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        tracing::debug!(
            "NATS TLS enabled (rustls/ring, certificate verification disabled for Prefer/Require)"
        );
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertVerification))
            .with_no_client_auth()
    };
    Ok(Arc::new(config))
}

/// Certificate verifier that accepts every certificate for `Prefer`/`Require` TLS modes.
///
/// Deliberately never used for [`TlsMode::VerifyFull`].
#[derive(Debug)]
struct NoCertVerification;

impl ServerCertVerifier for NoCertVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_plan_rejects_disable_when_server_requires_tls() {
        let err = plan_tls(TlsMode::Disable, true, false).unwrap_err();
        assert!(matches!(err, CoreError::Connection(_)));
        assert_eq!(
            plan_tls(TlsMode::Disable, false, true).unwrap(),
            TlsPlan::Plain
        );
    }

    #[test]
    fn tls_plan_prefers_tls_only_when_offered() {
        assert_eq!(
            plan_tls(TlsMode::Prefer, false, false).unwrap(),
            TlsPlan::Plain
        );
        assert_eq!(
            plan_tls(TlsMode::Prefer, true, false).unwrap(),
            TlsPlan::Tls { verify: false }
        );
        assert_eq!(
            plan_tls(TlsMode::Prefer, false, true).unwrap(),
            TlsPlan::Tls { verify: false }
        );
    }

    #[test]
    fn tls_plan_requires_tls_and_verifies_full_when_requested() {
        assert_eq!(
            plan_tls(TlsMode::Require, false, false).unwrap(),
            TlsPlan::Tls { verify: false }
        );
        assert_eq!(
            plan_tls(TlsMode::VerifyFull, false, false).unwrap(),
            TlsPlan::Tls { verify: true }
        );
    }

    #[test]
    fn tls_configs_build_with_ring() {
        assert!(tls_config(false).is_ok());
        match tls_config(true) {
            Ok(_) => {}
            Err(err) => assert!(matches!(err, CoreError::Internal(_)), "{err:?}"),
        }
    }

    #[test]
    fn server_name_accepts_dns_and_ip() {
        assert!(matches!(
            server_name("127.0.0.1").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("localhost").unwrap(),
            ServerName::DnsName(_)
        ));
    }
}
