//! RabbitMQ [`QueueProvider`](anvil_core::QueueProvider) for Anvil.
//!
//! Queue browsing and publishing go through the RabbitMQ management HTTP API
//! (`http://host:15672/api/...`), reusing [`anvil_provider_http`] for Basic authentication, the
//! shared rustls client and error mapping. The crate is split into small, independently tested
//! pieces:
//!
//! - [`factory`] implements [`anvil_core::ProviderFactory`] for
//!   [`anvil_core::ServiceKind::RabbitMq`].
//! - [`model`] deserializes management API records into Anvil's provider-neutral types.
//! - [`path`] builds percent-encoded endpoint paths for vhosts, queues and exchanges.
//! - [`provider`] implements the connection, queue and thin resource capabilities.
//!
//! Peeking messages uses `ack_requeue_true`, so it is allowed on read-only connections. Publishing
//! is the only mutating operation and is blocked before any network I/O.

pub mod factory;
pub mod model;
pub mod path;
pub mod provider;

pub use factory::RabbitMqProviderFactory;
pub use model::{
    ExchangeRecord, MessageRecord, MessageStats, PublishResponse, QueueRecord, RateDetails,
    VHostRecord, stringify_properties,
};
pub use path::DEFAULT_EXCHANGE;
pub use provider::RabbitMqProvider;
