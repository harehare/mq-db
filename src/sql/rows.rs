//! Conversion of documents and blocks to rows, plus shared row/AST helpers.

use super::output::{QueryOutput, json_string};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::block::{Block, DocumentId, Properties, PropertyValue};
use crate::document::Document;
pub(super) use crate::storage::codec::Cell;
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};
use sqlparser::ast::{Function, ObjectName, ObjectNamePart, Value as SqlValue};
use std::sync::Arc;

fn pv_to_json(pv: &PropertyValue) -> String {
    match pv {
        PropertyValue::String(s) => json_string(s),
        PropertyValue::Int(n) => n.to_string(),
        PropertyValue::Float(f) => f.to_string(),
        PropertyValue::Bool(b) => b.to_string(),
        PropertyValue::Array(arr) => {
            format!(
                "[{}]",
                arr.iter().map(pv_to_json).collect::<Vec<_>>().join(",")
            )
        }
        PropertyValue::Null => "null".to_string(),
    }
}

fn properties_to_json(props: &Properties) -> String {
    pairs_to_json(props.iter())
}

fn pairs_to_json<'a>(pairs: impl Iterator<Item = (&'a String, &'a PropertyValue)>) -> String {
    let pairs: Vec<String> = pairs
        .map(|(k, v)| format!("{}:{}", json_string(k), pv_to_json(v)))
        .collect();
    format!("{{{}}}", pairs.join(","))
}

/// Which expensive `blocks` columns the running query may read. A column the
/// query never mentions is filled with `NULL` instead of being computed for
/// every block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct ColumnNeeds {
    pub(super) content: bool,
    pub(super) content_hash: bool,
    pub(super) properties: bool,
    pub(super) anchor: bool,
}

impl ColumnNeeds {
    pub(super) const NONE: ColumnNeeds = ColumnNeeds {
        content: false,
        content_hash: false,
        properties: false,
        anchor: false,
    };
    pub(super) const ALL: ColumnNeeds = ColumnNeeds {
        content: true,
        content_hash: true,
        properties: true,
        anchor: true,
    };

    pub(super) fn merge(self, other: ColumnNeeds) -> ColumnNeeds {
        ColumnNeeds {
            content: self.content || other.content,
            content_hash: self.content_hash || other.content_hash,
            properties: self.properties || other.properties,
            anchor: self.anchor || other.anchor,
        }
    }
}

thread_local! {
    /// Defaults to everything so a query run outside `SqlEngine::execute`
    /// is never given a placeholder.
    pub(super) static QUERY_NEEDS: std::cell::Cell<ColumnNeeds> =
        const { std::cell::Cell::new(ColumnNeeds::ALL) };
}

/// Short lowercase names of every column a `SELECT` statement mentions.
pub(super) type ReferencedColumns = Arc<rustc_hash::FxHashSet<Box<str>>>;

thread_local! {
    /// `None` unless the statement is a `SELECT` whose columns are all named,
    /// so the rows joined may be cut down to them.
    pub(super) static QUERY_COLUMNS: std::cell::RefCell<Option<ReferencedColumns>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Lets tests run a query with and without column pruning.
    pub(super) static PRUNING_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// SHA-256 over `block_type`, a NUL and `content`, as 64 hex digits.
fn content_hash(block: &Block) -> String {
    let mut hasher = Sha256::new();
    hasher.update(block.block_type.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(block.content.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in hasher.finalize() {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0xf)] as char);
    }
    out
}

/// A location key per block that survives edits elsewhere: a heading's slug
/// path, else `<section path>::<type>:<n>`.
pub(super) fn block_anchors(blocks: &[Block]) -> Vec<String> {
    #[derive(Default)]
    struct Scope {
        depth: u8,
        path: String,
        children: FxHashMap<String, usize>,
        types: FxHashMap<&'static str, usize>,
    }
    let mut stack = vec![Scope::default()];
    let mut anchors = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Some(depth) = block.heading_depth() {
            while stack.len() > 1 && stack.last().is_some_and(|s| s.depth >= depth) {
                stack.pop();
            }
            let slug = match block.properties.get("slug") {
                Some(PropertyValue::String(s)) if !s.is_empty() => s.clone(),
                _ => block.content.to_lowercase(),
            };
            let parent = stack.last_mut().expect("root scope is never popped");
            let n = parent.children.entry(slug.clone()).or_insert(0);
            *n += 1;
            let segment = if *n == 1 { slug } else { format!("{slug}-{n}") };
            let path = if parent.path.is_empty() {
                segment
            } else {
                format!("{}/{segment}", parent.path)
            };
            anchors.push(path.clone());
            stack.push(Scope {
                depth,
                path,
                ..Scope::default()
            });
        } else {
            let scope = stack.last_mut().expect("root scope is never popped");
            let ty = block.block_type.as_str();
            let n = scope.types.entry(ty).or_insert(0);
            *n += 1;
            anchors.push(format!("{}::{ty}:{n}", scope.path));
        }
    }
    anchors
}

pub(super) const BLOCK_COLUMNS: [&str; 11] = [
    "id",
    "document_id",
    "block_type",
    "content",
    "pre",
    "post",
    "depth",
    "lang",
    "properties",
    "content_hash",
    "anchor",
];

/// The `blocks` column names, qualified with `prefix`, built once per scan and
/// shared by every row of it.
pub(super) fn qualified_block_columns(prefix: &str) -> Arc<[String]> {
    BLOCK_COLUMNS
        .iter()
        .map(|c| format!("{prefix}.{c}"))
        .collect()
}

/// Builds `blocks` rows for one scan, sharing the column names and the
/// repeated short strings (`block_type`, `lang`) across every row.
pub(super) struct BlockRowBuilder {
    columns: Arc<[String]>,
    needs: ColumnNeeds,
    interned: FxHashMap<&'static str, Arc<str>>,
    last_lang: Arc<str>,
}

impl BlockRowBuilder {
    pub(super) fn new(columns: Arc<[String]>) -> Self {
        Self {
            columns,
            needs: QUERY_NEEDS.with(std::cell::Cell::get),
            interned: FxHashMap::default(),
            last_lang: Arc::from(""),
        }
    }

    pub(super) fn needs_anchor(&self) -> bool {
        self.needs.anchor
    }

    /// An empty row with this scan's columns, for [`fill`](Self::fill) to reuse.
    pub(super) fn scratch(&self) -> Row {
        Row {
            columns: Arc::clone(&self.columns),
            values: Vec::with_capacity(BLOCK_COLUMNS.len()),
        }
    }

    /// Overwrites `row`'s values with `block`'s, keeping its allocation.
    pub(super) fn fill(
        &mut self,
        row: &mut Row,
        doc_id: DocumentId,
        block: &Block,
        block_idx: u32,
        anchor: &str,
    ) {
        let needs = self.needs;
        let ty = block.block_type.as_str();
        let block_type = self
            .interned
            .entry(ty)
            .or_insert_with(|| Arc::from(ty))
            .clone();
        let lang = block.code_lang().unwrap_or("");
        if *self.last_lang != *lang {
            self.last_lang = Arc::from(lang);
        }
        let opt = |need: bool, f: &dyn Fn() -> String| {
            if need { Value::str(f()) } else { Value::Null }
        };
        let values = &mut row.values;
        values.clear();
        values.extend([
            Value::Int(block_idx as i64),
            Value::Int(i64::from(doc_id.get())),
            Value::Str(block_type),
            if needs.content {
                Value::str(block.content.as_str())
            } else {
                Value::Null
            },
            Value::Int(block.pre as i64),
            Value::Int(block.post as i64),
            Value::Int(block.heading_depth().unwrap_or(0) as i64),
            Value::Str(self.last_lang.clone()),
            opt(needs.properties, &|| properties_to_json(&block.properties)),
            opt(needs.content_hash, &|| content_hash(block)),
            opt(needs.anchor, &|| anchor.to_string()),
        ]);
    }
}

pub(super) const LINK_COLUMNS: [&str; 6] =
    ["document_id", "block_id", "kind", "url", "text", "title"];

/// One row per link or image recorded on `block` at index time.
pub(super) fn link_rows(doc_id: DocumentId, block: &Block, block_idx: u32) -> Vec<Row> {
    let Some(PropertyValue::Array(links)) = block.properties.get("links") else {
        return Vec::new();
    };
    links
        .iter()
        .filter_map(|link| {
            let PropertyValue::Array(fields) = link else {
                return None;
            };
            let field = |i: usize| match fields.get(i) {
                Some(PropertyValue::String(s)) => Value::str(s.clone()),
                _ => Value::str(String::new()),
            };
            Some(Row {
                columns: LINK_COLUMNS.iter().map(|c| c.to_string()).collect(),
                values: vec![
                    Value::Int(i64::from(doc_id.get())),
                    Value::Int(block_idx as i64),
                    field(0),
                    field(1),
                    field(2),
                    field(3),
                ],
            })
        })
        .collect()
}

fn json_string_array<'a>(items: impl Iterator<Item = &'a String>) -> String {
    let items: Vec<String> = items.map(|s| json_string(s)).collect();
    format!("[{}]", items.join(","))
}

fn json_string_array_sorted<'a>(items: impl Iterator<Item = &'a String>) -> String {
    let mut sorted: Vec<&String> = items.collect();
    sorted.sort();
    json_string_array(sorted.into_iter())
}

pub(super) const DOCUMENT_COLUMNS: [&str; 9] = [
    "id",
    "path",
    "title",
    "tags",
    "block_count",
    "max_heading_depth",
    "code_languages",
    "frontmatter_keys",
    "properties",
];

pub(super) fn doc_to_row(doc: &Document) -> Row {
    Row {
        columns: DOCUMENT_COLUMNS.iter().map(|c| c.to_string()).collect(),
        values: vec![
            Value::Int(i64::from(doc.id.get())),
            Value::str(
                doc.path
                    .as_ref()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string(),
            ),
            Value::str(doc.zone_maps.title.clone().unwrap_or_default()),
            Value::str(json_string_array(doc.zone_maps.tags.iter())),
            Value::Int(doc.block_count as i64),
            Value::Int(doc.zone_maps.max_heading_depth as i64),
            Value::str(json_string_array_sorted(
                doc.zone_maps.code_languages.iter(),
            )),
            Value::str(json_string_array_sorted(
                doc.zone_maps.frontmatter_keys.iter(),
            )),
            Value::str(pairs_to_json(
                doc.zone_maps.frontmatter.iter().map(|(k, v)| (k, v)),
            )),
        ],
    }
}

/// The cell a table stores for `value`.
pub(super) fn cell_text(value: &Value) -> Cell {
    match value {
        Value::Null => None,
        other => Some(other.display()),
    }
}

/// Whether a `NOT NULL` column rejects `cell`: NULL, or the empty / `NULL` text older files used for it.
pub(super) fn cell_is_missing(cell: Option<&Cell>) -> bool {
    match cell {
        Some(Some(text)) => text.is_empty() || text == "NULL",
        _ => true,
    }
}

/// The value of a stored table cell.
pub(super) fn cell_value(cell: &Cell) -> Value {
    match cell {
        None => Value::Null,
        Some(text) => Value::str(text.as_str()),
    }
}

/// Prefixes each column name with `prefix.`; consecutive rows of one table share the result.
pub(super) fn qualify_row(row: Row, prefix: &str) -> Row {
    type Cached = (Arc<[String]>, String, Arc<[String]>);
    thread_local! {
        static LAST: std::cell::RefCell<Option<Cached>> = const { std::cell::RefCell::new(None) };
    }
    let columns = LAST.with(|last| {
        if let Some((input, p, out)) = last.borrow().as_ref()
            && p == prefix
            && (Arc::ptr_eq(input, &row.columns) || **input == *row.columns)
        {
            return Arc::clone(out);
        }
        let out: Arc<[String]> = row
            .columns
            .iter()
            .map(|c| format!("{prefix}.{c}"))
            .collect();
        *last.borrow_mut() = Some((
            Arc::clone(&row.columns),
            prefix.to_string(),
            Arc::clone(&out),
        ));
        out
    });
    Row {
        columns,
        values: row.values,
    }
}

pub(super) fn eval_sql_value(v: &SqlValue) -> Value {
    match v {
        SqlValue::Number(n, _) => {
            if let Ok(i) = n.parse::<i64>() {
                Value::Int(i)
            } else if let Ok(f) = n.parse::<f64>() {
                Value::Float(f)
            } else {
                Value::Null
            }
        }
        SqlValue::SingleQuotedString(s) | SqlValue::DoubleQuotedString(s) => Value::str(s.clone()),
        SqlValue::Boolean(b) => Value::Bool(*b),
        SqlValue::Null => Value::Null,
        _ => Value::Null,
    }
}

pub(super) fn ident_value(part: &ObjectNamePart) -> &str {
    match part {
        ObjectNamePart::Identifier(i) => &i.value,
        ObjectNamePart::Function(_) => "",
    }
}

/// Table name for DDL/DML targets, which must be unqualified; writes
/// through an ATTACHed database's `<alias>.<table>` are not supported.
pub(super) fn require_unqualified(name: &ObjectName) -> Result<String, MqdbError> {
    if name.0.len() > 1 {
        return Err(MqdbError::SqlExec(format!(
            "'{}': writes to an attached database are not supported — only SELECT/JOIN may use <alias>.<table>",
            name.0.iter().map(ident_value).collect::<Vec<_>>().join(".")
        )));
    }
    Ok(name.0.last().map(ident_value).unwrap_or("").to_lowercase())
}

/// Single-row `("ok")` result for statements with no natural row output
/// (`ATTACH`/`DETACH`).
pub(super) fn ok_result() -> QueryOutput {
    QueryOutput {
        columns: vec!["result".to_string()],
        rows: vec![vec![Value::str("ok".to_string())]],
    }
}

pub(super) fn function_name(f: &Function) -> &str {
    f.name.0.last().map(ident_value).unwrap_or("")
}
