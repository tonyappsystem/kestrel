//! `rusqlite` backed [`SqlProvider`] implementation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anvil_core::{
    AuthMethod, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider, CoreError,
    CoreResult, ProviderFactory, QueryRequest, SecretStore, ServiceKind, SqlProvider, TableRef,
    TabularResult, quote_ident,
};
use async_trait::async_trait;
use rusqlite::types::{Assign, ToSql, ValueRef};
use rusqlite::{Connection, OpenFlags, params_from_iter};
use uuid::Uuid;

/// Row limit applied when a request does not specify one.
pub const DEFAULT_MAX_ROWS: usize = 5_000;

/// Hard upper bound for requested row limits.
pub const MAX_ROWS_LIMIT: usize = 100_000;

/// Resolves the SQLite database path from a profile.
///
/// `profile.host` is preferred; `profile.database` is used only when `host` is blank. Optional
/// `sqlite://` / `file:` prefixes are stripped, and a blank result opens an in-memory database.
pub fn resolve_path(profile: &ConnectionProfile) -> String {
    let host = profile.host.trim();
    let raw = if host.is_empty() {
        profile.database.as_deref().map(str::trim).unwrap_or("")
    } else {
        host
    };
    let stripped = raw
        .strip_prefix("sqlite://")
        .or_else(|| raw.strip_prefix("file://"))
        .or_else(|| raw.strip_prefix("file:"))
        .unwrap_or(raw)
        .trim();
    if stripped.is_empty() {
        ":memory:".to_string()
    } else {
        stripped.to_string()
    }
}

fn open_connection(path: &str, read_only: bool) -> CoreResult<Connection> {
    // SQLite's `:memory:` database cannot be opened read-only with SQLITE_OPEN_READ_ONLY and still
    // have the connection be usable. Open an in-memory database read/write, then enforce read-only
    // through `PRAGMA query_only` for the lifetime of the connection.
    let is_memory = path == ":memory:";
    let flags = if !read_only || is_memory {
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let connection = Connection::open_with_flags(path, flags)
        .map_err(|err| CoreError::Provider(format!("failed to open SQLite database: {err}")))?;
    if read_only && is_memory {
        connection
            .execute_batch("PRAGMA query_only = ON")
            .map_err(map_sqlite_error)?;
    }
    Ok(connection)
}

/// Maps a `rusqlite` error onto the shared error model.
///
/// SQLite read-only failures become [`CoreError::ReadOnlyViolation`] so ad-hoc read-only requests
/// and read-only connections reject writes consistently.
pub fn map_sqlite_error(err: rusqlite::Error) -> CoreError {
    match &err {
        rusqlite::Error::SqliteFailure(code, message)
            if code.code == rusqlite::ErrorCode::ReadOnly =>
        {
            CoreError::ReadOnlyViolation(
                message
                    .clone()
                    .unwrap_or_else(|| "SQLite connection is read-only".to_string()),
            )
        }
        rusqlite::Error::SqliteFailure(_, Some(message)) => CoreError::Query(message.clone()),
        other => CoreError::Query(other.to_string()),
    }
}

/// Bound parameter adapter for [`CellValue`].
struct SqlParam<'a>(&'a CellValue);

impl std::fmt::Debug for SqlParam<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print parameter values: they may contain secrets.
        let kind = match self.0 {
            CellValue::Null => "null",
            CellValue::Bool(_) => "bool",
            CellValue::Int(_) => "int",
            CellValue::Float(_) => "float",
            CellValue::Text(_) => "text",
            CellValue::Bytes(_) => "bytes",
            CellValue::Other(_) => "other",
        };
        formatter.write_str(kind)
    }
}

impl ToSql for SqlParam<'_> {
    fn to_sql(&self, assign: Assign) -> rusqlite::Result<()> {
        match self.0 {
            CellValue::Null => assign.assign_null(),
            CellValue::Bool(value) => assign.assign_int(i64::from(*value)),
            CellValue::Int(value) => assign.assign_int(*value),
            CellValue::Float(value) => assign.assign_real(*value),
            CellValue::Text(value) | CellValue::Other(value) => {
                assign.assign_transient_text(value.as_ref())
            }
            CellValue::Bytes(value) => assign.assign_transient_blob(value.as_ref()),
        }
    }
}

fn cell_from_value(value: ValueRef<'_>) -> CellValue {
    match value {
        ValueRef::Null => CellValue::Null,
        ValueRef::Integer(value) => CellValue::Int(value),
        ValueRef::Real(value) => CellValue::Float(value),
        ValueRef::Text(bytes) => CellValue::text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => CellValue::Bytes(Arc::from(bytes)),
    }
}

/// Native SQLite connection provider.
pub struct SqliteProvider {
    id: Uuid,
    read_only: bool,
    path: String,
    connection: Mutex<Option<Connection>>,
    closed: AtomicBool,
}

impl SqliteProvider {
    /// Creates a lazily connected SQLite provider.
    pub fn new(id: Uuid, path: impl Into<String>, read_only: bool) -> Self {
        Self {
            id,
            read_only,
            path: path.into(),
            connection: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    /// Path of the SQLite database this provider opens.
    pub fn path(&self) -> &str {
        &self.path
    }

    fn with_connection<T>(
        &self,
        operation: impl FnOnce(&Connection) -> CoreResult<T>,
    ) -> CoreResult<T> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Connection("disconnected".to_string()));
        }
        let mut guard = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Connection("disconnected".to_string()));
        }
        if guard.is_none() {
            *guard = Some(open_connection(&self.path, self.read_only)?);
        }
        let connection = guard
            .as_ref()
            .ok_or_else(|| CoreError::Internal("missing SQLite connection".to_string()))?;
        operation(connection)
    }
}

#[async_trait]
impl ConnectionProvider for SqliteProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Sqlite
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.with_connection(|connection| {
            connection
                .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(map_sqlite_error)?;
            Ok(())
        })
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.closed.store(true, Ordering::SeqCst);
        let mut guard = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for SqliteProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        Ok(vec!["main".to_string()])
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        let schema_name = schema
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("main")
            .to_string();
        self.with_connection(|connection| {
            let query = format!(
                "SELECT name, type FROM {}.sqlite_master \
                 WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
                 ORDER BY name",
                quote_ident(&schema_name)
            );
            let entries: Vec<(String, String)> = {
                let mut statement = connection.prepare(&query).map_err(map_sqlite_error)?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(map_sqlite_error)?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(map_sqlite_error)?
            };

            let mut tables = Vec::with_capacity(entries.len());
            for (name, kind) in entries {
                let row_estimate = if kind == "table" {
                    let count_query = format!(
                        "SELECT COUNT(*) FROM {}.{}",
                        quote_ident(&schema_name),
                        quote_ident(&name)
                    );
                    connection
                        .query_row(&count_query, [], |row| row.get::<_, i64>(0))
                        .ok()
                        .and_then(|count| u64::try_from(count).ok())
                } else {
                    None
                };
                tables.push(TableRef {
                    schema: Some(schema_name.clone()),
                    name,
                    kind,
                    row_estimate,
                });
            }
            Ok(tables)
        })
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let schema = table
            .schema
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let pragma = match schema {
            Some(schema) => format!(
                "PRAGMA {}.table_info({})",
                quote_ident(schema),
                quote_ident(&table.name)
            ),
            None => format!("PRAGMA table_info({})", quote_ident(&table.name)),
        };
        self.with_connection(|connection| {
            let mut statement = connection.prepare(&pragma).map_err(map_sqlite_error)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(5)?,
                    ))
                })
                .map_err(map_sqlite_error)?;
            let mut columns = Vec::new();
            for row in rows {
                let (name, type_name, notnull, pk) = row.map_err(map_sqlite_error)?;
                columns.push(ColumnMeta {
                    name,
                    type_name: if type_name.trim().is_empty() {
                        None
                    } else {
                        Some(type_name)
                    },
                    // SQLite primary key columns are always non-null for this view of the schema.
                    nullable: Some(notnull == 0 && pk == 0),
                });
            }
            Ok(columns)
        })
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }
        let effective_read_only = request.effective_read_only(self.read_only);
        let max_rows = request
            .max_rows
            .unwrap_or(DEFAULT_MAX_ROWS)
            .min(MAX_ROWS_LIMIT);

        self.with_connection(|connection| {
            // Ad-hoc read-only requests on a writable connection are protected by
            // `PRAGMA query_only`; the profile read-only mode is already enforced by opening the
            // file with SQLITE_OPEN_READ_ONLY (or `query_only` for :memory:).
            let restore_query_only = effective_read_only && !self.read_only;
            if restore_query_only {
                connection
                    .execute_batch("PRAGMA query_only = ON")
                    .map_err(map_sqlite_error)?;
            }
            let outcome = execute_statement(connection, &request, max_rows);
            if restore_query_only
                && let Err(err) = connection.execute_batch("PRAGMA query_only = OFF")
            {
                tracing::warn!("failed to restore SQLite writable mode: {err}");
            }
            outcome
        })
    }
}

fn execute_statement(
    connection: &Connection,
    request: &QueryRequest,
    max_rows: usize,
) -> CoreResult<TabularResult> {
    let mut statement = connection.prepare(&request.sql).map_err(map_sqlite_error)?;
    let params: Vec<SqlParam<'_>> = request.params.iter().map(SqlParam).collect();

    if statement.column_count() == 0 {
        let affected = statement
            .execute(params_from_iter(params.iter()))
            .map_err(map_sqlite_error)?;
        let mut result = TabularResult::empty();
        result.rows_affected = Some(affected as u64);
        return Ok(result);
    }

    let columns: Vec<ColumnMeta> = (0..statement.column_count())
        .map(|index| {
            statement
                .column_name(index)
                .map(ColumnMeta::new)
                .map_err(map_sqlite_error)
        })
        .collect::<CoreResult<Vec<_>>>()?;

    let mut result_rows = Vec::new();
    let mut truncated = false;
    let mut rows = statement
        .query(params_from_iter(params.iter()))
        .map_err(map_sqlite_error)?;
    while let Some(row) = rows.next().map_err(map_sqlite_error)? {
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }
        if result_rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut values = Vec::with_capacity(columns.len());
        for index in 0..columns.len() {
            let value = row.get_ref(index).map_err(map_sqlite_error)?;
            values.push(cell_from_value(value));
        }
        result_rows.push(values);
    }

    let mut result = TabularResult::new(columns, result_rows);
    result.truncated = truncated;
    Ok(result)
}

/// Creates [`SqliteProvider`] instances for SQLite profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteProviderFactory;

impl SqliteProviderFactory {
    /// Creates a SQLite provider factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for SqliteProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Sqlite
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Sqlite && matches!(profile.auth, AuthMethod::None)
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        if profile.kind != ServiceKind::Sqlite {
            return Err(CoreError::InvalidProfile(format!(
                "SQLite provider cannot connect {} profiles",
                profile.kind.label()
            )));
        }
        if !matches!(profile.auth, AuthMethod::None)
            || !ServiceKind::Sqlite
                .supported_auth()
                .contains(&profile.auth.kind())
        {
            return Err(CoreError::InvalidProfile(format!(
                "SQLite does not support {} authentication",
                profile.auth.kind().label()
            )));
        }
        let provider = SqliteProvider::new(profile.id, resolve_path(profile), profile.read_only);
        Ok(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{
        AuthMethod, CancellationToken, ColumnMeta, ConnectionProfile, Environment, ServiceKind,
    };
    use std::sync::Arc;
    use tempfile::tempdir;

    fn secrets() -> Arc<dyn SecretStore> {
        Arc::new(anvil_core::InMemorySecretStore::new())
    }

    fn profile(host: &str, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "sqlite",
            ServiceKind::Sqlite,
            Environment::Dev,
            host,
            AuthMethod::None,
        );
        profile.read_only = read_only;
        profile
    }

    async fn connect_in_memory(read_only: bool) -> Arc<dyn ConnectionProvider> {
        SqliteProviderFactory
            .connect(&profile(":memory:", read_only), secrets())
            .await
            .expect("connect")
    }

    fn cell_text(value: &CellValue) -> &str {
        match value {
            CellValue::Text(text) | CellValue::Other(text) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn resolve_path_handles_prefixes_and_database_fallback() {
        let mut p = profile("  /tmp/test.db  ", false);
        assert_eq!(resolve_path(&p), "/tmp/test.db");

        p.host = "sqlite:///tmp/test.db".to_string();
        assert_eq!(resolve_path(&p), "/tmp/test.db");

        p.host = "file:/tmp/test.db".to_string();
        assert_eq!(resolve_path(&p), "/tmp/test.db");

        p.host = "file:///tmp/test.db".to_string();
        assert_eq!(resolve_path(&p), "/tmp/test.db");

        p.host = "sqlite://".to_string();
        assert_eq!(resolve_path(&p), ":memory:");

        p.host = "   ".to_string();
        p.database = Some("/tmp/from-database.db".to_string());
        assert_eq!(resolve_path(&p), "/tmp/from-database.db");

        p.host = String::new();
        p.database = None;
        assert_eq!(resolve_path(&p), ":memory:");

        // `database` is ignored when host is present.
        p.host = "/tmp/host.db".to_string();
        p.database = Some("/tmp/ignored.db".to_string());
        assert_eq!(resolve_path(&p), "/tmp/host.db");
    }

    #[test]
    fn factory_kind_and_supports() {
        let factory = SqliteProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::Sqlite);
        assert!(factory.supports(&profile(":memory:", false)));

        let mut wrong_kind = profile(":memory:", false);
        wrong_kind.kind = ServiceKind::Postgres;
        assert!(!factory.supports(&wrong_kind));

        let mut wrong_auth = profile(":memory:", false);
        wrong_auth.auth = AuthMethod::Credentials {
            username: "user".to_string(),
            secret_key: anvil_core::SecretKey::for_profile(wrong_auth.id),
        };
        assert!(!factory.supports(&wrong_auth));
    }

    #[tokio::test]
    async fn factory_connect_validates_profile() {
        let factory = SqliteProviderFactory;

        let mut wrong_kind = profile(":memory:", false);
        wrong_kind.kind = ServiceKind::Postgres;
        let err = match factory.connect(&wrong_kind, secrets()).await {
            Ok(_) => panic!("wrong kind must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)), "{err:?}");

        let mut wrong_auth = profile(":memory:", false);
        wrong_auth.auth = AuthMethod::Credentials {
            username: "user".to_string(),
            secret_key: anvil_core::SecretKey::for_profile(wrong_auth.id),
        };
        let err = match factory.connect(&wrong_auth, secrets()).await {
            Ok(_) => panic!("wrong auth must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)), "{err:?}");
    }

    #[tokio::test]
    async fn connect_is_lazy_and_preserves_identity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lazy.db");
        let p = profile("", false);
        let mut p = p;
        p.host = path.to_string_lossy().into_owned();

        let provider = SqliteProviderFactory.connect(&p, secrets()).await.unwrap();
        assert_eq!(provider.id(), p.id);
        assert_eq!(provider.kind(), ServiceKind::Sqlite);
        assert!(!provider.read_only());
        assert!(!path.exists(), "connect must not open the database eagerly");

        provider.test_connection().await.unwrap();
        assert!(path.exists(), "first use opens the database file");

        let sql = provider.clone().as_sql().expect("sql capability");
        assert_eq!(sql.list_databases().await.unwrap(), vec!["main"]);
    }

    #[tokio::test]
    async fn execute_create_insert_and_select_with_parameters() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().expect("sql capability");

        let created = sql
            .execute(QueryRequest::new(
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, active BOOLEAN, score REAL, data BLOB)",
            ))
            .await
            .unwrap();
        assert!(created.columns.is_empty());
        assert_eq!(created.rows_affected, Some(0));

        let inserted = sql
            .execute(
                QueryRequest::new(
                    "INSERT INTO users (id, name, active, score, data) VALUES (?, ?, ?, ?, ?)",
                )
                .with_params(vec![
                    CellValue::Int(1),
                    CellValue::text("alice"),
                    CellValue::Bool(true),
                    CellValue::Float(1.5),
                    CellValue::Bytes(Arc::from(&b"abc"[..])),
                ]),
            )
            .await
            .unwrap();
        assert_eq!(inserted.rows_affected, Some(1));
        assert!(!inserted.truncated);

        let null_insert = sql
            .execute(
                QueryRequest::new(
                    "INSERT INTO users (id, name, active, score, data) VALUES (?, ?, ?, ?, ?)",
                )
                .with_params(vec![
                    CellValue::Int(2),
                    CellValue::text("bob"),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                ]),
            )
            .await
            .unwrap();
        assert_eq!(null_insert.rows_affected, Some(1));

        let result = sql
            .execute(
                QueryRequest::new(
                    "SELECT id, name, active, score, data FROM users WHERE name = ? ORDER BY id",
                )
                .with_params(vec![CellValue::text("alice")]),
            )
            .await
            .unwrap();
        assert_eq!(
            result.columns,
            vec![
                ColumnMeta::new("id"),
                ColumnMeta::new("name"),
                ColumnMeta::new("active"),
                ColumnMeta::new("score"),
                ColumnMeta::new("data"),
            ]
        );
        assert_eq!(
            result.rows,
            vec![vec![
                CellValue::Int(1),
                CellValue::text("alice"),
                CellValue::Int(1),
                CellValue::Float(1.5),
                CellValue::Bytes(Arc::from(&b"abc"[..])),
            ]]
        );
        assert!(!result.truncated);
        assert_eq!(result.rows_affected, None);

        let all = sql
            .execute(QueryRequest::new("SELECT id, name FROM users ORDER BY id"))
            .await
            .unwrap();
        assert_eq!(all.rows.len(), 2);
        assert_eq!(all.rows[1][0], CellValue::Int(2));
        assert_eq!(cell_text(&all.rows[1][1]), "bob");
    }

    #[tokio::test]
    async fn list_tables_and_describe_table() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().expect("sql capability");

        sql.execute(QueryRequest::new(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, status TEXT)",
        ))
        .await
        .unwrap();
        sql.execute(QueryRequest::new(
            "INSERT INTO users (id, name, status) VALUES (1, 'alice', 'active'), (2, 'bob', NULL)",
        ))
        .await
        .unwrap();
        sql.execute(QueryRequest::new(
            "CREATE VIEW active_users AS SELECT * FROM users WHERE status IS NOT NULL",
        ))
        .await
        .unwrap();
        sql.execute(QueryRequest::new(
            "CREATE TABLE \"weird \"\"name\"\"\" (\"col \"\"x\"\"\" TEXT)",
        ))
        .await
        .unwrap();

        let tables = sql.list_tables(None).await.unwrap();
        let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, vec!["active_users", "users", "weird \"name\""]);

        let users = tables.iter().find(|table| table.name == "users").unwrap();
        assert_eq!(users.schema.as_deref(), Some("main"));
        assert_eq!(users.kind, "table");
        assert_eq!(users.row_estimate, Some(2));

        let view = tables
            .iter()
            .find(|table| table.name == "active_users")
            .unwrap();
        assert_eq!(view.kind, "view");
        assert_eq!(view.row_estimate, None);

        let columns = sql.describe_table(users).await.unwrap();
        assert_eq!(
            columns,
            vec![
                ColumnMeta {
                    name: "id".to_string(),
                    type_name: Some("INTEGER".to_string()),
                    nullable: Some(false),
                },
                ColumnMeta {
                    name: "name".to_string(),
                    type_name: Some("TEXT".to_string()),
                    nullable: Some(false),
                },
                ColumnMeta {
                    name: "status".to_string(),
                    type_name: Some("TEXT".to_string()),
                    nullable: Some(true),
                },
            ]
        );

        let weird = tables
            .iter()
            .find(|table| table.name == "weird \"name\"")
            .unwrap();
        let weird_columns = sql.describe_table(weird).await.unwrap();
        assert_eq!(weird_columns.len(), 1);
        assert_eq!(weird_columns[0].name, "col \"x\"");
        assert_eq!(weird_columns[0].nullable, Some(true));

        let scoped = sql.list_tables(Some("main")).await.unwrap();
        assert_eq!(scoped, tables);
    }

    #[tokio::test]
    async fn read_only_profile_rejects_writes_but_allows_reads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("read-only.db");
        let path_str = path.to_string_lossy().into_owned();

        {
            let writable = SqliteProviderFactory
                .connect(&profile(&path_str, false), secrets())
                .await
                .unwrap();
            let sql = writable.clone().as_sql().unwrap();
            sql.execute(QueryRequest::new(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)",
            ))
            .await
            .unwrap();
            sql.execute(QueryRequest::new(
                "INSERT INTO items (id, name) VALUES (1, 'one')",
            ))
            .await
            .unwrap();
        }

        let read_only_profile = profile(&path_str, true);
        let provider = SqliteProviderFactory
            .connect(&read_only_profile, secrets())
            .await
            .unwrap();
        assert!(provider.read_only());
        provider.test_connection().await.unwrap();
        let sql = provider.clone().as_sql().unwrap();

        let rows = sql
            .execute(QueryRequest::new("SELECT name FROM items WHERE id = 1"))
            .await
            .unwrap();
        assert_eq!(rows.rows, vec![vec![CellValue::text("one")]]);

        let insert_err = sql
            .execute(QueryRequest::new(
                "INSERT INTO items (id, name) VALUES (2, 'two')",
            ))
            .await
            .expect_err("read-only profile must reject writes");
        assert!(
            matches!(insert_err, CoreError::ReadOnlyViolation(_)),
            "{insert_err:?}"
        );

        let ddl_err = sql
            .execute(QueryRequest::new("CREATE TABLE other (id INTEGER)"))
            .await
            .expect_err("read-only profile must reject DDL");
        assert!(
            matches!(ddl_err, CoreError::ReadOnlyViolation(_)),
            "{ddl_err:?}"
        );

        // The rejected writes must not have changed the database.
        let count = sql
            .execute(QueryRequest::new("SELECT COUNT(*) FROM items"))
            .await
            .unwrap();
        assert_eq!(count.rows, vec![vec![CellValue::Int(1)]]);
    }

    #[tokio::test]
    async fn ad_hoc_read_only_rejects_writes_and_restores_writable_connection() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().unwrap();

        sql.execute(QueryRequest::new(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, value TEXT)",
        ))
        .await
        .unwrap();

        let err = sql
            .execute(
                QueryRequest::new("INSERT INTO t (id, value) VALUES (1, 'blocked')")
                    .with_read_only(true),
            )
            .await
            .expect_err("ad-hoc read-only request must reject writes");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");

        let read = sql
            .execute(QueryRequest::new("SELECT COUNT(*) FROM t").with_read_only(true))
            .await
            .unwrap();
        assert_eq!(read.rows, vec![vec![CellValue::Int(0)]]);

        // The connection must be writable again for subsequent normal requests.
        sql.execute(QueryRequest::new(
            "INSERT INTO t (id, value) VALUES (1, 'allowed')",
        ))
        .await
        .unwrap();
        let read = sql
            .execute(QueryRequest::new("SELECT value FROM t WHERE id = 1"))
            .await
            .unwrap();
        assert_eq!(read.rows, vec![vec![CellValue::text("allowed")]]);
    }

    #[tokio::test]
    async fn max_rows_sets_truncated_flag() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().unwrap();
        sql.execute(QueryRequest::new("CREATE TABLE numbers (n INTEGER)"))
            .await
            .unwrap();
        sql.execute(QueryRequest::new(
            "INSERT INTO numbers (n) VALUES (1), (2), (3), (4), (5)",
        ))
        .await
        .unwrap();

        let limited = sql
            .execute(QueryRequest::new("SELECT n FROM numbers ORDER BY n").with_max_rows(3))
            .await
            .unwrap();
        assert_eq!(limited.rows.len(), 3);
        assert!(limited.truncated);
        assert_eq!(limited.rows[2], vec![CellValue::Int(3)]);

        let exact = sql
            .execute(QueryRequest::new("SELECT n FROM numbers ORDER BY n").with_max_rows(5))
            .await
            .unwrap();
        assert_eq!(exact.rows.len(), 5);
        assert!(!exact.truncated);

        let zero = sql
            .execute(QueryRequest::new("SELECT n FROM numbers").with_max_rows(0))
            .await
            .unwrap();
        assert!(zero.rows.is_empty());
        assert!(zero.truncated);
    }

    #[tokio::test]
    async fn memory_read_only_profile_works_and_rejects_writes() {
        let provider = connect_in_memory(true).await;
        assert!(provider.read_only());
        provider.test_connection().await.unwrap();
        let sql = provider.clone().as_sql().unwrap();

        let value = sql.execute(QueryRequest::new("SELECT 1")).await.unwrap();
        assert_eq!(value.rows, vec![vec![CellValue::Int(1)]]);

        let err = sql
            .execute(QueryRequest::new("CREATE TABLE nope (id INTEGER)"))
            .await
            .expect_err("read-only memory database must reject writes");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");
    }

    #[tokio::test]
    async fn path_prefixes_and_database_fallback_open_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("prefixed.db");
        let path_str = path.to_string_lossy().into_owned();

        let sqlite_uri = format!("sqlite://{path_str}");
        let provider = SqliteProviderFactory
            .connect(&profile(&sqlite_uri, false), secrets())
            .await
            .unwrap();
        let sql = provider.clone().as_sql().unwrap();
        sql.execute(QueryRequest::new("CREATE TABLE p (id INTEGER)"))
            .await
            .unwrap();
        sql.execute(QueryRequest::new("INSERT INTO p (id) VALUES (42)"))
            .await
            .unwrap();
        provider.disconnect().await.unwrap();

        let file_uri = format!("file:{path_str}");
        let provider = SqliteProviderFactory
            .connect(&profile(&file_uri, false), secrets())
            .await
            .unwrap();
        let sql = provider.clone().as_sql().unwrap();
        let rows = sql
            .execute(QueryRequest::new("SELECT id FROM p"))
            .await
            .unwrap();
        assert_eq!(rows.rows, vec![vec![CellValue::Int(42)]]);
        provider.disconnect().await.unwrap();

        let mut fallback = profile("", false);
        fallback.database = Some(path_str);
        let provider = SqliteProviderFactory
            .connect(&fallback, secrets())
            .await
            .unwrap();
        let sql = provider.clone().as_sql().unwrap();
        let rows = sql
            .execute(QueryRequest::new("SELECT id FROM p"))
            .await
            .unwrap();
        assert_eq!(rows.rows, vec![vec![CellValue::Int(42)]]);
    }

    #[tokio::test]
    async fn disconnect_closes_connection_and_rejects_further_work() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().unwrap();
        provider.test_connection().await.unwrap();
        provider.disconnect().await.unwrap();
        provider.disconnect().await.unwrap();

        let err = provider
            .test_connection()
            .await
            .expect_err("closed provider must fail");
        assert!(matches!(err, CoreError::Connection(_)), "{err:?}");

        let err = sql
            .execute(QueryRequest::new("SELECT 1"))
            .await
            .expect_err("closed provider must reject queries");
        assert!(matches!(err, CoreError::Connection(_)), "{err:?}");
    }

    #[tokio::test]
    async fn cancelled_request_does_not_run() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = sql
            .execute(QueryRequest::new("SELECT 1").with_cancel(cancel))
            .await
            .expect_err("cancelled request must fail");
        assert!(matches!(err, CoreError::Cancelled), "{err:?}");
    }

    #[tokio::test]
    async fn sql_errors_are_mapped_to_query_errors() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().unwrap();
        let err = sql
            .execute(QueryRequest::new("SELECT * FROM missing_table"))
            .await
            .expect_err("missing table must fail");
        assert!(matches!(err, CoreError::Query(_)), "{err:?}");
    }

    #[tokio::test]
    async fn explain_and_apply_edits_default_to_unsupported() {
        let provider = connect_in_memory(false).await;
        let sql = provider.clone().as_sql().unwrap();
        let explain = sql
            .explain(anvil_core::ExplainRequest::new(
                "SELECT 1",
                anvil_core::ExplainMode::Estimated,
            ))
            .await;
        assert!(matches!(explain, Err(CoreError::Unsupported(_))));
    }
}
