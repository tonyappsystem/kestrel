use super::types::{ColumnInfo, display_type};

pub const Q_LIST_TABLES: &str = r#"
select
  trim(r.rdb$relation_name) as name,
  case coalesce(r.rdb$relation_type, 0)
    when 0 then 'TABLE'
    when 1 then 'VIEW'
    when 2 then 'GLOBAL_TEMPORARY'
    when 4 then 'GLOBAL_TEMPORARY'
    when 5 then 'GLOBAL_TEMPORARY'
    else 'RELATION'
  end as kind
from rdb$relations r
where coalesce(r.rdb$system_flag, 0) = 0
  and coalesce(r.rdb$relation_type, 0) in (0, 1, 2, 4, 5)
order by 1
"#;

pub const Q_LIST_COLUMNS: &str = r#"
select
  trim(rf.rdb$field_name) as field_name,
  coalesce(f.rdb$field_type, 0) as field_type,
  coalesce(f.rdb$field_sub_type, 0) as field_sub_type,
  coalesce(f.rdb$field_scale, 0) as field_scale,
  coalesce(f.rdb$character_length, coalesce(f.rdb$field_length, 0) / 1) as char_length,
  coalesce(f.rdb$field_precision, 0) as field_precision,
  coalesce(rf.rdb$null_flag, 0) as not_null,
  cast(coalesce(rf.rdb$default_source, f.rdb$default_source) as varchar(8191)) as default_source,
  coalesce(f.rdb$character_set_id, 0) as charset_id
from rdb$relation_fields rf
join rdb$fields f on f.rdb$field_name = rf.rdb$field_source
where trim(rf.rdb$relation_name) = ?
order by rf.rdb$field_position
"#;

pub const Q_LIST_PROCEDURES: &str = r#"
select trim(p.rdb$procedure_name) as name,
       coalesce(p.rdb$procedure_type, 0) as procedure_type,
       cast(p.rdb$procedure_source as blob sub_type text) as source
from rdb$procedures p
where coalesce(p.rdb$system_flag, 0) = 0
order by 1
"#;

pub const Q_LIST_TRIGGERS: &str = r#"
select trim(t.rdb$trigger_name) as name,
       trim(coalesce(t.rdb$relation_name, '')) as relation_name,
       coalesce(t.rdb$trigger_type, 0) as trigger_type,
       coalesce(t.rdb$trigger_inactive, 0) as inactive,
       cast(t.rdb$trigger_source as blob sub_type text) as source
from rdb$triggers t
where coalesce(t.rdb$system_flag, 0) = 0
order by 1
"#;

pub const Q_LIST_GENERATORS: &str = r#"
select trim(g.rdb$generator_name) as name,
       coalesce(g.rdb$generator_id, 0) as generator_id,
       coalesce(g.rdb$initial_value, 0) as initial_value,
       coalesce(g.rdb$generator_increment, 1) as increment
from rdb$generators g
where coalesce(g.rdb$system_flag, 0) = 0
order by 1
"#;

#[derive(Debug, Clone)]
pub struct RawColumnRow {
    pub name: String,
    pub field_type: i16,
    pub field_sub_type: i16,
    pub field_scale: i16,
    pub char_length: i16,
    pub field_precision: i16,
    pub not_null: i16,
    pub default_source: Option<String>,
    pub charset_id: i16,
}

pub fn decode_column(row: RawColumnRow) -> ColumnInfo {
    ColumnInfo {
        name: row.name.trim().to_string(),
        sql_type: display_type(
            row.field_type,
            row.field_sub_type,
            row.field_scale,
            row.char_length,
            row.field_precision,
        ),
        nullable: row.not_null == 0,
        default_source: row
            .default_source
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        charset_id: Some(row.charset_id),
    }
}

pub fn trigger_timing_and_event(trigger_type: i16) -> (&'static str, &'static str) {
    // Firebird trigger_type encoding:
    // 1 before insert,2 after insert,3 before update,4 after update,5 before delete,6 after delete
    // 17+ are DDL/database triggers in newer versions.
    match trigger_type {
        1 => ("BEFORE", "INSERT"),
        2 => ("AFTER", "INSERT"),
        3 => ("BEFORE", "UPDATE"),
        4 => ("AFTER", "UPDATE"),
        5 => ("BEFORE", "DELETE"),
        6 => ("AFTER", "DELETE"),
        17 => ("BEFORE", "DDL"),
        18 => ("AFTER", "DDL"),
        113 => ("BEFORE", "ANY DML"),
        114 => ("AFTER", "ANY DML"),
        _ => ("UNKNOWN", "UNKNOWN"),
    }
}
