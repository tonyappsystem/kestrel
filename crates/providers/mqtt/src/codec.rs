//! Minimal MQTT 3.1.1 packet encoder and decoder.
//!
//! Anvil speaks the small subset of MQTT needed to test a connection, subscribe to a topic
//! filter for a bounded peek window, publish QoS 0 messages and unsubscribe. The codec validates
//! every length before allocating or indexing so malformed or hostile broker frames are rejected
//! with a bounded amount of memory.

use std::fmt;

use anvil_core::{CoreError, CoreResult};

/// CONNECT packet type.
pub const PACKET_CONNECT: u8 = 1;
/// CONNACK packet type.
pub const PACKET_CONNACK: u8 = 2;
/// PUBLISH packet type.
pub const PACKET_PUBLISH: u8 = 3;
/// PUBACK packet type.
pub const PACKET_PUBACK: u8 = 4;
/// SUBSCRIBE packet type.
pub const PACKET_SUBSCRIBE: u8 = 8;
/// SUBACK packet type.
pub const PACKET_SUBACK: u8 = 9;
/// UNSUBSCRIBE packet type.
pub const PACKET_UNSUBSCRIBE: u8 = 10;
/// UNSUBACK packet type.
pub const PACKET_UNSUBACK: u8 = 11;
/// PINGREQ packet type.
pub const PACKET_PINGREQ: u8 = 12;
/// PINGRESP packet type.
pub const PACKET_PINGRESP: u8 = 13;
/// DISCONNECT packet type.
pub const PACKET_DISCONNECT: u8 = 14;

/// Largest MQTT remaining length representable by the 4-byte variable length encoding.
pub const MQTT_MAX_REMAINING_LENGTH: usize = 268_435_455;

/// Safety cap applied to every incoming and outgoing packet.
///
/// MQTT's wire format permits up to 256 MiB, which is far too much to buffer accidentally during
/// a peek or handshake. 16 MiB is generous for telemetry messages while keeping a single frame
/// bounded in memory.
pub const MAX_PACKET_SIZE: usize = 16 * 1024 * 1024;

fn protocol_error(message: impl Into<String>) -> CoreError {
    CoreError::Connection(format!("MQTT protocol error: {}", message.into()))
}

fn encode_error(message: impl Into<String>) -> CoreError {
    CoreError::Provider(format!("invalid MQTT packet: {}", message.into()))
}

/// One raw MQTT control packet with its fixed header decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPacket {
    /// MQTT packet type (upper nibble of the fixed header).
    pub packet_type: u8,
    /// Fixed-header flags (lower nibble).
    pub flags: u8,
    /// Variable header plus payload bytes.
    pub body: Vec<u8>,
}

/// Encodes MQTT's variable-length "remaining length" field.
pub fn encode_remaining_length(mut value: usize, out: &mut Vec<u8>) -> CoreResult<()> {
    if value > MQTT_MAX_REMAINING_LENGTH {
        return Err(encode_error(format!(
            "remaining length {value} exceeds the MQTT maximum of {MQTT_MAX_REMAINING_LENGTH}"
        )));
    }
    loop {
        let mut byte = (value % 128) as u8;
        value /= 128;
        if value > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
    Ok(())
}

/// Decodes MQTT's variable-length "remaining length" field.
///
/// Returns `Ok(None)` when the buffer ends before the field terminates. The second tuple element
/// is the number of bytes consumed from the slice.
pub fn decode_remaining_length(bytes: &[u8]) -> CoreResult<Option<(usize, usize)>> {
    let mut value = 0usize;
    let mut multiplier = 1usize;
    for (index, &byte) in bytes.iter().take(4).enumerate() {
        value += usize::from(byte & 0x7f) * multiplier;
        if byte & 0x80 == 0 {
            return Ok(Some((value, index + 1)));
        }
        multiplier *= 128;
    }
    if bytes.len() < 4 {
        return Ok(None);
    }
    Err(protocol_error("malformed remaining length field"))
}

/// Wraps `body` in an MQTT fixed header.
pub fn encode_frame(packet_type: u8, flags: u8, body: &[u8]) -> CoreResult<Vec<u8>> {
    if !(1..=14).contains(&packet_type) {
        return Err(encode_error(format!(
            "unsupported packet type {packet_type}"
        )));
    }
    if body.len() > MAX_PACKET_SIZE {
        return Err(encode_error(format!(
            "packet body of {} bytes exceeds the {MAX_PACKET_SIZE}-byte limit",
            body.len()
        )));
    }
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push((packet_type << 4) | (flags & 0x0f));
    encode_remaining_length(body.len(), &mut out)?;
    out.extend_from_slice(body);
    Ok(out)
}

/// Tries to parse one complete frame from the front of `buffer`.
///
/// Returns `Ok(None)` when more bytes are needed. On success the second tuple element is the
/// number of bytes consumed from `buffer`.
pub fn parse_frame(
    buffer: &[u8],
    max_packet_size: usize,
) -> CoreResult<Option<(RawPacket, usize)>> {
    let Some(&header) = buffer.first() else {
        return Ok(None);
    };
    let packet_type = header >> 4;
    let flags = header & 0x0f;
    if packet_type == 0 || packet_type == 15 {
        return Err(protocol_error(format!(
            "invalid fixed header packet type {packet_type}"
        )));
    }
    let Some((remaining, length_bytes)) = decode_remaining_length(&buffer[1..])? else {
        return Ok(None);
    };
    if remaining > max_packet_size {
        return Err(protocol_error(format!(
            "packet of {remaining} bytes exceeds the {max_packet_size}-byte limit"
        )));
    }
    let header_len = 1 + length_bytes;
    let total = header_len
        .checked_add(remaining)
        .ok_or_else(|| protocol_error("packet length overflow"))?;
    if buffer.len() < total {
        return Ok(None);
    }
    let body = buffer[header_len..total].to_vec();
    Ok(Some((
        RawPacket {
            packet_type,
            flags,
            body,
        },
        total,
    )))
}

fn write_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn read_u16(body: &[u8], offset: usize) -> CoreResult<(u16, usize)> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| protocol_error("offset overflow"))?;
    if body.len() < end {
        return Err(protocol_error("truncated 16-bit field"));
    }
    Ok((u16::from_be_bytes([body[offset], body[offset + 1]]), end))
}

fn encode_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> CoreResult<()> {
    let len = u16::try_from(bytes.len())
        .map_err(|_| encode_error("field exceeds the 65535-byte MQTT length limit"))?;
    write_u16(out, len);
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_string(out: &mut Vec<u8>, value: &str) -> CoreResult<()> {
    encode_bytes(out, value.as_bytes())
}

fn read_bytes(body: &[u8], offset: usize) -> CoreResult<(Vec<u8>, usize)> {
    let (len, mut offset) = read_u16(body, offset)?;
    let end = offset
        .checked_add(usize::from(len))
        .ok_or_else(|| protocol_error("field length overflow"))?;
    if body.len() < end {
        return Err(protocol_error("truncated length-prefixed field"));
    }
    let bytes = body[offset..end].to_vec();
    offset = end;
    Ok((bytes, offset))
}

fn read_string(body: &[u8], offset: usize) -> CoreResult<(String, usize)> {
    let (bytes, offset) = read_bytes(body, offset)?;
    let value =
        String::from_utf8(bytes).map_err(|_| protocol_error("invalid UTF-8 string field"))?;
    Ok((value, offset))
}

/// CONNECT packet contents.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectPacket {
    /// Client identifier.
    pub client_id: String,
    /// Optional user name.
    pub username: Option<String>,
    /// Optional password bytes.
    pub password: Option<Vec<u8>>,
    /// Keep-alive interval in seconds.
    pub keep_alive: u16,
    /// Clean-session flag.
    pub clean_session: bool,
}

impl fmt::Debug for ConnectPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectPacket")
            .field("client_id", &self.client_id)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("keep_alive", &self.keep_alive)
            .field("clean_session", &self.clean_session)
            .finish()
    }
}

/// Encodes a CONNECT packet (protocol name `MQTT`, level 4).
pub fn encode_connect(packet: &ConnectPacket) -> CoreResult<Vec<u8>> {
    if packet.client_id.is_empty() {
        return Err(encode_error("client_id must not be empty"));
    }
    let has_password = packet.password.is_some();
    let has_username = packet.username.is_some() || has_password;

    let mut body = Vec::new();
    // Protocol Name "MQTT" and Protocol Level 4 (MQTT 3.1.1).
    encode_string(&mut body, "MQTT")?;
    body.push(4);

    let mut flags = 0u8;
    if packet.clean_session {
        flags |= 0x02;
    }
    if has_username {
        flags |= 0x80;
    }
    if has_password {
        flags |= 0x40;
    }
    body.push(flags);
    write_u16(&mut body, packet.keep_alive);

    encode_string(&mut body, &packet.client_id)?;
    if has_username {
        encode_string(&mut body, packet.username.as_deref().unwrap_or(""))?;
    }
    if let Some(password) = &packet.password {
        encode_bytes(&mut body, password)?;
    }

    encode_frame(PACKET_CONNECT, 0, &body)
}

/// Parses a CONNECT packet. Used by local mock brokers in tests and by protocol validation.
pub fn parse_connect(raw: &RawPacket) -> CoreResult<ConnectPacket> {
    if raw.packet_type != PACKET_CONNECT || raw.flags != 0 {
        return Err(protocol_error("invalid CONNECT fixed header"));
    }
    let (protocol_name, mut offset) = read_string(&raw.body, 0)?;
    if protocol_name != "MQTT" {
        return Err(protocol_error(format!(
            "unsupported protocol name `{protocol_name}`"
        )));
    }
    if raw.body.len() < offset + 1 {
        return Err(protocol_error("truncated CONNECT protocol level"));
    }
    let level = raw.body[offset];
    offset += 1;
    if level != 4 {
        return Err(protocol_error(format!(
            "unsupported MQTT protocol level {level}"
        )));
    }
    if raw.body.len() < offset + 3 {
        return Err(protocol_error("truncated CONNECT variable header"));
    }
    let flags = raw.body[offset];
    offset += 1;
    if flags & 0x01 != 0 {
        return Err(protocol_error("CONNECT reserved flag is set"));
    }
    if flags & 0x04 != 0 {
        return Err(protocol_error("CONNECT will flag is not supported"));
    }
    let clean_session = flags & 0x02 != 0;
    let keep_alive = u16::from_be_bytes([raw.body[offset], raw.body[offset + 1]]);
    offset += 2;

    let (client_id, next) = read_string(&raw.body, offset)?;
    offset = next;
    let username = if flags & 0x80 != 0 {
        let (username, next) = read_string(&raw.body, offset)?;
        offset = next;
        Some(username)
    } else {
        None
    };
    let password = if flags & 0x40 != 0 {
        let (password, next) = read_bytes(&raw.body, offset)?;
        offset = next;
        Some(password)
    } else {
        None
    };
    if offset != raw.body.len() {
        return Err(protocol_error("trailing bytes after CONNECT payload"));
    }

    Ok(ConnectPacket {
        client_id,
        username,
        password,
        keep_alive,
        clean_session,
    })
}

/// CONNACK packet contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnAck {
    /// Session-present flag.
    pub session_present: bool,
    /// CONNACK return code (0 means accepted).
    pub return_code: u8,
}

/// Parses a CONNACK packet.
pub fn parse_connack(raw: &RawPacket) -> CoreResult<ConnAck> {
    if raw.packet_type != PACKET_CONNACK || raw.flags != 0 {
        return Err(protocol_error("invalid CONNACK fixed header"));
    }
    if raw.body.len() != 2 {
        return Err(protocol_error("CONNACK must carry exactly two bytes"));
    }
    if raw.body[0] & 0xfe != 0 {
        return Err(protocol_error("CONNACK reserved acknowledge flags are set"));
    }
    let return_code = raw.body[1];
    if return_code > 5 {
        return Err(protocol_error(format!(
            "unknown CONNACK return code {return_code}"
        )));
    }
    Ok(ConnAck {
        session_present: raw.body[0] & 0x01 != 0,
        return_code,
    })
}

/// Encodes a CONNACK packet.
pub fn encode_connack(session_present: bool, return_code: u8) -> CoreResult<Vec<u8>> {
    let flags = u8::from(session_present);
    encode_frame(PACKET_CONNACK, 0, &[flags, return_code])
}

/// PUBLISH packet contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishPacket {
    /// Topic name.
    pub topic: String,
    /// Application payload.
    pub payload: Vec<u8>,
    /// QoS level (0, 1 or 2).
    pub qos: u8,
    /// Duplicate delivery flag.
    pub dup: bool,
    /// Retain flag.
    pub retain: bool,
    /// Packet identifier, present when `qos > 0`.
    pub packet_id: Option<u16>,
}

fn validate_topic_name(topic: &str) -> CoreResult<()> {
    if topic.is_empty() {
        return Err(encode_error("topic must not be empty"));
    }
    if topic.contains('#') || topic.contains('+') {
        return Err(encode_error(
            "topic must not contain MQTT wildcard characters",
        ));
    }
    Ok(())
}

/// Encodes a PUBLISH packet.
pub fn encode_publish(packet: &PublishPacket) -> CoreResult<Vec<u8>> {
    validate_topic_name(&packet.topic)?;
    if packet.qos > 2 {
        return Err(encode_error(format!("invalid QoS {}", packet.qos)));
    }
    if packet.qos == 0 && packet.dup {
        return Err(encode_error("DUP must be clear for QoS 0"));
    }
    if packet.qos > 0 && packet.packet_id.is_none() {
        return Err(encode_error("packet_id is required for QoS > 0"));
    }
    if packet.qos == 0 && packet.packet_id.is_some() {
        return Err(encode_error("packet_id must be absent for QoS 0"));
    }
    if packet.packet_id == Some(0) {
        return Err(encode_error("packet_id must not be zero"));
    }

    let mut flags = (packet.qos & 0x03) << 1;
    if packet.dup {
        flags |= 0x08;
    }
    if packet.retain {
        flags |= 0x01;
    }

    let mut body = Vec::new();
    encode_string(&mut body, &packet.topic)?;
    if let Some(packet_id) = packet.packet_id {
        write_u16(&mut body, packet_id);
    }
    body.extend_from_slice(&packet.payload);
    encode_frame(PACKET_PUBLISH, flags, &body)
}

/// Parses a PUBLISH packet.
pub fn parse_publish(raw: &RawPacket) -> CoreResult<PublishPacket> {
    if raw.packet_type != PACKET_PUBLISH {
        return Err(protocol_error("invalid PUBLISH packet type"));
    }
    let dup = raw.flags & 0x08 != 0;
    let qos = (raw.flags >> 1) & 0x03;
    let retain = raw.flags & 0x01 != 0;
    if qos == 3 {
        return Err(protocol_error("PUBLISH uses reserved QoS value 3"));
    }
    if qos == 0 && dup {
        return Err(protocol_error("DUP is set on a QoS 0 PUBLISH"));
    }

    let (topic, mut offset) = read_string(&raw.body, 0)?;
    if topic.is_empty() || topic.contains('#') || topic.contains('+') {
        return Err(protocol_error(
            "PUBLISH topic name is empty or contains a wildcard",
        ));
    }
    let packet_id = if qos > 0 {
        let (id, next) = read_u16(&raw.body, offset)?;
        offset = next;
        if id == 0 {
            return Err(protocol_error("PUBLISH packet_id must not be zero"));
        }
        Some(id)
    } else {
        None
    };
    let payload = raw.body[offset..].to_vec();
    Ok(PublishPacket {
        topic,
        payload,
        qos,
        dup,
        retain,
        packet_id,
    })
}

/// SUBSCRIBE request contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeRequest {
    /// Packet identifier.
    pub packet_id: u16,
    /// Topic filter.
    pub topic_filter: String,
    /// Requested QoS level.
    pub qos: u8,
}

/// Encodes a single-topic SUBSCRIBE packet.
pub fn encode_subscribe(packet_id: u16, topic_filter: &str, qos: u8) -> CoreResult<Vec<u8>> {
    if packet_id == 0 {
        return Err(encode_error("SUBSCRIBE packet_id must not be zero"));
    }
    if topic_filter.is_empty() {
        return Err(encode_error("SUBSCRIBE topic filter must not be empty"));
    }
    if qos > 2 {
        return Err(encode_error(format!("invalid QoS {qos}")));
    }
    let mut body = Vec::new();
    write_u16(&mut body, packet_id);
    encode_string(&mut body, topic_filter)?;
    body.push(qos);
    encode_frame(PACKET_SUBSCRIBE, 0x02, &body)
}

/// Parses a SUBSCRIBE packet containing exactly one topic filter.
pub fn parse_subscribe(raw: &RawPacket) -> CoreResult<SubscribeRequest> {
    if raw.packet_type != PACKET_SUBSCRIBE || raw.flags != 0x02 {
        return Err(protocol_error("invalid SUBSCRIBE fixed header"));
    }
    let (packet_id, offset) = read_u16(&raw.body, 0)?;
    if packet_id == 0 {
        return Err(protocol_error("SUBSCRIBE packet_id must not be zero"));
    }
    let (topic_filter, offset) = read_string(&raw.body, offset)?;
    if raw.body.len() != offset + 1 {
        return Err(protocol_error(
            "SUBSCRIBE must contain exactly one topic filter",
        ));
    }
    let qos = raw.body[offset];
    if qos > 2 {
        return Err(protocol_error(format!("invalid SUBSCRIBE QoS {qos}")));
    }
    Ok(SubscribeRequest {
        packet_id,
        topic_filter,
        qos,
    })
}

/// SUBACK packet contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAck {
    /// Packet identifier echoed from SUBSCRIBE.
    pub packet_id: u16,
    /// One return code per requested topic filter (`0x80` means failure).
    pub return_codes: Vec<u8>,
}

/// Parses a SUBACK packet.
pub fn parse_suback(raw: &RawPacket) -> CoreResult<SubAck> {
    if raw.packet_type != PACKET_SUBACK || raw.flags != 0 {
        return Err(protocol_error("invalid SUBACK fixed header"));
    }
    if raw.body.len() < 3 {
        return Err(protocol_error("SUBACK is missing return codes"));
    }
    let (packet_id, _) = read_u16(&raw.body, 0)?;
    if packet_id == 0 {
        return Err(protocol_error("SUBACK packet_id must not be zero"));
    }
    let return_codes = raw.body[2..].to_vec();
    for &code in &return_codes {
        if !matches!(code, 0x00 | 0x01 | 0x02 | 0x80) {
            return Err(protocol_error(format!(
                "invalid SUBACK return code {code:#04x}"
            )));
        }
    }
    Ok(SubAck {
        packet_id,
        return_codes,
    })
}

/// Encodes a SUBACK packet.
pub fn encode_suback(packet_id: u16, return_codes: &[u8]) -> CoreResult<Vec<u8>> {
    if packet_id == 0 || return_codes.is_empty() {
        return Err(encode_error(
            "SUBACK requires a non-zero packet_id and at least one return code",
        ));
    }
    let mut body = Vec::with_capacity(2 + return_codes.len());
    write_u16(&mut body, packet_id);
    body.extend_from_slice(return_codes);
    encode_frame(PACKET_SUBACK, 0, &body)
}

/// UNSUBSCRIBE request contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubscribeRequest {
    /// Packet identifier.
    pub packet_id: u16,
    /// Topic filter.
    pub topic_filter: String,
}

/// Encodes a single-filter UNSUBSCRIBE packet.
pub fn encode_unsubscribe(packet_id: u16, topic_filter: &str) -> CoreResult<Vec<u8>> {
    if packet_id == 0 {
        return Err(encode_error("UNSUBSCRIBE packet_id must not be zero"));
    }
    if topic_filter.is_empty() {
        return Err(encode_error("UNSUBSCRIBE topic filter must not be empty"));
    }
    let mut body = Vec::new();
    write_u16(&mut body, packet_id);
    encode_string(&mut body, topic_filter)?;
    encode_frame(PACKET_UNSUBSCRIBE, 0x02, &body)
}

/// Parses an UNSUBSCRIBE packet containing exactly one topic filter.
pub fn parse_unsubscribe(raw: &RawPacket) -> CoreResult<UnsubscribeRequest> {
    if raw.packet_type != PACKET_UNSUBSCRIBE || raw.flags != 0x02 {
        return Err(protocol_error("invalid UNSUBSCRIBE fixed header"));
    }
    let (packet_id, offset) = read_u16(&raw.body, 0)?;
    if packet_id == 0 {
        return Err(protocol_error("UNSUBSCRIBE packet_id must not be zero"));
    }
    let (topic_filter, offset) = read_string(&raw.body, offset)?;
    if raw.body.len() != offset {
        return Err(protocol_error(
            "UNSUBSCRIBE must contain exactly one topic filter",
        ));
    }
    Ok(UnsubscribeRequest {
        packet_id,
        topic_filter,
    })
}

/// Parses an UNSUBACK packet and validates the echoed packet identifier.
pub fn parse_unsuback(raw: &RawPacket, expected_packet_id: u16) -> CoreResult<()> {
    if raw.packet_type != PACKET_UNSUBACK || raw.flags != 0 {
        return Err(protocol_error("invalid UNSUBACK fixed header"));
    }
    if raw.body.len() != 2 {
        return Err(protocol_error("UNSUBACK must carry exactly two bytes"));
    }
    let (packet_id, _) = read_u16(&raw.body, 0)?;
    if packet_id != expected_packet_id {
        return Err(protocol_error(format!(
            "UNSUBACK packet_id {packet_id} does not match {expected_packet_id}"
        )));
    }
    Ok(())
}

/// Encodes an UNSUBACK packet.
pub fn encode_unsuback(packet_id: u16) -> CoreResult<Vec<u8>> {
    if packet_id == 0 {
        return Err(encode_error("UNSUBACK packet_id must not be zero"));
    }
    encode_frame(PACKET_UNSUBACK, 0, &packet_id.to_be_bytes())
}

/// Encodes a PUBACK packet.
pub fn encode_puback(packet_id: u16) -> CoreResult<Vec<u8>> {
    if packet_id == 0 {
        return Err(encode_error("PUBACK packet_id must not be zero"));
    }
    encode_frame(PACKET_PUBACK, 0, &packet_id.to_be_bytes())
}

/// Encodes a PINGREQ packet.
pub fn encode_pingreq() -> Vec<u8> {
    vec![PACKET_PINGREQ << 4, 0]
}

/// Encodes a PINGRESP packet.
pub fn encode_pingresp() -> Vec<u8> {
    vec![PACKET_PINGRESP << 4, 0]
}

/// Encodes a DISCONNECT packet.
pub fn encode_disconnect() -> Vec<u8> {
    vec![PACKET_DISCONNECT << 4, 0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_length_roundtrips_at_boundaries() {
        for value in [
            0usize,
            1,
            127,
            128,
            16_383,
            16_384,
            2_097_151,
            2_097_152,
            MQTT_MAX_REMAINING_LENGTH,
        ] {
            let mut encoded = Vec::new();
            encode_remaining_length(value, &mut encoded).unwrap();
            assert!(encoded.len() <= 4, "{value} used {} bytes", encoded.len());
            let (decoded, consumed) = decode_remaining_length(&encoded).unwrap().unwrap();
            assert_eq!(decoded, value);
            assert_eq!(consumed, encoded.len());
        }
    }

    #[test]
    fn remaining_length_rejects_oversize_and_malformed_values() {
        let mut out = Vec::new();
        assert!(encode_remaining_length(MQTT_MAX_REMAINING_LENGTH + 1, &mut out).is_err());
        assert!(out.is_empty());

        // Continuation bit set on the fourth byte is malformed.
        assert!(decode_remaining_length(&[0x80, 0x80, 0x80, 0x80]).is_err());
        // Incomplete prefix returns None instead of an error.
        assert_eq!(decode_remaining_length(&[0x80]).unwrap(), None);
        assert_eq!(decode_remaining_length(&[]).unwrap(), None);
    }

    #[test]
    fn frame_parser_handles_incomplete_and_oversized_frames() {
        let packet = encode_pingreq();
        assert_eq!(
            parse_frame(&packet, MAX_PACKET_SIZE).unwrap().unwrap().0,
            RawPacket {
                packet_type: PACKET_PINGREQ,
                flags: 0,
                body: Vec::new(),
            }
        );
        assert!(
            parse_frame(&packet[..1], MAX_PACKET_SIZE)
                .unwrap()
                .is_none()
        );
        assert!(parse_frame(&[0x00, 0x00], MAX_PACKET_SIZE).is_err());

        // Remaining length 10_000 exceeds a 100-byte limit even before the body arrives.
        let mut header = vec![PACKET_PUBLISH << 4];
        encode_remaining_length(10_000, &mut header).unwrap();
        let err = parse_frame(&header, 100).unwrap_err();
        assert!(matches!(err, CoreError::Connection(_)));
    }

    #[test]
    fn connect_roundtrips_and_redacts_password_in_debug() {
        let packet = ConnectPacket {
            client_id: "anvil-test".to_string(),
            username: Some("alice".to_string()),
            password: Some(b"secret-value".to_vec()),
            keep_alive: 30,
            clean_session: true,
        };
        let bytes = encode_connect(&packet).unwrap();
        assert_eq!(bytes[0], PACKET_CONNECT << 4);
        assert!(bytes.windows(4).any(|window| window == b"MQTT"));

        let (raw, consumed) = parse_frame(&bytes, MAX_PACKET_SIZE).unwrap().unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(parse_connect(&raw).unwrap(), packet);
        assert!(!format!("{packet:?}").contains("secret-value"));
    }

    #[test]
    fn connect_without_auth_sets_no_username_or_password_flags() {
        let packet = ConnectPacket {
            client_id: "anvil-anon".to_string(),
            username: None,
            password: None,
            keep_alive: 30,
            clean_session: true,
        };
        let bytes = encode_connect(&packet).unwrap();
        // Fixed header (2 bytes) + protocol name string (6) + level (1) => flags at index 9.
        assert_eq!(bytes[9], 0x02);
        assert_eq!(
            parse_connect(&parse_frame(&bytes, MAX_PACKET_SIZE).unwrap().unwrap().0).unwrap(),
            packet
        );
    }

    #[test]
    fn publish_roundtrips_text_and_binary_payloads() {
        for packet in [
            PublishPacket {
                topic: "sensors/temp".to_string(),
                payload: b"22.5".to_vec(),
                qos: 0,
                dup: false,
                retain: true,
                packet_id: None,
            },
            PublishPacket {
                topic: "alerts".to_string(),
                payload: vec![0x00, 0xff, 0x7f],
                qos: 1,
                dup: true,
                retain: false,
                packet_id: Some(42),
            },
        ] {
            let bytes = encode_publish(&packet).unwrap();
            let (raw, consumed) = parse_frame(&bytes, MAX_PACKET_SIZE).unwrap().unwrap();
            assert_eq!(consumed, bytes.len());
            assert_eq!(parse_publish(&raw).unwrap(), packet);
        }
    }

    #[test]
    fn publish_validates_topic_qos_and_packet_id() {
        let wildcard = PublishPacket {
            topic: "sensors/#".to_string(),
            payload: Vec::new(),
            qos: 0,
            dup: false,
            retain: false,
            packet_id: None,
        };
        assert!(encode_publish(&wildcard).is_err());

        let qos_without_id = PublishPacket {
            topic: "ok".to_string(),
            payload: Vec::new(),
            qos: 1,
            dup: false,
            retain: false,
            packet_id: None,
        };
        assert!(encode_publish(&qos_without_id).is_err());
    }

    #[test]
    fn subscribe_and_suback_roundtrip() {
        let bytes = encode_subscribe(7, "sensors/+/temp", 0).unwrap();
        assert_eq!(bytes[0], (PACKET_SUBSCRIBE << 4) | 0x02);
        let (raw, _) = parse_frame(&bytes, MAX_PACKET_SIZE).unwrap().unwrap();
        assert_eq!(
            parse_subscribe(&raw).unwrap(),
            SubscribeRequest {
                packet_id: 7,
                topic_filter: "sensors/+/temp".to_string(),
                qos: 0,
            }
        );

        let ack = encode_suback(7, &[0x00]).unwrap();
        let (raw, _) = parse_frame(&ack, MAX_PACKET_SIZE).unwrap().unwrap();
        assert_eq!(
            parse_suback(&raw).unwrap(),
            SubAck {
                packet_id: 7,
                return_codes: vec![0x00],
            }
        );

        let failure = encode_suback(7, &[0x80]).unwrap();
        let (raw, _) = parse_frame(&failure, MAX_PACKET_SIZE).unwrap().unwrap();
        assert_eq!(parse_suback(&raw).unwrap().return_codes, vec![0x80]);
    }

    #[test]
    fn unsubscribe_and_connack_validate_expected_values() {
        let bytes = encode_unsubscribe(11, "sensors/#").unwrap();
        let (raw, _) = parse_frame(&bytes, MAX_PACKET_SIZE).unwrap().unwrap();
        assert_eq!(parse_unsubscribe(&raw).unwrap().topic_filter, "sensors/#");

        let ack = encode_unsuback(11).unwrap();
        let (raw, _) = parse_frame(&ack, MAX_PACKET_SIZE).unwrap().unwrap();
        parse_unsuback(&raw, 11).unwrap();
        assert!(parse_unsuback(&raw, 12).is_err());

        let connack = encode_connack(false, 5).unwrap();
        let (raw, _) = parse_frame(&connack, MAX_PACKET_SIZE).unwrap().unwrap();
        assert_eq!(
            parse_connack(&raw).unwrap(),
            ConnAck {
                session_present: false,
                return_code: 5,
            }
        );
    }
}
