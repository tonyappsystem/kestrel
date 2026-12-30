#[derive(Debug, Clone, PartialEq)]
pub enum FirebirdValue {
    Null,
    Bool(bool),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Decimal { raw: i64, scale: i16 }, // scale âm theo RDB$FIELD_SCALE
    Text(String),
    Bytes(Vec<u8>),
    Date(String),
    Time(String),
    Timestamp(String),
    TimestampTz(String),
    TimeTz(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub sql_type: String,
    pub nullable: bool,
    pub default_source: Option<String>,
    pub charset_id: Option<i16>,
}

pub fn display_type(ftype: i16, subtype: i16, scale: i16, char_len: i16, precision: i16) -> String {
    match ftype {
        7 => scaled_or("SMALLINT", subtype, precision, scale),
        8 => scaled_or("INTEGER", subtype, precision, scale),
        16 => scaled_or("BIGINT", subtype, precision, scale),
        10 => "FLOAT".into(),
        27 => "DOUBLE PRECISION".into(),
        12 => "DATE".into(),
        13 => "TIME".into(),
        35 => "TIMESTAMP".into(),
        37 => format!("VARCHAR({})", char_len.max(0)),
        14 => format!("CHAR({})", char_len.max(0)),
        261 => match subtype {
            0 => "BLOB SUB_TYPE BINARY".into(),
            1 => "BLOB SUB_TYPE TEXT".into(),
            _ => format!("BLOB SUB_TYPE {}", subtype),
        },
        23 => "BOOLEAN".into(),
        24 => "DECFLOAT(16)".into(),
        25 => "DECFLOAT(34)".into(),
        26 => "INT128".into(),
        28 => "TIME WITH TIME ZONE".into(),
        29 => "TIMESTAMP WITH TIME ZONE".into(),
        _ => format!(
            "UNKNOWN(type={},subtype={},scale={})",
            ftype, subtype, scale
        ),
    }
}

fn scaled_or(base: &str, subtype: i16, precision: i16, scale: i16) -> String {
    if scale < 0 {
        let name = match subtype {
            1 => "NUMERIC",
            2 => "DECIMAL",
            _ => "NUMERIC",
        };
        let p = if precision > 0 { precision } else { 18 };
        format!("{name}({p},{})", -scale)
    } else {
        base.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_numeric_scale() {
        assert_eq!(display_type(16, 1, -2, 0, 18), "NUMERIC(18,2)");
        assert_eq!(display_type(8, 2, -4, 0, 9), "DECIMAL(9,4)");
        assert_eq!(display_type(7, 0, 0, 0, 0), "SMALLINT");
    }
    #[test]
    fn decode_fb4_types() {
        assert_eq!(display_type(23, 0, 0, 0, 0), "BOOLEAN");
        assert_eq!(display_type(24, 0, 0, 0, 0), "DECFLOAT(16)");
        assert_eq!(display_type(25, 0, 0, 0, 0), "DECFLOAT(34)");
        assert_eq!(display_type(26, 0, 0, 0, 0), "INT128");
        assert_eq!(display_type(28, 0, 0, 0, 0), "TIME WITH TIME ZONE");
        assert_eq!(display_type(29, 0, 0, 0, 0), "TIMESTAMP WITH TIME ZONE");
        assert_eq!(display_type(261, 1, 0, 0, 0), "BLOB SUB_TYPE TEXT");
    }
}
