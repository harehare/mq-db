//! `read_csv()` / `read_json()` / `read_markdown()` table functions.

use super::engine::SqlEngine;
use super::join::output_to_rows;
use super::join::parse_display_value;
use super::plan::expr_str_val;
use super::rows::BLOCK_COLUMNS;
use super::rows::{ident_value, qualify_row};
use super::value::{Row, Value};
use crate::{DocumentStore, MqdbError};
use rustc_hash::FxHashMap;
use sqlparser::ast::{FunctionArg, FunctionArgExpr, TableFactor, TableFunctionArgs};
use std::rc::Rc;

/// The glob of a `read_markdown('…')` relation, else `None`.
pub(super) fn read_markdown_pattern(factor: &TableFactor) -> Option<String> {
    let TableFactor::Table {
        name,
        args: Some(args),
        ..
    } = factor
    else {
        return None;
    };
    if name.0.last().map(ident_value)?.to_lowercase() != "read_markdown" {
        return None;
    }
    table_function_path_arg("read_markdown", args).ok()
}

pub(super) fn table_factor_ident(factor: &TableFactor) -> Option<String> {
    match factor {
        TableFactor::Table { name, .. } => {
            Some(name.0.last().map(ident_value).unwrap_or("").to_lowercase())
        }
        _ => None,
    }
}

pub(super) fn resolve_table_function(
    name: &str,
    args: &TableFunctionArgs,
    prefix: &str,
) -> Result<Vec<Row>, MqdbError> {
    let path = table_function_path_arg(name, args)?;
    match name {
        "read_csv" => read_csv_rows(&path, prefix),
        "read_json" => read_json_rows(&path, prefix),
        "read_markdown" => read_markdown_rows(&path, prefix),
        _ => Err(MqdbError::SqlExec(format!(
            "unknown table function: {name}"
        ))),
    }
}

type Fingerprint = Vec<(std::path::PathBuf, Option<std::time::SystemTime>, u64)>;

struct CachedStore {
    fingerprint: Fingerprint,
    store: Rc<DocumentStore>,
}

/// Parsed stores kept across queries; at most this many globs.
const MARKDOWN_CACHE_CAP: usize = 8;

thread_local! {
    static MARKDOWN_STORES: std::cell::RefCell<FxHashMap<String, CachedStore>> =
        std::cell::RefCell::new(FxHashMap::default());
    /// Globs whose cache entry was already validated during the current query.
    static VALIDATED: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Start a new query: cached stores must be re-validated against the files.
pub(super) fn clear_markdown_stores() {
    VALIDATED.with(|c| c.borrow_mut().clear());
}

fn fingerprint(files: &[std::path::PathBuf]) -> Fingerprint {
    files
        .iter()
        .map(|f| {
            let meta = std::fs::metadata(f).ok();
            (
                f.clone(),
                meta.as_ref().and_then(|m| m.modified().ok()),
                meta.map_or(0, |m| m.len()),
            )
        })
        .collect()
}

/// The files `pattern` names, parsed into a scratch store. The parse is reused
/// across queries while the matched files (paths, mtimes, sizes) are unchanged,
/// so the rows and the full-text statistics come from one parse.
pub(super) fn markdown_store(pattern: &str) -> Result<Rc<DocumentStore>, MqdbError> {
    if VALIDATED.with(|v| v.borrow().contains(pattern))
        && let Some(store) =
            MARKDOWN_STORES.with(|c| c.borrow().get(pattern).map(|e| e.store.clone()))
    {
        return Ok(store);
    }
    let files = crate::discover::expand_markdown_glob(pattern)?;
    let fp = fingerprint(&files);
    let hit = MARKDOWN_STORES.with(|c| {
        c.borrow()
            .get(pattern)
            .filter(|e| e.fingerprint == fp)
            .map(|e| e.store.clone())
    });
    if let Some(store) = hit {
        VALIDATED.with(|v| v.borrow_mut().insert(pattern.to_string()));
        return Ok(store);
    }
    let mut store = DocumentStore::new();
    store.set_tokenizer(crate::indexes::detect_tokenizer(&files))?;
    let report = store.reindex_paths(&files, false)?;
    if let Some((path, err)) = report.failed.first() {
        return Err(MqdbError::SqlExec(format!(
            "read_markdown('{pattern}'): {}: {err}",
            path.display()
        )));
    }
    let store = Rc::new(store);
    MARKDOWN_STORES.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= MARKDOWN_CACHE_CAP && !c.contains_key(pattern) {
            c.clear();
        }
        c.insert(
            pattern.to_string(),
            CachedStore {
                fingerprint: fp,
                store: store.clone(),
            },
        );
    });
    VALIDATED.with(|v| v.borrow_mut().insert(pattern.to_string()));
    Ok(store)
}

/// `blocks` rows of the files `pattern` names, each with the source file's `path`.
fn read_markdown_rows(pattern: &str, prefix: &str) -> Result<Vec<Row>, MqdbError> {
    let store = markdown_store(pattern)?;
    let columns: Vec<String> = BLOCK_COLUMNS
        .iter()
        .map(|c| format!("b.{c} AS {c}"))
        .collect();
    let sql = format!(
        "SELECT d.path AS path, {} FROM blocks b JOIN documents d ON d.id = b.document_id \
         ORDER BY b.document_id, b.pre",
        columns.join(", ")
    );
    let out = SqlEngine::new(&store)?.execute(&sql)?;
    Ok(output_to_rows(&out, prefix))
}

fn table_function_path_arg(name: &str, args: &TableFunctionArgs) -> Result<String, MqdbError> {
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] = args.args.as_slice() else {
        return Err(MqdbError::SqlExec(format!(
            "{name}(path) expects exactly one string-literal argument"
        )));
    };
    expr_str_val(e)
        .ok_or_else(|| MqdbError::SqlExec(format!("{name}(path): path must be a string literal")))
}

fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' => in_quotes = true,
            ',' => record.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    records
}

fn read_csv_rows(path: &str, prefix: &str) -> Result<Vec<Row>, MqdbError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| MqdbError::SqlExec(format!("read_csv('{path}'): {e}")))?;
    let mut records = parse_csv(&text).into_iter();
    let header = records.next().unwrap_or_default();
    let rows = records
        .map(|record| {
            let values = header
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    record
                        .get(i)
                        .map(|v| parse_display_value(v))
                        .unwrap_or(Value::Null)
                })
                .collect();
            qualify_row(
                Row {
                    columns: header.clone().into(),
                    values,
                },
                prefix,
            )
        })
        .collect();
    Ok(rows)
}

fn json_to_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                Value::Null
            }
        }
        serde_json::Value::String(s) => Value::str(s.clone()),
        other => Value::str(other.to_string()),
    }
}

fn read_json_rows(path: &str, prefix: &str) -> Result<Vec<Row>, MqdbError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| MqdbError::SqlExec(format!("read_json('{path}'): {e}")))?;

    let mut columns: Vec<String> = Vec::new();
    let mut objects: Vec<serde_json::Map<String, serde_json::Value>> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| MqdbError::SqlExec(format!("read_json('{path}'): line {}: {e}", i + 1)))?;
        let serde_json::Value::Object(obj) = value else {
            return Err(MqdbError::SqlExec(format!(
                "read_json('{path}'): line {}: expected a JSON object per line",
                i + 1
            )));
        };
        for key in obj.keys() {
            if !columns.iter().any(|c| c == key) {
                columns.push(key.clone());
            }
        }
        objects.push(obj);
    }

    let rows = objects
        .into_iter()
        .map(|obj| {
            let values = columns
                .iter()
                .map(|c| obj.get(c).map(json_to_value).unwrap_or(Value::Null))
                .collect();
            qualify_row(
                Row {
                    columns: columns.clone().into(),
                    values,
                },
                prefix,
            )
        })
        .collect();
    Ok(rows)
}

impl SqlEngine<'_> {
    /// `export_markdown([doc_id])`: one `(doc_id, path, markdown)` row per
    /// document (or just `doc_id`), rebuilt from its blocks.
    pub(super) fn export_markdown_rows(
        &self,
        args: &TableFunctionArgs,
        prefix: &str,
    ) -> Result<Vec<Row>, MqdbError> {
        let only = match args.args.as_slice() {
            [] => None,
            [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] => {
                Some(super::plan::expr_int_val(e).ok_or_else(|| {
                    MqdbError::SqlExec("export_markdown(doc_id): doc_id must be an integer".into())
                })?)
            }
            _ => {
                return Err(MqdbError::SqlExec(
                    "export_markdown([doc_id]) takes at most one integer argument".into(),
                ));
            }
        };
        let columns: std::sync::Arc<[String]> = ["doc_id", "path", "markdown"]
            .map(String::from)
            .to_vec()
            .into();
        Ok(self
            .store
            .documents()
            .iter()
            .filter(|d| only.is_none_or(|id| i64::from(d.id) == id))
            .map(|d| {
                let path = d
                    .path
                    .as_ref()
                    .map_or(Value::Null, |p| Value::str(p.to_string_lossy().as_ref()));
                qualify_row(
                    Row {
                        columns: columns.clone(),
                        values: vec![
                            Value::Int(i64::from(d.id)),
                            path,
                            Value::str(crate::export::document_to_markdown(d)),
                        ],
                    },
                    prefix,
                )
            })
            .collect())
    }
}
