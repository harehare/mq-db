//! Query output and its text/JSON/CSV/HTML renderers.

use super::value::Value;
use crate::MqdbError;
use rustc_hash::FxHashMap;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use std::borrow::Cow;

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

fn object_keys(columns: &[String]) -> Vec<(&str, usize)> {
    let mut keys: Vec<(&str, usize)> = Vec::with_capacity(columns.len());
    let mut slots = FxHashMap::default();

    for (i, name) in columns.iter().enumerate() {
        match slots.get(name.as_str()) {
            Some(&slot) => keys[slot] = (name.as_str(), i),
            None => {
                slots.insert(name.as_str(), keys.len());
                keys.push((name, i));
            }
        }
    }

    keys
}

/// `keys`, or those of the cells `row` has if it is short, as under a `*`
/// without `FROM`.
fn row_keys<'a, 'k>(
    columns: &'a [String],
    keys: &'k [(&'a str, usize)],
    row: &[Value],
) -> Cow<'k, [(&'a str, usize)]> {
    match columns.get(..row.len()) {
        Some(present) if present.len() < columns.len() => Cow::Owned(object_keys(present)),
        _ => Cow::Borrowed(keys),
    }
}

struct JsonRow<'a> {
    keys: &'a [(&'a str, usize)],
    row: &'a [Value],
}

impl Serialize for JsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.keys.len()))?;

        for &(key, column) in self.keys {
            map.serialize_entry(key, &JsonCell(&self.row[column]))?;
        }

        map.end()
    }
}

struct JsonCell<'a>(&'a Value);

impl Serialize for JsonCell<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Str(s) => serializer.serialize_str(s),
            Value::Int(n) => serializer.serialize_i64(*n),
            Value::Float(f) if f.is_finite() => serializer.serialize_f64(*f),
            Value::Float(f) => serializer.collect_str(f),
            Value::Bool(b) => serializer.serialize_bool(*b),
            Value::Null => serializer.serialize_unit(),
        }
    }
}

struct JsonRows<'a>(&'a QueryOutput);

impl Serialize for JsonRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let keys = object_keys(&self.0.columns);
        let mut seq = serializer.serialize_seq(Some(self.0.rows.len()))?;

        for row in &self.0.rows {
            let keys = row_keys(&self.0.columns, &keys, row);
            seq.serialize_element(&JsonRow { keys: &keys, row })?;
        }

        seq.end()
    }
}

fn push_ndjson_line(out: &mut String, columns: &[String], keys: &[(&str, usize)], row: &[Value]) {
    let keys = row_keys(columns, keys, row);
    let object = serde_json::to_string(&JsonRow { keys: &keys, row });
    out.push_str(&object.expect("text keys and plain values always serialize"));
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

/// A type that [`QueryOutput::get`] reads a cell as. No type converts from
/// another, except an integer read as `f64`; only `Option` reads `NULL`.
pub trait FromValue<'a>: Sized {
    fn from_value(value: &'a Value) -> Option<Self>;
}

impl<'a> FromValue<'a> for &'a Value {
    fn from_value(value: &'a Value) -> Option<Self> {
        Some(value)
    }
}

impl<'a> FromValue<'a> for i64 {
    fn from_value(value: &'a Value) -> Option<Self> {
        match value {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }
}

impl<'a> FromValue<'a> for f64 {
    fn from_value(value: &'a Value) -> Option<Self> {
        value.as_f64()
    }
}

impl<'a> FromValue<'a> for bool {
    fn from_value(value: &'a Value) -> Option<Self> {
        match value {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

impl<'a> FromValue<'a> for &'a str {
    fn from_value(value: &'a Value) -> Option<Self> {
        value.as_str()
    }
}

impl<'a> FromValue<'a> for String {
    fn from_value(value: &'a Value) -> Option<Self> {
        value.as_str().map(str::to_string)
    }
}

macro_rules! from_int_value {
    ($($t:ty),*) => {$(
        impl<'a> FromValue<'a> for $t {
            fn from_value(value: &'a Value) -> Option<Self> {
                i64::from_value(value).and_then(|n| n.try_into().ok())
            }
        }
    )*};
}

from_int_value!(i32, u32, u64, usize);

/// A type that [`QueryOutput::rows_as`] reads a row as: a tuple of
/// [`FromValue`] types, one per column, or your own.
pub trait FromRow<'a>: Sized {
    /// Reads a row of `out`.
    fn from_row(out: &'a QueryOutput, row: usize) -> Result<Self, MqdbError>;
}

macro_rules! from_row_tuple {
    ($len:literal: $($t:ident $i:tt),+) => {
        impl<'a, $($t: FromValue<'a>),+> FromRow<'a> for ($($t,)+) {
            fn from_row(out: &'a QueryOutput, row: usize) -> Result<Self, MqdbError> {
                if out.columns.len() != $len {
                    return Err(MqdbError::SqlExec(format!(
                        "the result has {} columns, not {}",
                        out.columns.len(),
                        $len
                    )));
                }

                Ok(($(out.get_at::<$t>(row, $i)?,)+))
            }
        }
    };
}

from_row_tuple!(1: A 0);
from_row_tuple!(2: A 0, B 1);
from_row_tuple!(3: A 0, B 1, C 2);
from_row_tuple!(4: A 0, B 1, C 2, D 3);
from_row_tuple!(5: A 0, B 1, C 2, D 3, E 4);
from_row_tuple!(6: A 0, B 1, C 2, D 3, E 4, F 5);
from_row_tuple!(7: A 0, B 1, C 2, D 3, E 4, F 5, G 6);
from_row_tuple!(8: A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7);

impl<'a, T: FromValue<'a>> FromValue<'a> for Option<T> {
    fn from_value(value: &'a Value) -> Option<Self> {
        match value {
            Value::Null => Some(None),
            value => T::from_value(value).map(Some),
        }
    }
}

impl QueryOutput {
    /// The cell of row `row` in the column named `column`, in any case.
    ///
    /// ```
    /// # use mq_db::{DocumentStore, SqlEngine};
    /// # let store = DocumentStore::new();
    /// let out = SqlEngine::new(&store)?.execute("SELECT 2 AS n, NULL AS s")?;
    /// assert_eq!(out.get::<i64>(0, "n")?, 2);
    /// assert_eq!(out.get::<Option<&str>>(0, "s")?, None);
    /// # Ok::<(), mq_db::MqdbError>(())
    /// ```
    pub fn get<'a, T: FromValue<'a>>(&'a self, row: usize, column: &str) -> Result<T, MqdbError> {
        let at = self
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(column))
            .ok_or_else(|| MqdbError::SqlExec(format!("no column '{column}' in the result")))?;
        self.get_at(row, at)
    }

    /// [`get`](Self::get) by the column's position, from 0.
    pub fn get_at<'a, T: FromValue<'a>>(
        &'a self,
        row: usize,
        column: usize,
    ) -> Result<T, MqdbError> {
        let value = self
            .rows
            .get(row)
            .and_then(|r| r.get(column))
            .ok_or_else(|| {
                MqdbError::SqlExec(format!("no row {row}, column {column} in the result"))
            })?;

        T::from_value(value).ok_or_else(|| {
            let name = self.columns.get(column).map_or("?", String::as_str);
            MqdbError::SqlExec(format!(
                "column '{name}' of row {row} is {value:?}, not the type asked for"
            ))
        })
    }

    /// Every row as a `T`, failing on the first that is not one.
    ///
    /// ```
    /// # use mq_db::{DocumentStore, SqlEngine};
    /// # let store = DocumentStore::new();
    /// let out = SqlEngine::new(&store)?.execute("SELECT 'a', 2")?;
    /// let rows: Vec<(String, i64)> = out.rows_as()?;
    /// assert_eq!(rows, [("a".to_string(), 2)]);
    /// # Ok::<(), mq_db::MqdbError>(())
    /// ```
    pub fn rows_as<'a, T: FromRow<'a>>(&'a self) -> Result<Vec<T>, MqdbError> {
        (0..self.rows.len())
            .map(|row| T::from_row(self, row))
            .collect()
    }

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

    /// The value [`to_json_value`](Self::to_json_value) builds, serialized
    /// without building it.
    pub fn json_rows(&self) -> impl Serialize + '_ {
        JsonRows(self)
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
        let keys = object_keys(&self.columns);

        for row in &self.rows {
            push_ndjson_line(&mut out, &self.columns, &keys, row);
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
            let keys = object_keys(&columns);

            for row in rows.by_ref().take(rows_per_chunk.max(1)) {
                push_ndjson_line(&mut out, &columns, &keys, &row);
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

    /// Render as a Unicode box-drawing table. Cells > 60 chars are truncated.
    pub fn to_table(&self) -> String {
        const MAX_CELL: usize = 60;

        if self.columns.is_empty() {
            return "(no columns)\n".to_string();
        }

        if self.rows.is_empty() {
            return "(0 rows)\n".to_string();
        }

        let rows = self.text_rows();
        let mut widths: Vec<usize> = self.columns.iter().map(|h| h.len()).collect();

        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                if i < widths.len() {
                    let display_len = cell.replace('\r', "").replace('\n', " ").chars().count();
                    widths[i] = widths[i].max(display_len.min(MAX_CELL));
                }
            }
        }

        let col_count = self.columns.len();
        let mut out = String::new();

        out.push('┌');

        for (i, &w) in widths.iter().enumerate() {
            out.push_str(&"─".repeat(w + 2));
            out.push(if i + 1 < col_count { '┬' } else { '┐' });
        }

        out.push('\n');

        out.push('│');

        for (i, h) in self.columns.iter().enumerate() {
            out.push_str(&format!(" {:<width$} │", h, width = widths[i]));
        }

        out.push('\n');

        out.push('├');

        for (i, &w) in widths.iter().enumerate() {
            out.push_str(&"─".repeat(w + 2));
            out.push(if i + 1 < col_count { '┼' } else { '┤' });
        }

        out.push('\n');

        for row in &rows {
            out.push('│');

            for (i, &w) in widths.iter().enumerate() {
                let cell = row.get(i).map(String::as_str).unwrap_or("");
                let cell = cell.replace('\r', "").replace('\n', " ");
                let truncated: String = if cell.chars().count() > MAX_CELL {
                    let mut s: String = cell.chars().take(MAX_CELL - 1).collect();
                    s.push('…');
                    s
                } else {
                    cell
                };
                out.push_str(&format!(" {:<width$} │", truncated, width = w));
            }

            out.push('\n');
        }

        out.push('└');

        for (i, &w) in widths.iter().enumerate() {
            out.push_str(&"─".repeat(w + 2));
            out.push(if i + 1 < col_count { '┴' } else { '┘' });
        }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_rows_keep_only_the_columns_they_have() {
        let out = QueryOutput {
            columns: ["*", "a", "*"].map(String::from).to_vec(),
            rows: vec![
                vec![Value::Int(1)],
                vec![],
                vec![Value::Int(1), Value::Int(2)],
            ],
        };
        let expected = r#"[{"*":1},{},{"*":1,"a":2}]"#;

        assert_eq!(serde_json::to_string(&out.json_rows()).unwrap(), expected);
        assert_eq!(out.to_json_value().to_string(), expected);
        assert_eq!(out.to_ndjson(), "{\"*\":1}\n{}\n{\"*\":1,\"a\":2}\n");
    }

    #[rstest::rstest]
    #[case(&["a", "b"])]
    #[case(&["b", "a", "b"])]
    #[case(&["x", "x"])]
    fn json_rows_writes_what_the_value_tree_does(#[case] columns: &[&str]) {
        let values = [
            Value::str("q\"\n\u{1}é"),
            Value::Int(i64::MIN),
            Value::Float(0.1),
            Value::Float(1e300),
            Value::Float(f64::NAN),
            Value::Float(f64::NEG_INFINITY),
            Value::Bool(true),
            Value::Null,
        ];
        let out = QueryOutput {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: (0..values.len())
                .map(|i| {
                    (0..columns.len())
                        .map(|j| values[(i + j) % values.len()].clone())
                        .collect()
                })
                .collect(),
        };
        let tree = out.to_json_value();

        assert_eq!(
            serde_json::to_string(&out.json_rows()).unwrap(),
            tree.to_string()
        );
        let lines: String = tree
            .as_array()
            .unwrap()
            .iter()
            .map(|row| format!("{row}\n"))
            .collect();
        assert_eq!(out.to_ndjson(), lines);
    }
}
