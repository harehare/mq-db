//! Applies an edit to a paragraph's plain-text `content` back onto its
//! Markdown, so links, emphasis and inline code survive `UPDATE`.

use super::text_edit::byte_offset;
use crate::block::Span;
use crate::index::inline_text;
use mq_markdown::{Markdown, Node};
use std::ops::Range;

struct Segment {
    plain: Range<usize>,
    // Byte range in the paragraph source holding exactly this text, if any.
    source: Option<Range<usize>>,
    depth: usize,
}

/// The paragraph at `span` in `original` with its text changed from `old` to
/// `new`. `None` when the changed text does not fall inside one run of plain
/// text in the source (it crosses a link boundary, or touches an image's alt
/// text), so the edit cannot be placed without guessing.
pub(super) fn splice_paragraph(
    original: &str,
    span: &Span,
    old: &str,
    new: &str,
) -> Option<String> {
    let lines: Vec<&str> = original
        .lines()
        .skip(span.start_line.checked_sub(1)?)
        .take(span.end_line + 1 - span.start_line)
        .collect();
    let source = lines.join("\n");
    let line_starts: Vec<usize> = lines
        .iter()
        .scan(0, |at, l| {
            let start = *at;
            *at += l.len() + 1;
            Some(start)
        })
        .collect();
    let offset = |line: usize, col: usize| -> Option<usize> {
        let i = line.checked_sub(span.start_line)?;
        Some(line_starts.get(i)? + byte_offset(lines[i], col)?)
    };

    let doc = Markdown::from_markdown_str(original).ok()?;
    let mut plain = String::new();
    let mut segments = Vec::new();
    for node in nodes_on_lines(&doc, span.start_line, span.end_line) {
        walk(node, 0, &source, &offset, &mut plain, &mut segments);
    }
    if plain != old {
        return None;
    }

    let (start, old_end, new_end) = changed_range(old, new);
    let segment = segments
        .iter()
        .filter(|s| s.source.is_some() && s.plain.start <= start && old_end <= s.plain.end)
        .min_by_key(|s| s.depth)?;
    let src = segment.source.as_ref()?;
    let from = src.start + (start - segment.plain.start);
    let to = src.start + (old_end - segment.plain.start);
    let spliced = format!(
        "{}{}{}",
        &source[..from],
        &new[start..new_end],
        &source[to..]
    );
    // New text can hold markup characters (`]` in a link label, a backtick in
    // inline code); keep the edit only if it still reads back as `new`. Reparse
    // the whole file so reference definitions elsewhere still resolve.
    let all: Vec<&str> = original.lines().collect();
    let before = span.start_line - 1;
    let after = (span.start_line - 1 + lines.len()).min(all.len());
    let mut edited = all[..before].join("\n");
    if before > 0 {
        edited.push('\n');
    }
    edited.push_str(&spliced);
    for line in &all[after..] {
        edited.push('\n');
        edited.push_str(line);
    }
    let end_line = span.start_line + spliced.lines().count().max(1) - 1;
    let reparsed = Markdown::from_markdown_str(&edited).ok()?;
    let nodes: Vec<Node> = nodes_on_lines(&reparsed, span.start_line, end_line)
        .cloned()
        .collect();
    // A shortcut or collapsed reference (`[docs][]`) is identified by its
    // label, so editing the label can silently point it at another definition.
    let before_refs = link_targets(nodes_on_lines(&doc, span.start_line, span.end_line));
    (inline_text(&nodes) == new && link_targets(nodes.iter()) == before_refs).then_some(spliced)
}

/// Every link's destination or reference identifier, in document order.
fn link_targets<'a>(nodes: impl Iterator<Item = &'a Node>) -> Vec<String> {
    fn go(node: &Node, out: &mut Vec<String>) {
        match node {
            Node::Link(l) => out.push(format!("url:{}", l.url.as_str())),
            Node::LinkRef(l) => out.push(format!("ref:{}", l.ident)),
            _ => {}
        }
        node.children().iter().for_each(|c| go(c, out));
    }
    let mut out = Vec::new();
    nodes.for_each(|n| go(n, &mut out));
    out
}

fn nodes_on_lines(doc: &Markdown, first: usize, last: usize) -> impl Iterator<Item = &Node> {
    doc.nodes.iter().filter(move |n| {
        n.position()
            .is_some_and(|p| (first..=last).contains(&(p.start.line as usize)))
    })
}

fn walk(
    node: &Node,
    depth: usize,
    source: &str,
    offset: &dyn Fn(usize, usize) -> Option<usize>,
    plain: &mut String,
    out: &mut Vec<Segment>,
) {
    let range = || {
        let p = node.position()?;
        Some(
            offset(p.start.line as usize, p.start.column as usize)?
                ..offset(p.end.line as usize, p.end.column as usize)?,
        )
    };
    let start = plain.len();
    match node {
        Node::Link(l) => l
            .values
            .iter()
            .for_each(|c| walk(c, depth + 1, source, offset, plain, out)),
        Node::LinkRef(l) => l
            .values
            .iter()
            .for_each(|c| walk(c, depth + 1, source, offset, plain, out)),
        Node::Emphasis(e) => e
            .values
            .iter()
            .for_each(|c| walk(c, depth + 1, source, offset, plain, out)),
        Node::Strong(e) => e
            .values
            .iter()
            .for_each(|c| walk(c, depth + 1, source, offset, plain, out)),
        Node::Delete(e) => e
            .values
            .iter()
            .for_each(|c| walk(c, depth + 1, source, offset, plain, out)),
        Node::Text(t) => {
            plain.push_str(&t.value);
            // Escapes or stripped indentation make the source differ.
            let source = range().filter(|r| source.get(r.clone()) == Some(t.value.as_str()));
            out.push(Segment {
                plain: start..plain.len(),
                source,
                depth,
            });
        }
        Node::CodeInline(c) => {
            plain.push_str(&c.value);
            let source = range().and_then(|r| {
                let at = source.get(r.clone())?.find(c.value.as_str())?;
                Some(r.start + at..r.start + at + c.value.len())
            });
            out.push(Segment {
                plain: start..plain.len(),
                source,
                depth: depth + 1,
            });
        }
        other => {
            plain.push_str(&inline_text(std::slice::from_ref(other)));
            out.push(Segment {
                plain: start..plain.len(),
                source: None,
                depth,
            });
        }
    }
}

/// `(start, old_end, new_end)`: the bytes of `old` (`start..old_end`) that
/// became `new[start..new_end]`, after trimming the common prefix and suffix.
fn changed_range(old: &str, new: &str) -> (usize, usize, usize) {
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let room = old.len().min(new.len()) - prefix;
    let mut suffix = 0;
    for (a, b) in old.chars().rev().zip(new.chars().rev()) {
        if a != b || suffix + a.len_utf8() > room {
            break;
        }
        suffix += a.len_utf8();
    }
    (prefix, old.len() - suffix, new.len() - suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const SRC: &str = "Rotate every 90 days, see [Error codes](errors.md) for *details*.";

    fn span() -> Span {
        Span {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: SRC.len() + 1,
        }
    }

    #[rstest]
    #[case(
        "Rotate every 30 days, see Error codes for details.",
        Some("Rotate every 30 days, see [Error codes](errors.md) for *details*.")
    )]
    #[case(
        "Rotate every 90 days, see Errors for details.",
        Some("Rotate every 90 days, see [Errors](errors.md) for *details*.")
    )]
    #[case(
        "Rotate every 90 days, see Error codes for details. Thanks.",
        Some("Rotate every 90 days, see [Error codes](errors.md) for *details*. Thanks.")
    )]
    #[case(
        "Rotate every 90 days, see [Error codes](errors.md) for *details*.",
        None
    )]
    #[case("Rotate every 90 days, look at details.", None)]
    fn splices_into_one_text_run_or_refuses(#[case] new: &str, #[case] expected: Option<&str>) {
        let old = "Rotate every 90 days, see Error codes for details.";
        assert_eq!(
            splice_paragraph(SRC, &span(), old, new).as_deref(),
            expected
        );
    }

    #[rstest]
    #[case("docs", "docs [v2]", Some("[docs [v2]](d.md)"))]
    #[case("docs", "docs] v2", None)]
    #[case("docs", "docs [v2", None)]
    fn link_label_edits_must_keep_the_link(
        #[case] old: &str,
        #[case] new: &str,
        #[case] expected: Option<&str>,
    ) {
        let src = "[docs](d.md)";
        let span = Span {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: src.len() + 1,
        };
        assert_eq!(splice_paragraph(src, &span, old, new).as_deref(), expected);
    }

    #[test]
    fn reference_link_definition_outside_the_paragraph_is_kept() {
        let src = "intro\n\nSee [docs][guide] today.\n\n[guide]: guide.md\n";
        let span = Span {
            start_line: 3,
            start_col: 1,
            end_line: 3,
            end_col: 24,
        };
        assert_eq!(
            splice_paragraph(src, &span, "See docs today.", "See docs tomorrow.").as_deref(),
            Some("See [docs][guide] tomorrow.")
        );
    }

    #[rstest]
    #[case("See docs today.", "See guide today.", "See [docs][] today.", None)]
    #[case(
        "See docs today.",
        "See docs tomorrow.",
        "See [docs][] today.",
        Some("See [docs][] tomorrow.")
    )]
    #[case(
        "See docs today.",
        "See guide today.",
        "See [docs][old] today.",
        Some("See [guide][old] today.")
    )]
    fn label_edit_keeps_reference_identifier(
        #[case] old: &str,
        #[case] new: &str,
        #[case] para: &str,
        #[case] expected: Option<&str>,
    ) {
        let src = format!("{para}\n\n[docs]: old.md\n[guide]: new.md\n[old]: o.md\n");
        let span = Span {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: para.len() + 1,
        };
        assert_eq!(
            splice_paragraph(&src, &span, old, new),
            expected.map(String::from)
        );
    }

    #[test]
    fn backtick_in_inline_code_edit_is_refused() {
        let src = "run `ls` now";
        let span = Span {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: src.len() + 1,
        };
        assert_eq!(
            splice_paragraph(src, &span, "run ls now", "run l`s now"),
            None
        );
    }

    #[rstest]
    #[case("abc", "abXc", (2, 2, 3))]
    #[case("aa", "aaa", (2, 2, 3))]
    #[case("same", "same", (4, 4, 4))]
    #[case("héllo", "hallo", (1, 3, 2))]
    fn changed_range_trims_common_ends(
        #[case] old: &str,
        #[case] new: &str,
        #[case] expected: (usize, usize, usize),
    ) {
        assert_eq!(changed_range(old, new), expected);
    }
}
