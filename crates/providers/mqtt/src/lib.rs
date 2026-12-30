//! MQTT 3.1.1 [`QueueProvider`](anvil_core::QueueProvider) for Anvil.
//!
//! The crate contains a small, dependency-free MQTT client built directly on
//! `tokio::net::TcpStream` with optional TLS through `tokio-rustls` + `rustls` (ring only):
//!
//! - [`codec`] encodes and decodes MQTT 3.1.1 control packets with bounded lengths.
//! - [`config`] resolves endpoints, topics and authentication metadata without touching secrets.
//! - [`provider`] lazily opens the broker session, tests connectivity, publishes QoS 0 messages,
//!   and peeks live messages by subscribing to a topic filter for a short bounded window.
//! - [`factory`] implements [`anvil_core::ProviderFactory`] for
//!   [`anvil_core::ServiceKind::Mqtt`].

pub mod codec;
pub mod config;
pub mod factory;
pub mod provider;
mod tls;

pub use config::{DEFAULT_PORT, DEFAULT_VHOST, MqttAuth, MqttEndpoint, parse_topics};
pub use factory::MqttProviderFactory;
pub use provider::MqttProvider;
