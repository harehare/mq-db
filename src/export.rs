//! Rebuilding Markdown text from a document's blocks. Inline markup is kept,
//! but the source's exact spelling is not.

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

                    if starts_table(t) && !rows.is_empty() {
                        parts.push(table(&rows));
                        rows.clear();
                    }
                    if t.block_type == BlockType::TableCell {
                        let row = prop_int(t, "row").max(0) as usize;

                        while rows.len() <= row {
                            rows.push(Vec::new());
                        }

                        rows[row].push(escape_pipes(markdown(t)).replace('\n', " "));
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

/// Whether `b` is the first cell of a table.
pub(crate) fn starts_table(b: &Block) -> bool {
    b.block_type == BlockType::TableCell && prop_int(b, "row") == 0 && prop_int(b, "column") == 0
}

/// The block's text with its inline markup.
fn markdown(b: &Block) -> &str {
    b.properties
        .get("markdown")
        .and_then(|v| v.as_str())
        .unwrap_or(&b.content)
}

fn escape_pipes(cell: &str) -> String {
    let mut out = String::with_capacity(cell.len());
    let mut escaped = false;

    for c in cell.chars() {
        if c == '|' && !escaped {
            out.push('\\');
        }

        escaped = c == '\\' && !escaped;
        out.push(c);
    }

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
    let head = format!("{}{} ", "  ".repeat(level), marker);

    format!(
        "{head}{check}{}",
        indent_continuation(markdown(b), head.len())
    )
}

/// Indents every nonempty line after the first, keeping it in its container.
fn indent_continuation(text: &str, width: usize) -> String {
    let mut out = String::with_capacity(text.len());

    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');

            if !line.is_empty() {
                out.push_str(&" ".repeat(width));
            }
        }

        out.push_str(line);
    }

    out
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
            format!("{} {}", "#".repeat(d), markdown(b))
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
        BlockType::Blockquote => markdown(b)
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
        // Blocks indexed before `markdown` was stored.
        BlockType::Definition if !b.properties.contains_key("markdown") => {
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
            format!("[^{id}]: {}", indent_continuation(markdown(b), 4))
        }
        _ => markdown(b).to_string(),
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
    fn inline_markup_survives_the_round_trip() {
        let src = "# The **bold** `code`\n\n*a* [d](u \"t\") ![e](i.png) ~~f~~ <br> g[^1]\n\n\
            - [x] **done** [l](x.md)\n\n| *h* |\n| --- |\n| [k](y) |\n\n> *q*\n> [r][ref]\n\n\
            \\*not emphasis\\*\n\n| a\\|b |\n| --- |\n| `c\\|d` |\n\n[^1]: **n**\n\n[ref]: z\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);
    }

    #[test]
    fn a_code_block_stays_in_its_list_item() {
        let src = "1. run:\n\n   ```sh\n   ls\n   ```\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        let id2 = s.add_str(&md).unwrap();
        let content = |id| s.get_document(id).unwrap().blocks[0].content.clone();
        assert_eq!(content(id), content(id2), "{md}");
    }

    #[test]
    fn later_footnote_paragraphs_stay_in_the_footnote() {
        let src = "a[^n]\n\n[^n]: First paragraph.\n\n    **Second paragraph.**\n\n    \
            ```sh\n    ls\n\n    pwd\n    ```\n\nafter\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);

        let id2 = s.add_str(&md).unwrap();
        let blocks = &s.get_document(id2).unwrap().blocks;
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1].block_type, BlockType::Footnote);
        assert!(blocks[1].content.contains("First paragraph."));
        assert!(blocks[1].content.contains("Second paragraph."));
    }

    #[test]
    fn definitions_stay_valid() {
        let src = "[open][Guide] [b] [c]\n\n[Guide]: <Setup Guide.md> \"The \\\"title\\\"\"\n\n\
            [b]: <>\n\n[c]: x.md\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);

        // The parser yields a reference only where its definition is valid.
        let id2 = s.add_str(&md).unwrap();
        let blocks = &s.get_document(id2).unwrap().blocks;
        let url = blocks[1].properties.get("url").and_then(|v| v.as_str());
        assert_eq!(url, Some("Setup Guide.md"));

        let e = crate::SqlEngine::new(&s).unwrap();
        let out = e
            .execute(&format!(
                "SELECT text FROM links WHERE document_id = {id2} AND kind = 'ref'"
            ))
            .unwrap();
        assert_eq!(out.rows.len(), 3);
    }

    #[test]
    fn encoded_line_endings_keep_links_valid() {
        let src = "[Read][guide]\n\n\
            # [a](a.md \"b&#10;&#10;c\")\n\n\
            **[![d](d.png \"e&#10;&#13;f\")](g&#10;h)** [![i](i.png \"j&#10;&#10;k\")][guide]\n\n\
            > [l](l.md \"m&#10;&#10;n\")\n\n\
            [guide]: guide.md \"Overview&#10;&#10;Details\"\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);

        // The reference still resolves, and its title decodes to the same text.
        let nodes = md.parse::<mq_markdown::Markdown>().unwrap().nodes;
        assert!(matches!(&nodes[0], mq_markdown::Node::LinkRef(_)));
        let Some(mq_markdown::Node::Definition(d)) = nodes.last() else {
            panic!("no definition in {md}");
        };
        assert_eq!(d.url.as_str(), "guide.md");
        assert_eq!(
            d.title.as_ref().map(|t| t.to_value()).as_deref(),
            Some("Overview\n\nDetails")
        );
    }

    #[test]
    fn literal_character_references_stay_literal() {
        let src = "[a](a.md?x=1&y=2 \"R&D &amp;#10; &amp;copy; & b;\") ![i](i.png \"&amp;#xA;\")\n\n\
            [g]: g.md?a&amp;lt;b \"&amp;amp;&#10;\"\n";
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(md, src);
    }

    #[rstest::rstest]
    #[case::autolink_after_reference(
        "[docs]<https://example.com/?x=1&amp;y=2>\n\n[docs]: docs.md\n"
    )]
    #[case::plain_autolink_after_reference("[docs]<https://example.com>\n\n[docs]: docs.md\n")]
    #[case::email_after_reference("[docs]<a@example.com>\n\n[docs]: docs.md\n")]
    #[case::literal_after_reference("[docs]www.example.com\n\n[docs]: docs.md\n")]
    #[case::after_image_reference("![docs]<https://example.com>\n\n[docs]: docs.png\n")]
    #[case::after_full_reference("[a][docs]<https://example.com>\n\n[docs]: docs.md\n")]
    #[case::after_footnote("[^1]<https://example.com>\n\n[^1]: note\n")]
    #[case::nested("# **[docs]<https://example.com>**\n\n[docs]: docs.md\n")]
    #[case::autolink("<https://example.com/a_b?x=1&amp;y=2>\n")]
    #[case::label_like_encoded_url(
        "[https://example.com/#&amp;amp;D;x](https://example.com/#&D;x)\n"
    )]
    #[case::label_like_encoded_url_at_end(
        "[https://example.com/#R&amp;amp;D;](https://example.com/#R&D;)\n"
    )]
    fn character_references_keep_link_targets(#[case] src: &str) {
        let mut s = DocumentStore::new();
        let id = s.add_str(src).unwrap();
        let md = document_to_markdown(s.get_document(id).unwrap());
        assert_eq!(link_targets(&md), link_targets(src), "{md}");
        assert_eq!(mq_markdown::to_html(&md), mq_markdown::to_html(src), "{md}");

        let id = s.add_str(&md).unwrap();
        assert_eq!(document_to_markdown(s.get_document(id).unwrap()), md);
    }

    fn link_targets(src: &str) -> Vec<(String, String)> {
        src.parse::<mq_markdown::Markdown>()
            .unwrap()
            .nodes
            .iter()
            .filter_map(|node| match node {
                mq_markdown::Node::Link(l) => Some(("link".into(), l.url.as_str().into())),
                mq_markdown::Node::LinkRef(l) => Some(("ref".into(), l.ident.clone())),
                _ => None,
            })
            .collect()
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
