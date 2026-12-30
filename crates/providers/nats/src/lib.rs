//! NATS [`QueueProvider`](anvil_core::QueueProvider) for Anvil.
//!
//! The crate implements a small NATS client protocol directly over Tokio TCP/TLS (no external
//! NATS SDK). It is split into independently tested pieces:
//!
//! - [`target`] resolves host, port, TLS mode and credentials from a profile and secret store.
//! - [`protocol`] encodes/decodes the NATS wire protocol, including headers and base64 payloads.
//! - [`session`] performs TCP/TLS negotiation, the `CONNECT`/`PING` handshake and request/reply,
//!   subscribe-peek and publish operations.
//! - [`provider`] maps NATS onto Anvil's queue capability.
//! - [`factory`] implements [`anvil_core::ProviderFactory`] for
//!   [`anvil_core::ServiceKind::Nats`].
//!
//! ## TLS policy
//!
//! - `Disable` connects in plaintext and rejects servers whose `INFO` reports `tls_required`.
//! - `Prefer` uses TLS when the server advertises/requires it (accepting self-signed certificates,
//!   matching Anvil's `Prefer`/`Require` policy in other providers) and falls back to plaintext
//!   only when the server does not require TLS.
//! - `Require` always upgrades to TLS without certificate verification.
//! - `VerifyFull` always upgrades to TLS and validates the certificate chain against platform
//!   roots and the server host name.
//!
//! Only `rustls` with the `ring` backend is used; no OpenSSL or `aws-lc` dependency is linked.

pub mod factory;
pub mod protocol;
pub mod provider;
pub mod session;
pub mod target;

pub use factory::NatsProviderFactory;
pub use provider::{DEFAULT_VHOST, NatsProvider, STREAM_LIST_SUBJECT};
pub use session::{CONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, WRITE_TIMEOUT};
pub use target::{DEFAULT_NATS_PORT, NatsAuth, NatsTarget};
