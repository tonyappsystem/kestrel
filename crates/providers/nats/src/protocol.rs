//! Minimal NATS wire-protocol framing, encoding and validation.
//!
//! Only the subset needed by Anvil is implemented: the text control lines (`INFO`, `CONNECT`,
//! `PING`/`PONG`, `+OK`, `-ERR`, `PUB`, `SUB`, `UNSUB`) plus `MSG`/`HMSG` deliveries with optional
//! headers. All parsing is incremental over an `AsyncRead`, so payloads are read by exact byte
//! count and may contain arbitrary binary data and CRLF sequences.

use anvil_core::{CoreError, CoreResult};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use uuid::Uuid;

use crate::target::NatsAuth;

/// Maximum accepted protocol line length (control lines and `INFO`/`CONNECT` payloads).
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Maximum accepted message payload or header-block length.
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Status line carried by a NATS/1.0 header block (for example `503 No Responders`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderStatus {
    /// Numeric status code.
    pub code: u16,
    /// Human readable description (may be empty).
    pub description: String,
}

/// One decoded protocol frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// Client `CONNECT {json}`.
    Connect(Value),
    /// Server `INFO {json}`.
    Info(Value),
    /// Server `MSG <subject> <sid> [reply] <len>` delivery.
    Msg {
        /// Subject the message was published to.
        subject: String,
        /// Subscription id.
        sid: String,
        /// Optional reply subject.
        reply: Option<String>,
        /// Raw message body.
        payload: Vec<u8>,
    },
    /// Server `HMSG` delivery with a NATS/1.0 header block.
    HMsg {
        /// Subject the message was published to.
        subject: String,
        /// Subscription id.
        sid: String,
        /// Optional reply subject.
        reply: Option<String>,
        /// Header pairs parsed from the header block.
        headers: Vec<(String, String)>,
        /// Optional status line parsed from the header block.
        status: Option<HeaderStatus>,
        /// Raw message body.
        payload: Vec<u8>,
    },
    /// Client `PUB` publish request.
    Pub {
        /// Target subject.
        subject: String,
        /// Optional reply subject.
        reply: Option<String>,
        /// Raw message body.
        payload: Vec<u8>,
    },
    /// Client `HMSG` publish request with headers.
    HMsgPublish {
        /// Target subject.
        subject: String,
        /// Header pairs sent with the message.
        headers: Vec<(String, String)>,
        /// Raw message body.
        payload: Vec<u8>,
    },
    /// Client `SUB` subscription.
    Sub {
        /// Subject or pattern subscribed to.
        subject: String,
        /// Subscription id as sent on the wire.
        sid: String,
    },
    /// Client `UNSUB`.
    Unsub {
        /// Subscription id.
        sid: String,
    },
    /// `PING`.
    Ping,
    /// `PONG`.
    Pong,
    /// `+OK`.
    Ok,
    /// `-ERR <message>`.
    Err(String),
    /// Any protocol line not understood by this client.
    Unknown(String),
}

/// Reads NATS frames from a buffered async stream.
pub struct FrameReader<R> {
    inner: BufReader<R>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// Wraps `reader` with a protocol parser.
    pub fn new(reader: R) -> Self {
        Self {
            inner: BufReader::new(reader),
        }
    }

    /// Reads the next complete protocol frame.
    pub async fn read_frame(&mut self) -> CoreResult<Frame> {
        loop {
            let mut line = Vec::new();
            let read = self
                .inner
                .read_until(b'\n', &mut line)
                .await
                .map_err(|err| CoreError::Connection(format!("failed to read from NATS: {err}")))?;
            if read == 0 {
                return Err(CoreError::Connection("NATS connection closed".to_string()));
            }
            if line.len() > MAX_LINE_BYTES {
                return Err(CoreError::Provider(
                    "NATS protocol line exceeds maximum length".to_string(),
                ));
            }
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            let line = String::from_utf8(line).map_err(|_| {
                CoreError::Provider("NATS protocol line is not valid UTF-8".to_string())
            })?;
            if line.trim().is_empty() {
                continue;
            }

            let (verb, rest) = match line.split_once(' ') {
                Some((verb, rest)) => (verb, rest.trim_start()),
                None => (line.as_str(), ""),
            };

            match verb {
                "CONNECT" => return parse_json(rest).map(Frame::Connect),
                "INFO" => return parse_json(rest).map(Frame::Info),
                "MSG" => return self.read_msg(rest).await,
                "HMSG" => return self.read_hmsg(rest).await,
                "PUB" => return self.read_pub(rest).await,
                "SUB" => {
                    let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
                    return match tokens.as_slice() {
                        [subject, sid] | [subject, _, sid] => Ok(Frame::Sub {
                            subject: (*subject).to_string(),
                            sid: (*sid).to_string(),
                        }),
                        _ => Err(CoreError::Provider(format!(
                            "malformed NATS SUB line: {line}"
                        ))),
                    };
                }
                "UNSUB" => {
                    let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
                    return match tokens.as_slice() {
                        [sid, ..] => Ok(Frame::Unsub {
                            sid: (*sid).to_string(),
                        }),
                        [] => Err(CoreError::Provider(format!(
                            "malformed NATS UNSUB line: {line}"
                        ))),
                    };
                }
                "PING" => return Ok(Frame::Ping),
                "PONG" => return Ok(Frame::Pong),
                "+OK" => return Ok(Frame::Ok),
                "-ERR" => {
                    let message = rest.trim().trim_matches('\'').trim().to_string();
                    return Ok(Frame::Err(message));
                }
                _ => return Ok(Frame::Unknown(line)),
            }
        }
    }

    async fn read_msg(&mut self, rest: &str) -> CoreResult<Frame> {
        let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
        let (subject, sid, reply, len) = match tokens.as_slice() {
            [subject, sid, len] => (*subject, *sid, None, parse_len(len)?),
            [subject, sid, reply, len] => (*subject, *sid, Some(*reply), parse_len(len)?),
            _ => {
                return Err(CoreError::Provider(format!(
                    "malformed NATS MSG line: {rest}"
                )));
            }
        };
        if len > MAX_PAYLOAD_BYTES {
            return Err(CoreError::Provider(
                "NATS message exceeds maximum payload length".to_string(),
            ));
        }
        let payload = read_exact(&mut self.inner, len).await?;
        read_crlf(&mut self.inner).await?;
        Ok(Frame::Msg {
            subject: subject.to_string(),
            sid: sid.to_string(),
            reply: reply.map(str::to_string),
            payload,
        })
    }

    async fn read_hmsg(&mut self, rest: &str) -> CoreResult<Frame> {
        let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
        match tokens.as_slice() {
            [subject, hdr_len, total_len] => {
                let (hdr_len, total_len) = (parse_len(hdr_len)?, parse_len(total_len)?);
                let (headers, _status, payload) =
                    read_header_and_payload(&mut self.inner, hdr_len, total_len).await?;
                Ok(Frame::HMsgPublish {
                    subject: (*subject).to_string(),
                    headers,
                    payload,
                })
            }
            [subject, sid, hdr_len, total_len] | [subject, sid, _, hdr_len, total_len] => {
                let reply = match tokens.as_slice() {
                    [_, _, reply, _, _] => Some((*reply).to_string()),
                    _ => None,
                };
                let (hdr_len, total_len) = (parse_len(hdr_len)?, parse_len(total_len)?);
                let (headers, status, payload) =
                    read_header_and_payload(&mut self.inner, hdr_len, total_len).await?;
                Ok(Frame::HMsg {
                    subject: (*subject).to_string(),
                    sid: (*sid).to_string(),
                    reply,
                    headers,
                    status,
                    payload,
                })
            }
            _ => Err(CoreError::Provider(format!(
                "malformed NATS HMSG line: {rest}"
            ))),
        }
    }

    async fn read_pub(&mut self, rest: &str) -> CoreResult<Frame> {
        let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
        let (subject, reply, len) = match tokens.as_slice() {
            [subject, len] => (*subject, None, parse_len(len)?),
            [subject, reply, len] => (*subject, Some(*reply), parse_len(len)?),
            _ => {
                return Err(CoreError::Provider(format!(
                    "malformed NATS PUB line: {rest}"
                )));
            }
        };
        if len > MAX_PAYLOAD_BYTES {
            return Err(CoreError::Provider(
                "NATS message exceeds maximum payload length".to_string(),
            ));
        }
        let payload = read_exact(&mut self.inner, len).await?;
        read_crlf(&mut self.inner).await?;
        Ok(Frame::Pub {
            subject: subject.to_string(),
            reply: reply.map(str::to_string),
            payload,
        })
    }
}

fn parse_json(rest: &str) -> CoreResult<Value> {
    serde_json::from_str(rest)
        .map_err(|err| CoreError::Provider(format!("invalid JSON in NATS protocol line: {err}")))
}

fn parse_len(token: &str) -> CoreResult<usize> {
    token
        .parse::<usize>()
        .map_err(|_| CoreError::Provider(format!("invalid NATS payload length `{token}`")))
}

async fn read_exact<R: AsyncRead + Unpin>(reader: &mut R, len: usize) -> CoreResult<Vec<u8>> {
    let mut buffer = vec![0u8; len];
    reader.read_exact(&mut buffer).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            CoreError::Connection("NATS connection closed in the middle of a frame".to_string())
        } else {
            CoreError::Connection(format!("failed to read NATS frame: {err}"))
        }
    })?;
    Ok(buffer)
}

async fn read_crlf<R: AsyncRead + Unpin>(reader: &mut R) -> CoreResult<()> {
    let crlf = read_exact(reader, 2).await?;
    if crlf != b"\r\n" {
        return Err(CoreError::Provider(
            "malformed NATS frame terminator".to_string(),
        ));
    }
    Ok(())
}

async fn read_header_and_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    hdr_len: usize,
    total_len: usize,
) -> CoreResult<(Vec<(String, String)>, Option<HeaderStatus>, Vec<u8>)> {
    if hdr_len > total_len || total_len > MAX_PAYLOAD_BYTES {
        return Err(CoreError::Provider(
            "malformed NATS HMSG length fields".to_string(),
        ));
    }
    let data = read_exact(reader, total_len).await?;
    read_crlf(reader).await?;
    let (status, headers) = parse_header_block(&data[..hdr_len]);
    let payload = data[hdr_len..].to_vec();
    Ok((headers, status, payload))
}

/// Parses a NATS/1.0 header block into its optional status line and header pairs.
pub fn parse_header_block(bytes: &[u8]) -> (Option<HeaderStatus>, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split('\n').map(|line| line.trim_end_matches('\r'));
    let mut status = None;
    let mut headers = Vec::new();

    if let Some(first) = lines.next() {
        let first = first.trim();
        if let Some(rest) = first.strip_prefix("NATS/1.0") {
            let rest = rest.trim();
            if !rest.is_empty() {
                let mut parts = rest.splitn(2, ' ');
                if let Ok(code) = parts.next().unwrap_or("").parse::<u16>() {
                    status = Some(HeaderStatus {
                        code,
                        description: parts.next().unwrap_or("").trim().to_string(),
                    });
                }
            }
        } else if let Some((key, value)) = first.split_once(':') {
            headers.push((key.trim().to_string(), value.trim().to_string()));
        }
    }

    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_string(), value.trim().to_string()));
        }
    }

    (status, headers)
}

/// Validates a subject used when publishing (wildcards are not allowed).
pub fn validate_publish_subject(subject: &str) -> CoreResult<()> {
    validate_subject(subject, false)
}

/// Validates a subject or wildcard pattern used for a subscription.
pub fn validate_subscribe_subject(subject: &str) -> CoreResult<()> {
    validate_subject(subject, true)
}

fn validate_subject(subject: &str, allow_wildcards: bool) -> CoreResult<()> {
    let invalid = |reason: &str| {
        CoreError::InvalidProfile(format!("invalid NATS subject `{subject}`: {reason}"))
    };
    if subject.is_empty() {
        return Err(invalid("subject must not be empty"));
    }
    if subject.len() > 1024 {
        return Err(invalid("subject is too long"));
    }
    if subject
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid(
            "subject must not contain whitespace or control characters",
        ));
    }
    let tokens: Vec<&str> = subject.split('.').collect();
    if tokens.iter().any(|token| token.is_empty()) {
        return Err(invalid("subject tokens must not be empty"));
    }
    if !allow_wildcards && (subject.contains('*') || subject.contains('>')) {
        return Err(invalid("wildcards are not allowed when publishing"));
    }
    if allow_wildcards {
        for (index, token) in tokens.iter().enumerate() {
            if token.contains('*') && *token != "*" {
                return Err(invalid("`*` must occupy a whole token"));
            }
            if token.contains('>') && (*token != ">" || index + 1 != tokens.len()) {
                return Err(invalid("`>` must be the last token"));
            }
        }
    }
    Ok(())
}

/// Validates user-supplied headers so they cannot inject extra protocol lines.
pub fn validate_headers(headers: &[(String, String)]) -> CoreResult<()> {
    for (key, value) in headers {
        if key.is_empty()
            || key.contains(':')
            || key.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(CoreError::InvalidProfile(format!(
                "invalid NATS header name `{key}`"
            )));
        }
        if value.contains(['\r', '\n']) {
            return Err(CoreError::InvalidProfile(format!(
                "invalid NATS header value for `{key}`: line breaks are not allowed"
            )));
        }
    }
    Ok(())
}

/// Builds the JSON body of a NATS `CONNECT` frame.
pub fn connect_json(auth: &NatsAuth, tls_required: bool, client_id: Uuid) -> CoreResult<String> {
    let mut map = serde_json::Map::new();
    map.insert("verbose".to_string(), Value::Bool(false));
    map.insert("pedantic".to_string(), Value::Bool(false));
    map.insert("tls_required".to_string(), Value::Bool(tls_required));
    map.insert("protocol".to_string(), Value::from(1));
    map.insert("name".to_string(), Value::String(client_id.to_string()));
    map.insert("lang".to_string(), Value::String("anvil".to_string()));
    map.insert(
        "version".to_string(),
        Value::String(env!("CARGO_PKG_VERSION").to_string()),
    );
    map.insert("headers".to_string(), Value::Bool(true));
    map.insert("no_responders".to_string(), Value::Bool(true));
    match auth {
        NatsAuth::None => {}
        NatsAuth::UserPass { username, password } => {
            map.insert("user".to_string(), Value::String(username.clone()));
            map.insert("pass".to_string(), Value::String(password.clone()));
        }
        NatsAuth::Token(token) => {
            map.insert("auth_token".to_string(), Value::String(token.clone()));
        }
    }
    serde_json::to_string(&Value::Object(map))
        .map_err(|err| CoreError::Internal(format!("failed to encode NATS CONNECT: {err}")))
}

/// Builds a complete `CONNECT` protocol line, including the trailing CRLF.
pub fn encode_connect(auth: &NatsAuth, tls_required: bool, client_id: Uuid) -> CoreResult<String> {
    Ok(format!(
        "CONNECT {}\r\n",
        connect_json(auth, tls_required, client_id)?
    ))
}

/// Builds a `SUB` protocol line.
pub fn encode_sub(subject: &str, sid: &str) -> CoreResult<String> {
    validate_subscribe_subject(subject)?;
    Ok(format!("SUB {subject} {sid}\r\n"))
}

/// Builds an `UNSUB` protocol line.
pub fn encode_unsub(sid: &str) -> String {
    format!("UNSUB {sid}\r\n")
}

/// Builds a `PUB` frame (control line, payload and trailing CRLF).
pub fn encode_pub(subject: &str, reply: Option<&str>, payload: &[u8]) -> CoreResult<Vec<u8>> {
    validate_publish_subject(subject)?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(CoreError::InvalidProfile(
            "NATS message exceeds maximum payload length".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(payload.len() + subject.len() + 32);
    match reply {
        Some(reply) => {
            validate_publish_subject(reply)?;
            out.extend_from_slice(
                format!("PUB {subject} {reply} {}\r\n", payload.len()).as_bytes(),
            );
        }
        None => {
            out.extend_from_slice(format!("PUB {subject} {}\r\n", payload.len()).as_bytes());
        }
    }
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\r\n");
    Ok(out)
}

/// Builds an `HMSG` publish frame carrying a NATS/1.0 header block.
pub fn encode_hmsg_publish(
    subject: &str,
    headers: &[(String, String)],
    payload: &[u8],
) -> CoreResult<Vec<u8>> {
    validate_publish_subject(subject)?;
    validate_headers(headers)?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(CoreError::InvalidProfile(
            "NATS message exceeds maximum payload length".to_string(),
        ));
    }
    let mut block = String::from("NATS/1.0\r\n");
    for (key, value) in headers {
        block.push_str(key);
        block.push_str(": ");
        block.push_str(value);
        block.push_str("\r\n");
    }
    block.push_str("\r\n");
    let header_bytes = block.as_bytes();
    let total = header_bytes.len() + payload.len();

    let mut out = Vec::with_capacity(total + subject.len() + 32);
    out.extend_from_slice(format!("HMSG {subject} {} {total}\r\n", header_bytes.len()).as_bytes());
    out.extend_from_slice(header_bytes);
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\r\n");
    Ok(out)
}

/// Maps a server `-ERR` message to [`CoreError`], putting permission problems in `Auth`.
pub fn map_server_error(message: &str) -> CoreError {
    let message = message.trim().trim_matches('\'').trim();
    let lower = message.to_ascii_lowercase();
    if lower.contains("authorization")
        || lower.contains("authentication")
        || lower.contains("permissions violation")
        || lower.contains("access violation")
    {
        CoreError::Auth(format!("NATS: {message}"))
    } else {
        CoreError::Provider(format!("NATS: {message}"))
    }
}

/// Encodes bytes as standard base64 with padding (used for non-UTF-8 payloads).
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parses_msg_and_hmsg_frames() {
        let header_one = b"NATS/1.0\r\nX-Test: one\r\n\r\n";
        let header_503 = b"NATS/1.0 503 No Responders\r\n\r\n";
        let bytes = format!(
            "INFO {{\"server_id\":\"abc\",\"tls_required\":false}}\r\n\
             PING\r\n\
             PONG\r\n\
             +OK\r\n\
             -ERR 'Permissions Violation for Publish to foo'\r\n\
             MSG events 1 reply.to 5\r\nhello\r\n\
             HMSG events 2 {} {}\r\n{}{}\r\n\
             HMSG events 3 {} {}\r\n{}\r\n",
            header_one.len(),
            header_one.len() + 5,
            String::from_utf8_lossy(header_one),
            "world",
            header_503.len(),
            header_503.len(),
            String::from_utf8_lossy(header_503),
        );
        let mut reader = FrameReader::new(bytes.as_bytes());
        assert!(matches!(reader.read_frame().await.unwrap(), Frame::Info(_)));
        assert_eq!(reader.read_frame().await.unwrap(), Frame::Ping);
        assert_eq!(reader.read_frame().await.unwrap(), Frame::Pong);
        assert_eq!(reader.read_frame().await.unwrap(), Frame::Ok);
        match reader.read_frame().await.unwrap() {
            Frame::Err(message) => {
                assert!(message.contains("Permissions Violation"));
                assert!(matches!(map_server_error(&message), CoreError::Auth(_)));
            }
            other => panic!("expected ERR, got {other:?}"),
        }
        assert_eq!(
            reader.read_frame().await.unwrap(),
            Frame::Msg {
                subject: "events".to_string(),
                sid: "1".to_string(),
                reply: Some("reply.to".to_string()),
                payload: b"hello".to_vec(),
            }
        );
        let hmsg = reader.read_frame().await.unwrap();
        match hmsg {
            Frame::HMsg {
                subject,
                sid,
                reply,
                headers,
                status,
                payload,
            } => {
                assert_eq!(subject, "events");
                assert_eq!(sid, "2");
                assert_eq!(reply, None);
                assert_eq!(headers, vec![("X-Test".to_string(), "one".to_string())]);
                assert_eq!(status, None);
                assert_eq!(payload, b"world".to_vec());
            }
            other => panic!("expected HMSG, got {other:?}"),
        }
        match reader.read_frame().await.unwrap() {
            Frame::HMsg {
                status, payload, ..
            } => {
                assert_eq!(
                    status,
                    Some(HeaderStatus {
                        code: 503,
                        description: "No Responders".to_string(),
                    })
                );
                assert!(payload.is_empty());
            }
            other => panic!("expected HMSG, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn parses_client_frames_for_tests_and_servers() {
        let header = b"NATS/1.0\r\nA: b\r\n\r\n";
        let bytes = format!(
            "CONNECT {{\"verbose\":false,\"protocol\":1}}\r\n\
             SUB foo sid1\r\n\
             UNSUB sid1\r\n\
             PUB foo 3\r\nabc\r\n\
             PUB foo reply.inbox 0\r\n\r\n\
             HMSG foo {} {}\r\n{}{}\r\n",
            header.len(),
            header.len() + 3,
            String::from_utf8_lossy(header),
            "xyz",
        );
        let mut reader = FrameReader::new(bytes.as_bytes());
        assert!(matches!(
            reader.read_frame().await.unwrap(),
            Frame::Connect(_)
        ));
        assert_eq!(
            reader.read_frame().await.unwrap(),
            Frame::Sub {
                subject: "foo".to_string(),
                sid: "sid1".to_string(),
            }
        );
        assert_eq!(
            reader.read_frame().await.unwrap(),
            Frame::Unsub {
                sid: "sid1".to_string(),
            }
        );
        assert_eq!(
            reader.read_frame().await.unwrap(),
            Frame::Pub {
                subject: "foo".to_string(),
                reply: None,
                payload: b"abc".to_vec(),
            }
        );
        assert_eq!(
            reader.read_frame().await.unwrap(),
            Frame::Pub {
                subject: "foo".to_string(),
                reply: Some("reply.inbox".to_string()),
                payload: Vec::new(),
            }
        );
        assert_eq!(
            reader.read_frame().await.unwrap(),
            Frame::HMsgPublish {
                subject: "foo".to_string(),
                headers: vec![("A".to_string(), "b".to_string())],
                payload: b"xyz".to_vec(),
            }
        );
    }

    #[test]
    fn connect_payload_reflects_auth_and_client_options() {
        let id = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let none = connect_json(&NatsAuth::None, false, id).unwrap();
        let value: Value = serde_json::from_str(&none).unwrap();
        assert_eq!(value["verbose"], false);
        assert_eq!(value["pedantic"], false);
        assert_eq!(value["protocol"], 1);
        assert_eq!(value["name"], id.to_string());
        assert_eq!(value["tls_required"], false);
        assert!(value.get("user").is_none());
        assert!(value.get("pass").is_none());
        assert!(value.get("auth_token").is_none());

        let creds = connect_json(
            &NatsAuth::UserPass {
                username: "user".to_string(),
                password: "pass".to_string(),
            },
            true,
            id,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&creds).unwrap();
        assert_eq!(value["user"], "user");
        assert_eq!(value["pass"], "pass");
        assert_eq!(value["tls_required"], true);
        assert!(value.get("auth_token").is_none());

        let token = connect_json(&NatsAuth::Token("tok".to_string()), false, id).unwrap();
        let value: Value = serde_json::from_str(&token).unwrap();
        assert_eq!(value["auth_token"], "tok");
        assert!(value.get("user").is_none());
    }

    #[test]
    fn encode_connect_has_line_terminator() {
        let line = encode_connect(&NatsAuth::None, false, Uuid::nil()).unwrap();
        assert!(line.starts_with("CONNECT {"));
        assert!(line.ends_with("}\r\n"));
    }

    #[test]
    fn encodes_pub_and_hmsg() {
        let pub_frame = encode_pub("orders.created", None, b"hello").unwrap();
        assert_eq!(pub_frame, b"PUB orders.created 5\r\nhello\r\n");

        let pub_reply = encode_pub("orders.created", Some("_INBOX.1"), b"{}").unwrap();
        assert_eq!(pub_reply, b"PUB orders.created _INBOX.1 2\r\n{}\r\n");

        let hmsg = encode_hmsg_publish(
            "orders.created",
            &[("X-Trace".to_string(), "abc".to_string())],
            b"body",
        )
        .unwrap();
        let header = b"NATS/1.0\r\nX-Trace: abc\r\n\r\n";
        let expected = format!(
            "HMSG orders.created {} {}\r\n",
            header.len(),
            header.len() + 4
        );
        let mut expected_bytes = expected.into_bytes();
        expected_bytes.extend_from_slice(header);
        expected_bytes.extend_from_slice(b"body\r\n");
        assert_eq!(hmsg, expected_bytes);
    }

    #[test]
    fn rejects_invalid_subjects_and_headers() {
        assert!(validate_publish_subject("orders.created").is_ok());
        assert!(validate_publish_subject("").is_err());
        assert!(validate_publish_subject("orders..created").is_err());
        assert!(validate_publish_subject("orders.*").is_err());
        assert!(validate_publish_subject("orders.>").is_err());
        assert!(validate_publish_subject("orders created").is_err());
        assert!(validate_subscribe_subject("orders.*").is_ok());
        assert!(validate_subscribe_subject("orders.>").is_ok());
        assert!(validate_subscribe_subject("orders.>.tail").is_err());
        assert!(validate_headers(&[("X".to_string(), "ok".to_string())]).is_ok());
        assert!(validate_headers(&[("X".to_string(), "bad\r\nInjected: 1".to_string())]).is_err());
        assert!(validate_headers(&[("Bad Name".to_string(), "v".to_string())]).is_err());
        assert!(encode_pub("bad subject", None, b"x").is_err());
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xfe]), "//4=");
    }

    #[test]
    fn server_errors_map_to_auth_or_provider() {
        assert!(matches!(
            map_server_error("Authorization Violation"),
            CoreError::Auth(_)
        ));
        assert!(matches!(
            map_server_error("Permissions Violation for Publish"),
            CoreError::Auth(_)
        ));
        assert!(matches!(
            map_server_error("Maximum Payload Violation"),
            CoreError::Provider(_)
        ));
    }

    #[test]
    fn truncated_frame_is_connection_error() {
        let mut reader = FrameReader::new(&b"MSG foo 1 10\r\nabc"[..]);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let mut read = std::pin::pin!(reader.read_frame());
        match std::future::Future::poll(read.as_mut(), &mut cx) {
            std::task::Poll::Ready(Err(CoreError::Connection(_))) => {}
            other => panic!("expected connection error, got {other:?}"),
        }
    }
}
