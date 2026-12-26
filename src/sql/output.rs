//! Query output and its text/JSON/CSV/HTML renderers.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::value::Value;

const MAX_CELL: usize = 60;

// Box-table cells already truncated, and padded to their column's display width.
pub(crate) struct TableCells {
    pub(crate) widths: Vec<usize>,
    pub(crate) header: Vec<String>,
    pub(crate) rows: Vec<Vec<String>>,
}

pub(crate) fn table_rule(widths: &[usize], left: char, mid: char, right: char) -> String {
    let segments: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
    format!("{left}{}{right}", segments.join(&mid.to_string()))
}

fn table_text(cell: &str) -> String {
    let flat = cell.replace('\r', "").replace(['\n', '\t'], " ");

    if flat.width() <= MAX_CELL {
        return flat;
    }

    let mut out = String::new();
    let mut width = 0;

    for c in flat.chars() {
        width += c.width().unwrap_or(0);

        if width > MAX_CELL - 1 {
            break;
        }

        out.push(c);
    }

    out.push('…');
    out
}

/// Single-row `("ok")` result for statements with no natural row output
/// (`ATTACH`/`DETACH`).
pub(super) fn ok_result() -> QueryOutput {
    QueryOutput {
        columns: vec!["result".to_string()],
        rows: vec![vec![Value::str("ok".to_string())]],
    }
}

fn json_value(v: &Value) -> String {
    match v {
        Value::Str(s) => json_string(s),
        Value::Int(n) => n.to_string(),
        Value::Float(f) if f.is_finite() => f.to_string(),
        Value::Float(f) => json_string(&f.to_string()),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
    }
}

/// One row as a JSON object, keeping value types.
fn json_object(columns: &[String], row: &[Value]) -> serde_json::Value {
    let to_json = |v: &Value| match v {
        Value::Str(s) => serde_json::Value::String(s.to_string()),
        Value::Int(n) => serde_json::Value::from(*n),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map_or_else(|| serde_json::Value::String(f.to_string()), Into::into),
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Null => serde_json::Value::Null,
    };
    serde_json::Value::Object(
        columns
            .iter()
            .zip(row)
            .map(|(c, v)| (c.clone(), to_json(v)))
            .collect(),
    )
}

fn push_ndjson_line(out: &mut String, columns: &[String], row: &[Value]) {
    out.push_str(&json_object(columns, row).to_string());
    out.push('\n');
}

/// `s` as a JSON string literal, escaping quotes, backslashes and control characters.
pub(super) fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn csv_cell(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn csv_row<T: std::fmt::Display>(fields: &[T]) -> String {
    let mut row = fields
        .iter()
        .map(|f| csv_cell(&f.to_string()))
        .collect::<Vec<_>>()
        .join(",");
    row.push('\n');
    row
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(super) fn text_cells(rows: Vec<Vec<String>>) -> Vec<Vec<Value>> {
    rows.into_iter()
        .map(|r| r.into_iter().map(Value::str).collect())
        .collect()
}

/// The tabular output of a SQL query.
#[derive(Debug, Clone)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl QueryOutput {
    /// Every cell as its display text (`NULL` for a null), as the table renderers show it.
    pub fn text_rows(&self) -> Vec<Vec<String>> {
        self.rows
            .iter()
            .map(|r| r.iter().map(Value::display).collect())
            .collect()
    }

    /// Render as a `serde_json` array of objects, one per row, keeping value types.
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.rows
                .iter()
                .map(|row| json_object(&self.columns, row))
                .collect(),
        )
    }

    /// Render as a JSON array of objects, one object per row.
    pub fn to_json(&self) -> String {
        if self.rows.is_empty() {
            return "[]\n".to_string();
        }

        let objects: Vec<String> = self
            .rows
            .iter()
            .map(|row| {
                let pairs: Vec<String> = self
                    .columns
                    .iter()
                    .zip(row.iter())
                    .map(|(col, val)| format!("{}:{}", json_string(col), json_value(val)))
                    .collect();
                format!("{{{}}}", pairs.join(","))
            })
            .collect();
        format!("[{}]\n", objects.join(","))
    }

    /// Render as newline-delimited JSON, one object per line.
    pub fn to_ndjson(&self) -> String {
        let mut out = String::new();

        for row in &self.rows {
            push_ndjson_line(&mut out, &self.columns, row);
        }

        out
    }

    /// [`to_ndjson`](Self::to_ndjson) in pieces of `rows_per_chunk` rows,
    /// freeing the rows as they are rendered.
    pub fn into_ndjson_chunks(self, rows_per_chunk: usize) -> impl Iterator<Item = String> + Send {
        let columns = self.columns;
        let mut rows = self.rows.into_iter();
        std::iter::from_fn(move || {
            let mut out = String::new();

            for row in rows.by_ref().take(rows_per_chunk.max(1)) {
                push_ndjson_line(&mut out, &columns, &row);
            }

            (!out.is_empty()).then_some(out)
        })
    }

    /// Render as RFC 4180 CSV with a header row.
    pub fn to_csv(&self) -> String {
        let mut out = String::new();

        if !self.columns.is_empty() {
            out.push_str(&csv_row(&self.columns));
        }

        for row in &self.rows {
            out.push_str(&csv_row(row));
        }

        out
    }

    /// Render as tab-separated values with a header row. Backslash, tab,
    /// newline and carriage return inside a cell are written as `\\`, `\t`,
    /// `\n` and `\r`, so every record stays on one line.
    pub fn to_tsv(&self) -> String {
        let mut out = String::new();

        if !self.columns.is_empty() {
            let cells: Vec<String> = self.columns.iter().map(|c| tsv_escape(c)).collect();
            out.push_str(&cells.join("\t"));
            out.push('\n');
        }

        for row in &self.rows {
            let cells: Vec<String> = row.iter().map(|v| tsv_escape(&v.display())).collect();
            out.push_str(&cells.join("\t"));
            out.push('\n');
        }

        out
    }

    /// Render as a GFM Markdown table.
    pub fn to_markdown_table(&self) -> String {
        if self.columns.is_empty() {
            return String::new();
        }

        let rows = self.text_rows();
        let mut widths: Vec<usize> = self.columns.iter().map(|h| h.len().max(3)).collect();

        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                if i < widths.len() {
                    widths[i] = widths[i].max(cell.len());
                }
            }
        }

        let mut out = String::new();
        out.push('|');

        for (i, h) in self.columns.iter().enumerate() {
            out.push_str(&format!(" {:<w$} |", h, w = widths[i]));
        }

        out.push('\n');

        out.push('|');

        for &w in &widths {
            out.push_str(&format!(" {} |", "-".repeat(w)));
        }

        out.push('\n');

        for row in &rows {
            out.push('|');

            for (i, &w) in widths.iter().enumerate() {
                let cell = row.get(i).map(String::as_str).unwrap_or("");
                let escaped = cell
                    .replace('|', "\\|")
                    .replace('\n', " ")
                    .replace('\r', "");
                out.push_str(&format!(" {:<w$} |", escaped, w = w));
            }

            out.push('\n');
        }

        out
    }

    /// Render as an HTML `<table>`.
    pub fn to_html_table(&self) -> String {
        let mut out = String::from("<table>\n");

        if !self.columns.is_empty() {
            out.push_str("<thead><tr>");

            for h in &self.columns {
                out.push_str(&format!("<th>{}</th>", html_escape(h)));
            }

            out.push_str("</tr></thead>\n");
        }

        out.push_str("<tbody>\n");

        for row in &self.text_rows() {
            out.push_str("<tr>");

            for (i, _) in self.columns.iter().enumerate() {
                let cell = row.get(i).map(String::as_str).unwrap_or("");
                out.push_str(&format!("<td>{}</td>", html_escape(cell)));
            }

            out.push_str("</tr>\n");
        }

        out.push_str("</tbody>\n</table>\n");
        out
    }

    pub(crate) fn table_cells(&self, numbers_right: bool) -> TableCells {
        let header: Vec<String> = self.columns.iter().map(|c| table_text(c)).collect();
        let rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|r| {
                (0..self.columns.len())
                    .map(|i| {
                        r.get(i)
                            .map_or_else(String::new, |v| table_text(&v.display()))
                    })
                    .collect()
            })
            .collect();
        let widths: Vec<usize> = header
            .iter()
            .enumerate()
            .map(|(i, h)| {
                rows.iter()
                    .map(|r| r[i].width())
                    .fold(h.width(), usize::max)
            })
            .collect();
        // `numbers_right` is the TUI's look; text output stays left-aligned.
        let pad = |cell: &str, i: usize, right: bool| {
            let fill = " ".repeat(widths[i] - cell.width());
            if right {
                format!("{fill}{cell}")
            } else {
                format!("{cell}{fill}")
            }
        };
        let header = header
            .iter()
            .enumerate()
            .map(|(i, h)| pad(h, i, false))
            .collect();
        let rows = rows
            .iter()
            .zip(&self.rows)
            .map(|(cells, values)| {
                cells
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let number = matches!(values.get(i), Some(Value::Int(_) | Value::Float(_)));
                        let number = numbers_right && number;
                        pad(c, i, number)
                    })
                    .collect()
            })
            .collect();

        TableCells {
            widths,
            header,
            rows,
        }
    }

    /// Render as a Unicode box-drawing table. Cells wider than 60 columns are truncated.
    pub fn to_table(&self) -> String {
        if self.columns.is_empty() {
            return "(no columns)\n".to_string();
        }

        if self.rows.is_empty() {
            return "(0 rows)\n".to_string();
        }

        let table = self.table_cells(false);
        let row_line = |cells: &[String]| format!("│ {} │\n", cells.join(" │ "));
        let mut out = table_rule(&table.widths, '┌', '┬', '┐');
        out.push('\n');
        out.push_str(&row_line(&table.header));
        out.push_str(&table_rule(&table.widths, '├', '┼', '┤'));
        out.push('\n');

        for row in &table.rows {
            out.push_str(&row_line(row));
        }

        out.push_str(&table_rule(&table.widths, '└', '┴', '┘'));
        out.push('\n');
        out.push_str(&format!(
            "({} row{})\n",
            self.rows.len(),
            if self.rows.len() == 1 { "" } else { "s" }
        ));
        out
    }
}

fn tsv_escape(cell: &str) -> String {
    let mut out = String::with_capacity(cell.len());

    for c in cell.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }

    out
}
