use rustc_hash::FxHashMap;
use std::sync::Arc;

/// Unique identifier for a block within a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct BlockId(u32);

impl BlockId {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    /// The id after this one.
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl std::fmt::Display for BlockId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Unique identifier for a document within the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct DocumentId(u32);

impl DocumentId {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    /// The id after this one.
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl std::fmt::Display for DocumentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Source span (1-based line/column).
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

/// Strongly-typed block categories mapping directly to Markdown constructs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockType {
    /// Heading (H1–H6). The `depth` property carries the level (1–6).
    Heading,
    /// Regular paragraph / inline text content (Text, Emphasis, Strong, etc.).
    Paragraph,
    /// Fenced or indented code block. The `lang` property carries the language.
    Code,
    /// List item (ordered or unordered).
    List,
    /// Table cell.
    TableCell,
    /// Table row.
    TableRow,
    /// Table alignment row.
    TableAlign,
    /// Block quote.
    Blockquote,
    /// Horizontal rule (`---`).
    HorizontalRule,
    /// Raw HTML block.
    Html,
    /// YAML front-matter; keys become properties.
    Yaml,
    /// TOML front-matter.
    Toml,
    /// Math block (`$$...$$`).
    Math,
    /// Link definition (`[id]: url`).
    Definition,
    /// Footnote definition (`[^id]: ...`).
    Footnote,
}

impl BlockType {
    /// Number of variants; `Footnote` is the last.
    pub(crate) const COUNT: usize = BlockType::Footnote as usize + 1;

    pub fn as_str(&self) -> &'static str {
        match self {
            BlockType::Heading => "heading",
            BlockType::Paragraph => "paragraph",
            BlockType::Code => "code",
            BlockType::List => "list",
            BlockType::TableCell => "table_cell",
            BlockType::TableRow => "table_row",
            BlockType::TableAlign => "table_align",
            BlockType::Blockquote => "blockquote",
            BlockType::HorizontalRule => "horizontal_rule",
            BlockType::Html => "html",
            BlockType::Yaml => "yaml",
            BlockType::Toml => "toml",
            BlockType::Math => "math",
            BlockType::Definition => "definition",
            BlockType::Footnote => "footnote",
        }
    }
}

impl std::fmt::Display for BlockType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// A property value that varies by block type.
///
/// Common keys:
/// - `Heading`: `depth`, `slug`
/// - `Code`: `lang`, `meta`, `fence`
/// - `List`: `ordered`, `level`, `checked`
/// - `TableCell`: `row`, `column`
/// - `Yaml`: front-matter keys
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<PropertyValue>),
    Null,
}

impl PropertyValue {
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(s) = self {
            Some(s)
        } else {
            None
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        if let Self::Int(i) = self {
            Some(*i)
        } else {
            None
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(b) = self {
            Some(*b)
        } else {
            None
        }
    }

    pub fn as_array(&self) -> Option<&[PropertyValue]> {
        if let Self::Array(a) = self {
            Some(a)
        } else {
            None
        }
    }
}

impl From<String> for PropertyValue {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

impl From<&str> for PropertyValue {
    fn from(s: &str) -> Self {
        Self::String(s.to_string())
    }
}

impl From<i64> for PropertyValue {
    fn from(i: i64) -> Self {
        Self::Int(i)
    }
}

impl From<u8> for PropertyValue {
    fn from(i: u8) -> Self {
        Self::Int(i as i64)
    }
}

impl From<u32> for PropertyValue {
    fn from(i: u32) -> Self {
        Self::Int(i as i64)
    }
}

impl From<usize> for PropertyValue {
    fn from(i: usize) -> Self {
        Self::Int(i as i64)
    }
}

impl From<bool> for PropertyValue {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

/// Per-block properties keyed by name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Properties(FxHashMap<String, PropertyValue>);

impl Properties {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<&PropertyValue> {
        self.0.get(key)
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<PropertyValue>) {
        self.0.insert(key.into(), value.into());
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &PropertyValue)> {
        self.0.iter()
    }
}

/// A logical block of a Markdown document.
///
/// `pre`/`post` form an interval index over the heading hierarchy: `A` is a
/// descendant of `B` iff `B.pre < A.pre && A.post < B.post`.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub id: BlockId,
    pub document_id: DocumentId,
    pub block_type: BlockType,
    /// Plain-text content rendered from the block (without markup).
    pub content: Arc<str>,
    /// Source location (line/column, 1-based). `None` for synthetic blocks.
    pub span: Option<Span>,
    /// Left bound of the section interval.
    pub pre: u32,
    /// Right bound of the section interval.
    pub post: u32,
    /// Type-specific attributes.
    pub properties: Properties,
}

impl Block {
    /// Whether `other` is under `self` in the section hierarchy.
    pub fn contains(&self, other: &Block) -> bool {
        self.pre < other.pre && other.post < self.post
    }

    /// Returns `true` if `self` is a descendant of `ancestor`.
    pub fn is_under(&self, ancestor: &Block) -> bool {
        ancestor.pre < self.pre && self.post < ancestor.post
    }

    /// Whether `self` falls within `(anc_pre, anc_post)`.
    pub fn is_under_interval(&self, anc_pre: u32, anc_post: u32) -> bool {
        anc_pre < self.pre && self.post < anc_post
    }

    /// Heading depth (1–6), or `None` for non-heading blocks.
    pub fn heading_depth(&self) -> Option<u8> {
        self.properties.get("depth")?.as_int().map(|d| d as u8)
    }

    /// Code language tag (e.g. `"rust"`), or `None` for non-code blocks.
    pub fn code_lang(&self) -> Option<&str> {
        self.properties.get("lang")?.as_str()
    }
}
