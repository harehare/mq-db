use mq_markdown::{Link, Markdown, Node, Point, Position, Text, Title, Url};
use rustc_hash::FxHashMap;
use saphyr::{LoadableYamlNode, ScalarOwned, YamlOwned};
use saphyr_parser::{Event, Parser};

use crate::block::{Block, BlockId, BlockType, DocumentId, Properties, PropertyValue, Span};

fn node_to_span(node: &Node) -> Option<Span> {
    node.position().map(|p| Span {
        start_line: p.start.line as usize,
        start_col: p.start.column as usize,
        end_line: p.end.line as usize,
        end_col: p.end.column as usize,
    })
}

// Readable text of inline nodes: link text rather than the URL, image alt
// text, and emphasis without its markers.
fn push_inline_text(node: &Node, out: &mut String) {
    match node {
        Node::Text(t) => out.push_str(&t.value),
        Node::Link(l) => l.values.iter().for_each(|c| push_inline_text(c, out)),
        Node::LinkRef(l) => l.values.iter().for_each(|c| push_inline_text(c, out)),
        Node::Emphasis(e) => e.values.iter().for_each(|c| push_inline_text(c, out)),
        Node::Strong(e) => e.values.iter().for_each(|c| push_inline_text(c, out)),
        Node::Delete(e) => e.values.iter().for_each(|c| push_inline_text(c, out)),
        Node::Image(i) => out.push_str(&i.alt),
        Node::ImageRef(i) => out.push_str(&i.alt),
        Node::CodeInline(c) => out.push_str(&c.value),
        Node::MathInline(m) => out.push_str(&m.value),
        Node::FootnoteRef(_) => {}
        Node::Break(_) => out.push('\n'),
        other => out.push_str(&other.value()),
    }
}

pub(crate) fn inline_text(nodes: &[Node]) -> String {
    let mut out = String::new();

    for node in nodes {
        push_inline_text(node, &mut out);
    }

    out
}

// Inline variants mq-markdown flattens into the top-level node list.
fn is_paragraph_inline(node: &Node) -> bool {
    matches!(
        node,
        Node::Text(_)
            | Node::Emphasis(_)
            | Node::Strong(_)
            | Node::Delete(_)
            | Node::Link(_)
            | Node::LinkRef(_)
            | Node::Image(_)
            | Node::ImageRef(_)
            | Node::CodeInline(_)
            | Node::MathInline(_)
            | Node::FootnoteRef(_)
            | Node::Break(_)
            | Node::MdxJsxTextElement(_)
            | Node::MdxTextExpression(_)
    )
}

// Inline HTML joins only on the same line; HTML starting a unit is a block of its own.
fn continues_paragraph(first: &Node, prev: &Node, cur: &Node) -> bool {
    let html = |n: &Node| matches!(n, Node::Html(_));
    let inline = |n: &Node| is_paragraph_inline(n) || html(n);
    let (Some(p), Some(c)) = (prev.position(), cur.position()) else {
        return false;
    };
    let gap = if html(prev) || html(cur) { 0 } else { 1 };

    !html(first) && inline(prev) && inline(cur) && c.start.line <= p.end.line + gap
}

// Whether `s`, which follows an `&`, completes a character reference.
fn completes_char_ref(s: &str) -> bool {
    let name = s.strip_prefix('#').unwrap_or(s);

    name.find(|c: char| !c.is_ascii_alphanumeric())
        .is_some_and(|end| end > 0 && name[end..].starts_with(';'))
}

// `None` where `s` can be written as it is.
fn encode_char_refs(s: &str) -> Option<String> {
    if !s.contains(['\n', '\r', '&']) {
        return None;
    }

    let mut out = String::with_capacity(s.len() + 8);

    for (i, c) in s.char_indices() {
        match c {
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '&' if completes_char_ref(&s[i + 1..]) => out.push_str("&amp;"),
            _ => out.push(c),
        }
    }

    (out != s).then_some(out)
}

// Asks the renderer, which picks the syntax by comparing the URL with the label.
fn is_autolink(link: &Link) -> bool {
    Node::Link(Box::new(link.clone()))
        .to_string()
        .starts_with('<')
}

// `[a][b](url)` reads `[b]` as the label of `[a]`, so a shortcut reference is written `[a][]`.
fn separate_shortcut_refs(nodes: &mut Vec<Node>) {
    for i in (1..nodes.len()).rev() {
        if matches!(nodes[i - 1], Node::LinkRef(_) | Node::ImageRef(_))
            && matches!(nodes[i], Node::Link(_))
            && nodes[i].to_string().starts_with('[')
            && !nodes[i - 1].to_string().contains("][")
        {
            // The renderer breaks the line before a node that does not start after the previous one.
            let position = nodes[i - 1].position().map(|p| Position {
                start: Point {
                    column: p.end.column.saturating_sub(1),
                    ..p.end.clone()
                },
                end: p.end,
            });
            let brackets = Text {
                value: "[]".to_string(),
                escaped: true,
                position,
            };
            nodes.insert(i, Node::Text(brackets));
        }
    }
}

// mq-markdown writes URLs and titles decoded: a blank line would end the link or
// definition, and a literal `&#10;` would read back as a line ending.
fn encode_link_char_refs(node: &mut Node) {
    let encode_url = |url: &mut Url| {
        if let Some(encoded) = encode_char_refs(url.as_str()) {
            *url = Url::new(encoded);
        }
    };
    let encode_title = |title: &mut Option<Title>| {
        if let Some(encoded) = title.as_ref().and_then(|t| encode_char_refs(&t.to_value())) {
            *title = Some(Title::new(encoded));
        }
    };

    let children = match node {
        Node::Definition(d) => {
            encode_url(&mut d.url);
            encode_title(&mut d.title);
            return;
        }
        Node::Image(i) => {
            if let Some(encoded) = encode_char_refs(&i.url) {
                i.url = encoded;
            }

            if let Some(encoded) = i.title.as_deref().and_then(encode_char_refs) {
                i.title = Some(encoded);
            }
            return;
        }
        Node::Link(l) => {
            // An autolink is read as it is, so encoding it would change its destination.
            if !is_autolink(l) {
                encode_url(&mut l.url);
                encode_title(&mut l.title);

                // The encoded URL may match the label; a second child keeps the link explicit.
                if is_autolink(l) {
                    l.values.push(String::new().into());
                }
            }
            &mut l.values
        }
        Node::LinkRef(l) => &mut l.values,
        Node::Emphasis(e) => &mut e.values,
        Node::Strong(e) => &mut e.values,
        Node::Delete(e) => &mut e.values,
        Node::Heading(h) => &mut h.values,
        Node::List(l) => &mut l.values,
        Node::Blockquote(b) => &mut b.values,
        Node::Footnote(f) => &mut f.values,
        Node::TableRow(r) => &mut r.values,
        Node::TableCell(c) => &mut c.values,
        Node::Fragment(f) => &mut f.values,
        _ => return,
    };

    children.iter_mut().for_each(encode_link_char_refs);
    separate_shortcut_refs(children);
}

// The block's inline Markdown, without its heading, list or quote marker.
// A definition is kept whole.
fn inline_markdown(nodes: &[Node]) -> Option<String> {
    let inner = match nodes {
        [Node::Heading(h)] => &h.values,
        [Node::List(l)] => &l.values,
        [Node::TableCell(c)] => &c.values,
        [Node::Blockquote(b)] => &b.values,
        [Node::Footnote(f)] => &f.values,
        [Node::Definition(_)] => nodes,
        [first, ..] if is_paragraph_inline(first) => nodes,
        _ => return None,
    };
    let mut inner = inner.to_vec();
    inner.iter_mut().for_each(encode_link_char_refs);
    separate_shortcut_refs(&mut inner);
    let text = Markdown::new(inner).to_string();

    Some(text.trim_end_matches('\n').to_string())
}

// Consecutive inline nodes with no blank line form one paragraph.
fn block_units(nodes: &[Node]) -> Vec<std::ops::Range<usize>> {
    let mut units: Vec<std::ops::Range<usize>> = Vec::with_capacity(nodes.len());

    for (i, node) in nodes.iter().enumerate() {
        if let Some(last) = units.last_mut()
            && last.end == i
            && continues_paragraph(&nodes[last.start], &nodes[i - 1], node)
        {
            last.end = i + 1;
            continue;
        }
        units.push(i..i + 1);
    }

    units
}

fn heading_depth(node: &Node) -> Option<u8> {
    if let Node::Heading(h) = node {
        Some(h.depth.get())
    } else {
        None
    }
}

/// How deep front matter may nest. Loading it recurses, so without a bound a few
/// kilobytes of `- - - …` overflow the stack. The parser itself stops `[[[…` at 255.
const MAX_YAML_DEPTH: usize = 256;

/// Whether `source` nests more than [`MAX_YAML_DEPTH`] collections, counting what
/// its aliases expand to.
fn nests_too_deeply(source: &str) -> bool {
    // Each level takes a character at least.
    if source.len() <= MAX_YAML_DEPTH {
        return false;
    }

    /// An open collection: its anchor and the deepest nesting inside it so far.
    struct Open {
        anchor: usize,
        inner: usize,
    }

    let mut open: Vec<Open> = Vec::new();
    let mut anchored: FxHashMap<usize, usize> = FxHashMap::default();

    // Events come from a loop, not from recursion as in `load_from_str`.
    for event in Parser::new_from_str(source) {
        let Ok((event, _)) = event else {
            return false; // loading reports the error
        };
        let inner = match event {
            Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                open.push(Open { anchor, inner: 0 });
                0
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let Some(closed) = open.pop() else {
                    return false;
                };
                let depth = closed.inner + 1;
                // Id 0 stands for no anchor.
                if closed.anchor != 0 {
                    anchored.insert(closed.anchor, depth);
                }

                depth
            }
            Event::Alias(id) => anchored.get(&id).copied().unwrap_or(0),
            _ => 0,
        };

        if open.len() + inner > MAX_YAML_DEPTH {
            return true;
        }

        if let Some(parent) = open.last_mut() {
            parent.inner = parent.inner.max(inner);
        }
    }

    false
}

fn yaml_value_to_property(v: YamlOwned) -> PropertyValue {
    match v {
        YamlOwned::Value(ScalarOwned::Null) => PropertyValue::Null,
        YamlOwned::Value(ScalarOwned::Boolean(b)) => PropertyValue::Bool(b),
        YamlOwned::Value(ScalarOwned::Integer(i)) => PropertyValue::Int(i),
        YamlOwned::Value(ScalarOwned::FloatingPoint(f)) => PropertyValue::Float(f.into_inner()),
        YamlOwned::Value(ScalarOwned::String(s)) | YamlOwned::Representation(s, _, _) => {
            PropertyValue::String(s)
        }
        YamlOwned::Sequence(seq) => {
            PropertyValue::Array(seq.into_iter().map(yaml_value_to_property).collect())
        }
        YamlOwned::Tagged(_, inner) => yaml_value_to_property(*inner),
        YamlOwned::Mapping(_) | YamlOwned::Alias(_) | YamlOwned::BadValue => {
            PropertyValue::String(format!("{v:?}"))
        }
    }
}

/// Appends every link and image under `node` as `[kind, target, text, title]`.
///
/// `target` is the URL, or the reference identifier for `ref`/`image_ref`.
fn collect_links(node: &Node, out: &mut Vec<PropertyValue>) {
    let entry = |kind: &str, target: &str, text: String, title: Option<String>| {
        PropertyValue::Array(vec![
            PropertyValue::String(kind.to_string()),
            PropertyValue::String(target.to_string()),
            PropertyValue::String(text),
            PropertyValue::String(title.unwrap_or_default()),
        ])
    };
    let text = |values: &[Node]| values.iter().map(|c| c.value()).collect::<String>();

    match node {
        Node::Link(l) => out.push(entry(
            "link",
            l.url.as_str(),
            text(&l.values),
            l.title.as_ref().map(|t| t.to_value()),
        )),
        Node::LinkRef(l) => out.push(entry("ref", &l.ident, text(&l.values), None)),
        Node::Image(i) => out.push(entry("image", &i.url, i.alt.clone(), i.title.clone())),
        Node::ImageRef(i) => out.push(entry("image_ref", &i.ident, i.alt.clone(), None)),
        _ => {}
    }

    for child in node.children() {
        collect_links(&child, out);
    }
}

// Returns `None` for skipped nodes (Fragment, Empty).

fn node_to_parts(node: &Node) -> Option<(BlockType, String, Properties)> {
    let mut props = Properties::new();

    match node {
        Node::Heading(h) => {
            props.set("depth", PropertyValue::Int(i64::from(h.depth)));
            let content = inline_text(&h.values);
            let slug = content
                .to_lowercase()
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == ' ' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join("-");
            props.set("slug", PropertyValue::String(slug));
            Some((BlockType::Heading, content, props))
        }

        Node::Code(c) => {
            // A bare ``` fence parses as an empty language; store it as absent.
            if let Some(lang) = c.lang.as_ref().filter(|l| !l.is_empty()) {
                props.set("lang", PropertyValue::String(lang.clone()));
            }

            if let Some(meta) = &c.meta {
                props.set("meta", PropertyValue::String(meta.clone()));
            }

            props.set("fence", PropertyValue::Bool(c.fence));
            Some((BlockType::Code, c.value.clone(), props))
        }

        Node::List(l) => {
            props.set("ordered", PropertyValue::Bool(l.ordered));
            props.set("level", PropertyValue::Int(l.level as i64));

            if let Some(checked) = l.checked {
                props.set("checked", PropertyValue::Bool(checked));
            }

            let content = inline_text(&l.values);
            Some((BlockType::List, content, props))
        }

        Node::TableRow(r) => {
            let content = inline_text(&r.values);
            Some((BlockType::TableRow, content, props))
        }

        Node::TableCell(c) => {
            props.set("row", PropertyValue::Int(c.row as i64));
            props.set("column", PropertyValue::Int(c.column as i64));
            let content = inline_text(&c.values);
            Some((BlockType::TableCell, content, props))
        }

        Node::TableAlign(_) => Some((BlockType::TableAlign, String::new(), props)),

        Node::Blockquote(b) => {
            let content = inline_text(&b.values);
            Some((BlockType::Blockquote, content, props))
        }

        Node::Html(h) => Some((BlockType::Html, h.value.clone(), props)),

        Node::Yaml(y) => {
            if !nests_too_deeply(&y.value)
                && let Some(YamlOwned::Mapping(map)) = YamlOwned::load_from_str(&y.value)
                    .ok()
                    .and_then(|docs| docs.into_iter().next())
            {
                for (k, v) in map {
                    if let YamlOwned::Value(ScalarOwned::String(key)) = k {
                        props.set(key, yaml_value_to_property(v));
                    }
                }
            }
            Some((BlockType::Yaml, y.value.clone(), props))
        }

        Node::Toml(t) => Some((BlockType::Toml, t.value.clone(), props)),

        Node::Math(m) => Some((BlockType::Math, m.value.clone(), props)),

        Node::Definition(d) => {
            props.set("url", PropertyValue::String(d.url.as_str().to_string()));

            if let Some(label) = &d.label {
                props.set("label", PropertyValue::String(label.clone()));
            }

            Some((BlockType::Definition, d.ident.clone(), props))
        }

        Node::Footnote(f) => {
            let content = inline_text(&f.values);
            props.set("ident", PropertyValue::String(f.ident.clone()));
            Some((BlockType::Footnote, content, props))
        }

        Node::HorizontalRule(_) => Some((BlockType::HorizontalRule, String::new(), props)),

        // mq-markdown flattens paragraph children to the top level.
        Node::Text(_)
        | Node::Emphasis(_)
        | Node::Strong(_)
        | Node::Delete(_)
        | Node::Link(_)
        | Node::LinkRef(_)
        | Node::Image(_)
        | Node::ImageRef(_)
        | Node::CodeInline(_)
        | Node::MathInline(_)
        | Node::FootnoteRef(_)
        | Node::Break(_)
        | Node::MdxFlowExpression(_)
        | Node::MdxJsxFlowElement(_)
        | Node::MdxJsxTextElement(_)
        | Node::MdxTextExpression(_)
        | Node::MdxJsEsm(_) => Some((
            BlockType::Paragraph,
            inline_text(std::slice::from_ref(node)),
            props,
        )),

        Node::Fragment(_) | Node::Empty => None,

        // Unmapped node types from newer mq-markdown are skipped.
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Converts mq-markdown nodes into [`Block`]s with pre/post interval indexing
/// over the heading hierarchy:
/// `ancestor.pre < descendant.pre && descendant.post < ancestor.post`.
pub fn build_blocks(doc_id: DocumentId, nodes: &[Node]) -> Vec<Block> {
    let units = block_units(nodes);
    let n = units.len();

    if n == 0 {
        return Vec::new();
    }

    // Phase 1: section tree. Slot 0 is the virtual root; nodes start at 1.

    let mut children: Vec<Vec<usize>> = Vec::with_capacity(n + 1);
    children.push(Vec::new()); // slot 0 = root

    let mut node_slot: Vec<usize> = Vec::with_capacity(n);

    // (slot, heading depth)
    let mut stack: Vec<(usize, u8)> = vec![(0, 0)];

    for unit in &units {
        let slot = children.len();
        children.push(Vec::new());
        node_slot.push(slot);

        if let Some(depth) = heading_depth(&nodes[unit.start]) {
            // Close sections that are at the same or deeper nesting level
            while let Some(&(_, d)) = stack.last() {
                if d >= depth {
                    stack.pop();
                } else {
                    break;
                }
            }

            let parent = stack.last().map_or(0, |&(s, _)| s);
            children[parent].push(slot);
            stack.push((slot, depth));
        } else {
            let parent = stack.last().map_or(0, |&(s, _)| s);
            children[parent].push(slot);
        }
    }

    // Phase 2: iterative DFS assigning pre/post

    let num_slots = children.len();
    let mut pre = vec![0u32; num_slots];
    let mut post = vec![0u32; num_slots];
    let mut counter = 0u32;

    // (slot, next child)
    let mut dfs: Vec<(usize, usize)> = Vec::with_capacity(num_slots);
    pre[0] = counter;
    counter += 1;
    dfs.push((0, 0));

    while let Some(frame) = dfs.last_mut() {
        let slot = frame.0;
        let child_idx = frame.1;

        if child_idx < children[slot].len() {
            let child = children[slot][child_idx];
            frame.1 += 1; // advance before pushing
            pre[child] = counter;
            counter += 1;
            dfs.push((child, 0));
        } else {
            post[slot] = counter;
            counter += 1;
            dfs.pop();
        }
    }

    // Phase 3: build blocks

    let mut blocks: Vec<Block> = Vec::with_capacity(n);
    let mut next_id = BlockId::new(0);

    for (idx, unit) in units.iter().enumerate() {
        let slot = node_slot[idx];
        let unit_nodes = &nodes[unit.clone()];
        let parts = if unit_nodes.len() == 1 {
            node_to_parts(&unit_nodes[0])
        } else {
            Some((
                BlockType::Paragraph,
                inline_text(unit_nodes),
                Properties::new(),
            ))
        };
        if let Some((block_type, content, mut properties)) = parts {
            let mut links = Vec::new();

            for node in unit_nodes {
                collect_links(node, &mut links);
            }

            // Kept only where `content` alone would lose something.
            if let Some(markdown) = inline_markdown(unit_nodes)
                && markdown != content
            {
                properties.set("markdown", PropertyValue::String(markdown));
            }

            if !links.is_empty() {
                properties.set("links", PropertyValue::Array(links));
            }

            let span = match (unit_nodes.first(), unit_nodes.last()) {
                (Some(first), Some(last)) => {
                    node_to_span(first)
                        .zip(node_to_span(last))
                        .map(|(a, b)| Span {
                            end_line: b.end_line,
                            end_col: b.end_col,
                            ..a
                        })
                }
                _ => None,
            };
            blocks.push(Block {
                id: next_id,
                document_id: doc_id,
                block_type,
                content: content.into(),
                span,
                pre: pre[slot],
                post: post[slot],
                properties,
            });
            next_id = next_id.next();
        }
    }

    blocks
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use mq_markdown::Markdown;

    /// The `x` property of front matter whose `x` is `depth` nested lists.
    fn nested_front_matter(depth: usize) -> Option<PropertyValue> {
        let text = format!("---\nx:\n  {}1\n---\n", "- ".repeat(depth));
        let md = Markdown::from_markdown_str(&text).unwrap();
        let blocks = build_blocks(DocumentId::new(0), &md.nodes);
        assert_eq!(blocks[0].block_type, BlockType::Yaml);
        blocks[0].properties.get("x").cloned()
    }

    #[test]
    fn front_matter_nested_without_end_is_kept_as_text_only() {
        // One level is the mapping that holds `x`.
        assert!(nested_front_matter(MAX_YAML_DEPTH - 1).is_some());
        assert!(nested_front_matter(MAX_YAML_DEPTH).is_none());
        assert!(nested_front_matter(1_000).is_none());
        assert!(nested_front_matter(100_000).is_none());
    }

    #[test]
    fn the_deepest_front_matter_fits_the_stack_of_a_server_thread() {
        let maps: String = (0..MAX_YAML_DEPTH)
            .map(|i| format!("{}k:\n", " ".repeat(i)))
            .collect();
        let text = format!("---\n{maps}{}v\n---\n", " ".repeat(MAX_YAML_DEPTH));
        let properties = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                let md = Markdown::from_markdown_str(&text).unwrap();
                build_blocks(DocumentId::new(0), &md.nodes)[0]
                    .properties
                    .clone()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(properties.get("k").is_some());
    }

    #[test]
    fn aliases_count_towards_the_nesting_of_front_matter() {
        let level = |i: usize| match i {
            0 => format!("a0: &a0 {}{}\n", "[".repeat(50), "]".repeat(50)),
            _ => format!(
                "a{i}: &a{i} {}*a{} {}\n",
                "[".repeat(50),
                i - 1,
                "]".repeat(50)
            ),
        };
        let front_matter = |n: usize| (0..n).map(level).collect::<String>();
        assert!(!nests_too_deeply(&front_matter(2)));
        assert!(nests_too_deeply(&front_matter(6)));
    }
    use rstest::rstest;

    fn parse_blocks(md: &str) -> Vec<Block> {
        let doc = md.parse::<Markdown>().unwrap();
        build_blocks(DocumentId::new(0), &doc.nodes)
    }

    #[test]
    fn test_heading_depth_property() {
        let blocks = parse_blocks("## Section\n\nParagraph\n");
        let h = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Heading)
            .unwrap();
        assert_eq!(h.heading_depth(), Some(2));
        assert_eq!(&*h.content, "Section");
    }

    #[test]
    fn test_code_lang_property() {
        let blocks = parse_blocks("```rust\nfn main() {}\n```\n");
        let c = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Code)
            .unwrap();
        assert_eq!(c.code_lang(), Some("rust"));
    }

    #[test]
    fn test_interval_index_ancestor_check() {
        let md = "# H1\n\npara1\n\n## H2\n\npara2\n\n# H1b\n\npara3\n";
        let blocks = parse_blocks(md);

        let h1 = blocks
            .iter()
            .find(|b| {
                b.block_type == BlockType::Heading
                    && b.heading_depth() == Some(1)
                    && &*b.content == "H1"
            })
            .unwrap();
        let h2 = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Heading && b.heading_depth() == Some(2))
            .unwrap();
        let para2 = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Paragraph && &*b.content == "para2")
            .unwrap();
        let para3 = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Paragraph && &*b.content == "para3")
            .unwrap();

        // para2 is under both H1 and H2
        assert!(para2.is_under(h1), "para2 should be under H1");
        assert!(para2.is_under(h2), "para2 should be under H2");

        // para3 is NOT under H1 (it belongs to H1b)
        assert!(!para3.is_under(h1), "para3 should not be under first H1");

        // H2 is under H1
        assert!(h2.is_under(h1), "H2 should be under H1");
    }

    #[test]
    fn test_sibling_via_post_plus_one() {
        let md = "## A\n\n## B\n\n## C\n";
        let blocks = parse_blocks(md);

        let a = blocks.iter().find(|b| &*b.content == "A").unwrap();
        let b_block = blocks.iter().find(|b| &*b.content == "B").unwrap();

        // For headings with no children (leaf sections), B.pre == A.post + 1
        assert_eq!(
            b_block.pre,
            a.post + 1,
            "B.pre should be A.post + 1 (next sibling)"
        );
    }

    #[test]
    fn test_first_child_via_pre_plus_one() {
        let md = "## Section\n\nContent paragraph\n";
        let blocks = parse_blocks(md);

        let heading = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Heading)
            .unwrap();
        let para = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Paragraph)
            .unwrap();

        // The paragraph is the first child of the heading section
        assert_eq!(
            para.pre,
            heading.pre + 1,
            "first child pre == heading.pre + 1"
        );
    }

    #[test]
    fn test_yaml_frontmatter_properties() {
        let md = "---\ntitle: My Doc\ntags:\n  - rust\n  - db\n---\n\n# Hello\n";
        let blocks = parse_blocks(md);

        let yaml = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Yaml)
            .unwrap();
        assert_eq!(
            yaml.properties.get("title").and_then(|v| v.as_str()),
            Some("My Doc")
        );
        let tags = yaml
            .properties
            .get("tags")
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].as_str(), Some("rust"));
    }

    #[rstest]
    #[case(1, "# Heading\n\nparagraph\n", "Heading")]
    #[case(2, "## Heading\n\nparagraph\n", "Heading")]
    #[case(3, "### Heading\n\nparagraph\n", "Heading")]
    #[case(4, "#### Heading\n\nparagraph\n", "Heading")]
    #[case(5, "##### Heading\n\nparagraph\n", "Heading")]
    #[case(6, "###### Heading\n\nparagraph\n", "Heading")]
    fn test_heading_depth_param(#[case] depth: u8, #[case] md: &str, #[case] content: &str) {
        let blocks = parse_blocks(md);
        let h = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Heading)
            .unwrap();
        assert_eq!(h.heading_depth(), Some(depth));
        assert_eq!(&*h.content, content);
    }

    #[rstest]
    #[case("rust")]
    #[case("python")]
    #[case("go")]
    #[case("javascript")]
    #[case("typescript")]
    #[case("bash")]
    fn test_code_language_param(#[case] lang: &str) {
        let md = format!("```{lang}\ncode body\n```\n");
        let blocks = parse_blocks(&md);
        let code = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Code)
            .unwrap();
        assert_eq!(code.code_lang(), Some(lang));
    }

    #[rstest]
    #[case("title", "My Title")]
    #[case("author", "Alice")]
    #[case("version", "1.0.0")]
    #[case("description", "A test document")]
    fn test_frontmatter_string_key_param(#[case] key: &str, #[case] value: &str) {
        let md = format!("---\n{key}: {value}\n---\n\n# Doc\n");
        let blocks = parse_blocks(&md);
        let yaml = blocks
            .iter()
            .find(|b| b.block_type == BlockType::Yaml)
            .unwrap();
        assert_eq!(
            yaml.properties.get(key).and_then(|v| v.as_str()),
            Some(value),
        );
    }
}
