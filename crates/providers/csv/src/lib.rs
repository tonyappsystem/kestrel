//! Native CSV provider for Anvil.
//!
//! CSV files are loaded into a private in-memory SQLite database so the SQL console can query
//! them with real SQL, parameters and ordering. The source files are never modified: every query
//! runs with `PRAGMA query_only = ON`, statements are checked for read-only intent before
//! execution, and SQLite read-only failures are mapped to [`CoreError::ReadOnlyViolation`].

use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anvil_core::{
    AuthMethod, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider, CoreError,
    CoreResult, Editability, ProviderFactory, QueryRequest, SecretStore, ServiceKind, SqlProvider,
    TableRef, TabularResult, quote_ident,
};
use async_trait::async_trait;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, types::Value};
use uuid::Uuid;

/// Metadata for one CSV file loaded into the in-memory catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvFileInfo {
    /// Table name generated from the file stem (sanitized and collision-free).
    pub table: String,
    /// Original path of the CSV file on disk.
    pub path: PathBuf,
    /// Columns of the table, in CSV header order.
    pub columns: Vec<String>,
}

/// A live connection that exposes CSV files as read-only SQLite tables.
pub struct CsvProvider {
    id: Uuid,
    source_path: PathBuf,
    files: Vec<CsvFileInfo>,
    connection: Mutex<Option<Connection>>,
}

impl CsvProvider {
    /// Opens `host` (one `.csv` file or a directory of `.csv` files) into a private in-memory
    /// SQLite database.
    pub fn open(id: Uuid, host: &str) -> CoreResult<Self> {
        let source_path = resolve_source_path(host)?;
        let paths = discover_csv_files(&source_path)?;

        let connection = Connection::open_in_memory().map_err(map_sqlite_error)?;
        let mut used_tables = HashSet::new();
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            files.push(load_csv_file(&connection, &path, &mut used_tables)?);
        }

        connection
            .execute_batch("PRAGMA query_only = ON;")
            .map_err(map_sqlite_error)?;

        Ok(Self {
            id,
            source_path,
            files,
            connection: Mutex::new(Some(connection)),
        })
    }

    /// Original path configured for this connection.
    pub fn source_path(&self) -> &Path {
        &self.source_path
    }

    /// Metadata for every CSV file loaded into the catalog.
    pub fn files(&self) -> &[CsvFileInfo] {
        &self.files
    }

    fn with_connection<T>(&self, f: impl FnOnce(&Connection) -> CoreResult<T>) -> CoreResult<T> {
        let guard = self
            .connection
            .lock()
            .map_err(|_| CoreError::Internal("CSV connection lock poisoned".to_string()))?;
        let connection = guard
            .as_ref()
            .ok_or_else(|| CoreError::Connection("CSV connection is closed".to_string()))?;
        f(connection)
    }
}

/// Creates [`CsvProvider`] instances for CSV profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct CsvProviderFactory;

#[async_trait]
impl ProviderFactory for CsvProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Csv
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Csv && matches!(profile.auth, AuthMethod::None)
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        if profile.kind != ServiceKind::Csv {
            return Err(CoreError::InvalidProfile(format!(
                "CSV provider cannot connect {} profiles",
                profile.kind.label()
            )));
        }
        if !matches!(profile.auth, AuthMethod::None) {
            return Err(CoreError::InvalidProfile(
                "CSV connections do not use authentication; use AuthMethod::None".to_string(),
            ));
        }
        let provider = CsvProvider::open(profile.id, &profile.host)?;
        Ok(Arc::new(provider))
    }
}

#[async_trait]
impl ConnectionProvider for CsvProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Csv
    }

    /// CSV sources are always treated as read-only, regardless of the profile flag.
    fn read_only(&self) -> bool {
        true
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.with_connection(|connection| {
            let value: i64 = connection
                .query_row("SELECT 1", [], |row| row.get(0))
                .map_err(map_sqlite_error)?;
            if value != 1 {
                return Err(CoreError::Connection(
                    "CSV connection health check failed".to_string(),
                ));
            }
            Ok(())
        })
    }

    async fn disconnect(&self) -> CoreResult<()> {
        let mut guard = self
            .connection
            .lock()
            .map_err(|_| CoreError::Internal("CSV connection lock poisoned".to_string()))?;
        guard.take();
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for CsvProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        Ok(vec!["csv".to_string()])
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        if schema
            .filter(|schema| !schema.trim().is_empty())
            .is_some_and(|schema| {
                !schema.eq_ignore_ascii_case("csv") && !schema.eq_ignore_ascii_case("main")
            })
        {
            return Ok(Vec::new());
        }

        self.with_connection(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                     ORDER BY name",
                )
                .map_err(map_sqlite_error)?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(map_sqlite_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_error)?;
            drop(statement);

            names
                .into_iter()
                .map(|name| {
                    let count_sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&name));
                    let count = connection
                        .query_row(&count_sql, [], |row| row.get::<_, i64>(0))
                        .ok()
                        .and_then(|count| u64::try_from(count).ok());
                    Ok(TableRef {
                        schema: Some("csv".to_string()),
                        name,
                        kind: "table".to_string(),
                        row_estimate: count,
                    })
                })
                .collect()
        })
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        if table.name.trim().is_empty() {
            return Err(CoreError::Query("table name must not be empty".to_string()));
        }

        self.with_connection(|connection| {
            let pragma = format!("PRAGMA table_info({})", quote_ident(&table.name));
            let mut statement = connection.prepare(&pragma).map_err(map_sqlite_error)?;
            let columns = statement
                .query_map([], |row| {
                    let name: String = row.get(1)?;
                    let type_name: String = row.get(2)?;
                    let not_null: i64 = row.get(3)?;
                    Ok(ColumnMeta {
                        name,
                        type_name: Some(if type_name.is_empty() {
                            "TEXT".to_string()
                        } else {
                            type_name
                        }),
                        nullable: Some(not_null == 0),
                    })
                })
                .map_err(map_sqlite_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_error)?;

            if columns.is_empty() {
                return Err(CoreError::Query(format!("table not found: {}", table.name)));
            }
            Ok(columns)
        })
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        if request
            .cancel
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }

        ensure_read_only_statement(&request.sql)?;
        let params: Vec<Value> = request.params.iter().map(cell_to_value).collect();
        let max_rows = request.max_rows;
        let cancel = request.cancel.clone();

        self.with_connection(|connection| {
            if strip_leading_sql_comments(&request.sql).trim().is_empty() {
                return Ok(TabularResult::empty());
            }

            let mut statement = connection.prepare(&request.sql).map_err(map_sqlite_error)?;
            if !statement.readonly() {
                return Err(read_only_error());
            }

            let columns: Vec<ColumnMeta> = statement.column_names().map(ColumnMeta::new).collect();
            let mut rows = statement
                .query(rusqlite::params_from_iter(params.iter()))
                .map_err(map_sqlite_error)?;

            let mut result_rows = Vec::new();
            let mut truncated = false;
            loop {
                if cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                    return Err(CoreError::Cancelled);
                }
                let Some(row) = rows.next().map_err(map_sqlite_error)? else {
                    break;
                };
                if max_rows.is_some_and(|limit| result_rows.len() >= limit) {
                    truncated = true;
                    break;
                }

                let mut cells = Vec::with_capacity(columns.len());
                for index in 0..columns.len() {
                    let value = row.get_ref(index).map_err(map_sqlite_error)?;
                    cells.push(cell_from_value_ref(value));
                }
                result_rows.push(cells);
            }

            let mut result = TabularResult::new(columns, result_rows);
            result.truncated = truncated;
            result.rows_affected = None;
            result.editability = if request.resolve_edit_target {
                Editability::Unavailable("CSV connections are read-only".to_string())
            } else {
                Editability::Unknown
            };
            Ok(result)
        })
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        // The in-memory database exposes tables without a real attached schema name.
        format!("SELECT * FROM {} LIMIT {limit}", quote_ident(&table.name))
    }
}

fn resolve_source_path(host: &str) -> CoreResult<PathBuf> {
    let trimmed = host.trim();
    let trimmed = trimmed.strip_prefix("file://").unwrap_or(trimmed).trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidProfile(
            "CSV path must not be empty".to_string(),
        ));
    }
    let path = PathBuf::from(trimmed);
    let metadata = std::fs::metadata(&path).map_err(|err| {
        CoreError::InvalidProfile(format!(
            "CSV path is not accessible: {} ({err})",
            path.display()
        ))
    })?;
    if metadata.is_dir() {
        Ok(path)
    } else if metadata.is_file() {
        if !is_csv_path(&path) {
            return Err(CoreError::InvalidProfile(format!(
                "CSV path must point to a .csv file or a directory of .csv files: {}",
                path.display()
            )));
        }
        Ok(path)
    } else {
        Err(CoreError::InvalidProfile(format!(
            "CSV path must point to a .csv file or a directory of .csv files: {}",
            path.display()
        )))
    }
}

fn discover_csv_files(source: &Path) -> CoreResult<Vec<PathBuf>> {
    let metadata = std::fs::metadata(source).map_err(|err| {
        CoreError::InvalidProfile(format!(
            "CSV path is not accessible: {} ({err})",
            source.display()
        ))
    })?;
    if metadata.is_file() {
        if !is_csv_path(source) {
            return Err(CoreError::InvalidProfile(format!(
                "CSV path must point to a .csv file or a directory of .csv files: {}",
                source.display()
            )));
        }
        return Ok(vec![source.to_path_buf()]);
    }
    if !metadata.is_dir() {
        return Err(CoreError::InvalidProfile(format!(
            "CSV path must point to a .csv file or a directory of .csv files: {}",
            source.display()
        )));
    }

    let entries = std::fs::read_dir(source).map_err(|err| {
        CoreError::InvalidProfile(format!(
            "failed to read CSV directory {}: {err}",
            source.display()
        ))
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            CoreError::InvalidProfile(format!(
                "failed to read CSV directory {}: {err}",
                source.display()
            ))
        })?;
        let path = entry.path();
        if path.is_file() && is_csv_path(&path) {
            files.push(path);
        }
    }
    files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    if files.is_empty() {
        return Err(CoreError::InvalidProfile(format!(
            "no .csv files found in directory: {}",
            source.display()
        )));
    }
    Ok(files)
}

fn is_csv_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("csv"))
}

fn load_csv_file(
    connection: &Connection,
    path: &Path,
    used_tables: &mut HashSet<String>,
) -> CoreResult<CsvFileInfo> {
    let file = File::open(path).map_err(|err| {
        CoreError::Provider(format!("failed to open CSV file {}: {err}", path.display()))
    })?;
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(BufReader::new(file));

    let headers_record = reader
        .headers()
        .map_err(|err| csv_parse_error(path, &err))?
        .clone();
    let mut raw_headers: Vec<String> = headers_record.iter().map(str::to_string).collect();
    if let Some(first) = raw_headers.first_mut() {
        let stripped = first.strip_prefix('\u{feff}').unwrap_or(first).to_string();
        *first = stripped;
    }
    if raw_headers.is_empty() {
        return Err(CoreError::Provider(format!(
            "CSV file {} is empty (missing header row)",
            path.display()
        )));
    }

    let mut used_columns = HashSet::new();
    let mut columns = Vec::with_capacity(raw_headers.len());
    for (index, header) in raw_headers.iter().enumerate() {
        let fallback = format!("column_{}", index + 1);
        let base = sanitize_identifier(header, &fallback);
        columns.push(unique_identifier(base, &mut used_columns));
    }

    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let table_base = sanitize_identifier(&stem, "table").to_lowercase();
    let table = unique_identifier(table_base, used_tables);

    let quoted_columns: Vec<String> = columns.iter().map(|column| quote_ident(column)).collect();
    let create_sql = format!(
        "CREATE TABLE {} ({})",
        quote_ident(&table),
        quoted_columns
            .iter()
            .map(|column| format!("{column} TEXT"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let placeholders: Vec<String> = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect();
    let insert_sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_ident(&table),
        quoted_columns.join(", "),
        placeholders.join(", ")
    );

    let transaction = connection
        .unchecked_transaction()
        .map_err(map_sqlite_error)?;
    transaction
        .execute_batch(&create_sql)
        .map_err(map_sqlite_error)?;
    {
        let mut statement = transaction.prepare(&insert_sql).map_err(map_sqlite_error)?;
        for record in reader.records() {
            let record = record.map_err(|err| csv_parse_error(path, &err))?;
            if record.len() != columns.len() {
                return Err(CoreError::Provider(format!(
                    "failed to parse CSV file {}: expected {} columns, found {}",
                    path.display(),
                    columns.len(),
                    record.len()
                )));
            }
            statement
                .execute(rusqlite::params_from_iter(record.iter()))
                .map_err(map_sqlite_error)?;
        }
    }
    transaction.commit().map_err(map_sqlite_error)?;

    Ok(CsvFileInfo {
        table,
        path: path.to_path_buf(),
        columns,
    })
}

fn csv_parse_error(path: &Path, err: &csv::Error) -> CoreError {
    CoreError::Provider(format!(
        "failed to parse CSV file {}: {err}",
        path.display()
    ))
}

fn sanitize_identifier(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str(fallback);
    }
    if out.chars().next().is_some_and(|ch| ch.is_numeric()) {
        out.insert(0, '_');
    }
    out
}

fn unique_identifier(base: String, used: &mut HashSet<String>) -> String {
    let mut candidate = base.clone();
    let mut suffix = 2;
    while !used.insert(candidate.to_lowercase()) {
        candidate = format!("{base}_{suffix}");
        suffix += 1;
    }
    candidate
}

fn strip_leading_sql_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            sql = rest.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(rest) = sql.strip_prefix("/*") {
            match rest.split_once("*/") {
                Some((_, tail)) => sql = tail,
                None => return "",
            }
        } else {
            return sql;
        }
    }
}

fn read_only_error() -> CoreError {
    CoreError::ReadOnlyViolation(
        "CSV connections are read-only; only read queries are allowed".to_string(),
    )
}

fn ensure_read_only_statement(sql: &str) -> CoreResult<()> {
    let trimmed = strip_leading_sql_comments(sql).trim_start();
    if trimmed.is_empty() {
        return Ok(());
    }
    let keyword_end = trimmed
        .char_indices()
        .find(|(_, ch)| !(ch.is_ascii_alphabetic() || *ch == '_'))
        .map(|(index, _)| index)
        .unwrap_or(trimmed.len());
    let keyword = trimmed[..keyword_end].to_ascii_uppercase();
    match keyword.as_str() {
        "SELECT" | "WITH" | "VALUES" | "EXPLAIN" | "TABLE" => Ok(()),
        "PRAGMA" => ensure_safe_pragma(&trimmed[keyword_end..]),
        _ => Err(read_only_error()),
    }
}

fn ensure_safe_pragma(rest: &str) -> CoreResult<()> {
    let rest = rest.trim_start();
    let name_end = rest
        .find(|ch: char| ch.is_whitespace() || ch == '(' || ch == '=' || ch == ';')
        .unwrap_or(rest.len());
    let full_name = &rest[..name_end];
    if full_name.is_empty() {
        return Err(read_only_error());
    }
    let name = full_name
        .rsplit('.')
        .next()
        .unwrap_or(full_name)
        .to_ascii_lowercase();
    let trailing = rest[name_end..].trim_start();
    let is_assignment = trailing.starts_with('=');
    if is_assignment {
        return Err(read_only_error());
    }

    let read_only_pragma = matches!(
        name.as_str(),
        "table_info"
            | "table_xinfo"
            | "table_list"
            | "table_exists"
            | "database_list"
            | "index_list"
            | "index_info"
            | "index_xinfo"
            | "index_exists"
            | "foreign_key_list"
            | "collation_list"
            | "compile_options"
            | "function_list"
            | "pragma_list"
            | "module_list"
    );
    if read_only_pragma {
        return Ok(());
    }
    if name == "query_only" && trailing.is_empty() && !rest.ends_with(';') {
        return Ok(());
    }
    // Allow a trailing semicolon on `PRAGMA query_only;`.
    if name == "query_only" && rest.trim_end().ends_with(';') {
        let without_semicolon = rest.trim_end().strip_suffix(';').unwrap_or(rest).trim_end();
        if without_semicolon.eq_ignore_ascii_case("query_only") {
            return Ok(());
        }
    }
    Err(read_only_error())
}

fn cell_to_value(cell: &CellValue) -> Value {
    match cell {
        CellValue::Null => Value::Null,
        CellValue::Bool(value) => Value::Integer(i64::from(*value)),
        CellValue::Int(value) => Value::Integer(*value),
        CellValue::Float(value) => Value::Real(*value),
        CellValue::Text(value) | CellValue::Other(value) => Value::Text(value.to_string()),
        CellValue::Bytes(value) => Value::Blob(value.to_vec()),
    }
}

fn cell_from_value_ref(value: ValueRef<'_>) -> CellValue {
    match value {
        ValueRef::Null => CellValue::Null,
        ValueRef::Integer(value) => CellValue::Int(value),
        ValueRef::Real(value) => CellValue::Float(value),
        ValueRef::Text(bytes) => CellValue::text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => CellValue::Bytes(bytes.to_vec().into()),
    }
}

fn map_sqlite_error(err: rusqlite::Error) -> CoreError {
    let message = err.to_string();
    let lower = message.to_lowercase();
    if lower.contains("readonly")
        || lower.contains("read-only")
        || lower.contains("read only")
        || lower.contains("query_only")
    {
        return CoreError::ReadOnlyViolation(format!("CSV connections are read-only: {message}"));
    }
    CoreError::Query(message)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use anvil_core::{Environment, InMemorySecretStore};

    fn profile_for(host: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            "csv test",
            ServiceKind::Csv,
            Environment::Dev,
            host,
            AuthMethod::None,
        )
    }

    async fn try_connect(host: &str) -> CoreResult<Arc<dyn ConnectionProvider>> {
        CsvProviderFactory
            .connect(&profile_for(host), Arc::new(InMemorySecretStore::new()))
            .await
    }

    async fn connect_profile(profile: &ConnectionProfile) -> Arc<dyn ConnectionProvider> {
        CsvProviderFactory
            .connect(profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("connect")
    }

    async fn connect_host(host: &str) -> (Arc<dyn ConnectionProvider>, Arc<dyn SqlProvider>) {
        let provider = connect_profile(&profile_for(host)).await;
        let sql = provider.clone().as_sql().expect("sql capability");
        (provider, sql)
    }

    fn text(value: &str) -> CellValue {
        CellValue::text(value.to_string())
    }

    fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn factory_kind_and_support() {
        let factory = CsvProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::Csv);

        let none = profile_for("/tmp/data.csv");
        assert!(factory.supports(&none));

        let mut credentials = profile_for("/tmp/data.csv");
        credentials.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: anvil_core::SecretKey::for_profile(Uuid::new_v4()),
        };
        assert!(!factory.supports(&credentials));

        let other = ConnectionProfile::new(
            "pg",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::None,
        );
        assert!(!factory.supports(&other));
    }

    #[tokio::test]
    async fn connect_rejects_authenticated_profile() {
        let mut profile = profile_for("/tmp/data.csv");
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: anvil_core::SecretKey::for_profile(Uuid::new_v4()),
        };
        let err = match CsvProviderFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
        {
            Ok(_) => panic!("authenticated CSV connect must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn single_csv_file_quotes_commas_and_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let csv = "\u{feff}id,name,note\n1,\"Doe, Jane\",\"line1\nline2\"\n2,\"He said \"\"hi\"\"\",\"\"\n3,plain,\n";
        let path = write_file(dir.path(), "people.csv", csv);

        let profile = profile_for(&path.to_string_lossy());
        let provider = connect_profile(&profile).await;
        assert_eq!(provider.id(), profile.id);
        assert_eq!(provider.kind(), ServiceKind::Csv);
        assert!(provider.read_only());
        provider.test_connection().await.unwrap();

        let sql = provider.clone().as_sql().expect("sql");
        assert_eq!(sql.list_databases().await.unwrap(), vec!["csv".to_string()]);

        let tables = sql.list_tables(Some("csv")).await.unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "people");
        assert_eq!(tables[0].schema.as_deref(), Some("csv"));
        assert_eq!(tables[0].kind, "table");
        assert_eq!(tables[0].row_estimate, Some(3));

        let columns = sql.describe_table(&tables[0]).await.unwrap();
        let names: Vec<&str> = columns.iter().map(|col| col.name.as_str()).collect();
        assert_eq!(names, vec!["id", "name", "note"]);
        assert!(
            columns
                .iter()
                .all(|col| col.type_name.as_deref() == Some("TEXT") && col.nullable == Some(true))
        );

        let result = sql
            .execute(QueryRequest::new(
                "SELECT id, name, note FROM people ORDER BY id",
            ))
            .await
            .unwrap();
        assert_eq!(
            result
                .columns
                .iter()
                .map(|col| col.name.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name", "note"]
        );
        assert_eq!(result.rows.len(), 3);
        assert!(!result.truncated);
        assert_eq!(
            result.rows[0],
            vec![text("1"), text("Doe, Jane"), text("line1\nline2")]
        );
        assert_eq!(
            result.rows[1],
            vec![text("2"), text("He said \"hi\""), text("")]
        );
        assert_eq!(result.rows[2], vec![text("3"), text("plain"), text("")]);

        let preview = sql.preview_sql(&tables[0], 5);
        assert_eq!(preview, "SELECT * FROM \"people\" LIMIT 5");

        provider.disconnect().await.unwrap();
        assert!(matches!(
            provider.test_connection().await,
            Err(CoreError::Connection(_))
        ));
    }

    #[tokio::test]
    async fn directory_loads_multiple_csvs_with_sanitized_names() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "2024-Sales.csv", "region,total\nwest,10\n");
        write_file(
            dir.path(),
            "Users List.csv",
            "id,first name,first name,,2col,select,weird\"col\n1,Ada,Lovelace,x,7,y,z\n",
        );
        write_file(dir.path(), "a-b.csv", "k,v\na,1\n");
        write_file(dir.path(), "a_b.csv", "k,v\nb,2\n");
        write_file(dir.path(), "notes.txt", "ignored\n");

        let (provider, sql) = connect_host(&dir.path().to_string_lossy()).await;
        assert!(provider.read_only());

        let tables = sql.list_tables(None).await.unwrap();
        let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, vec!["_2024_sales", "a_b", "a_b_2", "users_list"]);
        assert!(sql.list_tables(Some("other")).await.unwrap().is_empty());

        let users = tables
            .iter()
            .find(|table| table.name == "users_list")
            .unwrap();
        let columns = sql.describe_table(users).await.unwrap();
        let column_names: Vec<&str> = columns.iter().map(|col| col.name.as_str()).collect();
        assert_eq!(
            column_names,
            vec![
                "id",
                "first_name",
                "first_name_2",
                "column_4",
                "_2col",
                "select",
                "weird_col"
            ]
        );

        let result = sql
            .execute(QueryRequest::new(
                "SELECT \"select\", \"_2col\", weird_col FROM users_list",
            ))
            .await
            .unwrap();
        assert_eq!(result.rows[0], vec![text("y"), text("7"), text("z")]);

        let collisions = sql
            .execute(QueryRequest::new(
                "SELECT (SELECT v FROM a_b) AS first, (SELECT v FROM a_b_2) AS second",
            ))
            .await
            .unwrap();
        assert_eq!(collisions.rows[0], vec![text("1"), text("2")]);

        let sales = tables
            .iter()
            .find(|table| table.name == "_2024_sales")
            .unwrap();
        let sales_rows = sql
            .execute(QueryRequest::new(format!(
                "SELECT region, total FROM {}",
                quote_ident(&sales.name)
            )))
            .await
            .unwrap();
        assert_eq!(sales_rows.rows[0], vec![text("west"), text("10")]);
    }

    #[tokio::test]
    async fn header_only_csv_creates_empty_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "empty.csv", "id,name\n");
        let (provider, sql) = connect_host(&path.to_string_lossy()).await;
        assert!(provider.read_only());

        let tables = sql.list_tables(None).await.unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "empty");
        assert_eq!(tables[0].row_estimate, Some(0));

        let columns = sql.describe_table(&tables[0]).await.unwrap();
        assert_eq!(
            columns
                .iter()
                .map(|col| col.name.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name"]
        );

        let result = sql
            .execute(QueryRequest::new("SELECT * FROM empty"))
            .await
            .unwrap();
        assert!(result.rows.is_empty());
        assert_eq!(
            result
                .columns
                .iter()
                .map(|col| col.name.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name"]
        );
    }

    #[tokio::test]
    async fn parameters_filters_and_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "items.csv",
            "id,name,qty\n1,alpha,10\n2,beta,20\n3,gamma,30\n",
        );
        let (_, sql) = connect_host(&path.to_string_lossy()).await;

        let filtered = sql
            .execute(
                QueryRequest::new("SELECT name, qty FROM items WHERE id = ?1")
                    .with_params(vec![text("2")]),
            )
            .await
            .unwrap();
        assert_eq!(filtered.rows, vec![vec![text("beta"), text("20")]]);

        let ordered = sql
            .execute(
                QueryRequest::new("SELECT id FROM items WHERE id <> ?1 ORDER BY id DESC")
                    .with_params(vec![text("2")]),
            )
            .await
            .unwrap();
        assert_eq!(ordered.rows, vec![vec![text("3")], vec![text("1")]]);

        let null_param = sql
            .execute(QueryRequest::new("SELECT ?1 AS value").with_params(vec![CellValue::Null]))
            .await
            .unwrap();
        assert_eq!(null_param.rows, vec![vec![CellValue::Null]]);
    }

    #[tokio::test]
    async fn max_rows_marks_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "numbers.csv", "n\n1\n2\n3\n4\n5\n");
        let (_, sql) = connect_host(&path.to_string_lossy()).await;

        let limited = sql
            .execute(QueryRequest::new("SELECT n FROM numbers ORDER BY n").with_max_rows(2))
            .await
            .unwrap();
        assert_eq!(limited.rows.len(), 2);
        assert_eq!(limited.rows, vec![vec![text("1")], vec![text("2")]]);
        assert!(limited.truncated);

        let exact = sql
            .execute(QueryRequest::new("SELECT n FROM numbers ORDER BY n").with_max_rows(5))
            .await
            .unwrap();
        assert_eq!(exact.rows.len(), 5);
        assert!(!exact.truncated);

        let zero = sql
            .execute(QueryRequest::new("SELECT n FROM numbers ORDER BY n").with_max_rows(0))
            .await
            .unwrap();
        assert!(zero.rows.is_empty());
        assert!(zero.truncated);
    }

    #[tokio::test]
    async fn writes_and_query_only_escape_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "people.csv", "id,name\n1,Ada\n2,Alan\n");
        let (_, sql) = connect_host(&path.to_string_lossy()).await;

        let forbidden = [
            "INSERT INTO people (id, name) VALUES ('3', 'Grace')",
            "UPDATE people SET name = 'x'",
            "DELETE FROM people",
            "DROP TABLE people",
            "CREATE TABLE other (id TEXT)",
            "ALTER TABLE people ADD COLUMN extra TEXT",
            "WITH x AS (SELECT 1) DELETE FROM people",
            "PRAGMA query_only = OFF",
            "-- leading comment\nDELETE FROM people",
        ];
        for statement in forbidden {
            let err = sql
                .execute(QueryRequest::new(statement))
                .await
                .expect_err("write must be rejected");
            assert!(
                matches!(
                    err,
                    CoreError::ReadOnlyViolation(_) | CoreError::Unsupported(_)
                ),
                "{statement}: {err:?}"
            );
        }

        let query_only = sql
            .execute(QueryRequest::new("PRAGMA query_only"))
            .await
            .unwrap();
        assert_eq!(query_only.rows, vec![vec![CellValue::Int(1)]]);

        let result = sql
            .execute(QueryRequest::new("SELECT COUNT(*) AS total FROM people"))
            .await
            .unwrap();
        assert_eq!(result.rows, vec![vec![CellValue::Int(2)]]);

        let missing = sql
            .execute(QueryRequest::new("SELECT * FROM does_not_exist"))
            .await
            .unwrap_err();
        assert!(matches!(missing, CoreError::Query(_)));
    }

    #[tokio::test]
    async fn file_url_prefix_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "single.csv", "id\n1\n");
        let host = format!("file://{}", path.display());
        let (_, sql) = connect_host(&host).await;
        let result = sql
            .execute(QueryRequest::new("SELECT id FROM single"))
            .await
            .unwrap();
        assert_eq!(result.rows, vec![vec![text("1")]]);
    }

    #[tokio::test]
    async fn missing_and_invalid_paths_return_clear_errors() {
        let missing = try_connect("/definitely/missing/file.csv")
            .await
            .err()
            .expect("missing path must fail");
        assert!(matches!(missing, CoreError::InvalidProfile(_)));
        assert!(missing.to_string().contains("file.csv"));

        let dir = tempfile::tempdir().unwrap();
        let empty_dir = dir.path().join("empty");
        std::fs::create_dir(&empty_dir).unwrap();
        let no_csv = try_connect(&empty_dir.to_string_lossy())
            .await
            .err()
            .expect("empty directory must fail");
        assert!(matches!(no_csv, CoreError::InvalidProfile(_)));

        let text_path = write_file(dir.path(), "notes.txt", "hello");
        let non_csv = try_connect(&text_path.to_string_lossy())
            .await
            .err()
            .expect("non-csv file must fail");
        assert!(matches!(non_csv, CoreError::InvalidProfile(_)));

        let blank = try_connect("   ")
            .await
            .err()
            .expect("blank host must fail");
        assert!(matches!(blank, CoreError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn malformed_csv_reports_file_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "broken.csv", "a,b\n1,2,3\n");
        let err = try_connect(&path.to_string_lossy())
            .await
            .err()
            .expect("malformed CSV must fail");
        assert!(matches!(
            err,
            CoreError::Provider(_) | CoreError::InvalidProfile(_)
        ));
        assert!(err.to_string().contains("broken.csv"), "{err}");

        let empty = write_file(dir.path(), "empty-file.csv", "");
        let err = try_connect(&empty.to_string_lossy())
            .await
            .err()
            .expect("empty CSV must fail");
        assert!(matches!(
            err,
            CoreError::Provider(_) | CoreError::InvalidProfile(_)
        ));
        assert!(err.to_string().contains("empty-file.csv"), "{err}");
    }

    #[tokio::test]
    async fn direct_provider_exposes_file_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "Inventory.csv", "sku,qty\nA1,4\n");
        let provider = CsvProvider::open(Uuid::new_v4(), &path.to_string_lossy()).unwrap();
        assert_eq!(provider.source_path(), path.as_path());
        assert_eq!(provider.files().len(), 1);
        let info = &provider.files()[0];
        assert_eq!(info.table, "inventory");
        assert_eq!(info.path, path);
        assert_eq!(info.columns, vec!["sku", "qty"]);
    }
}
