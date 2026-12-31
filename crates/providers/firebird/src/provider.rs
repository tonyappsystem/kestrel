//! `rsfbclient` backed [`SqlProvider`] implementation for Firebird.

use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anvil_core::{
    AdminObject, AdminObjectKind, AdminObjectList, AuthMethod, CellValue, ColumnMeta,
    ConnectionProfile, ConnectionProvider, CoreError, CoreResult, ObjectDetails, PrincipalInfo,
    ProviderFactory, QueryRequest, RoleAttributes, RoleInfo, RoutineKind, RoutineRef, SecretStore,
    SequenceRef, ServiceKind, SqlAdminProvider, SqlProvider, SshAuth, SshTunnelConfig, TableRef,
    TabularResult, ensure_writable,
};
use async_trait::async_trait;
use rsfbclient::prelude::*;
use rsfbclient::{Column, FbError, Row, SimpleConnection, SqlType, builder_pure_rust};
use uuid::Uuid;

/// Row limit applied when a request does not specify one.
pub const DEFAULT_MAX_ROWS: usize = 5_000;

/// Hard upper bound for requested row limits.
pub const MAX_ROWS_LIMIT: usize = 100_000;

type FbConn = SimpleConnection;

struct SshTunnel {
    local_port: u16,
    child: Mutex<Option<Child>>,
    askpass_files: Vec<PathBuf>,
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        for path in &self.askpass_files {
            let _ = fs::remove_file(path);
        }
    }
}

fn start_ssh_tunnel(
    cfg: &SshTunnelConfig,
    remote_host: &str,
    remote_port: u16,
    ssh_password: Option<&str>,
) -> CoreResult<SshTunnel> {
    let listener = TcpListener::bind(("127.0.0.1", cfg.local_port.unwrap_or(0)))
        .map_err(|e| CoreError::InvalidProfile(format!("ssh tunnel bind failed: {e}")))?;
    let local_port = listener
        .local_addr()
        .map_err(|e| CoreError::InvalidProfile(e.to_string()))?
        .port();
    drop(listener);

    let mut cmd = Command::new("ssh");
    let mut askpass_files = Vec::new();
    cmd.arg("-N")
        .arg("-L")
        .arg(format!("{local_port}:{remote_host}:{remote_port}"))
        .arg("-p")
        .arg(cfg.port.to_string())
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    match &cfg.auth {
        SshAuth::PrivateKey { path, .. } => {
            cmd.arg("-o").arg("BatchMode=yes").arg("-i").arg(path);
        }
        SshAuth::Password { .. } => {
            let password = ssh_password.ok_or_else(|| {
                CoreError::Auth("ssh password auth requires a secret".to_string())
            })?;
            let dir = std::env::temp_dir();
            let nonce = uuid::Uuid::new_v4();
            let pass_path = dir.join(format!("anvil-ssh-pass-{nonce}"));
            let askpass_path = dir.join(format!("anvil-ssh-askpass-{nonce}.sh"));

            {
                let mut f = fs::File::create(&pass_path).map_err(|e| {
                    CoreError::Connection(format!("failed to create ssh askpass file: {e}"))
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    f.set_permissions(fs::Permissions::from_mode(0o600))
                        .map_err(|e| {
                            CoreError::Connection(format!("failed to secure ssh askpass file: {e}"))
                        })?;
                }
                f.write_all(password.as_bytes()).map_err(|e| {
                    CoreError::Connection(format!("failed to write ssh askpass file: {e}"))
                })?;
            }

            {
                let mut f = fs::File::create(&askpass_path).map_err(|e| {
                    CoreError::Connection(format!("failed to create ssh askpass helper: {e}"))
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    f.set_permissions(fs::Permissions::from_mode(0o700))
                        .map_err(|e| {
                            CoreError::Connection(format!(
                                "failed to secure ssh askpass helper: {e}"
                            ))
                        })?;
                }
                // Helper prints password; ssh invokes it via SSH_ASKPASS.
                let script = format!("#!/bin/sh\n/bin/cat {}\n", shell_escape_path(&pass_path));
                f.write_all(script.as_bytes()).map_err(|e| {
                    CoreError::Connection(format!("failed to write ssh askpass helper: {e}"))
                })?;
            }

            cmd.arg("-o")
                .arg("StrictHostKeyChecking=accept-new")
                .arg("-o")
                .arg("PreferredAuthentications=password,keyboard-interactive")
                .arg("-o")
                .arg("PubkeyAuthentication=no")
                .arg("-o")
                .arg("NumberOfPasswordPrompts=1")
                .env("SSH_ASKPASS", &askpass_path)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("DISPLAY", "anvil");
            askpass_files.push(pass_path);
            askpass_files.push(askpass_path);
        }
    }

    cmd.arg(format!("{}@{}", cfg.username, cfg.host));

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::Connection(format!("failed to start ssh tunnel: {e}")))?;

    // Give ssh a moment to establish the tunnel.
    std::thread::sleep(std::time::Duration::from_millis(400));
    if let Some(status) = child
        .try_wait()
        .map_err(|e| CoreError::Connection(format!("failed to check ssh tunnel: {e}")))?
    {
        for path in &askpass_files {
            let _ = fs::remove_file(path);
        }
        return Err(CoreError::Connection(format!(
            "ssh tunnel exited early with status {status}"
        )));
    }

    Ok(SshTunnel {
        local_port,
        child: Mutex::new(Some(child)),
        askpass_files,
    })
}

fn shell_escape_path(path: &PathBuf) -> String {
    let s = path.to_string_lossy();
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn resolve_database(profile: &ConnectionProfile) -> CoreResult<String> {
    let db = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            CoreError::InvalidProfile(
                "Firebird profile requires a database path or alias".to_string(),
            )
        })?;
    Ok(db.to_string())
}

fn resolve_username(auth: &AuthMethod) -> CoreResult<String> {
    match auth {
        AuthMethod::Credentials { username, .. } => {
            let name = username.trim();
            if name.is_empty() {
                return Err(CoreError::InvalidProfile(
                    "Firebird username must not be empty".to_string(),
                ));
            }
            Ok(name.to_string())
        }
        _ => Err(CoreError::InvalidProfile(
            "Firebird requires username/password authentication".to_string(),
        )),
    }
}

fn map_firebird_error(err: FbError) -> CoreError {
    let message = err.to_string();
    let lower = message.to_ascii_lowercase();
    if lower.contains("read-only") || lower.contains("read only") {
        return CoreError::ReadOnlyViolation(message);
    }
    if lower.contains("password") || lower.contains("authentication") || lower.contains("login") {
        return CoreError::Auth(message);
    }
    if lower.contains("connect") || lower.contains("network") || lower.contains("i/o") {
        return CoreError::Connection(message);
    }
    CoreError::Query(message)
}

fn cell_from_sql_type(value: SqlType) -> CellValue {
    match value {
        SqlType::Null => CellValue::Null,
        SqlType::Text(v) => CellValue::text(v),
        SqlType::Integer(v) => CellValue::Int(v),
        SqlType::Floating(v) => CellValue::Float(v),
        SqlType::Boolean(v) => CellValue::Bool(v),
        SqlType::Timestamp(ts) => CellValue::other(ts.to_string()),
        SqlType::Binary(bytes) => CellValue::Bytes(Arc::from(bytes.into_boxed_slice())),
    }
}

fn row_to_cells(row: Row) -> Vec<CellValue> {
    row.cols
        .into_iter()
        .map(|c| cell_from_sql_type(c.value))
        .collect()
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_embedded_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h.is_empty() || h == "embedded" || h == "local" || h == "localhost-embedded"
}

/// Native Firebird connection provider.
pub struct FirebirdProvider {
    id: Uuid,
    read_only: bool,
    host: String,
    port: u16,
    database: String,
    username: String,
    password: String,
    ssh_tunnel: Option<SshTunnelConfig>,
    ssh_password: Option<String>,
    client_library: Option<String>,
    connection: Mutex<Option<FbConn>>,
    tunnel: Mutex<Option<SshTunnel>>,
    closed: AtomicBool,
}

impl FirebirdProvider {
    pub fn new(
        id: Uuid,
        host: impl Into<String>,
        port: u16,
        database: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        read_only: bool,
        ssh_tunnel: Option<SshTunnelConfig>,
        ssh_password: Option<String>,
        client_library: Option<String>,
    ) -> Self {
        Self {
            id,
            read_only,
            host: host.into(),
            port,
            database: database.into(),
            username: username.into(),
            password: password.into(),
            ssh_tunnel,
            ssh_password,
            client_library,
            connection: Mutex::new(None),
            tunnel: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    fn connect(&self) -> CoreResult<(FbConn, Option<SshTunnel>)> {
        let (host, port, tunnel) = if let Some(cfg) = &self.ssh_tunnel {
            let tunnel =
                start_ssh_tunnel(cfg, &self.host, self.port, self.ssh_password.as_deref())?;
            ("127.0.0.1".to_string(), tunnel.local_port, Some(tunnel))
        } else {
            (self.host.clone(), self.port, None)
        };

        let embedded = tunnel.is_none() && is_embedded_host(&host);
        let conn = if embedded {
            let lib_path = self
                .client_library
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or_default();
            let lib_path = if lib_path.is_empty() {
                if cfg!(target_os = "macos") {
                    "libfbclient.dylib"
                } else if cfg!(target_os = "windows") {
                    "fbclient.dll"
                } else {
                    "libfbclient.so"
                }
            } else {
                lib_path
            };
            let mut builder = rsfbclient::builder_native()
                .with_dyn_load(lib_path)
                .with_embedded();
            builder.db_name(&self.database).user(&self.username);
            // Embedded builder does not expose pass(); rely on embedded/OS auth.
            builder.connect().map_err(map_firebird_error)?.into()
        } else {
            let mut builder = builder_pure_rust();
            builder
                .host(&host)
                .port(port)
                .db_name(&self.database)
                .user(&self.username)
                .pass(&self.password)
                .connect()
                .map_err(map_firebird_error)?
                .into()
        };
        Ok((conn, tunnel))
    }

    fn with_connection<T>(
        &self,
        operation: impl FnOnce(&mut FbConn) -> CoreResult<T>,
    ) -> CoreResult<T> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Connection("disconnected".to_string()));
        }
        let mut guard = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut tunnel_guard = self
            .tunnel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Connection("disconnected".to_string()));
        }
        if guard.is_none() {
            let (conn, tunnel) = self.connect()?;
            *guard = Some(conn);
            *tunnel_guard = tunnel;
        }
        let conn = guard
            .as_mut()
            .ok_or_else(|| CoreError::Internal("missing Firebird connection".to_string()))?;
        match operation(conn) {
            Ok(value) => Ok(value),
            Err(err) => {
                if matches!(err, CoreError::Connection(_)) {
                    *guard = None;
                    *tunnel_guard = None;
                }
                Err(err)
            }
        }
    }
}

#[async_trait]
impl ConnectionProvider for FirebirdProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Firebird
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.with_connection(|conn| {
            let _rows: Vec<Row> = conn
                .query("SELECT 1 FROM RDB$DATABASE", ())
                .map_err(map_firebird_error)?;
            Ok(())
        })
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.closed.store(true, Ordering::SeqCst);
        let mut guard = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut tunnel_guard = self
            .tunnel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
        *tunnel_guard = None;
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }

    fn as_sql_admin(self: Arc<Self>) -> Option<Arc<dyn SqlAdminProvider>> {
        Some(self)
    }
}

fn is_select_like(sql: &str) -> bool {
    let s = sql.trim_start().to_ascii_lowercase();
    s.starts_with("select")
        || s.starts_with("with")
        || s.starts_with("show")
        || s.starts_with("execute block")
}

#[async_trait]
impl SqlProvider for FirebirdProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let name = std::path::Path::new(&self.database)
            .file_name()
            .and_then(|v| v.to_str())
            .filter(|v| !v.is_empty())
            .unwrap_or(self.database.as_str())
            .to_string();
        Ok(vec![name])
    }

    async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        self.with_connection(|conn| {
            let sql = "SELECT TRIM(RDB$RELATION_NAME) AS NAME, \
                              CASE WHEN RDB$VIEW_BLR IS NULL THEN 'table' ELSE 'view' END AS KIND \
                       FROM RDB$RELATIONS \
                       WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 \
                         AND COALESCE(RDB$RELATION_TYPE, 0) <= 1 \
                       ORDER BY 1";
            let rows: Vec<Row> = conn.query(sql, ()).map_err(map_firebird_error)?;
            let mut tables = Vec::with_capacity(rows.len());
            for row in rows {
                let name = row_value_string(&row, 0)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let kind = row_value_string(&row, 1)
                    .unwrap_or_else(|| "table".to_string())
                    .trim()
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let row_estimate = if kind == "table" {
                    let q = format!("SELECT COUNT(*) FROM {}", quote_ident(&name));
                    conn.query(&q, ())
                        .ok()
                        .and_then(|r: Vec<Row>| r.into_iter().next())
                        .and_then(|r| row_value_i64(&r, 0))
                        .and_then(|n| u64::try_from(n.max(0)).ok())
                } else {
                    None
                };
                tables.push(TableRef {
                    schema: None,
                    name,
                    kind,
                    row_estimate,
                });
            }
            Ok(tables)
        })
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        self.with_connection(|conn| {
            let sql = "SELECT TRIM(rf.RDB$FIELD_NAME) AS NAME, \
                              TRIM(CASE f.RDB$FIELD_TYPE \
                                WHEN 7 THEN 'SMALLINT' \
                                WHEN 8 THEN 'INTEGER' \
                                WHEN 10 THEN 'FLOAT' \
                                WHEN 12 THEN 'DATE' \
                                WHEN 13 THEN 'TIME' \
                                WHEN 14 THEN 'CHAR' \
                                WHEN 16 THEN 'BIGINT' \
                                WHEN 27 THEN 'DOUBLE PRECISION' \
                                WHEN 35 THEN 'TIMESTAMP' \
                                WHEN 37 THEN 'VARCHAR' \
                                WHEN 261 THEN 'BLOB' \
                                ELSE 'UNKNOWN' END) AS TYPE_NAME, \
                              COALESCE(rf.RDB$NULL_FLAG, 0) AS NOT_NULL \
                       FROM RDB$RELATION_FIELDS rf \
                       JOIN RDB$FIELDS f ON rf.RDB$FIELD_SOURCE = f.RDB$FIELD_NAME \
                       WHERE TRIM(rf.RDB$RELATION_NAME) = ? \
                       ORDER BY rf.RDB$FIELD_POSITION";
            let params = vec![SqlType::Text(table.name.trim().to_string())];
            let rows: Vec<Row> = conn.query(sql, params).map_err(map_firebird_error)?;
            let mut columns = Vec::with_capacity(rows.len());
            for row in rows {
                let name = row_value_string(&row, 0)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let type_name = row_value_string(&row, 1)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let not_null = row_value_i64(&row, 2).unwrap_or(0);
                columns.push(ColumnMeta {
                    name,
                    type_name: if type_name.is_empty() {
                        None
                    } else {
                        Some(type_name)
                    },
                    nullable: Some(not_null == 0),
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

        if effective_read_only && !is_select_like(&request.sql) {
            return Err(CoreError::ReadOnlyViolation(
                "Connection is read-only".to_string(),
            ));
        }
        if !effective_read_only && self.read_only {
            ensure_writable(false)?;
        }

        self.with_connection(|conn| {
            let params = request
                .params
                .iter()
                .map(cell_to_sql_type)
                .collect::<Vec<_>>();
            execute_sql(
                conn,
                &request.sql,
                params,
                max_rows,
                request.cancel.as_ref(),
            )
        })
    }

    async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
        let table = TableRef::new(name.to_string());
        let meta_cols = self.describe_table(&table).await.unwrap_or_default();
        let columns = meta_cols
            .into_iter()
            .map(|c| anvil_core::object_info::ObjectColumn {
                name: c.name,
                sql_type: c.type_name.unwrap_or_else(|| "UNKNOWN".to_string()),
                nullable: c.nullable.unwrap_or(true),
                default: None,
                identity: false,
                is_pk: false,
            })
            .collect::<Vec<_>>();

        let (indexes, foreign_keys, triggers) = self.with_connection(|conn| {
            let indexes = list_indexes(conn, name).unwrap_or_default();
            let foreign_keys = list_foreign_keys(conn, name).unwrap_or_default();
            let triggers = list_triggers(conn, name).unwrap_or_default();
            Ok((indexes, foreign_keys, triggers))
        }).unwrap_or_default();

        Ok(ObjectDetails {
            schema: String::new(),
            name: name.to_string(),
            kind: "table".to_string(),
            columns,
            indexes,
            foreign_keys,
            referenced_by: Vec::new(),
            row_estimate: None,
            triggers,
        })
    }

    async fn list_routines(&self, _schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
        self.with_connection(|conn| {
            let mut routines = Vec::new();
            let proc_rows: Vec<Row> = conn
                .query(
                    "SELECT TRIM(RDB$PROCEDURE_NAME) FROM RDB$PROCEDURES WHERE COALESCE(RDB$SYSTEM_FLAG,0)=0 ORDER BY 1",
                    (),
                )
                .map_err(map_firebird_error)?;
            for row in proc_rows {
                if let Some(name) = row_value_string(&row, 0) {
                    let name = name.trim().to_string();
                    if !name.is_empty() {
                        routines.push(RoutineRef {
                            schema: None,
                            name,
                            kind: RoutineKind::Procedure,
                            arguments: None,
                            return_type: None,
                        });
                    }
                }
            }

            let fn_rows: Vec<Row> = conn
                .query(
                    "SELECT TRIM(RDB$FUNCTION_NAME) FROM RDB$FUNCTIONS WHERE COALESCE(RDB$SYSTEM_FLAG,0)=0 ORDER BY 1",
                    (),
                )
                .map_err(map_firebird_error)?;
            for row in fn_rows {
                if let Some(name) = row_value_string(&row, 0) {
                    let name = name.trim().to_string();
                    if !name.is_empty() {
                        routines.push(RoutineRef {
                            schema: None,
                            name,
                            kind: RoutineKind::Function,
                            arguments: None,
                            return_type: None,
                        });
                    }
                }
            }
            Ok(routines)
        })
    }

    async fn get_routine_definition(&self, routine: &RoutineRef) -> CoreResult<String> {
        self.with_connection(|conn| {
            let (sql, params) = match routine.kind {
                RoutineKind::Procedure => (
                    "SELECT RDB$PROCEDURE_SOURCE FROM RDB$PROCEDURES WHERE TRIM(RDB$PROCEDURE_NAME)=?",
                    vec![SqlType::Text(routine.name.trim().to_string())],
                ),
                RoutineKind::Function => (
                    "SELECT RDB$FUNCTION_SOURCE FROM RDB$FUNCTIONS WHERE TRIM(RDB$FUNCTION_NAME)=?",
                    vec![SqlType::Text(routine.name.trim().to_string())],
                ),
            };
            let rows: Vec<Row> = conn.query(sql, params).map_err(map_firebird_error)?;
            let source = rows
                .into_iter()
                .next()
                .and_then(|r| row_value_string(&r, 0))
                .unwrap_or_default();
            if source.trim().is_empty() {
                return Ok(format!("-- No source available for {}", routine.name));
            }
            let kind = match routine.kind {
                RoutineKind::Procedure => "PROCEDURE",
                RoutineKind::Function => "FUNCTION",
            };
            Ok(format!(
                "SET TERM ^ ;\nCREATE OR ALTER {kind} {} \n{}\n^\nSET TERM ; ^",
                quote_ident(&routine.name),
                source.trim()
            ))
        })
    }

    async fn list_sequences(&self, _schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
        self.with_connection(|conn| {
            let rows: Vec<Row> = conn
                .query(
                    "SELECT TRIM(RDB$GENERATOR_NAME) FROM RDB$GENERATORS WHERE COALESCE(RDB$SYSTEM_FLAG,0)=0 ORDER BY 1",
                    (),
                )
                .map_err(map_firebird_error)?;
            let mut seqs = Vec::new();
            for row in rows {
                let Some(name) = row_value_string(&row, 0) else { continue; };
                let name = name.trim().to_string();
                if name.is_empty() { continue; }
                let current = conn
                    .query(&format!("SELECT GEN_ID({}, 0) FROM RDB$DATABASE", quote_ident(&name)), ())
                    .ok()
                    .and_then(|r: Vec<Row>| r.into_iter().next())
                    .and_then(|r| row_value_i64(&r, 0))
                    .map(|v| v.to_string());
                seqs.push(SequenceRef {
                    schema: None,
                    name,
                    data_type: "BIGINT".to_string(),
                    start_value: None,
                    increment: Some("1".to_string()),
                    current_value: current,
                });
            }
            Ok(seqs)
        })
    }
}

fn list_indexes(conn: &mut FbConn, table: &str) -> CoreResult<Vec<anvil_core::object_info::ObjectIndex>> {
    let rows: Vec<Row> = conn.query(
        "select trim(i.rdb$index_name), coalesce(i.rdb$unique_flag,0), coalesce(i.rdb$index_type,0), trim(coalesce(s.rdb$field_name,'')) \
         from rdb$indices i left join rdb$index_segments s on s.rdb$index_name=i.rdb$index_name \
         where trim(i.rdb$relation_name)=? and coalesce(i.rdb$system_flag,0)=0 \
         order by i.rdb$index_name, s.rdb$field_position",
        vec![SqlType::Text(table.trim().to_string())],
    ).map_err(map_firebird_error)?;
    let mut map: std::collections::BTreeMap<String, anvil_core::object_info::ObjectIndex> = std::collections::BTreeMap::new();
    for row in rows {
        let name = row_value_string(&row, 0).unwrap_or_default().trim().to_string();
        if name.is_empty() { continue; }
        let unique = row_value_i64(&row, 1).unwrap_or(0) == 1;
        let col = row_value_string(&row, 3).unwrap_or_default().trim().to_string();
        let entry = map.entry(name.clone()).or_insert(anvil_core::object_info::ObjectIndex {
            name,
            unique,
            primary: false,
            columns: Vec::new(),
            included: Vec::new(),
        });
        if !col.is_empty() { entry.columns.push(col); }
    }
    Ok(map.into_values().collect())
}

fn list_foreign_keys(conn: &mut FbConn, table: &str) -> CoreResult<Vec<anvil_core::object_info::ForeignKey>> {
    let rows: Vec<Row> = conn.query(
        "select trim(rc.rdb$constraint_name), trim(coalesce(i.rdb$relation_name,'')), trim(coalesce(s.rdb$field_name,'')), \
                trim(coalesce(ref_i.rdb$relation_name,'')), trim(coalesce(ref_s.rdb$field_name,'')) \
         from rdb$relation_constraints rc \
         join rdb$indices i on i.rdb$index_name=rc.rdb$index_name \
         left join rdb$index_segments s on s.rdb$index_name=i.rdb$index_name \
         left join rdb$ref_constraints refc on refc.rdb$constraint_name=rc.rdb$constraint_name \
         left join rdb$indices ref_i on ref_i.rdb$index_name=refc.rdb$const_name_uq \
         left join rdb$index_segments ref_s on ref_s.rdb$index_name=ref_i.rdb$index_name and ref_s.rdb$field_position=s.rdb$field_position \
         where rc.rdb$constraint_type='FOREIGN KEY' and trim(i.rdb$relation_name)=? \
         order by rc.rdb$constraint_name, s.rdb$field_position",
        vec![SqlType::Text(table.trim().to_string())],
    ).map_err(map_firebird_error)?;
    let mut map: std::collections::BTreeMap<String, anvil_core::object_info::ForeignKey> = std::collections::BTreeMap::new();
    for row in rows {
        let name = row_value_string(&row, 0).unwrap_or_default().trim().to_string();
        if name.is_empty() { continue; }
        let src_table = row_value_string(&row, 1).unwrap_or_default().trim().to_string();
        let src_col = row_value_string(&row, 2).unwrap_or_default().trim().to_string();
        let ref_table = row_value_string(&row, 3).unwrap_or_default().trim().to_string();
        let ref_col = row_value_string(&row, 4).unwrap_or_default().trim().to_string();
        let entry = map.entry(name.clone()).or_insert(anvil_core::object_info::ForeignKey {
            name,
            schema: String::new(),
            table: src_table,
            columns: Vec::new(),
            ref_schema: String::new(),
            ref_table,
            ref_columns: Vec::new(),
        });
        if !src_col.is_empty() && !entry.columns.iter().any(|c| c == &src_col) { entry.columns.push(src_col); }
        if !ref_col.is_empty() && !entry.ref_columns.iter().any(|c| c == &ref_col) { entry.ref_columns.push(ref_col); }
    }
    Ok(map.into_values().collect())
}

fn list_triggers(conn: &mut FbConn, table: &str) -> CoreResult<Vec<anvil_core::object_info::TriggerInfo>> {
    let rows: Vec<Row> = conn.query(
        "select trim(rdb$trigger_name), coalesce(rdb$trigger_type,0), coalesce(rdb$trigger_inactive,0) \
         from rdb$triggers where trim(coalesce(rdb$relation_name,''))=? and coalesce(rdb$system_flag,0)=0 order by 1",
        vec![SqlType::Text(table.trim().to_string())],
    ).map_err(map_firebird_error)?;
    let mut out = Vec::new();
    for row in rows {
        let name = row_value_string(&row, 0).unwrap_or_default().trim().to_string();
        if name.is_empty() { continue; }
        let ttype = row_value_i64(&row, 1).unwrap_or(0) as i16;
        let inactive = row_value_i64(&row, 2).unwrap_or(0) != 0;
        let (timing, event) = super::engine::metadata::trigger_timing_and_event(ttype);
        out.push(anvil_core::object_info::TriggerInfo {
            name,
            timing: timing.to_string(),
            events: vec![event.to_string()],
            enabled: !inactive,
        });
    }
    Ok(out)
}

fn execute_sql(
    conn: &mut FbConn,
    sql: &str,
    params: Vec<SqlType>,
    max_rows: usize,
    cancel: Option<&anvil_core::CancellationToken>,
) -> CoreResult<TabularResult> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(CoreError::Cancelled);
    }

    if !is_select_like(sql) {
        let affected = conn.execute(sql, params).map_err(map_firebird_error)?;
        let mut result = TabularResult::empty();
        result.rows_affected = Some(affected as u64);
        return Ok(result);
    }

    let rows: Vec<Row> = conn.query(sql, params).map_err(map_firebird_error)?;
    rows_to_result(rows, max_rows, cancel)
}

fn rows_to_result(
    rows: Vec<Row>,
    max_rows: usize,
    cancel: Option<&anvil_core::CancellationToken>,
) -> CoreResult<TabularResult> {
    let mut result_rows = Vec::new();
    let mut truncated = false;
    let mut columns: Vec<ColumnMeta> = Vec::new();

    for (idx, row) in rows.into_iter().enumerate() {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(CoreError::Cancelled);
        }
        if idx == 0 {
            columns = row
                .cols
                .iter()
                .map(|c: &Column| ColumnMeta::new(c.name.clone()))
                .collect();
            if columns.is_empty() {
                columns = (0..row.cols.len())
                    .map(|i| ColumnMeta::new(format!("col{}", i + 1)))
                    .collect();
            }
        }
        if result_rows.len() >= max_rows {
            truncated = true;
            break;
        }
        result_rows.push(row_to_cells(row));
    }

    let mut result = TabularResult::new(columns, result_rows);
    result.truncated = truncated;
    Ok(result)
}

fn row_value_string(row: &Row, idx: usize) -> Option<String> {
    row.cols.get(idx).map(|c| match &c.value {
        SqlType::Text(v) => v.clone(),
        SqlType::Integer(v) => v.to_string(),
        SqlType::Floating(v) => v.to_string(),
        SqlType::Boolean(v) => v.to_string(),
        SqlType::Timestamp(v) => v.to_string(),
        SqlType::Null => String::new(),
        SqlType::Binary(v) => format!("<{} bytes>", v.len()),
    })
}

fn row_value_i64(row: &Row, idx: usize) -> Option<i64> {
    row.cols.get(idx).and_then(|c| match c.value {
        SqlType::Integer(v) => Some(v),
        SqlType::Floating(v) => Some(v as i64),
        SqlType::Boolean(v) => Some(if v { 1 } else { 0 }),
        _ => None,
    })
}

fn cell_to_sql_type(value: &CellValue) -> SqlType {
    match value {
        CellValue::Null => SqlType::Null,
        CellValue::Bool(v) => SqlType::Boolean(*v),
        CellValue::Int(v) => SqlType::Integer(*v),
        CellValue::Float(v) => SqlType::Floating(*v),
        CellValue::Text(v) | CellValue::Other(v) => SqlType::Text(v.to_string()),
        CellValue::Bytes(v) => SqlType::Binary(v.to_vec()),
    }
}

#[async_trait]
impl SqlAdminProvider for FirebirdProvider {
    fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
        &[
            AdminObjectKind::Roles,
            AdminObjectKind::DatabasePrincipals,
            AdminObjectKind::ServerPrincipals,
        ]
    }

    async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
        match kind {
            AdminObjectKind::Roles => self.with_connection(|conn| {
                let rows: Vec<Row> = conn
                    .query(
                        "SELECT TRIM(RDB$ROLE_NAME), COALESCE(RDB$SYSTEM_FLAG,0), TRIM(COALESCE(RDB$OWNER_NAME,'')) \
                         FROM RDB$ROLES ORDER BY 1",
                        (),
                    )
                    .map_err(map_firebird_error)?;
                let mut objects = Vec::new();
                for row in rows {
                    let name = row_value_string(&row, 0).unwrap_or_default().trim().to_string();
                    if name.is_empty() { continue; }
                    let system = row_value_i64(&row, 1).unwrap_or(0) != 0;
                    objects.push(AdminObject::Role(RoleInfo {
                        name,
                        comment: None,
                        attributes: RoleAttributes::default(),
                        is_system: system,
                    }));
                }
                Ok(AdminObjectList { objects, partial: false })
            }),
            AdminObjectKind::DatabasePrincipals | AdminObjectKind::ServerPrincipals => self.with_connection(|conn| {
                // SEC$USERS exists in FB 2.5+/3.0+. Best-effort.
                let rows: Vec<Row> = match conn.query(
                    "SELECT TRIM(SEC$USER_NAME), COALESCE(SEC$ADMIN,0), COALESCE(SEC$ACTIVE,0) FROM SEC$USERS ORDER BY 1",
                    (),
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let msg = e.to_string().to_ascii_lowercase();
                        if msg.contains("sec$users") || msg.contains("not defined") {
                            return Ok(AdminObjectList { objects: Vec::new(), partial: true });
                        }
                        return Err(map_firebird_error(e));
                    }
                };
                let mut objects = Vec::new();
                for row in rows {
                    let name = row_value_string(&row, 0).unwrap_or_default().trim().to_string();
                    if name.is_empty() { continue; }
                    let admin = row_value_i64(&row, 1).unwrap_or(0) != 0;
                    let active = row_value_i64(&row, 2).unwrap_or(1) != 0;
                    objects.push(AdminObject::Principal(PrincipalInfo {
                        name,
                        type_code: "U".to_string(),
                        type_desc: if admin { "USER (admin)".to_string() } else { "USER".to_string() },
                        is_role: false,
                        is_fixed: false,
                        is_disabled: !active,
                        default_database: None,
                        default_schema: None,
                        login_name: None,
                        owner: None,
                    }));
                }
                Ok(AdminObjectList { objects, partial: false })
            }),
            _ => Err(CoreError::Unsupported(
                "this admin object kind is not supported for Firebird",
            )),
        }
    }
}

/// Creates [`FirebirdProvider`] instances for Firebird profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct FirebirdProviderFactory;

impl FirebirdProviderFactory {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for FirebirdProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Firebird
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Firebird
            && matches!(profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        if profile.kind != ServiceKind::Firebird {
            return Err(CoreError::InvalidProfile(format!(
                "Firebird provider cannot connect {} profiles",
                profile.kind.label()
            )));
        }
        let username = resolve_username(&profile.auth)?;
        let secret_key = profile.auth.secret_key().ok_or_else(|| {
            CoreError::InvalidProfile("Firebird profile is missing a secret key".to_string())
        })?;
        let password = secrets
            .get(secret_key)?
            .ok_or_else(|| CoreError::Secret("missing Firebird password".to_string()))?;
        let host = profile.host.trim().to_string();
        let port = profile.port.unwrap_or(3050);
        let database = resolve_database(profile)?;
        let embedded = is_embedded_host(&host);
        if host.is_empty() && !embedded {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }

        let ssh_password = match &profile.ssh_tunnel {
            Some(SshTunnelConfig {
                auth: SshAuth::Password { secret_key },
                ..
            }) => Some(
                secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::Secret("missing SSH password".to_string()))?,
            ),
            _ => None,
        };

        let provider = FirebirdProvider::new(
            profile.id,
            host,
            port,
            database,
            username,
            password,
            profile.read_only,
            profile.ssh_tunnel.clone(),
            ssh_password,
            profile.firebird_client.clone(),
        );
        Ok(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{AuthMethod, ConnectionProfile, Environment, SecretKey, ServiceKind};

    fn profile() -> ConnectionProfile {
        let mut p = ConnectionProfile::new(
            "fb",
            ServiceKind::Firebird,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "SYSDBA".to_string(),
                secret_key: SecretKey::for_profile(uuid::Uuid::new_v4()),
            },
        );
        p.port = Some(3050);
        p.database = Some("/tmp/test.fdb".to_string());
        p
    }

    #[test]
    fn factory_supports_firebird_credentials() {
        let f = FirebirdProviderFactory::new();
        assert!(f.supports(&profile()));
    }

    #[test]
    fn resolve_database_requires_value() {
        let mut p = profile();
        p.database = None;
        let err = resolve_database(&p).unwrap_err();
        assert!(format!("{err}").to_lowercase().contains("database"));
    }

    #[test]
    fn is_select_like_detects_queries() {
        assert!(is_select_like("select * from rdb$database"));
        assert!(is_select_like(
            "  WITH x as (select 1 from rdb$database) select * from x"
        ));
        assert!(is_select_like("execute block returns (x int) as begin end"));
        assert!(!is_select_like("insert into t values (1)"));
    }
}
