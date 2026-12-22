//! Conversion of documents and blocks to rows, plus shared row/AST helpers.

use super::output::json_string;
use super::value::{Row, Value, canonical_float, canonical_int};
use crate::block::{Block, BlockType, DocumentId, Properties, PropertyValue};
use crate::document::Document;
use crate::storage::catalog::ColumnType;
pub(super) use crate::storage::codec::Cell;
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};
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
    pub(super) depth: bool,
    pub(super) lang: bool,
}

impl ColumnNeeds {
    pub(super) const NONE: ColumnNeeds = ColumnNeeds {
        content: false,
        content_hash: false,
        properties: false,
        anchor: false,
        depth: false,
        lang: false,
    };
    pub(super) const ALL: ColumnNeeds = ColumnNeeds {
        content: true,
        content_hash: true,
        properties: true,
        anchor: true,
        depth: true,
        lang: true,
    };

    pub(super) fn merge(self, other: ColumnNeeds) -> ColumnNeeds {
        ColumnNeeds {
            content: self.content || other.content,
            content_hash: self.content_hash || other.content_hash,
            properties: self.properties || other.properties,
            anchor: self.anchor || other.anchor,
            depth: self.depth || other.depth,
            lang: self.lang || other.lang,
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
pub(super) fn content_hash(block: &Block) -> String {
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

/// One heading section while assigning anchors.
#[derive(Default)]
struct Scope {
    depth: u8,
    path: String,
    children: FxHashMap<String, usize>,
    types: FxHashMap<&'static str, usize>,
}

/// A location key per block that survives edits elsewhere: a heading's slug
/// path, else `<section path>::<type>:<n>`.
pub(super) fn block_anchors(blocks: &[Block]) -> Vec<String> {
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
    /// `block_type` text, indexed by the variant.
    types: [Option<Arc<str>>; BlockType::COUNT],
    last_lang: Arc<str>,
}

impl BlockRowBuilder {
    pub(super) fn new(columns: Arc<[String]>) -> Self {
        Self {
            columns,
            needs: QUERY_NEEDS.with(std::cell::Cell::get),
            types: Default::default(),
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
        let block_type = self.types[block.block_type.clone() as usize]
            .get_or_insert_with(|| Arc::from(block.block_type.as_str()))
            .clone();
        let lang = if needs.lang {
            let lang = block.code_lang().unwrap_or("");

            if *self.last_lang != *lang {
                self.last_lang = Arc::from(lang);
            }

            Value::Str(self.last_lang.clone())
        } else {
            Value::Null
        };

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
            if needs.depth {
                Value::Int(block.heading_depth().unwrap_or(0) as i64)
            } else {
                Value::Null
            },
            lang,
            opt(needs.properties, &|| properties_to_json(&block.properties)),
            opt(needs.content_hash, &|| content_hash(block)),
            opt(needs.anchor, &|| anchor.to_string()),
        ]);
    }
}

pub(super) const LINK_COLUMNS: [&str; 8] = [
    "document_id",
    "block_id",
    "kind",
    "url",
    "text",
    "title",
    "target_document_id",
    "target_anchor",
];

/// The `[kind, url, text, title]` of each link or image recorded on `block` at index time.
pub(super) fn block_links(block: &Block) -> impl Iterator<Item = [&str; 4]> {
    let links = match block.properties.get("links") {
        Some(PropertyValue::Array(links)) => links.as_slice(),
        _ => &[],
    };
    links.iter().filter_map(|link| {
        let PropertyValue::Array(fields) = link else {
            return None;
        };
        Some(std::array::from_fn(|i| match fields.get(i) {
            Some(PropertyValue::String(s)) => s.as_str(),
            _ => "",
        }))
    })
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

/// The value of a cell in a column of type `ty`. A numeric column gives a number
/// only for text written the way that number displays, so no digits are lost.
pub(super) fn typed_value(cell: &Cell, ty: ColumnType) -> Value {
    let Some(text) = cell else {
        return Value::Null;
    };
    let number = match ty {
        ColumnType::Text => None,
        ColumnType::Integer => canonical_int(text)
            .map(Value::Int)
            .or_else(|| canonical_float(text).map(Value::Float)),
        ColumnType::Real => canonical_float(text).map(Value::Float),
    };

    number.unwrap_or_else(|| Value::str(text.as_str()))
}

/// The values of a stored row of a table with these column types.
pub(super) fn row_values(cells: &[Cell], types: &[ColumnType]) -> Vec<Value> {
    cells
        .iter()
        .enumerate()
        .map(|(i, cell)| typed_value(cell, types.get(i).copied().unwrap_or_default()))
        .collect()
}

/// The cell a column of type `ty` stores for `value`. A numeric column rewrites
/// a number to one spelling (`01` to `1`), so that `UNIQUE` sees equal numbers.
pub(super) fn typed_cell(value: &Value, ty: ColumnType) -> Cell {
    let text = cell_text(value)?;

    Some(match ty {
        ColumnType::Text => text,
        ColumnType::Integer | ColumnType::Real => normalize_number(&text).unwrap_or(text),
    })
}

/// `text` as a number is displayed, or `None` if it is not one or rewriting it
/// could lose digits.
fn normalize_number(text: &str) -> Option<String> {
    let trimmed = text.trim();

    if let Ok(int) = trimmed.parse::<i64>() {
        return Some(int.to_string());
    }

    // A float holds 15 significant digits exactly.
    let mantissa = trimmed.split(['e', 'E']).next()?;
    let digits = mantissa
        .chars()
        .filter(char::is_ascii_digit)
        .skip_while(|c| *c == '0')
        .count();
    let float: f64 = trimmed.parse().ok()?;

    // Adding zero turns -0.0 into 0.
    (float.is_finite() && digits <= 15).then(|| (float + 0.0).to_string())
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
