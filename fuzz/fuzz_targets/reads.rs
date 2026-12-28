//! A condition on `blocks` gives the same rows from memory, from a loaded file
//! and from a lazily read one, whether or not an index answers it.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use mq_db::{DocumentStore, SqlEngine};

/// A piece of Markdown. Built from parts, so that short inputs have headings and
/// code blocks.
#[derive(Arbitrary, Debug)]
enum Part {
    Heading(u8, Word),
    Paragraph(Word),
    Code(bool, Word),
    List(Word),
    Table(Word),
    Raw(String),
}

#[derive(Arbitrary, Debug, Clone, Copy)]
enum Word {
    Alpha,
    Beta,
    Seven,
    Japanese,
}

impl Word {
    fn text(self) -> &'static str {
        match self {
            Self::Alpha => "alpha",
            Self::Beta => "Alpha beta",
            Self::Seven => "7",
            Self::Japanese => "日本語",
        }
    }
}

impl Part {
    fn markdown(&self) -> String {
        match self {
            Self::Heading(depth, w) => {
                format!("{} {}", "#".repeat(usize::from(depth % 6) + 1), w.text())
            }
            Self::Paragraph(w) => w.text().to_string(),
            Self::Code(rust, w) => {
                format!("```{}\n{}\n```", if *rust { "rust" } else { "" }, w.text())
            }
            Self::List(w) => format!("- {}\n- beta", w.text()),
            Self::Table(w) => format!("| a | b |\n| - | - |\n| {} | 1 |", w.text()),
            Self::Raw(text) => text.clone(),
        }
    }
}

#[derive(Arbitrary, Debug)]
enum Condition {
    BlockType(u8),
    Depth(u8),
    Lang(Text),
    Content(Text),
    Match(Text),
    Pre(u8),
    PreBetween(u8, u8),
    Document(u8),
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
}

/// Text of a block, which a condition is likely to match, or any other.
#[derive(Arbitrary, Debug)]
enum Text {
    OfBlock(u8),
    Any(String),
}

impl Text {
    fn literal(&self, contents: &[String]) -> String {
        let text = match self {
            Self::OfBlock(n) => contents
                .get(usize::from(*n) % contents.len().max(1))
                .map_or("", String::as_str),
            Self::Any(text) => text,
        };
        format!("'{}'", text.replace('\'', "''"))
    }
}

impl Condition {
    fn sql(&self, contents: &[String]) -> String {
        const TYPES: [&str; 6] = ["heading", "paragraph", "code", "list", "table_cell", "html"];

        match self {
            Self::BlockType(n) => {
                format!("block_type = '{}'", TYPES[usize::from(*n) % TYPES.len()])
            }
            Self::Depth(n) => format!("depth = {}", n % 8),
            Self::Lang(text) => format!("lang = {}", text.literal(contents)),
            Self::Content(text) => format!("content = {}", text.literal(contents)),
            Self::Match(text) => format!("match(content, {})", text.literal(contents)),
            Self::Pre(n) => format!("pre = {n}"),
            Self::PreBetween(from, to) => format!("pre BETWEEN {from} AND {to}"),
            Self::Document(n) => format!("document_id = {}", n % 4),
            Self::And(a, b) => format!("({} AND {})", a.sql(contents), b.sql(contents)),
            Self::Or(a, b) => format!("({} OR {})", a.sql(contents), b.sql(contents)),
            Self::Not(a) => format!("(NOT {})", a.sql(contents)),
        }
    }
}

fn rows(store: &DocumentStore, sql: &str) -> Result<Vec<Vec<String>>, String> {
    SqlEngine::new(store)
        .and_then(|engine| engine.execute(sql))
        .map(|output| output.text_rows())
        .map_err(|e| e.to_string())
}

fuzz_target!(|input: (Vec<Vec<Part>>, Condition)| {
    let (documents, condition) = input;
    let mut memory = DocumentStore::new();

    for parts in documents.iter().take(4) {
        let text: Vec<String> = parts.iter().map(Part::markdown).collect();

        if memory.add_str(&text.join("\n\n")).is_err() {
            return;
        }
    }

    let contents: Vec<String> = memory
        .documents()
        .iter()
        .flat_map(|doc| doc.blocks.iter().map(|block| block.content.to_string()))
        .collect();
    let condition = condition.sql(&contents);
    // In the SELECT list, a condition uses no index and skips no document.
    let Ok(all) = rows(&memory, &format!("SELECT {condition}, id FROM blocks")) else {
        return;
    };
    let expected: Vec<Vec<String>> = all
        .into_iter()
        .filter(|row| row[0] == "true")
        .map(|row| row[1..].to_vec())
        .collect();
    let expected = Ok(expected);
    let sql = format!("SELECT id FROM blocks WHERE {condition}");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.mq-db");
    memory.save(&path).unwrap();
    let loaded = DocumentStore::load(&path).unwrap();
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(1);

    assert_eq!(rows(&memory, &sql), expected, "in memory: {sql}");
    assert_eq!(rows(&loaded, &sql), expected, "loaded: {sql}");
    assert_eq!(rows(&lazy, &sql), expected, "lazy, first read: {sql}");
    assert_eq!(rows(&lazy, &sql), expected, "lazy, second read: {sql}");
});
