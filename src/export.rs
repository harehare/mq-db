//! Rebuilding Markdown text from a document's blocks (best effort: inline
//! markup such as emphasis and links is not stored, so it is not restored).

use crate::{
    block::{Block, BlockType},
    document::Document,
};

/// Renders `doc` as Markdown.
pub fn document_to_markdown(doc: &Document) -> String {
    blocks_to_markdown(&doc.blocks)
}

/// Renders `blocks` as Markdown.
pub(crate) fn blocks_to_markdown(blocks: &[Block]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;

    while i < blocks.len() {
        let b = &blocks[i];

        match b.block_type {
            BlockType::List => {
                let mut lines = Vec::new();

                while i < blocks.len() && blocks[i].block_type == BlockType::List {
                    lines.push(list_line(&blocks[i], lines.len()));
                    i += 1;
                }

                parts.push(lines.join("\n"));
                continue;
            }
            BlockType::TableCell | BlockType::TableRow | BlockType::TableAlign => {
                let mut rows: Vec<Vec<String>> = Vec::new();
                while i < blocks.len()
                    && matches!(
                        blocks[i].block_type,
                        BlockType::TableCell | BlockType::TableRow | BlockType::TableAlign
                    )
                {
                    let t = &blocks[i];
                    // A cell at (0, 0) starts a new table.
                    if t.block_type == BlockType::TableCell
                        && prop_int(t, "row") == 0
                        && prop_int(t, "column") == 0
                        && !rows.is_empty()
                    {
                        parts.push(table(&rows));
                        rows.clear();
                    }
                    if t.block_type == BlockType::TableCell {
                        let row = prop_int(t, "row").max(0) as usize;

                        while rows.len() <= row {
                            rows.push(Vec::new());
                        }

                        rows[row].push(t.content.replace('|', "\\|").replace('\n', " "));
                    }

                    i += 1;
                }
                parts.push(table(&rows));
                continue;
            }
            _ => parts.push(block_text(b)),
        }

        i += 1;
    }

    let mut out = parts.join("\n\n");
    out.push('\n');
    out
}

fn prop_int(b: &Block, key: &str) -> i64 {
    b.properties.get(key).and_then(|v| v.as_int()).unwrap_or(0)
}

fn list_line(b: &Block, n: usize) -> String {
    let level = prop_int(b, "level").max(0) as usize;
    let ordered = b
        .properties
        .get("ordered")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let marker = if ordered {
        format!("{}.", n + 1)
    } else {
        "-".to_string()
    };
    let check = match b.properties.get("checked").and_then(|v| v.as_bool()) {
        Some(true) => "[x] ",
        Some(false) => "[ ] ",
        None => "",
    };
    format!("{}{} {}{}", "  ".repeat(level), marker, check, b.content)
}

fn table(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let line = |r: &Vec<String>| {
        let mut cells = r.clone();
        cells.resize(cols, String::new());
        format!("| {} |", cells.join(" | "))
    };
    let mut out = Vec::new();

    for (idx, r) in rows.iter().enumerate() {
        out.push(line(r));

        if idx == 0 {
            out.push(format!("|{}", " --- |".repeat(cols)));
        }
    }

    out.join("\n")
}

/// Fence length that is longer than any run of `marker` in `content`.
fn fence_len(content: &str, marker: char, min: usize) -> usize {
    let mut longest = 0;
    let mut run = 0;

    for c in content.chars() {
        if c == marker {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }

    min.max(longest + 1)
}

fn block_text(b: &Block) -> String {
    match b.block_type {
        BlockType::Heading => {
            let d = prop_int(b, "depth").clamp(1, 6) as usize;
            format!("{} {}", "#".repeat(d), b.content)
        }
        BlockType::Code => {
            let lang = b.code_lang().unwrap_or("");
            let meta = b
                .properties
                .get("meta")
                .and_then(|v| v.as_str())
                .map(|m| format!(" {m}"))
                .unwrap_or_default();
            let fence = "`".repeat(fence_len(&b.content, '`', 3));
            format!("{fence}{lang}{meta}\n{}\n{fence}", b.content)
        }
        BlockType::Blockquote => b
            .content
            .lines()
            .map(|l| format!("> {l}"))
            .collect::<Vec<_>>()
            .join("\n"),
        BlockType::HorizontalRule => "---".to_string(),
        BlockType::Yaml => format!("---\n{}\n---", b.content),
        BlockType::Toml => format!("+++\n{}\n+++", b.content),
        BlockType::Math => {
            let fence = "$".repeat(fence_len(&b.content, '$', 2));
            format!("{fence}\n{}\n{fence}", b.content)
        }
        BlockType::Definition => {
            let url = b
                .properties
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            format!("[{}]: {url}", b.content)
        }
        BlockType::Footnote => {
            let id = b
                .properties
                .get("ident")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            format!("[^{id}]: {}", b.content)
        }
        _ => b.content.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DocumentStore;

    #[test]
    fn exports_common_blocks() {
        let src = "# Title\n\nHello world\n\n## Sec\n\n- a\n- b\n\n```rust\nfn x() {}\n```\n\n| h1 | h2 |\n| --- | --- |\n| 1 | 2 |\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        println!("{md}");
        assert_eq!(md, src);
    }

    #[test]
    fn adjacent_tables_stay_separate() {
        let src = "| Name |\n| --- |\n| Alice |\n\n| Status |\n| --- |\n| Ready |\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);
    }

    #[test]
    fn fences_outgrow_content() {
        let src = "````md\n```rust\nfn x() {}\n```\n````\n\nafter\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);

        let src = "$$$\n$$\nx\n$$\n$$$\n\nafter\n";
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        let id2 = s.add_str(&md).unwrap();
        let again = document_to_markdown(s.get_document(id2).unwrap());
        assert_eq!(md, again);
        assert!(md.ends_with("after\n"));
    }

    #[test]
    fn sql_export_markdown_table_function() {
        let mut s = DocumentStore::new();
        let id = s.add_str("# A\n\ntext\n").unwrap();
        s.add_str("# B\n").unwrap();
        let e = crate::SqlEngine::new(&s).unwrap();
        let out = e
            .execute(&format!("SELECT markdown FROM export_markdown({id})"))
            .unwrap();
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0][0].to_string(), "# A\n\ntext\n");
        let all = e.execute("SELECT doc_id FROM export_markdown()").unwrap();
        assert_eq!(all.rows.len(), 2);
    }
}
