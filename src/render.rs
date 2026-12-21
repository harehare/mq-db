//! Turning results into text: tables, Markdown, HTML, terminal colours.

use mq_db::block::BlockType;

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

/// Prints `label` and value pairs as aligned rows, the value starting `width` columns in.
pub(crate) fn print_fields<V: std::fmt::Display>(width: usize, fields: &[(&str, V)]) {
    let mut out = String::new();

    for (label, value) in fields {
        out.push_str(&format!("  {label:<width$}{value}\n", width = width - 2));
    }

    print!("{out}");
}

/// Prints what a reindex changed to stderr, one `+`, `~`, `-` or `✗` line per path.
pub(crate) fn print_changes(report: &mq_db::ReindexReport) {
    let mut out = String::new();
    for (mark, paths) in [
        ('+', &report.added),
        ('~', &report.updated),
        ('-', &report.removed),
    ] {
        for path in paths {
            out.push_str(&format!("  {mark} {}\n", path.display()));
        }
    }
    for (path, err) in &report.failed {
        out.push_str(&format!("  ✗ {}: {err}\n", path.display()));
    }

    eprint!("{out}");
}
