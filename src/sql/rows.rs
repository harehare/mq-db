//! Conversion of documents and blocks to rows, plus shared row/AST helpers.

use super::column::{Column, Columns, qualified_columns};
use super::context;
use super::output::json_string;
use super::value::{Row, Value, canonical_float, canonical_int, exact_int};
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

/// Which `blocks` columns that cost something to build the running query may read. A column the
/// query never mentions is filled with `NULL` instead of being computed for
/// every block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct ColumnNeeds {
    pub(super) content: bool,
    pub(super) content_hash: bool,
    pub(super) properties: bool,
    pub(super) anchor: bool,
    pub(super) section_path: bool,
    pub(super) depth: bool,
    pub(super) lang: bool,
    pub(super) block_type: bool,
}

impl ColumnNeeds {
    pub(super) const NONE: ColumnNeeds = ColumnNeeds {
        content: false,
        content_hash: false,
        properties: false,
        anchor: false,
        section_path: false,
        depth: false,
        lang: false,
        block_type: false,
    };
    pub(super) const ALL: ColumnNeeds = ColumnNeeds {
        content: true,
        content_hash: true,
        properties: true,
        anchor: true,
        section_path: true,
        depth: true,
        lang: true,
        block_type: true,
    };

    pub(super) fn merge(self, other: ColumnNeeds) -> ColumnNeeds {
        ColumnNeeds {
            content: self.content || other.content,
            content_hash: self.content_hash || other.content_hash,
            properties: self.properties || other.properties,
            anchor: self.anchor || other.anchor,
            section_path: self.section_path || other.section_path,
            depth: self.depth || other.depth,
            lang: self.lang || other.lang,
            block_type: self.block_type || other.block_type,
        }
    }
}

/// Short lowercase names of every column a `SELECT` statement mentions.
pub(super) type ReferencedColumns = Arc<rustc_hash::FxHashSet<Box<str>>>;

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

/// Left out of `*`: a JSON array of the headings a block is under, itself
/// included if it is one.
const SECTION_PATH: &str = "section_path";

/// The columns of `blocks` read as `qualifier`.
pub(super) fn block_columns(qualifier: &str) -> Columns {
    let visible = qualified_columns(qualifier, BLOCK_COLUMNS);
    let hidden = qualified_columns(qualifier, [SECTION_PATH]);

    visible
        .iter()
        .cloned()
        .chain(hidden.iter().cloned().map(Column::unlist))
        .collect()
}

/// What the rows of one document's blocks take from its other blocks.
#[derive(Default)]
pub(super) struct BlockPaths {
    anchors: Vec<String>,
    sections: Vec<Arc<str>>,
}

/// The [`SECTION_PATH`] of each block.
pub(super) fn section_paths(blocks: &[Block]) -> Vec<Arc<str>> {
    // The `post` and quoted text of each heading the next block may be under.
    let mut open: Vec<(u32, String)> = Vec::new();
    let mut current: Arc<str> = Arc::from("[]");

    blocks
        .iter()
        .map(|block| {
            let mut changed = false;

            while open.last().is_some_and(|(post, _)| *post < block.post) {
                open.pop();
                changed = true;
            }

            if block.heading_depth().is_some() {
                open.push((block.post, json_string(&block.content)));
                changed = true;
            }

            if changed {
                let names: Vec<&str> = open.iter().map(|(_, name)| name.as_str()).collect();
                current = format!("[{}]", names.join(",")).into();
            }

            Arc::clone(&current)
        })
        .collect()
}

/// Builds `blocks` rows for one scan, sharing the column names and the
/// repeated short strings (`block_type`, `lang`) across every row.
#[derive(Clone)]
pub(super) struct BlockRowBuilder {
    columns: Columns,
    needs: ColumnNeeds,
    /// `block_type` text, indexed by the variant.
    types: [Option<Arc<str>>; BlockType::COUNT],
    last_lang: Arc<str>,
}

impl BlockRowBuilder {
    pub(super) fn new(columns: Columns) -> Self {
        Self {
            columns,
            needs: context::with(|c| c.needs),
            types: Default::default(),
            last_lang: Arc::from(""),
        }
    }

    /// The [`BlockPaths`] of a document with `blocks`, as far as they are read.
    pub(super) fn paths(&self, blocks: &[Block]) -> BlockPaths {
        BlockPaths {
            anchors: if self.needs.anchor {
                block_anchors(blocks)
            } else {
                Vec::new()
            },
            sections: if self.needs.section_path {
                section_paths(blocks)
            } else {
                Vec::new()
            },
        }
    }

    /// An empty row with this scan's columns, for [`fill`](Self::fill) to reuse.
    pub(super) fn scratch(&self) -> Row {
        Row::with_columns(Arc::clone(&self.columns))
    }

    /// Overwrites `row`'s values with `block`'s, keeping its allocation.
    pub(super) fn fill(
        &mut self,
        row: &mut Row,
        doc_id: DocumentId,
        block: &Block,
        block_idx: u32,
        paths: &BlockPaths,
        local: usize,
    ) {
        let needs = self.needs;
        let block_type = if needs.block_type {
            let text = self.types[block.block_type as usize]
                .get_or_insert_with(|| Arc::from(block.block_type.as_str()));

            Value::Str(Arc::clone(text))
        } else {
            Value::Null
        };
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
        // Pushed one by one: an array would be built first and then moved.
        values.clear();
        values.reserve(BLOCK_COLUMNS.len() + 1);
        values.push(Value::Int(block_idx as i64));
        values.push(Value::Int(i64::from(doc_id.get())));
        values.push(block_type);
        values.push(if needs.content {
            Value::Str(Arc::clone(&block.content))
        } else {
            Value::Null
        });
        values.push(Value::Int(block.pre as i64));
        values.push(Value::Int(block.post as i64));
        values.push(if needs.depth {
            Value::Int(block.heading_depth().unwrap_or(0) as i64)
        } else {
            Value::Null
        });
        values.push(lang);
        values.push(opt(needs.properties, &|| {
            properties_to_json(&block.properties)
        }));
        values.push(opt(needs.content_hash, &|| content_hash(block)));
        values.push(opt(needs.anchor, &|| {
            paths.anchors.get(local).cloned().unwrap_or_default()
        }));
        values.push(
            paths
                .sections
                .get(local)
                .map_or(Value::Null, |path| Value::Str(Arc::clone(path))),
        );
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

/// A column of `documents`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocumentColumn {
    Id,
    Path,
    Title,
    Tags,
    BlockCount,
    MaxHeadingDepth,
    CodeLanguages,
    FrontmatterKeys,
    Properties,
}

impl DocumentColumn {
    /// Every column, in the order of `*`.
    pub(super) const ALL: [Self; 9] = [
        Self::Id,
        Self::Path,
        Self::Title,
        Self::Tags,
        Self::BlockCount,
        Self::MaxHeadingDepth,
        Self::CodeLanguages,
        Self::FrontmatterKeys,
        Self::Properties,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Path => "path",
            Self::Title => "title",
            Self::Tags => "tags",
            Self::BlockCount => "block_count",
            Self::MaxHeadingDepth => "max_heading_depth",
            Self::CodeLanguages => "code_languages",
            Self::FrontmatterKeys => "frontmatter_keys",
            Self::Properties => "properties",
        }
    }

    pub(super) fn names() -> [&'static str; 9] {
        Self::ALL.map(Self::name)
    }

    pub(super) fn value(self, doc: &Document) -> Value {
        let zone_maps = &doc.zone_maps;

        match self {
            Self::Id => Value::Int(i64::from(doc.id.get())),
            Self::Path => Value::str(doc.path.as_ref().and_then(|p| p.to_str()).unwrap_or("")),
            Self::Title => Value::str(zone_maps.title.as_deref().unwrap_or("")),
            Self::Tags => Value::str(json_string_array(zone_maps.tags.iter())),
            Self::BlockCount => Value::Int(doc.block_count as i64),
            Self::MaxHeadingDepth => Value::Int(zone_maps.max_heading_depth as i64),
            Self::CodeLanguages => {
                Value::str(json_string_array_sorted(zone_maps.code_languages.iter()))
            }
            Self::FrontmatterKeys => {
                Value::str(json_string_array_sorted(zone_maps.frontmatter_keys.iter()))
            }
            Self::Properties => Value::str(pairs_to_json(
                zone_maps.frontmatter.iter().map(|(k, v)| (k, v)),
            )),
        }
    }
}

/// The columns of a relation that the statement may read; the others are `NULL`.
pub(super) struct ReadColumns(Option<Vec<bool>>);

impl ReadColumns {
    /// `None` reads every column.
    pub(super) fn new(mask: Option<Vec<bool>>) -> Self {
        Self(mask)
    }

    fn contains(&self, at: usize) -> bool {
        self.0
            .as_ref()
            .is_none_or(|mask| mask.get(at).copied().unwrap_or(true))
    }

    /// Overwrites `values` with those of `doc`, keeping the allocation.
    pub(super) fn fill_document(&self, values: &mut Vec<Value>, doc: &Document) {
        values.clear();
        values.extend(DocumentColumn::ALL.iter().enumerate().map(|(at, column)| {
            if self.contains(at) {
                column.value(doc)
            } else {
                Value::Null
            }
        }));
    }

    /// Overwrites `values` with those of a stored row, keeping the allocation.
    pub(super) fn fill_cells(&self, values: &mut Vec<Value>, cells: &[Cell], types: &[ColumnType]) {
        values.clear();
        values.extend(cells.iter().enumerate().map(|(at, cell)| {
            if self.contains(at) {
                typed_value(cell, types.get(at).copied().unwrap_or_default())
            } else {
                Value::Null
            }
        }));
    }
}

/// The cell a table stores for `value`.
pub(super) fn cell_text(value: &Value) -> Cell {
    match value {
        Value::Null => None,
        Value::Str(s) => Some(Arc::clone(s)),
        other => Some(other.display().into()),
    }
}

/// Whether a `NOT NULL` column rejects `cell`: NULL, or the empty / `NULL` text older files used for it.
pub(super) fn cell_is_missing(cell: Option<&Cell>) -> bool {
    match cell {
        Some(Some(text)) => text.is_empty() || &**text == "NULL",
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
        ColumnType::Integer | ColumnType::InferredInteger => canonical_int(text)
            .map(Value::Int)
            .or_else(|| canonical_float(text).map(Value::Float)),
        ColumnType::Real => canonical_float(text).map(Value::Float),
        ColumnType::InferredReal => match (canonical_int(text), canonical_float(text)) {
            // A float can hold an integer such as 2^60 yet display it rounded.
            (Some(int), float) if float.and_then(exact_int) != Some(int) => Some(Value::Int(int)),
            (_, float) => float.map(Value::Float),
        },
    };

    number.unwrap_or_else(|| Value::Str(Arc::clone(text)))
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
/// a number to one spelling (`01` to `1`), so that `UNIQUE` sees equal numbers;
/// an inferred one keeps text as written.
pub(super) fn typed_cell(value: &Value, ty: ColumnType) -> Cell {
    let text = cell_text(value)?;

    Some(match ty {
        ColumnType::Text => text,
        ColumnType::InferredInteger | ColumnType::InferredReal
            if matches!(value, Value::Str(_)) =>
        {
            text
        }
        ColumnType::Integer
        | ColumnType::Real
        | ColumnType::InferredInteger
        | ColumnType::InferredReal => normalize_number(&text).map_or(text, Arc::from),
    })
}

/// A float holds this many significant digits exactly.
pub(super) const FLOAT_DIGITS: usize = 15;

/// The digits of the mantissa of `text`, from the first non-zero one.
pub(super) fn significant_digits(text: &str) -> usize {
    text.chars()
        .take_while(|c| !matches!(c, 'e' | 'E'))
        .filter(char::is_ascii_digit)
        .skip_while(|c| *c == '0')
        .count()
}

/// `text` as a number is displayed, or `None` if it is not one or rewriting it
/// could lose digits.
fn normalize_number(text: &str) -> Option<String> {
    let trimmed = text.trim();

    if let Ok(int) = trimmed.parse::<i64>() {
        return Some(int.to_string());
    }

    let digits = significant_digits(trimmed);
    let float: f64 = trimmed.parse().ok()?;

    // Adding zero turns -0.0 into 0.
    (float.is_finite() && digits <= FLOAT_DIGITS).then(|| (float + 0.0).to_string())
}
