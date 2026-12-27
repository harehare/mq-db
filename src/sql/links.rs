//! Resolves a link's URL to the indexed document and heading it points at.

use super::engine::SqlEngine;
use super::rows::block_anchors;
use super::value::Value;
use crate::MqdbError;
use crate::block::{Block, BlockType, PropertyValue};
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;
use std::path::{Component, Path, PathBuf};

/// Lookup state shared by the rows of one `links` scan.
pub(super) struct LinkResolver {
    /// Normalized path to position in `documents()`.
    paths: FxHashMap<PathBuf, usize>,
    /// Fragment to anchor, per target document that a fragment pointed at.
    fragments: FxHashMap<usize, FxHashMap<String, String>>,
}

impl LinkResolver {
    pub(super) fn new(engine: &SqlEngine) -> Self {
        let paths = engine
            .docs()
            .documents
            .iter()
            .enumerate()
            .filter_map(|(i, doc)| Some((normalize(doc.path.as_deref()?), i)))
            .collect();

        Self {
            paths,
            fragments: FxHashMap::default(),
        }
    }

    /// `(target_document_id, target_anchor)` of `url` written in document `source`.
    pub(super) fn resolve(
        &mut self,
        engine: &SqlEngine,
        source: usize,
        url: &str,
    ) -> Result<(Value, Value), MqdbError> {
        let docs = engine.docs();
        let unresolved = (Value::Null, Value::Null);

        if url.is_empty() || url.starts_with('/') || has_scheme(url) {
            return Ok(unresolved);
        }

        let (path, fragment) = url.split_once('#').unwrap_or((url, ""));
        let path = percent_decode(path.split('?').next().unwrap_or(path));
        let target = if path.is_empty() {
            Some(source)
        } else {
            let base = docs.documents[source]
                .path
                .as_deref()
                .and_then(Path::parent);
            base.map(|base| normalize(&base.join(path)))
                .and_then(|p| self.paths.get(&p).copied())
        };
        let Some(target) = target else {
            return Ok(unresolved);
        };
        let id = Value::Int(i64::from(docs.documents[target].id.get()));

        if fragment.is_empty() {
            return Ok((id, Value::Null));
        }

        let fragments = match self.fragments.entry(target) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                e.insert(heading_fragments(engine.doc_view(&docs, target)?.blocks()?))
            }
        };
        let anchor = fragments
            .get(&percent_decode(fragment).to_lowercase())
            .map_or(Value::Null, |a| Value::str(a.as_str()));

        Ok((id, anchor))
    }
}

/// The `[label]: url` definitions of one document, keyed by lowercase label.
pub(super) fn definitions(blocks: &[Block]) -> FxHashMap<String, String> {
    blocks
        .iter()
        .filter(|b| b.block_type == BlockType::Definition)
        .filter_map(|b| match b.properties.get("url") {
            Some(PropertyValue::String(url)) => Some((b.content.to_lowercase(), url.clone())),
            _ => None,
        })
        .collect()
}

/// Maps both the GitHub-style slug and the stored `slug` of each heading to its anchor.
fn heading_fragments(blocks: &[Block]) -> FxHashMap<String, String> {
    let anchors = block_anchors(blocks);
    let mut seen: FxHashMap<String, usize> = FxHashMap::default();
    let mut out = FxHashMap::default();
    let headings = || {
        blocks
            .iter()
            .zip(&anchors)
            .filter(|(b, _)| b.heading_depth().is_some())
    };

    for (block, anchor) in headings() {
        let slug = github_slug(&block.content);
        let repeat = seen.entry(slug.clone()).or_insert(0);
        let slug = match *repeat {
            0 => slug,
            n => format!("{slug}-{n}"),
        };
        *repeat += 1;
        out.entry(slug).or_insert_with(|| anchor.clone());
    }

    for (block, anchor) in headings() {
        if let Some(PropertyValue::String(slug)) = block.properties.get("slug") {
            out.entry(slug.clone()).or_insert_with(|| anchor.clone());
        }
    }

    out
}

pub(super) fn github_slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c => c.is_alphanumeric().then_some(c),
        })
        .collect()
}

/// Whether `url` starts with `scheme:`; a single letter is a Windows drive.
fn has_scheme(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

/// Resolves `.` and `..` without touching the file system, keeping leading `..`.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();

    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other),
        }
    }

    out
}

pub(super) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());

        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_keeps_a_leading_parent_dir() {
        assert_eq!(
            normalize(Path::new("../docs/./a/../b.md")),
            PathBuf::from("../docs/b.md")
        );
        assert_eq!(
            normalize(Path::new("../../a.md")),
            PathBuf::from("../../a.md")
        );
    }
}
