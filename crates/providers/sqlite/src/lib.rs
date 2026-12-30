//! Native SQLite [`SqlProvider`] implementation for Anvil.
//!
//! SQLite connections are opened lazily on first use and serialized behind a mutex because
//! `rusqlite` connections are synchronous. Read-only profiles open the file with
//! `SQLITE_OPEN_READ_ONLY`; ad-hoc read-only requests temporarily enable `PRAGMA query_only`.

mod provider;

pub use provider::{
    DEFAULT_MAX_ROWS, MAX_ROWS_LIMIT, SqliteProvider, SqliteProviderFactory, map_sqlite_error,
    resolve_path,
};
