//! Secondary indexes for fast block lookups in the SQL engine.
//!
//! Four index types, matching the characteristics of each column:
//!
//! | Index | Column(s) | Type | Why |
//! |---|---|---|---|
//! | [`BitmapIndex`] | `block_type` | Inverted list per type | 15 variants → very low cardinality |
//! | [`BTreeIndex`] | `pre`, `post` | Sorted Vec + binary search | Monotonically increasing integers, range queries |
//! | [`HashIndex`] | `content`, `lang`, `depth` | HashMap | Point/equality lookups |
//! | [`TermIndex`] | `content` (tokenized) | Inverted postings list | Full-text `match()`/`score()`/`bm25()` |
//!
//! ## Complexity
//!
//! Block counts per document are small, so plain structures are enough:
//!
//! - Bitmap lookup: `O(1)` key + `O(k)` iteration (k = matching blocks)
//! - B-Tree range: `O(log n)` to find start + `O(k)` iteration
//! - Hash lookup: `O(1)` average
//!
//! All three beat the `O(n)` full scan when `k << n`.
//!
//! ## Zone maps
//!
//! [`crate::document::ZoneMaps`] provides document-level skipping (skip entire
//! files that cannot match). These indexes operate *within* a document once
//! Zone Maps have decided it is worth scanning.
//!
//! `SqlEngine` applies this automatically (see `zone_map_skip` in
//! `src/sql/plan.rs`) for `lang =` / `depth =` / heading `content =` conjuncts,
//! but only for a single, non-`JOIN`ed `FROM blocks`.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;

use crate::{
    block::{Block, BlockType},
    error::MqdbError,
};

// BitmapIndex: block_type → sorted Vec of block positions

/// Bitmap-style inverted index on `block_type`.
///
/// Each entry maps a [`BlockType`] to a sorted list of block indices
/// (positions in `Document::blocks`). Equivalent to a RoaringBitmap but
/// using plain `Vec<u32>` since block counts per document are small.
///
/// Best for: `WHERE block_type = 'heading'`  
/// Complexity: build O(n), lookup O(1) key + O(k) iterate
#[derive(Debug, Default, Clone)]
pub struct BitmapIndex {
    map: FxHashMap<BlockType, Vec<u32>>,
}

impl BitmapIndex {
    pub fn build(blocks: &[Block]) -> Self {
        let mut map: FxHashMap<BlockType, Vec<u32>> = FxHashMap::default();
        for (idx, block) in blocks.iter().enumerate() {
            map.entry(block.block_type.clone())
                .or_default()
                .push(idx as u32);
        }
        Self { map }
    }

    /// Returns block indices for a single type. O(1).
    pub fn get(&self, block_type: &BlockType) -> &[u32] {
        self.map.get(block_type).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Returns block indices matching any of the given types (union). O(k).
    pub fn get_any(&self, types: &[BlockType]) -> Vec<u32> {
        let mut result: Vec<u32> = types
            .iter()
            .flat_map(|t| self.get(t).iter().copied())
            .collect();
        result.sort_unstable();
        result.dedup();
        result
    }

    /// Returns whether any block of the given type exists.
    pub fn contains_type(&self, block_type: &BlockType) -> bool {
        self.map.contains_key(block_type)
    }
}

// BTreeIndex: pre/post → block position

/// B-Tree index on `pre` (and a secondary one on `post`).
///
/// Since blocks produced by [`crate::index::build_blocks`] are already in
/// DFS pre-order, `blocks[i].pre` is *not* necessarily equal to `i`: the
/// pre counter increments for every tree slot, including heading scopes.
/// We need an explicit map for O(log n) lookup.
///
/// Best for: `WHERE pre = X`, `WHERE pre BETWEEN X AND Y`,
///           `JOIN … ON b.pre = h.post + 1` (next-sibling join)  
/// Complexity: build O(n log n), point O(log n), range O(log n + k)
#[derive(Debug, Default, Clone)]
pub struct BTreeIndex {
    /// pre value → index in `Document::blocks`
    by_pre: BTreeMap<u32, u32>,
    /// post value → index in `Document::blocks`
    by_post: BTreeMap<u32, u32>,
}

impl BTreeIndex {
    pub fn build(blocks: &[Block]) -> Self {
        let mut by_pre = BTreeMap::new();
        let mut by_post = BTreeMap::new();
        for (idx, block) in blocks.iter().enumerate() {
            by_pre.insert(block.pre, idx as u32);
            by_post.insert(block.post, idx as u32);
        }
        Self { by_pre, by_post }
    }

    /// O(log n) point lookup by `pre`.
    pub fn get_by_pre(&self, pre: u32) -> Option<u32> {
        self.by_pre.get(&pre).copied()
    }

    /// O(log n) point lookup by `post`.
    pub fn get_by_post(&self, post: u32) -> Option<u32> {
        self.by_post.get(&post).copied()
    }

    /// O(log n + k) range scan over `pre` values in `[lo, hi]`.
    pub fn range_by_pre(&self, lo: u32, hi: u32) -> impl Iterator<Item = u32> + '_ {
        self.by_pre.range(lo..=hi).map(|(_, &idx)| idx)
    }

    /// O(log n + k) range scan over `post` values in `[lo, hi]`.
    pub fn range_by_post(&self, lo: u32, hi: u32) -> impl Iterator<Item = u32> + '_ {
        self.by_post.range(lo..=hi).map(|(_, &idx)| idx)
    }
}

// HashIndex: content / lang / depth → block positions

/// Hash index for point-equality lookups on string/integer columns.
///
/// Covers `content` (exact match), `lang` (code language), and heading `depth`.
///
/// Best for: `WHERE content = 'Architecture'`, `WHERE lang = 'rust'`,
///           `WHERE depth = 2`  
/// Complexity: build O(n), lookup O(1) average
#[derive(Debug, Default, Clone)]
pub struct HashIndex {
    /// content (exact lowercase) → block indices
    pub by_content: FxHashMap<String, Vec<u32>>,
    /// lang tag → block indices (code blocks only)
    pub by_lang: FxHashMap<String, Vec<u32>>,
    /// heading depth → block indices
    pub by_depth: FxHashMap<u8, Vec<u32>>,
}

impl HashIndex {
    pub fn build(blocks: &[Block]) -> Self {
        let mut by_content: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut by_lang: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut by_depth: FxHashMap<u8, Vec<u32>> = FxHashMap::default();

        for (idx, block) in blocks.iter().enumerate() {
            let i = idx as u32;
            by_content
                .entry(block.content.to_lowercase())
                .or_default()
                .push(i);

            if let Some(lang) = block.code_lang() {
                by_lang.entry(lang.to_string()).or_default().push(i);
            }
            if let Some(depth) = block.heading_depth() {
                by_depth.entry(depth).or_default().push(i);
            }
        }

        Self {
            by_content,
            by_lang,
            by_depth,
        }
    }

    /// Exact content match (case-insensitive). O(1).
    pub fn by_content(&self, content: &str) -> &[u32] {
        self.by_content
            .get(&content.to_lowercase())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Exact lang match. O(1).
    pub fn by_lang(&self, lang: &str) -> &[u32] {
        self.by_lang.get(lang).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Heading depth lookup. O(1).
    pub fn by_depth(&self, depth: u8) -> &[u32] {
        self.by_depth.get(&depth).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// Tokenization strategy for [`TermIndex`]/`match()`/`bm25()`, fixed per
/// store (see `DocumentStore::set_tokenizer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenizerKind {
    /// Current behavior: split on non-alphanumeric only.
    #[default]
    Word,
    /// CJK runs split into overlapping 2-char n-grams; other runs as `Word`.
    Bigram,
    /// Like `Bigram` but 3-char n-grams.
    Trigram,
}

impl TokenizerKind {
    fn ngram_size(self) -> Option<usize> {
        match self {
            TokenizerKind::Word => None,
            TokenizerKind::Bigram => Some(2),
            TokenizerKind::Trigram => Some(3),
        }
    }

    /// Persisted tag byte; don't renumber existing variants.
    pub fn to_u8(self) -> u8 {
        match self {
            TokenizerKind::Word => 0,
            TokenizerKind::Bigram => 1,
            TokenizerKind::Trigram => 2,
        }
    }

    pub fn from_u8(value: u8) -> Result<Self, MqdbError> {
        match value {
            0 => Ok(TokenizerKind::Word),
            1 => Ok(TokenizerKind::Bigram),
            2 => Ok(TokenizerKind::Trigram),
            other => Err(MqdbError::Storage(format!(
                "invalid tokenizer kind tag: {other}"
            ))),
        }
    }
}

/// Hiragana, Katakana, Han, and Hangul ranges, scripts needing n-gram
/// tokenization instead of whole-run tokens.
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF     // Hangul Jamo (decomposed Korean)
        | 0x3040..=0x30FF     // Hiragana, Katakana
        | 0x3130..=0x318F   // Hangul Compatibility Jamo
        | 0x31F0..=0x31FF   // Katakana phonetic extensions
        | 0xA960..=0xA97F   // Hangul Jamo Extended-A
        | 0xAC00..=0xD7A3   // Hangul Syllables
        | 0xD7B0..=0xD7FF   // Hangul Jamo Extended-B
        | 0xFF66..=0xFF9D   // halfwidth Katakana
        | 0x3400..=0x4DBF   // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF   // CJK Unified Ideographs
        | 0xF900..=0xFAFF   // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF // CJK Unified Ideographs Extension B
        | 0x2A700..=0x2EBEF // CJK Unified Ideographs Extension C-F
        | 0x2F800..=0x2FA1F // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x3134F // CJK Unified Ideographs Extension G
        | 0x31350..=0x323AF // CJK Unified Ideographs Extension H
    )
}

const SAMPLE_BYTES: usize = 64 * 1024;
const MAX_SAMPLED_FILES: usize = 256;

/// Picks [`TokenizerKind::Bigram`] if any of `paths` contains CJK text in its
/// first 64 KiB (at most 256 files sampled), else [`TokenizerKind::Word`].
pub fn detect_tokenizer(paths: &[std::path::PathBuf]) -> TokenizerKind {
    use std::io::Read;
    tokenizer_for_samples(paths.iter().take(MAX_SAMPLED_FILES).filter_map(|path| {
        let file = std::fs::File::open(path).ok()?;
        let mut buf = Vec::new();
        file.take(SAMPLE_BYTES as u64).read_to_end(&mut buf).ok()?;
        Some(buf)
    }))
}

/// [`detect_tokenizer`] over contents already in memory.
pub(crate) fn detect_tokenizer_in(contents: &[String]) -> TokenizerKind {
    tokenizer_for_samples(
        contents
            .iter()
            .take(MAX_SAMPLED_FILES)
            .map(|c| &c.as_bytes()[..c.len().min(SAMPLE_BYTES)]),
    )
}

fn tokenizer_for_samples(samples: impl Iterator<Item = impl AsRef<[u8]>>) -> TokenizerKind {
    for sample in samples {
        // A truncated trailing multi-byte char becomes U+FFFD, which is not CJK.
        if String::from_utf8_lossy(sample.as_ref()).chars().any(is_cjk) {
            return TokenizerKind::Bigram;
        }
    }
    TokenizerKind::Word
}

/// Tokenizes `text` per `kind`. Used at both index build time and query time
/// (`src/sql/`); the two **must** pass the same `kind`, or the index
/// silently drops true matches instead of just mis-ranking them.
pub fn tokenize(text: &str, kind: TokenizerKind) -> Vec<String> {
    let mut tokens = Vec::new();
    for_each_token(text, kind, |t| tokens.push(t.to_string()));
    tokens
}

/// Calls `f` with every token [`tokenize`] would return, in the same order,
/// without allocating a `String` per token (every token is a slice of the
/// lowercased text).
pub fn for_each_token(text: &str, kind: TokenizerKind, mut f: impl FnMut(&str)) {
    let lower = text.to_lowercase();
    let Some(n) = kind.ngram_size() else {
        lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .for_each(f);
        return;
    };

    // A script transition (CJK <-> non-CJK) is also a run boundary, so
    // "abc日本語" splits into "abc" + a CJK run instead of staying one token.
    #[derive(PartialEq, Clone, Copy)]
    enum Class {
        Other,
        Cjk,
        Skip,
    }
    fn classify(c: char) -> Class {
        if !c.is_alphanumeric() {
            Class::Skip
        } else if is_cjk(c) {
            Class::Cjk
        } else {
            Class::Other
        }
    }

    // Byte offset of each char of the current CJK run, plus its end.
    let mut offsets: Vec<usize> = Vec::new();
    let mut chars = lower.char_indices().peekable();
    while let Some(&(start, first)) = chars.peek() {
        let class = classify(first);
        offsets.clear();
        let mut end = start;
        while let Some(&(i, c)) = chars.peek() {
            if classify(c) != class {
                break;
            }
            offsets.push(i);
            end = i + c.len_utf8();
            chars.next();
        }
        match class {
            Class::Skip => {}
            Class::Other => f(&lower[start..end]),
            Class::Cjk => {
                offsets.push(end);
                let len = offsets.len() - 1;
                // All window sizes up to n, not just n, so a query shorter than
                // n (e.g. one character against Bigram) can still match inside
                // a longer indexed run.
                for w in 1..=n.min(len) {
                    for i in 0..=len - w {
                        f(&lower[offsets[i]..offsets[i + w]]);
                    }
                }
            }
        }
    }
}

/// Inverted index on tokenized `content`: term → sorted, deduped block
/// indices containing that term at least once.
///
/// Best for: `WHERE match(content, 'foo bar')` (AND intersection across
/// query terms).
/// Complexity: build `O(n * avg_tokens)`, intersect `O(k)` for the rarest
/// term's postings length.
///
/// `block_count`/`total_token_count` feed `bm25()`'s corpus stats in `sql/fts.rs`.
#[derive(Debug, Default, Clone)]
pub struct TermIndex {
    postings: FxHashMap<String, Vec<u32>>,
    pub block_count: u32,
    pub total_token_count: u64,
}

impl TermIndex {
    pub fn build(blocks: &[Block], kind: TokenizerKind) -> Self {
        let mut postings: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut total_token_count: u64 = 0;
        for (idx, block) in blocks.iter().enumerate() {
            let mut terms = tokenize(&block.content, kind);
            total_token_count += terms.len() as u64;
            // Sort + dedup the token list itself rather than allocating a
            // side `HashSet` per block, cheaper for the small token counts
            // typical of one block, and avoids an allocation per block.
            terms.sort_unstable();
            terms.dedup();
            for term in terms {
                postings.entry(term).or_default().push(idx as u32);
            }
        }
        Self {
            postings,
            block_count: blocks.len() as u32,
            total_token_count,
        }
    }

    /// `(term, document frequency)` pairs for this document.
    pub fn document_frequencies(&self) -> impl Iterator<Item = (&str, u32)> {
        self.postings
            .iter()
            .map(|(term, list)| (term.as_str(), list.len() as u32))
    }

    /// AND-intersection of postings for `terms`. Empty `terms` → empty
    /// result (mirrors `match()`'s "no terms → no match" semantics).
    ///
    /// Each per-term postings list is already sorted ascending and deduped
    /// (see `build`), so this intersects them with a plain sorted merge,
    /// no hashing, no per-call `BTreeSet`/`HashSet` allocation. Terms are
    /// processed shortest-postings-first so the accumulator shrinks as fast
    /// as possible and a term with an empty postings list short-circuits
    /// immediately.
    pub fn intersect(&self, terms: &[String]) -> Vec<u32> {
        if terms.is_empty() {
            return Vec::new();
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(terms.len());
        for term in terms {
            match self.postings.get(term) {
                Some(list) if !list.is_empty() => lists.push(list),
                _ => return Vec::new(),
            }
        }
        lists.sort_unstable_by_key(|l| l.len());

        let mut acc: Vec<u32> = lists[0].to_vec();
        for list in &lists[1..] {
            if acc.is_empty() {
                break;
            }
            acc = merge_intersect(&acc, list);
        }
        acc
    }
}

/// Two-pointer intersection of two sorted, deduped slices. O(a.len() + b.len()).
fn merge_intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

// DocumentIndex: all four indexes bundled for one document

/// All secondary indexes for a single [`crate::document::Document`].
///
/// Built once when the document is added to the store (O(n) construction),
/// then consulted by the SQL engine's predicate pushdown to skip full scans.
#[derive(Debug, Default, Clone)]
pub struct DocumentIndex {
    pub bitmap: BitmapIndex,
    pub btree: BTreeIndex,
    pub hash: HashIndex,
    pub term: TermIndex,
}

impl DocumentIndex {
    pub fn build(blocks: &[Block], kind: TokenizerKind) -> Self {
        Self {
            bitmap: BitmapIndex::build(blocks),
            btree: BTreeIndex::build(blocks),
            hash: HashIndex::build(blocks),
            term: TermIndex::build(blocks, kind),
        }
    }

    /// Serialize the index to bytes for persistent storage.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();

        // BitmapIndex
        let mut bitmap_entries: Vec<(&BlockType, &Vec<u32>)> = self.bitmap.map.iter().collect();
        bitmap_entries.sort_by_key(|(bt, _)| block_type_ord(bt));
        out.extend_from_slice(&(bitmap_entries.len() as u32).to_le_bytes());
        for (bt, indices) in &bitmap_entries {
            out.push(block_type_ord(bt));
            out.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            for &idx in indices.iter() {
                out.extend_from_slice(&idx.to_le_bytes());
            }
        }

        // BTreeIndex by_pre
        out.extend_from_slice(&(self.btree.by_pre.len() as u32).to_le_bytes());
        for (&pre, &idx) in &self.btree.by_pre {
            out.extend_from_slice(&pre.to_le_bytes());
            out.extend_from_slice(&idx.to_le_bytes());
        }

        // BTreeIndex by_post
        out.extend_from_slice(&(self.btree.by_post.len() as u32).to_le_bytes());
        for (&post, &idx) in &self.btree.by_post {
            out.extend_from_slice(&post.to_le_bytes());
            out.extend_from_slice(&idx.to_le_bytes());
        }

        // HashIndex by_content
        let mut content_entries: Vec<(&String, &Vec<u32>)> = self.hash.by_content.iter().collect();
        content_entries.sort_by_key(|(k, _)| k.as_str());
        out.extend_from_slice(&(content_entries.len() as u32).to_le_bytes());
        for (key, indices) in &content_entries {
            let kb = key.as_bytes();
            // Block content is unbounded (e.g. a large code block or table cell can
            // exceed 64KB), so the length prefix must be u32; a u16 here would
            // silently wrap and desync the rest of the index stream.
            out.extend_from_slice(&(kb.len() as u32).to_le_bytes());
            out.extend_from_slice(kb);
            out.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            for &idx in indices.iter() {
                out.extend_from_slice(&idx.to_le_bytes());
            }
        }

        // HashIndex by_lang
        let mut lang_entries: Vec<(&String, &Vec<u32>)> = self.hash.by_lang.iter().collect();
        lang_entries.sort_by_key(|(k, _)| k.as_str());
        out.extend_from_slice(&(lang_entries.len() as u32).to_le_bytes());
        for (key, indices) in &lang_entries {
            let kb = key.as_bytes();
            out.extend_from_slice(&(kb.len() as u32).to_le_bytes());
            out.extend_from_slice(kb);
            out.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            for &idx in indices.iter() {
                out.extend_from_slice(&idx.to_le_bytes());
            }
        }

        // HashIndex by_depth
        let mut depth_entries: Vec<(&u8, &Vec<u32>)> = self.hash.by_depth.iter().collect();
        depth_entries.sort_by_key(|&(&d, _)| d);
        out.extend_from_slice(&(depth_entries.len() as u32).to_le_bytes());
        for &(&depth, indices) in &depth_entries {
            out.push(depth);
            out.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            for &idx in indices.iter() {
                out.extend_from_slice(&idx.to_le_bytes());
            }
        }

        // TermIndex postings, appended after the four pre-existing sections
        // above; each of those is self-length-prefixed, so this is purely
        // additive and doesn't disturb their encoding/decoding order.
        let mut term_entries: Vec<(&String, &Vec<u32>)> = self.term.postings.iter().collect();
        term_entries.sort_by_key(|(k, _)| k.as_str());
        out.extend_from_slice(&(term_entries.len() as u32).to_le_bytes());
        for (term, indices) in &term_entries {
            let tb = term.as_bytes();
            out.extend_from_slice(&(tb.len() as u32).to_le_bytes());
            out.extend_from_slice(tb);
            out.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            for &idx in indices.iter() {
                out.extend_from_slice(&idx.to_le_bytes());
            }
        }

        // TermIndex corpus stats
        out.extend_from_slice(&self.term.block_count.to_le_bytes());
        out.extend_from_slice(&self.term.total_token_count.to_le_bytes());

        out
    }

    /// Deserialize an index from bytes previously produced by [`to_bytes`].
    pub fn from_bytes(data: &[u8]) -> Result<Self, MqdbError> {
        let mut pos = 0usize;

        macro_rules! read_u8 {
            () => {{
                if pos >= data.len() {
                    return Err(MqdbError::Storage("unexpected end of index data".into()));
                }
                let v = data[pos];
                pos += 1;
                v
            }};
        }
        macro_rules! read_u32 {
            () => {{
                let end = pos + 4;
                if end > data.len() {
                    return Err(MqdbError::Storage("unexpected end of index data".into()));
                }
                let v = u32::from_le_bytes(data[pos..end].try_into().unwrap());
                pos = end;
                v
            }};
        }
        macro_rules! read_str {
            ($len:expr) => {{
                let end = pos + $len;
                if end > data.len() {
                    return Err(MqdbError::Storage("unexpected end of index data".into()));
                }
                let s = String::from_utf8(data[pos..end].to_vec())
                    .map_err(|_| MqdbError::Storage("invalid UTF-8 in index".into()))?;
                pos = end;
                s
            }};
        }

        // BitmapIndex
        let num_bitmap = read_u32!() as usize;
        let mut bitmap_map: FxHashMap<BlockType, Vec<u32>> = FxHashMap::default();
        for _ in 0..num_bitmap {
            let bt = block_type_from_ord(read_u8!())?;
            let count = read_u32!() as usize;
            let mut indices = Vec::with_capacity(count.min((data.len() - pos) / 4));
            for _ in 0..count {
                indices.push(read_u32!());
            }
            bitmap_map.insert(bt, indices);
        }

        // BTreeIndex by_pre
        let num_pre = read_u32!() as usize;
        let mut by_pre = BTreeMap::new();
        for _ in 0..num_pre {
            let pre = read_u32!();
            let idx = read_u32!();
            by_pre.insert(pre, idx);
        }

        // BTreeIndex by_post
        let num_post = read_u32!() as usize;
        let mut by_post = BTreeMap::new();
        for _ in 0..num_post {
            let post = read_u32!();
            let idx = read_u32!();
            by_post.insert(post, idx);
        }

        // HashIndex by_content
        let num_content = read_u32!() as usize;
        let mut by_content: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        for _ in 0..num_content {
            let key_len = read_u32!() as usize;
            let key = read_str!(key_len);
            let count = read_u32!() as usize;
            let mut indices = Vec::with_capacity(count.min((data.len() - pos) / 4));
            for _ in 0..count {
                indices.push(read_u32!());
            }
            by_content.insert(key, indices);
        }

        // HashIndex by_lang
        let num_lang = read_u32!() as usize;
        let mut by_lang: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        for _ in 0..num_lang {
            let key_len = read_u32!() as usize;
            let key = read_str!(key_len);
            let count = read_u32!() as usize;
            let mut indices = Vec::with_capacity(count.min((data.len() - pos) / 4));
            for _ in 0..count {
                indices.push(read_u32!());
            }
            by_lang.insert(key, indices);
        }

        // HashIndex by_depth
        let num_depth = read_u32!() as usize;
        let mut by_depth: FxHashMap<u8, Vec<u32>> = FxHashMap::default();
        for _ in 0..num_depth {
            let depth = read_u8!();
            let count = read_u32!() as usize;
            let mut indices = Vec::with_capacity(count.min((data.len() - pos) / 4));
            for _ in 0..count {
                indices.push(read_u32!());
            }
            by_depth.insert(depth, indices);
        }

        // TermIndex postings
        let num_terms = read_u32!() as usize;
        let mut postings: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        for _ in 0..num_terms {
            let term_len = read_u32!() as usize;
            let term = read_str!(term_len);
            let count = read_u32!() as usize;
            let mut indices = Vec::with_capacity(count.min((data.len() - pos) / 4));
            for _ in 0..count {
                indices.push(read_u32!());
            }
            postings.insert(term, indices);
        }

        // TermIndex corpus stats
        let block_count = read_u32!();
        let end = pos + 8;
        if end > data.len() {
            return Err(MqdbError::Storage("unexpected end of index data".into()));
        }
        let total_token_count = u64::from_le_bytes(data[pos..end].try_into().unwrap());

        Ok(DocumentIndex {
            bitmap: BitmapIndex { map: bitmap_map },
            btree: BTreeIndex { by_pre, by_post },
            hash: HashIndex {
                by_content,
                by_lang,
                by_depth,
            },
            term: TermIndex {
                postings,
                block_count,
                total_token_count,
            },
        })
    }
}

fn block_type_ord(bt: &BlockType) -> u8 {
    match bt {
        BlockType::Heading => 0,
        BlockType::Paragraph => 1,
        BlockType::Code => 2,
        BlockType::List => 3,
        BlockType::TableCell => 4,
        BlockType::TableRow => 5,
        BlockType::TableAlign => 6,
        BlockType::Blockquote => 7,
        BlockType::HorizontalRule => 8,
        BlockType::Html => 9,
        BlockType::Yaml => 10,
        BlockType::Toml => 11,
        BlockType::Math => 12,
        BlockType::Definition => 13,
        BlockType::Footnote => 14,
    }
}

fn block_type_from_ord(v: u8) -> Result<BlockType, MqdbError> {
    match v {
        0 => Ok(BlockType::Heading),
        1 => Ok(BlockType::Paragraph),
        2 => Ok(BlockType::Code),
        3 => Ok(BlockType::List),
        4 => Ok(BlockType::TableCell),
        5 => Ok(BlockType::TableRow),
        6 => Ok(BlockType::TableAlign),
        7 => Ok(BlockType::Blockquote),
        8 => Ok(BlockType::HorizontalRule),
        9 => Ok(BlockType::Html),
        10 => Ok(BlockType::Yaml),
        11 => Ok(BlockType::Toml),
        12 => Ok(BlockType::Math),
        13 => Ok(BlockType::Definition),
        14 => Ok(BlockType::Footnote),
        _ => Err(MqdbError::Storage(format!("unknown block type ord: {v}"))),
    }
}

// IndexHint: what the SQL planner decided to use

/// A candidate (or chosen) access plan for a WHERE clause. Multiple viable
/// candidates for the same query are cost-compared, see
/// `SqlEngine::choose_best_hint`, rather than picked by syntax alone.
#[derive(Debug, Clone, PartialEq)]
pub enum IndexHint {
    /// Use the bitmap index: `WHERE block_type = 'X'` or `IN (...)`.
    BlockType(Vec<BlockType>),
    /// Use the btree index: `WHERE pre = X`.
    PreExact(u32),
    /// Use the btree index: `WHERE pre BETWEEN lo AND hi`.
    PreRange(u32, u32),
    /// Use the hash index: `WHERE content = 'X'`.
    ContentExact(String),
    /// Use the hash index: `WHERE lang = 'X'`.
    LangExact(String),
    /// Use the hash index: `WHERE depth = N`.
    DepthExact(u8),
    /// Use the term index: `WHERE match(content, 'foo bar')` (AND of tokens).
    TermMatch(Vec<String>),
    /// No applicable index; fall back to full scan.
    FullScan,
}

impl IndexHint {
    /// Apply the hint against a `DocumentIndex` to get matching block indices.
    ///
    /// Returns `None` if the hint is `FullScan` (caller does the scan).
    pub fn resolve(&self, idx: &DocumentIndex) -> Option<Vec<u32>> {
        match self {
            IndexHint::BlockType(types) => Some(idx.bitmap.get_any(types)),
            IndexHint::PreExact(pre) => Some(idx.btree.get_by_pre(*pre).into_iter().collect()),
            IndexHint::PreRange(lo, hi) => Some(idx.btree.range_by_pre(*lo, *hi).collect()),
            IndexHint::ContentExact(c) => Some(idx.hash.by_content(c).to_vec()),
            IndexHint::LangExact(l) => Some(idx.hash.by_lang(l).to_vec()),
            IndexHint::DepthExact(d) => Some(idx.hash.by_depth(*d).to_vec()),
            IndexHint::TermMatch(terms) => Some(idx.term.intersect(terms)),
            IndexHint::FullScan => None,
        }
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use mq_markdown::Markdown;
    use rstest::rstest;

    use crate::index::build_blocks;

    fn blocks_from(md: &str) -> Vec<Block> {
        let doc = md.parse::<Markdown>().unwrap();
        build_blocks(0, &doc.nodes)
    }

    #[test]
    fn test_bitmap_heading_lookup() {
        let blocks = blocks_from("# H1\n\n## H2\n\nParagraph\n\n```rust\ncode\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        let headings = idx.bitmap.get(&BlockType::Heading);
        assert_eq!(headings.len(), 2);

        let codes = idx.bitmap.get(&BlockType::Code);
        assert_eq!(codes.len(), 1);

        let paras = idx.bitmap.get(&BlockType::Paragraph);
        assert_eq!(paras.len(), 1);
    }

    #[test]
    fn test_bitmap_get_any() {
        let blocks = blocks_from("# H1\n\nParagraph\n\n```rust\ncode\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        let result = idx.bitmap.get_any(&[BlockType::Heading, BlockType::Code]);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn test_btree_pre_lookup() {
        let blocks = blocks_from("# H1\n\nParagraph\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        // Every block's pre must be findable
        for (i, block) in blocks.iter().enumerate() {
            let found = idx.btree.get_by_pre(block.pre);
            assert_eq!(
                found,
                Some(i as u32),
                "pre={} not found in btree",
                block.pre
            );
        }
    }

    #[test]
    fn test_btree_pre_range() {
        let blocks = blocks_from("# A\n\n## B\n\n### C\n\nParagraph\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        let max_pre = blocks.iter().map(|b| b.pre).max().unwrap_or(0);
        let all: Vec<u32> = idx.btree.range_by_pre(0, max_pre).collect();
        assert_eq!(
            all.len(),
            blocks.len(),
            "range scan should cover all blocks"
        );
    }

    #[test]
    fn test_hash_content_lookup() {
        let blocks = blocks_from("## Architecture\n\nDetails\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        let found = idx.hash.by_content("architecture");
        assert_eq!(found.len(), 1);
        assert_eq!(blocks[found[0] as usize].content, "Architecture");
    }

    #[test]
    fn test_hash_lang_lookup() {
        let blocks = blocks_from("```rust\nfn main(){}\n```\n\n```python\npass\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        assert_eq!(idx.hash.by_lang("rust").len(), 1);
        assert_eq!(idx.hash.by_lang("python").len(), 1);
        assert_eq!(idx.hash.by_lang("go").len(), 0);
    }

    #[test]
    fn test_hash_depth_lookup() {
        let blocks = blocks_from("# H1\n\n## H2\n\n## H2b\n\n### H3\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        assert_eq!(idx.hash.by_depth(1).len(), 1);
        assert_eq!(idx.hash.by_depth(2).len(), 2);
        assert_eq!(idx.hash.by_depth(3).len(), 1);
    }

    #[test]
    fn test_index_hint_resolve_block_type() {
        let blocks = blocks_from("# H1\n\nPara\n\n```rust\ncode\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        let hint = IndexHint::BlockType(vec![BlockType::Heading]);
        let result = hint.resolve(&idx).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(blocks[result[0] as usize].block_type, BlockType::Heading);
    }

    #[test]
    fn test_index_hint_fullscan_returns_none() {
        let blocks = blocks_from("# H1\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        assert!(IndexHint::FullScan.resolve(&idx).is_none());
    }

    #[rstest]
    #[case(BlockType::Heading, 2)]
    #[case(BlockType::Paragraph, 1)]
    #[case(BlockType::Code, 1)]
    #[case(BlockType::List, 1)]
    #[case(BlockType::Blockquote, 0)]
    fn test_bitmap_block_type_count_param(#[case] block_type: BlockType, #[case] expected: usize) {
        let blocks = blocks_from("# H1\n\n## H2\n\nParagraph\n\n```rust\ncode\n```\n\n- item\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        assert_eq!(idx.bitmap.get(&block_type).len(), expected);
    }

    #[rstest]
    #[case(1, 1)]
    #[case(2, 2)]
    #[case(3, 1)]
    #[case(4, 0)]
    fn test_hash_depth_count_param(#[case] depth: u8, #[case] expected: usize) {
        let blocks = blocks_from("# H1\n\n## H2a\n\n## H2b\n\n### H3\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        assert_eq!(idx.hash.by_depth(depth).len(), expected);
    }

    #[rstest]
    #[case("rust", 1)]
    #[case("python", 1)]
    #[case("go", 0)]
    fn test_hash_lang_count_param(#[case] lang: &str, #[case] expected: usize) {
        let blocks = blocks_from("```rust\nfn main(){}\n```\n\n```python\npass\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        assert_eq!(idx.hash.by_lang(lang).len(), expected);
    }

    #[rstest]
    #[case(vec![BlockType::Heading], 2)]
    #[case(vec![BlockType::Paragraph], 1)]
    #[case(vec![BlockType::Code], 1)]
    #[case(vec![BlockType::Heading, BlockType::Code], 3)]
    fn test_index_hint_block_type_count_param(
        #[case] types: Vec<BlockType>,
        #[case] expected: usize,
    ) {
        let blocks = blocks_from("# H1\n\n## H2\n\nParagraph\n\n```rust\ncode\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let result = IndexHint::BlockType(types).resolve(&idx).unwrap();
        assert_eq!(result.len(), expected);
    }

    #[rstest]
    #[case("fn main() {}", vec!["fn", "main"])]
    #[case("v1.2.3", vec!["v1", "2", "3"])]
    #[case("", vec![])]
    #[case("CamelCase HTML_tag", vec!["camelcase", "html", "tag"])]
    fn test_tokenize_param(#[case] input: &str, #[case] expected: Vec<&str>) {
        let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
        assert_eq!(tokenize(input, TokenizerKind::Word), expected);
    }

    #[test]
    fn test_tokenize_word_lumps_cjk_run_into_one_token() {
        assert_eq!(
            tokenize("検索エンジンについて", TokenizerKind::Word),
            vec!["検索エンジンについて"]
        );
    }

    #[rstest]
    #[case("検索エンジン", vec!["検", "索", "エ", "ン", "ジ", "ン", "検索", "索エ", "エン", "ンジ", "ジン"])]
    #[case("犬", vec!["犬"])]
    #[case("abc日本語", vec!["abc", "日", "本", "語", "日本", "本語"])]
    #[case("hello world", vec!["hello", "world"])]
    #[case("", vec![])]
    fn test_tokenize_bigram_param(#[case] input: &str, #[case] expected: Vec<&str>) {
        let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
        assert_eq!(tokenize(input, TokenizerKind::Bigram), expected);
    }

    #[rstest]
    #[case("検索エンジン", vec![
        "検", "索", "エ", "ン", "ジ", "ン",
        "検索", "索エ", "エン", "ンジ", "ジン",
        "検索エ", "索エン", "エンジ", "ンジン",
    ])]
    #[case("犬", vec!["犬"])]
    #[case("日本", vec!["日", "本", "日本"])]
    #[case("abc日本語です", vec![
        "abc",
        "日", "本", "語", "で", "す",
        "日本", "本語", "語で", "です",
        "日本語", "本語で", "語です",
    ])]
    fn test_tokenize_trigram_param(#[case] input: &str, #[case] expected: Vec<&str>) {
        let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
        assert_eq!(tokenize(input, TokenizerKind::Trigram), expected);
    }

    #[test]
    fn test_trigram_match_finds_japanese_content() {
        let blocks = blocks_from("# 日記\n\n今日は良い天気です\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Trigram);
        let query = tokenize("良い天気", TokenizerKind::Trigram);
        let hits = idx.term.intersect(&query);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn test_bigram_match_finds_one_char_query_within_longer_run() {
        let blocks = blocks_from("# Doc\n\n私は日本人です\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Bigram);
        let query = tokenize("日", TokenizerKind::Bigram);
        assert_eq!(idx.term.intersect(&query).len(), 1);
    }

    #[rstest]
    #[case("日")]
    #[case("日本")]
    fn test_trigram_match_finds_short_query_within_longer_run(#[case] q: &str) {
        let blocks = blocks_from("# Doc\n\n私は日本人です\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Trigram);
        let query = tokenize(q, TokenizerKind::Trigram);
        assert_eq!(idx.term.intersect(&query).len(), 1);
    }

    #[test]
    fn test_supplementary_han_stays_in_same_cjk_run_as_bmp_han() {
        assert_eq!(
            tokenize("𠮷野家", TokenizerKind::Bigram),
            vec!["𠮷", "野", "家", "𠮷野", "野家"]
        );
    }

    #[test]
    fn test_tokenize_bigram_decomposed_hangul_jamo() {
        // 한 (NFD): choseong ㅎ + jungseong ㅏ + jongseong ㄴ
        let han_nfd = "\u{1112}\u{1161}\u{11AB}";
        assert_eq!(
            tokenize(han_nfd, TokenizerKind::Bigram),
            vec![
                "\u{1112}",
                "\u{1161}",
                "\u{11ab}",
                "\u{1112}\u{1161}",
                "\u{1161}\u{11ab}",
            ]
        );
    }

    #[test]
    fn test_bigram_match_finds_decomposed_hangul_partial_query() {
        // Content "한" and query "하" (a prefix of 한) in decomposed (NFD) form.
        let han_nfd = "\u{1112}\u{1161}\u{11AB}";
        let ha_nfd = "\u{1112}\u{1161}";
        let blocks = blocks_from(&format!("# Doc\n\n{han_nfd}\n"));
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Bigram);
        let query = tokenize(ha_nfd, TokenizerKind::Bigram);
        assert_eq!(idx.term.intersect(&query).len(), 1);
    }

    #[test]
    fn test_document_index_to_bytes_from_bytes_roundtrip_with_trigram() {
        let blocks = blocks_from("# 日記\n\n今日は良い天気です\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Trigram);
        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();

        let mut original: Vec<(String, Vec<u32>)> = idx
            .term
            .postings
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut round_tripped: Vec<(String, Vec<u32>)> = restored
            .term
            .postings
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        original.sort();
        round_tripped.sort();
        assert_eq!(original, round_tripped);
    }

    #[test]
    fn test_term_index_build_and_postings() {
        let blocks = blocks_from("# Hello World\n\nSome prose about Rust\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let hits = idx.term.intersect(&["rust".to_string()]);
        assert_eq!(hits.len(), 1);
        assert!(blocks[hits[0] as usize].content.contains("Rust"));
    }

    #[test]
    fn test_term_index_intersect_and_semantics() {
        let blocks = blocks_from("# H1\n\nfoo bar baz\n\nfoo only\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);

        let both = idx.term.intersect(&["foo".to_string(), "bar".to_string()]);
        assert_eq!(both.len(), 1);

        let missing = idx
            .term
            .intersect(&["foo".to_string(), "nonexistent".to_string()]);
        assert!(missing.is_empty());

        assert!(idx.term.intersect(&[]).is_empty());
    }

    #[test]
    fn test_document_index_to_bytes_from_bytes_roundtrip_includes_term_index() {
        let blocks =
            blocks_from("# Title\n\nSome prose here.\n\n```rust\nfn main() { let x = 1; }\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();

        let mut original: Vec<(String, Vec<u32>)> = idx
            .term
            .postings
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut round_tripped: Vec<(String, Vec<u32>)> = restored
            .term
            .postings
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        original.sort();
        round_tripped.sort();

        assert!(!original.is_empty());
        assert_eq!(original, round_tripped);
    }
}

#[cfg(test)]
mod detect_tokenizer_tests {
    use super::*;

    #[test]
    fn detects_cjk_and_defaults_to_word() {
        let dir = tempfile::tempdir().unwrap();
        let en = dir.path().join("en.md");
        let ja = dir.path().join("ja.md");
        std::fs::write(&en, "# Hello\n\nplain text").unwrap();
        std::fs::write(&ja, "# こんにちは\n\n日本語の文書").unwrap();
        assert_eq!(
            detect_tokenizer(std::slice::from_ref(&en)),
            TokenizerKind::Word
        );
        assert_eq!(detect_tokenizer(&[en, ja]), TokenizerKind::Bigram);
        assert_eq!(detect_tokenizer(&[]), TokenizerKind::Word);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use mq_markdown::Markdown;
    use proptest::prelude::*;

    fn kind() -> impl Strategy<Value = TokenizerKind> {
        prop::sample::select(vec![
            TokenizerKind::Word,
            TokenizerKind::Bigram,
            TokenizerKind::Trigram,
        ])
    }

    proptest! {
        /// Serialising a built index and reading it back is lossless.
        #[test]
        fn index_bytes_round_trip(
            parts in prop::collection::vec(
                prop_oneof!["# [a-z日本 ]{1,8}", "[a-z日本語 ]{1,12}", "- [a-z ]{1,8}", "```rust\n[a-z ]{0,6}\n```"],
                0..8,
            ),
            kind in kind(),
        ) {
            let md = Markdown::from_markdown_str(&parts.join("\n\n")).unwrap();
            let blocks = crate::index::build_blocks(0, &md.nodes);
            let bytes = DocumentIndex::build(&blocks, kind).to_bytes();
            let again = DocumentIndex::from_bytes(&bytes).unwrap().to_bytes();
            prop_assert_eq!(bytes, again);
        }

        #[test]
        fn from_bytes_never_panics(data in prop::collection::vec(any::<u8>(), 0..256)) {
            let _ = DocumentIndex::from_bytes(&data);
        }

        #[test]
        fn tokens_are_never_empty_and_tokenize_never_panics(text in "\\PC{0,40}", kind in kind()) {
            prop_assert!(tokenize(&text, kind).iter().all(|t| !t.is_empty()));
        }
    }
}
