#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbHealth {
    pub database_name: String,
    pub oit: i64,
    pub oat: i64,
    pub next_transaction: i64,
    pub active_gap: i64,
    pub oit_gap: i64,
    pub page_size: i64,
    pub page_buffers: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthLevel {
    Ok,
    Warn,
    Critical,
}

pub fn classify_health(h: &DbHealth) -> HealthLevel {
    match h.active_gap {
        0..=50_000 => HealthLevel::Ok,
        50_001..=200_000 => HealthLevel::Warn,
        _ => HealthLevel::Critical,
    }
}

pub const Q_DB_HEALTH: &str = r#"
select
  trim(coalesce(mon$database_name, '')) as database_name,
  coalesce(mon$oldest_transaction, 0) as oit,
  coalesce(mon$oldest_active, 0) as oat,
  coalesce(mon$next_transaction, 0) as next_tx,
  (coalesce(mon$next_transaction, 0) - coalesce(mon$oldest_active, 0)) as active_gap,
  (coalesce(mon$next_transaction, 0) - coalesce(mon$oldest_transaction, 0)) as oit_gap,
  coalesce(mon$page_size, 0) as page_size,
  coalesce(mon$page_buffers, 0) as page_buffers
from mon$database
"#;

pub const Q_ACTIVE_STATEMENTS: &str = r#"
select
  s.mon$statement_id,
  s.mon$attachment_id,
  s.mon$state,
  cast(s.mon$sql_text as varchar(8191)) as sql_text,
  datediff(second from s.mon$timestamp to current_timestamp) as seconds_running
from mon$statements s
where s.mon$sql_text is not null
order by seconds_running desc
"#;

pub const Q_ATTACHMENTS: &str = r#"
select
  a.mon$attachment_id,
  trim(coalesce(a.mon$user, '')) as user_name,
  trim(coalesce(a.mon$remote_address, '')) as remote_address,
  trim(coalesce(a.mon$remote_process, '')) as remote_process,
  a.mon$state,
  a.mon$timestamp
from mon$attachments a
order by a.mon$timestamp desc
"#;

pub const Q_TRANSACTIONS: &str = r#"
select
  t.mon$transaction_id,
  t.mon$attachment_id,
  t.mon$state,
  t.mon$top_transaction,
  t.mon$oldest_transaction,
  t.mon$oldest_active,
  t.mon$isolation_mode,
  t.mon$lock_timeout,
  t.mon$read_only,
  t.mon$auto_commit,
  t.mon$auto_undo,
  t.mon$timestamp
from mon$transactions t
order by t.mon$transaction_id desc
"#;

pub fn cancel_statement_sql(statement_id: i64) -> String {
    // Parameterized execution preferred; this is a fallback helper.
    format!(
        "delete from mon$statements where mon$statement_id = {}",
        statement_id
    )
}

pub const Q_CANCEL_STATEMENT: &str = "delete from mon$statements where mon$statement_id = ?";
