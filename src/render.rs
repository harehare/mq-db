//! Turning results into text: tables, Markdown, HTML, terminal colours.

use mq_db::{block::BlockType, sql::html_escape};

pub(crate) fn bar(count: usize, max: usize, width: usize) -> String {
    if max == 0 {
        return " ".repeat(width);
    }
    let filled = (count * width / max).min(width);
    let empty = width - filled;
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// Wraps each `(start, end)` char range in bold-yellow ANSI codes.
/// `ranges` must be sorted and non-overlapping.
pub(crate) fn highlight_ansi(text: &str, ranges: &[(usize, usize)]) -> String {
    if ranges.is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + ranges.len() * 9);
    let mut i = 0;
    for &(s, e) in ranges {
        let s = s.min(chars.len());
        let e = e.min(chars.len());
        if s > i {
            out.extend(&chars[i..s]);
        }
        if e > s {
            out.push_str("\x1b[1;33m");
            out.extend(&chars[s..e]);
            out.push_str("\x1b[0m");
        }
        i = i.max(e);
    }
    if i < chars.len() {
        out.extend(&chars[i..]);
    }
    out
}

/// Like [`block_type_icon`] but keyed by string, since `find` results come
/// back as SQL row strings rather than typed blocks.
pub(crate) fn block_type_icon_str(block_type: &str) -> &'static str {
    match block_type {
        "heading" => "#",
        "paragraph" => "¶",
        "code" => "{}",
        "list" => "•",
        "table_cell" | "table_row" | "table_align" => "▦",
        "blockquote" => "❝",
        "horizontal_rule" => "─",
        "html" => "<>",
        "yaml" | "toml" => "≡",
        "math" => "∑",
        "definition" => "§",
        "footnote" => "†",
        _ => "?",
    }
}

pub(crate) fn block_type_icon(bt: &BlockType) -> &'static str {
    match bt {
        BlockType::Heading => "#",
        BlockType::Paragraph => "¶",
        BlockType::Code => "{}",
        BlockType::List => "•",
        BlockType::TableCell | BlockType::TableRow | BlockType::TableAlign => "▦",
        BlockType::Blockquote => "❝",
        BlockType::HorizontalRule => "─",
        BlockType::Html => "<>",
        BlockType::Yaml | BlockType::Toml => "≡",
        BlockType::Math => "∑",
        BlockType::Definition => "§",
        BlockType::Footnote => "†",
    }
}

pub(crate) fn digits(n: u32) -> usize {
    if n == 0 { 1 } else { n.ilog10() as usize + 1 }
}

/// Join mq results back into reconstructed Markdown, separated by blank lines.
/// Adjacent list items are kept together without a blank line between them.
pub(crate) fn mq_to_markdown(results: &[String]) -> String {
    let mut out = String::new();
    for (i, block) in results.iter().enumerate() {
        if i > 0 {
            let prev = &results[i - 1];
            let prev_is_list = prev.trim_start().starts_with("- ")
                || prev.trim_start().starts_with("* ")
                || prev
                    .trim_start()
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
            let curr_is_list = block.trim_start().starts_with("- ")
                || block.trim_start().starts_with("* ")
                || block
                    .trim_start()
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
            if prev_is_list && curr_is_list {
                out.push('\n');
            } else {
                out.push_str("\n\n");
            }
        }
        out.push_str(block);
    }
    out
}

/// Convert mq results (markdown block strings) to HTML.
pub(crate) fn mq_to_html(results: &[String]) -> String {
    let mut out = String::new();
    for block in results {
        out.push_str(&md_block_to_html(block));
        out.push('\n');
    }
    out
}

pub(crate) fn md_block_to_html(s: &str) -> String {
    let trimmed = s.trim();

    // Headings: # … ######
    for depth in (1u8..=6).rev() {
        let prefix = "#".repeat(depth as usize);
        if let Some(rest) = trimmed.strip_prefix(&prefix)
            && (rest.starts_with(' ') || rest.is_empty())
        {
            let text = html_escape(rest.trim());
            return format!("<h{depth}>{text}</h{depth}>");
        }
    }

    // Fenced code block
    if trimmed.starts_with("```") {
        let first_line = trimmed.lines().next().unwrap_or("");
        let lang = first_line.trim_start_matches('`').trim();
        let code: String = trimmed
            .lines()
            .skip(1)
            .take_while(|l| !l.trim_start().starts_with("```"))
            .collect::<Vec<_>>()
            .join("\n");
        let escaped = html_escape(&code);
        return if lang.is_empty() {
            format!("<pre><code>{escaped}</code></pre>")
        } else {
            format!("<pre><code class=\"language-{lang}\">{escaped}</code></pre>")
        };
    }

    // Blockquote
    if trimmed.starts_with("> ") {
        let inner = trimmed
            .lines()
            .map(|l| l.strip_prefix("> ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        return format!("<blockquote><p>{}</p></blockquote>", html_escape(&inner));
    }

    // Horizontal rule
    if matches!(trimmed, "---" | "***" | "___") {
        return "<hr>".to_string();
    }

    // Unordered list
    if trimmed.lines().all(|l| {
        let l = l.trim();
        l.is_empty() || l.starts_with("- ") || l.starts_with("* ")
    }) && trimmed
        .lines()
        .any(|l| l.trim().starts_with("- ") || l.trim().starts_with("* "))
    {
        let items: String = trimmed
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let text = l.trim().trim_start_matches("- ").trim_start_matches("* ");
                format!("<li>{}</li>", html_escape(text))
            })
            .collect::<Vec<_>>()
            .join("\n");
        return format!("<ul>\n{items}\n</ul>");
    }

    // Ordered list
    if trimmed.lines().all(|l| {
        let l = l.trim();
        l.is_empty() || l.chars().next().is_some_and(|c| c.is_ascii_digit())
    }) && trimmed
        .lines()
        .any(|l| l.trim().chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        let items: String = trimmed
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let text = l.trim().split_once(". ").map(|x| x.1).unwrap_or(l.trim());
                format!("<li>{}</li>", html_escape(text))
            })
            .collect::<Vec<_>>()
            .join("\n");
        return format!("<ol>\n{items}\n</ol>");
    }

    // Paragraph (default)
    format!("<p>{}</p>", html_escape(trimmed))
}
