//! Native Firebird [`SqlProvider`](anvil_core::SqlProvider) implementation for Anvil.
//!
//! Connections are opened lazily and serialized behind a mutex because the underlying
//! Firebird client is synchronous. Read-only profiles reject writes before execution.

pub mod engine;
mod provider;

pub use provider::{DEFAULT_MAX_ROWS, FirebirdProvider, FirebirdProviderFactory, MAX_ROWS_LIMIT};
