//! Clipboard formatting for result-table cells and rows.
//!
//! Unlike [`crate::panels::result_table::display_cell`], which truncates a value to a
//! single-line preview for drawing, these helpers always preserve the complete cell value so a
//! copy never loses data.

use anvil_core::{CellValue, hex_bytes};

/// Full clipboard text for one cell.
///
/// `NULL` copies as `NULL`, binary values copy as a PostgreSQL-style hex literal, and every other
/// value copies its complete, un-truncated string form (including multi-line text).
pub fn cell_clipboard_text(value: &CellValue) -> String {
    match value {
        CellValue::Null => "NULL".to_string(),
        CellValue::Bytes(bytes) => hex_bytes(bytes),
        _ => value.to_string(),
    }
}

/// Clipboard text for one row, formatted as TSV.
///
/// Cells are separated by tabs, and `NULL` becomes an empty field. A non-null field is quoted with
/// double quotes (and embedded quotes doubled) when it contains a tab, quote, or line break, so
/// spreadsheet applications parse the pasted row back into the same cells.
pub fn row_clipboard_tsv(row: &[CellValue]) -> String {
    let mut out = String::new();
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.push('\t');
        }
        if value.is_null() {
            continue;
        }
        let text = cell_clipboard_text(value);
        push_tsv_field(&mut out, &text);
    }
    out
}

/// Whole result as TSV (header + rows).
pub fn result_tsv(result: &anvil_core::TabularResult) -> String {
    let mut out = String::new();
    for (i, col) in result.columns.iter().enumerate() {
        if i > 0 {
            out.push('\t');
        }
        push_tsv_field(&mut out, &col.name);
    }
    out.push('\n');
    for row in &result.rows {
        out.push_str(&row_clipboard_tsv(row));
        out.push('\n');
    }
    out
}

fn push_csv_field(out: &mut String, s: &str) {
    let needs = s.chars().any(|c| matches!(c, ',' | '"' | '\n' | '\r'));
    if needs {
        out.push('"');
        for ch in s.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(s);
    }
}

/// Whole result as CSV.
pub fn result_csv(result: &anvil_core::TabularResult) -> String {
    let mut out = String::new();
    for (i, c) in result.columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_csv_field(&mut out, &c.name);
    }
    out.push('\n');
    for row in &result.rows {
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if !v.is_null() {
                push_csv_field(&mut out, &cell_clipboard_text(v));
            }
        }
        out.push('\n');
    }
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whole result as JSON array of objects.
pub fn result_json(result: &anvil_core::TabularResult) -> String {
    let mut out = String::from("[\n");
    for (ri, row) in result.rows.iter().enumerate() {
        out.push_str("  {");
        for (ci, (col, val)) in result.columns.iter().zip(row.iter()).enumerate() {
            if ci > 0 {
                out.push_str(", ");
            }
            out.push_str(&json_escape(&col.name));
            out.push_str(": ");
            let v = match val {
                CellValue::Null => "null".to_string(),
                CellValue::Bool(b) => b.to_string(),
                CellValue::Int(n) => n.to_string(),
                CellValue::Float(n) => {
                    if n.is_finite() {
                        n.to_string()
                    } else {
                        "null".to_string()
                    }
                }
                CellValue::Text(s) | CellValue::Other(s) => json_escape(s),
                CellValue::Bytes(b) => json_escape(&hex_bytes(b)),
            };
            out.push_str(&v);
        }
        out.push('}');
        if ri + 1 < result.rows.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push(']');
    out
}

/// Whole result as Markdown table.
pub fn result_markdown(result: &anvil_core::TabularResult) -> String {
    let mut out = String::new();
    out.push('|');
    for c in &result.columns {
        out.push(' ');
        out.push_str(&c.name.replace('|', "\\|"));
        out.push_str(" |");
    }
    out.push('\n');
    out.push('|');
    for _ in &result.columns {
        out.push_str(" --- |");
    }
    out.push('\n');
    for row in &result.rows {
        out.push('|');
        for v in row {
            out.push(' ');
            let t = if v.is_null() {
                "".to_string()
            } else {
                cell_clipboard_text(v)
                    .replace('|', "\\|")
                    .replace('\n', "<br>")
            };
            out.push_str(&t);
            out.push_str(" |");
        }
        out.push('\n');
    }
    out
}

fn push_tsv_field(out: &mut String, text: &str) {
    let needs_quotes = text
        .chars()
        .any(|character| matches!(character, '\t' | '"' | '\n' | '\r'));
    if !needs_quotes {
        out.push_str(text);
        return;
    }
    out.push('"');
    for character in text.chars() {
        if character == '"' {
            out.push('"');
        }
        out.push(character);
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anvil_core::CellValue;

    use super::{cell_clipboard_text, row_clipboard_tsv};

    #[test]
    fn long_and_multiline_text_copies_in_full() {
        let long = format!("{}\nsecond line", "x".repeat(250));
        let value = CellValue::text(long.clone());
        assert_eq!(cell_clipboard_text(&value), long);

        let multiline = "first\nsecond\r\nthird";
        assert_eq!(cell_clipboard_text(&CellValue::text(multiline)), multiline);
    }

    #[test]
    fn null_copies_as_literal_for_cells_and_empty_for_rows() {
        assert_eq!(cell_clipboard_text(&CellValue::Null), "NULL");
        assert_eq!(row_clipboard_tsv(&[CellValue::Null]), "");
        assert_eq!(
            row_clipboard_tsv(&[CellValue::text("a"), CellValue::Null]),
            "a\t"
        );
        assert_eq!(
            row_clipboard_tsv(&[CellValue::Null, CellValue::Null, CellValue::Null]),
            "\t\t"
        );
    }

    #[test]
    fn bytes_copy_as_hex() {
        let bytes = CellValue::Bytes(Arc::from(&[0x00, 0xAB, 0xFF][..]));
        assert_eq!(cell_clipboard_text(&bytes), "\\x00abff");
    }

    #[test]
    fn scalars_copy_as_their_string_representation() {
        assert_eq!(cell_clipboard_text(&CellValue::Bool(true)), "true");
        assert_eq!(cell_clipboard_text(&CellValue::Int(-42)), "-42");
        assert_eq!(cell_clipboard_text(&CellValue::Float(1.5)), "1.5");
        assert_eq!(cell_clipboard_text(&CellValue::other("custom")), "custom");
    }

    #[test]
    fn rows_quote_tabs_quotes_and_line_breaks() {
        let row = [
            CellValue::text("plain"),
            CellValue::text("has\ttab"),
            CellValue::text("say \"hi\""),
            CellValue::text("line\nbreak"),
            CellValue::text("carriage\rreturn"),
            CellValue::Null,
        ];
        assert_eq!(
            row_clipboard_tsv(&row),
            "plain\t\"has\ttab\"\t\"say \"\"hi\"\"\"\t\"line\nbreak\"\t\"carriage\rreturn\"\t"
        );
    }

    #[test]
    fn empty_and_missing_rows_are_empty() {
        assert_eq!(row_clipboard_tsv(&[]), "");
        assert_eq!(row_clipboard_tsv(&[CellValue::text("")]), "");
    }
}
