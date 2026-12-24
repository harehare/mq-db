//! `read_csv()` / `read_json()` / `read_markdown()` table functions.

use super::analysis::ident_value;
use super::engine::SqlEngine;
use super::join::output_to_rows;
use super::join::parse_display_value;
use super::plan::expr_str_val;
use super::rows::BLOCK_COLUMNS;
use super::rows::qualify_row;
use super::table_function::TableFunction;
use super::value::{Row, Value};
use crate::store::read_files_parallel;
use crate::{DocumentStore, MqdbError};
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};
use sqlparser::ast::{FunctionArg, FunctionArgExpr, TableFactor, TableFunctionArgs};
use std::io::{BufRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};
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
    if TableFunction::of(name) != Some(TableFunction::ReadMarkdown) {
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

pub(super) fn resolve_file_function(
    function: TableFunction,
    name: &str,
    args: &TableFunctionArgs,
    prefix: &str,
) -> Result<Vec<Row>, MqdbError> {
    let path = table_function_path_arg(name, args)?;

    match function {
        TableFunction::ReadCsv => read_csv_rows(&path, prefix),
        TableFunction::ReadJson => read_json_rows(&path, prefix),
        TableFunction::ReadMarkdown => read_markdown_rows(&path, prefix),
        _ => Err(unknown_table_function(name)),
    }
}

pub(super) fn unknown_table_function(name: &str) -> MqdbError {
    MqdbError::SqlExec(format!("unknown table function: {name}"))
}

/// Each matched file with the SHA-256 of its contents.
type Fingerprint = Vec<(PathBuf, [u8; 32])>;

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
    static QUERY_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// What the current query read from each pipe, which can be read only once.
    static PIPES: std::cell::RefCell<FxHashMap<String, Result<Rc<str>, String>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

/// Held while a query runs. When the outermost one ends, cached stores must be
/// re-validated; nested queries (e.g. over a scratch store) keep them.
pub(super) struct MarkdownQueryScope(());

impl MarkdownQueryScope {
    pub(super) fn enter() -> Self {
        QUERY_DEPTH.with(|d| d.set(d.get() + 1));
        Self(())
    }
}

impl Drop for MarkdownQueryScope {
    fn drop(&mut self) {
        let depth = QUERY_DEPTH.with(|d| {
            d.set(d.get() - 1);
            d.get()
        });
        if depth == 0 {
            VALIDATED.with(|c| c.borrow_mut().clear());
            PIPES.with(|c| c.borrow_mut().clear());
        }
    }
}

/// Parses the matched files into a scratch store, reused while paths and
/// contents are unchanged. Files are always read, so unreadable ones error.
pub(super) fn markdown_store(pattern: &str) -> Result<Rc<DocumentStore>, MqdbError> {
    if VALIDATED.with(|v| v.borrow().contains(pattern))
        && let Some(store) =
            MARKDOWN_STORES.with(|c| c.borrow().get(pattern).map(|e| e.store.clone()))
    {
        return Ok(store);
    }
    // Taken out so that a failure below doesn't keep the old contents around.
    let cached = MARKDOWN_STORES.with(|c| c.borrow_mut().remove(pattern));
    let files = crate::discover::expand_markdown_glob(pattern)?;
    let mut contents = Vec::with_capacity(files.len());
    let mut fingerprint = Fingerprint::with_capacity(files.len());

    for (path, content) in files.iter().zip(read_files_parallel(&files)) {
        let content = content.map_err(|e| file_error(pattern, path, e))?;
        fingerprint.push((path.clone(), Sha256::digest(content.as_bytes()).into()));
        contents.push(content);
    }

    let store = match cached.filter(|e| e.fingerprint == fingerprint) {
        Some(entry) => entry.store,
        None => Rc::new(parse_store(pattern, &files, &contents)?),
    };
    MARKDOWN_STORES.with(|c| {
        let mut c = c.borrow_mut();

        if c.len() >= MARKDOWN_CACHE_CAP {
            c.clear();
        }

        c.insert(
            pattern.to_string(),
            CachedStore {
                fingerprint,
                store: store.clone(),
            },
        );
    });
    VALIDATED.with(|v| v.borrow_mut().insert(pattern.to_string()));
    Ok(store)
}

/// A scratch store of `contents`, never reopening `files`: they may have changed
/// since they were hashed.
fn parse_store(
    pattern: &str,
    files: &[PathBuf],
    contents: &[String],
) -> Result<DocumentStore, MqdbError> {
    let mut store = DocumentStore::new();
    store.set_tokenizer(crate::indexes::detect_tokenizer_in(contents))?;

    for (path, content) in files.iter().zip(contents) {
        store
            .add_str_with_path(content, Some(path.clone()))
            .map_err(|e| file_error(pattern, path, e))?;
    }

    Ok(store)
}

fn file_error(pattern: &str, path: &Path, err: MqdbError) -> MqdbError {
    MqdbError::SqlExec(format!(
        "read_markdown('{pattern}'): {}: {err}",
        path.display()
    ))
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

/// The text of the file at `path`; a pipe's is kept until the query ends.
fn read_text(path: &str) -> Result<Rc<str>, String> {
    let read = || {
        std::fs::read_to_string(path)
            .map(Rc::from)
            .map_err(|e| e.to_string())
    };

    if std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return read();
    }

    PIPES.with(|c| {
        c.borrow_mut()
            .entry(path.to_string())
            .or_insert_with(read)
            .clone()
    })
}

/// Reads and keeps the pipe a `read_csv(..)` or `read_json(..)` names, if any.
pub(super) fn buffer_pipe(function: &str, args: &TableFunctionArgs) {
    if let Ok(path) = table_function_path_arg(function, args)
        && std::fs::metadata(&path).is_ok_and(|m| !m.is_file())
    {
        // A failure is kept too, and reported by the scan.
        let _ = read_text(&path);
    }
}

/// The first record of `reader`.
fn read_header(mut reader: impl BufRead) -> Option<Vec<String>> {
    let mut header = String::new();

    // A quoted field may span lines.
    while reader.read_line(&mut header).ok()? > 0 && header.matches('"').count() % 2 == 1 {}

    Some(parse_csv(&header).into_iter().next().unwrap_or_default())
}

/// The header of a `read_csv(..)` file, or `None` if it can't be read.
pub(super) fn csv_columns(args: &TableFunctionArgs) -> Option<Vec<String>> {
    let path = table_function_path_arg("read_csv", args).ok()?;

    if !std::fs::metadata(&path).ok()?.is_file() {
        return read_header(read_text(&path).ok()?.as_bytes());
    }

    let mut file = std::fs::File::open(path).ok()?;
    // `/dev/stdin` can share its offset with the reopening read.
    let start = file.stream_position().ok()?;
    let header = read_header(std::io::BufReader::new(&file));
    file.seek(SeekFrom::Start(start)).ok()?;
    header
}

fn read_csv_rows(path: &str, prefix: &str) -> Result<Vec<Row>, MqdbError> {
    let text =
        read_text(path).map_err(|e| MqdbError::SqlExec(format!("read_csv('{path}'): {e}")))?;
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
    let text =
        read_text(path).map_err(|e| MqdbError::SqlExec(format!("read_json('{path}'): {e}")))?;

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
        let mut rows = Vec::new();

        for (i, d) in self.store.documents().iter().enumerate() {
            if only.is_some_and(|id| i64::from(d.id.get()) != id) {
                continue;
            }

            let view = self.doc_view(i)?;
            let path = d
                .path
                .as_ref()
                .map_or(Value::Null, |p| Value::str(p.to_string_lossy().as_ref()));
            rows.push(qualify_row(
                Row {
                    columns: columns.clone(),
                    values: vec![
                        Value::Int(i64::from(d.id.get())),
                        path,
                        Value::str(crate::export::blocks_to_markdown(view.blocks())),
                    ],
                },
                prefix,
            ));
        }

        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexes::TokenizerKind;

    #[test]
    fn tokenizer_comes_from_captured_contents_not_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ja.md");
        // As if an in-place save truncated the file after it was read.
        std::fs::write(&path, "").unwrap();
        let store = parse_store("*.md", &[path], &["日本語".to_string()]).unwrap();
        assert_eq!(store.tokenizer(), TokenizerKind::Bigram);
    }
}
