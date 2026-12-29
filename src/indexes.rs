//! Per-document secondary indexes for the SQL engine.
//!
//! | Index | Column(s) |
//! |---|---|
//! | [`BitmapIndex`] | `block_type` |
//! | [`BTreeIndex`] | `pre`, `post` |
//! | [`HashIndex`] | `content`, `lang`, `depth` |
//! | [`TermIndex`] | tokenized `content` (`match()`/`score()`/`bm25()`) |
//!
//! These work within a document; [`crate::document::ZoneMaps`] skips whole
//! documents first.

use std::{cmp::Ordering, ops::Range};

use memchr::memmem;
use rustc_hash::FxHashMap;

use crate::{
    block::{Block, BlockType},
    error::MqdbError,
    storage::wire::{Decoder, PutBytes},
};

#[derive(Debug, Clone)]
struct Postings<K> {
    entries: Vec<(K, Range<usize>)>,
    positions: Vec<u32>,
}

impl<K> Default for Postings<K> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            positions: Vec::new(),
        }
    }
}

impl<K> Postings<K> {
    fn push(&mut self, key: K, positions: impl IntoIterator<Item = u32>) {
        let start = self.positions.len();
        self.positions.extend(positions);
        self.entries.push((key, start..self.positions.len()));
    }

    fn sort_by(&mut self, mut cmp: impl FnMut(&K, &K) -> Ordering) {
        if !self
            .entries
            .is_sorted_by(|(a, _), (b, _)| cmp(a, b).is_le())
        {
            self.entries.sort_by(|(a, _), (b, _)| cmp(a, b));
        }
    }

    fn find(&self, mut cmp: impl FnMut(&K) -> Ordering) -> &[u32] {
        self.entries
            .binary_search_by(|(key, _)| cmp(key))
            .map_or(&[], |i| &self.positions[self.entries[i].1.clone()])
    }

    fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &[u32])> {
        self.entries
            .iter()
            .map(|(key, range)| (key, &self.positions[range.clone()]))
    }
}

/// Sorted block positions per [`BlockType`].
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

    /// Block indices of one type.
    pub fn get(&self, block_type: &BlockType) -> &[u32] {
        self.map.get(block_type).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Block indices of any of `types`.
    pub fn get_any(&self, types: &[BlockType]) -> Vec<u32> {
        // One type's positions are already sorted and distinct.
        if let [only] = types {
            return self.get(only).to_vec();
        }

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

/// Maps `pre`/`post` to block positions. Needed because `pre` also counts
/// heading scopes, so `blocks[i].pre` is not necessarily `i`.
#[derive(Debug, Default, Clone)]
pub struct BTreeIndex {
    /// (pre value, index in `Document::blocks`), sorted
    by_pre: Vec<(u32, u32)>,
    /// (post value, index in `Document::blocks`), sorted
    by_post: Vec<(u32, u32)>,
}

impl BTreeIndex {
    pub fn build(blocks: &[Block]) -> Self {
        let sorted = |position: fn(&Block) -> u32| {
            let mut order: Vec<(u32, u32)> = blocks.iter().map(position).zip(0..).collect();
            order.sort_unstable();
            order
        };

        Self {
            by_pre: sorted(|b| b.pre),
            by_post: sorted(|b| b.post),
        }
    }

    pub fn get_by_pre(&self, pre: u32) -> Option<u32> {
        order_range(&self.by_pre, pre, pre).next()
    }

    pub fn get_by_post(&self, post: u32) -> Option<u32> {
        order_range(&self.by_post, post, post).next()
    }

    /// Positions with `pre` in `[lo, hi]`.
    pub fn range_by_pre(&self, lo: u32, hi: u32) -> impl Iterator<Item = u32> + '_ {
        order_range(&self.by_pre, lo, hi)
    }

    /// Positions with `post` in `[lo, hi]`.
    pub fn range_by_post(&self, lo: u32, hi: u32) -> impl Iterator<Item = u32> + '_ {
        order_range(&self.by_post, lo, hi)
    }
}

fn order_range(order: &[(u32, u32)], lo: u32, hi: u32) -> impl Iterator<Item = u32> + '_ {
    let start = order.partition_point(|&(position, _)| position < lo);
    order[start..]
        .iter()
        .take_while(move |&&(position, _)| position <= hi)
        .map(|&(_, idx)| idx)
}

/// Equality lookups on `content`, `lang` and heading `depth`.
#[derive(Debug, Default, Clone)]
pub struct HashIndex {
    /// [`content_key`](Self::content_key) → block indices; may collide
    by_content: Postings<u64>,
    /// lang tag → block indices (code blocks only)
    pub by_lang: FxHashMap<String, Vec<u32>>,
    /// heading depth → block indices
    pub by_depth: FxHashMap<u8, Vec<u32>>,
}

impl HashIndex {
    pub fn build(blocks: &[Block]) -> Self {
        let mut content_keys: Vec<(u64, u32)> = Vec::with_capacity(blocks.len());
        let mut by_lang: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut by_depth: FxHashMap<u8, Vec<u32>> = FxHashMap::default();

        for (idx, block) in blocks.iter().enumerate() {
            let i = idx as u32;
            content_keys.push((Self::content_key(&block.content), i));

            if let Some(lang) = block.code_lang() {
                by_lang.entry(lang.to_string()).or_default().push(i);
            }

            if let Some(depth) = block.heading_depth() {
                by_depth.entry(depth).or_default().push(i);
            }
        }

        content_keys.sort_unstable();
        let mut by_content = Postings::default();

        for same_key in content_keys.chunk_by(|a, b| a.0 == b.0) {
            by_content.push(same_key[0].0, same_key.iter().map(|&(_, i)| i));
        }

        Self {
            by_content,
            by_lang,
            by_depth,
        }
    }

    /// Persisted key: 64-bit FNV-1a of the lowercased content, so it must never change.
    pub fn content_key(content: &str) -> u64 {
        content
            .to_lowercase()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            })
    }

    /// Case-insensitive content candidates; callers must recheck for collisions.
    pub fn by_content(&self, content: &str) -> &[u32] {
        let key = Self::content_key(content);
        self.by_content.find(|k| k.cmp(&key))
    }

    pub fn by_lang(&self, lang: &str) -> &[u32] {
        self.by_lang.get(lang).map(Vec::as_slice).unwrap_or(&[])
    }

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

/// Scripts that need n-gram tokenization.
pub(crate) fn is_cjk(c: char) -> bool {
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

/// Tokenizes `text`. Index build and query must use the same `kind`, or true
/// matches are silently dropped.
pub fn tokenize(text: &str, kind: TokenizerKind) -> Vec<String> {
    let mut tokens = Vec::new();
    for_each_token(text, kind, |t| tokens.push(t.to_string()));
    tokens
}

/// What a char is to the n-gram tokenizer: a CJK <-> non-CJK transition ends a run.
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

/// Like [`tokenize`], but passes each token to `f` without allocating.
pub fn for_each_token(text: &str, kind: TokenizerKind, mut f: impl FnMut(&str)) {
    let lower = text.to_lowercase();
    let Some(n) = kind.ngram_size() else {
        lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .for_each(f);
        return;
    };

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
                // Sizes up to n, so queries shorter than n still match.
                for w in 1..=n.min(len) {
                    for i in 0..=len - w {
                        f(&lower[offsets[i]..offsets[i + w]]);
                    }
                }
            }
        }
    }
}

/// The tokens of a query, ready to be counted in many texts.
pub(crate) struct QueryTerms {
    kind: TokenizerKind,
    terms: Vec<QueryTerm>,
}

struct QueryTerm {
    text: String,
    finder: memmem::Finder<'static>,
}

/// How often each of the [`QueryTerms`] is in a text.
pub(crate) struct TermCounts {
    /// In the order of the query.
    pub(crate) hits: Vec<u32>,
    /// Tokens of the text, whether in the query or not.
    pub(crate) tokens: u32,
}

impl QueryTerms {
    pub(crate) fn new(query: &str, kind: TokenizerKind) -> Self {
        let terms = tokenize(query, kind)
            .into_iter()
            .map(|text| QueryTerm {
                finder: memmem::Finder::new(&text).into_owned(),
                text,
            })
            .collect();

        Self { kind, terms }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> {
        self.terms.iter().map(|term| term.text.as_str())
    }

    pub(crate) fn count_in(&self, text: &str) -> TermCounts {
        if text.is_ascii() {
            return self.count_in_ascii(&text.to_ascii_lowercase());
        }

        let mut counts = TermCounts {
            hits: vec![0; self.terms.len()],
            tokens: 0,
        };
        for_each_token(text, self.kind, |token| {
            counts.tokens += 1;

            for (hits, term) in counts.hits.iter_mut().zip(&self.terms) {
                *hits += u32::from(term.text == token);
            }
        });

        counts
    }

    /// Every [`TokenizerKind`] splits ASCII at what is not alphanumeric, so terms
    /// can be searched for without splitting. `lower` is in lowercase.
    fn count_in_ascii(&self, lower: &str) -> TermCounts {
        let bytes = lower.as_bytes();
        let in_token = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_alphanumeric);
        let is_token = |start: usize, len: usize| {
            let before = start.checked_sub(1).and_then(|at| bytes.get(at));

            !in_token(before) && !in_token(bytes.get(start + len))
        };
        let hits = self.terms.iter().map(|term| {
            term.finder
                .find_iter(bytes)
                .filter(|&start| is_token(start, term.text.len()))
                .count() as u32
        });

        TermCounts {
            hits: hits.collect(),
            tokens: count_ascii_tokens(bytes),
        }
    }
}

/// The number of alphanumeric runs in `bytes`.
fn count_ascii_tokens(bytes: &[u8]) -> u32 {
    let first = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let later: usize = bytes
        .iter()
        .zip(bytes.iter().skip(1))
        .map(|(a, b)| usize::from(!a.is_ascii_alphanumeric() & b.is_ascii_alphanumeric()))
        .sum();

    u32::from(first) + later as u32
}

/// Char ranges of `text` whose tokens are in `terms`, sorted and merged.
pub(crate) fn match_ranges(
    text: &str,
    terms: &[String],
    kind: TokenizerKind,
) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let ngram = kind.ngram_size();
    let class_of = |c: char| match ngram {
        Some(_) => classify(c),
        None if c.is_alphanumeric() => Class::Other,
        None => Class::Skip,
    };
    let is_term = |from: usize, to: usize| {
        let token: String = chars[from..to]
            .iter()
            .flat_map(|c| c.to_lowercase())
            .collect();
        terms.contains(&token)
    };
    let mut ranges = Vec::new();
    let mut start = 0;

    while start < chars.len() {
        let class = class_of(chars[start]);
        let end = chars[start..]
            .iter()
            .position(|&c| class_of(c) != class)
            .map_or(chars.len(), |len| start + len);

        match (class, ngram) {
            (Class::Skip, _) => {}
            (Class::Cjk, Some(n)) => {
                for from in start..end {
                    for to in from + 1..=(from + n).min(end) {
                        if is_term(from, to) {
                            ranges.push((from, to));
                        }
                    }
                }
            }
            _ => {
                if is_term(start, end) {
                    ranges.push((start, end));
                }
            }
        }

        start = end;
    }

    ranges.sort_unstable();
    crate::search::merge_overlapping(&mut ranges);
    ranges
}

/// Inverted index: term → sorted, deduped block indices.
/// `block_count`/`total_token_count` are `bm25()` corpus stats.
#[derive(Debug, Default, Clone)]
pub struct TermIndex {
    text: String,
    postings: Postings<Range<usize>>,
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
            // Sort + dedup avoids a `HashSet` allocation per block.
            terms.sort_unstable();
            terms.dedup();

            for term in terms {
                postings.entry(term).or_default().push(idx as u32);
            }
        }

        let mut index = Self {
            block_count: blocks.len() as u32,
            total_token_count,
            ..Self::default()
        };

        for (term, blocks) in postings {
            index.push(&term, blocks);
        }

        index.sort();
        index
    }

    fn push(&mut self, term: &str, blocks: impl IntoIterator<Item = u32>) {
        let start = self.text.len();
        self.text.push_str(term);
        self.postings.push(start..self.text.len(), blocks);
    }

    fn sort(&mut self) {
        let text = &self.text;
        self.postings
            .sort_by(|a, b| text[a.clone()].cmp(&text[b.clone()]));
    }

    fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &[u32])> {
        self.postings
            .iter()
            .map(|(term, blocks)| (&self.text[term.clone()], blocks))
    }

    fn blocks_with(&self, term: &str) -> &[u32] {
        self.postings.find(|k| self.text[k.clone()].cmp(term))
    }

    /// `(term, document frequency)` pairs for this document.
    pub fn document_frequencies(&self) -> impl Iterator<Item = (&str, u32)> {
        self.iter()
            .map(|(term, blocks)| (term, blocks.len() as u32))
    }

    /// Blocks containing all `terms`; no terms matches nothing. Intersects the
    /// shortest postings first.
    pub fn intersect(&self, terms: &[String]) -> Vec<u32> {
        if terms.is_empty() {
            return Vec::new();
        }

        let mut lists: Vec<&[u32]> = Vec::with_capacity(terms.len());

        for term in terms {
            match self.blocks_with(term) {
                [] => return Vec::new(),
                list => lists.push(list),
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

/// Intersection of two sorted, deduped slices.
fn merge_intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0usize, 0usize);

    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }

    out
}

/// All secondary indexes of one [`crate::document::Document`].
#[derive(Debug, Default, Clone)]
pub struct DocumentIndex {
    pub bitmap: BitmapIndex,
    pub btree: BTreeIndex,
    pub hash: HashIndex,
    pub term: TermIndex,
}

/// Writes a block-index list as a length-prefixed run of `u32`.
fn put_indices(out: &mut Vec<u8>, indices: &[u32]) {
    out.put_len_u32(indices.len(), "block index list");

    for &idx in indices {
        out.put_u32(idx);
    }
}

fn read_indices<'a>(d: &mut Decoder<'a>) -> Result<impl Iterator<Item = u32> + use<'a>, MqdbError> {
    Ok(read_u32s(d)?.map(|[idx]| idx))
}

fn read_u32s<'a, const N: usize>(
    d: &mut Decoder<'a>,
) -> Result<impl Iterator<Item = [u32; N]> + use<'a, N>, MqdbError> {
    let count = d.read_count_u32("index list")?;
    let bytes = d.read_bytes(count.saturating_mul(N * size_of::<u32>()))?;
    let (groups, _) = bytes.as_chunks::<4>().0.as_chunks::<N>();

    Ok(groups.iter().map(|group| group.map(u32::from_le_bytes)))
}

fn read_order(d: &mut Decoder) -> Result<Vec<(u32, u32)>, MqdbError> {
    let mut order: Vec<(u32, u32)> = read_u32s(d)?
        .map(|[position, idx]| (position, idx))
        .collect();

    if !order.is_sorted() {
        order.sort_unstable();
    }

    Ok(order)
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
    ///
    /// Every section is a `u32` entry count followed by its entries, in this
    /// order. Each entry ends in a list of block indices (`count u32 | u32 ...`):
    ///
    /// ```text
    /// bitmap   block_type u8 | indices
    /// by_pre   pre u32 | block index u32
    /// by_post  post u32 | block index u32
    /// content  key u64 | indices
    /// lang     len u32 | utf-8 | indices
    /// depth    depth u8 | indices
    /// terms    len u32 | utf-8 | indices
    /// then     block_count u32 | total_token_count u64
    /// ```
    ///
    /// Entries are sorted so the same index always produces the same bytes. The
    /// terms and the two counts were appended after the rest, so older readers
    /// of the first five sections still work.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();

        let mut bitmap_entries: Vec<(&BlockType, &Vec<u32>)> = self.bitmap.map.iter().collect();
        bitmap_entries.sort_by_key(|(bt, _)| block_type_ord(bt));
        out.put_len_u32(bitmap_entries.len(), "bitmap entries");

        for (bt, indices) in &bitmap_entries {
            out.put_u8(block_type_ord(bt));
            put_indices(&mut out, indices);
        }

        for order in [&self.btree.by_pre, &self.btree.by_post] {
            out.put_len_u32(order.len(), "order entries");

            for &(position, idx) in order {
                out.put_u32(position);
                out.put_u32(idx);
            }
        }

        out.put_len_u32(self.hash.by_content.entries.len(), "content entries");

        for (&key, indices) in self.hash.by_content.iter() {
            out.put_u64(key);
            put_indices(&mut out, indices);
        }

        let mut lang_entries: Vec<(&String, &Vec<u32>)> = self.hash.by_lang.iter().collect();
        lang_entries.sort_by_key(|(k, _)| k.as_str());
        out.put_len_u32(lang_entries.len(), "language entries");

        for (key, indices) in &lang_entries {
            out.put_str_u32(key, "language");
            put_indices(&mut out, indices);
        }

        let mut depth_entries: Vec<(&u8, &Vec<u32>)> = self.hash.by_depth.iter().collect();
        depth_entries.sort_by_key(|&(&d, _)| d);
        out.put_len_u32(depth_entries.len(), "depth entries");

        for &(&depth, indices) in &depth_entries {
            out.put_u8(depth);
            put_indices(&mut out, indices);
        }

        out.put_len_u32(self.term.postings.entries.len(), "term entries");

        for (term, indices) in self.term.iter() {
            out.put_str_u32(term, "term");
            put_indices(&mut out, indices);
        }

        out.put_u32(self.term.block_count);
        out.put_u64(self.term.total_token_count);

        out
    }

    /// Deserialize an index from bytes previously produced by [`Self::to_bytes`].
    pub fn from_bytes(data: &[u8]) -> Result<Self, MqdbError> {
        let mut d = Decoder::new(data);

        let mut bitmap_map: FxHashMap<BlockType, Vec<u32>> = FxHashMap::default();

        for _ in 0..d.read_count_u32("bitmap entries")? {
            let bt = block_type_from_ord(d.read_u8()?)?;
            bitmap_map.insert(bt, read_indices(&mut d)?.collect());
        }

        let by_pre = read_order(&mut d)?;
        let by_post = read_order(&mut d)?;

        let mut by_content = Postings::default();

        for _ in 0..d.read_count_u32("content entries")? {
            let key = d.read_u64()?;
            by_content.push(key, read_indices(&mut d)?);
        }

        by_content.sort_by(u64::cmp);

        let mut by_lang: FxHashMap<String, Vec<u32>> = FxHashMap::default();

        for _ in 0..d.read_count_u32("language entries")? {
            let key = d.read_str_u32()?;
            by_lang.insert(key, read_indices(&mut d)?.collect());
        }

        let mut by_depth: FxHashMap<u8, Vec<u32>> = FxHashMap::default();

        for _ in 0..d.read_count_u32("depth entries")? {
            let depth = d.read_u8()?;
            by_depth.insert(depth, read_indices(&mut d)?.collect());
        }

        let mut term = TermIndex::default();

        for _ in 0..d.read_count_u32("term entries")? {
            let text = d.read_text_u32()?;
            term.push(text, read_indices(&mut d)?);
        }

        term.sort();
        term.block_count = d.read_u32()?;
        term.total_token_count = d.read_u64()?;

        Ok(DocumentIndex {
            bitmap: BitmapIndex { map: bitmap_map },
            btree: BTreeIndex { by_pre, by_post },
            hash: HashIndex {
                by_content,
                by_lang,
                by_depth,
            },
            term,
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

/// Access plan for a WHERE clause; candidates are compared by cost.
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
    /// Matching block indices, or `None` for `FullScan`.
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

/// Term counts over all blocks of a set of documents, as BM25 needs them.
#[derive(Debug, Default)]
pub(crate) struct CorpusStats {
    pub blocks: u64,
    pub tokens: u64,
    /// In how many blocks each term occurs.
    pub block_frequencies: FxHashMap<String, u32>,
}

impl CorpusStats {
    pub fn add(&mut self, terms: &TermIndex) {
        self.blocks += u64::from(terms.block_count);
        self.tokens += terms.total_token_count;

        for (term, count) in terms.document_frequencies() {
            // `entry()` would allocate the key on every call.
            if let Some(slot) = self.block_frequencies.get_mut(term) {
                *slot += count;
            } else {
                self.block_frequencies.insert(term.to_string(), count);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mq_markdown::Markdown;
    use rstest::rstest;

    use crate::index::build_blocks;

    #[rstest]
    fn query_terms_are_counted_as_tokens(
        #[values(TokenizerKind::Word, TokenizerKind::Bigram)] kind: TokenizerKind,
        #[values(
            "",
            " ",
            "aa",
            "aaa aa AA-aa",
            "xaa aax,aa",
            "--Index_9--\tindex\n",
            "日本語 aa 日本",
            "É aa é"
        )]
        text: &str,
        #[values("", "aa", "index 9 aa", "aa aa", "日本 aa", "é")] query: &str,
    ) {
        let tokens = tokenize(text, kind);
        let expected: Vec<u32> = tokenize(query, kind)
            .iter()
            .map(|term| tokens.iter().filter(|t| *t == term).count() as u32)
            .collect();
        let counts = QueryTerms::new(query, kind).count_in(text);

        assert_eq!(counts.hits, expected);
        assert_eq!(counts.tokens as usize, tokens.len());
    }

    fn blocks_from(md: &str) -> Vec<Block> {
        let doc = md.parse::<Markdown>().unwrap();
        build_blocks(crate::block::DocumentId::new(0), &doc.nodes)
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
        assert_eq!(&*blocks[found[0] as usize].content, "Architecture");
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

    fn terms(index: &DocumentIndex) -> Vec<(String, Vec<u32>)> {
        index
            .term
            .iter()
            .map(|(term, blocks)| (term.to_string(), blocks.to_vec()))
            .collect()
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

    #[rstest]
    #[case::empty("", 0xcbf2_9ce4_8422_2325)]
    #[case::ascii("a", 0xaf63_dc4c_8601_ec8c)]
    #[case::case_folded("FooBar", 0x8594_4171_f739_67e8)]
    fn test_content_key_is_stable(#[case] content: &str, #[case] key: u64) {
        assert_eq!(HashIndex::content_key(content), key);
    }

    #[test]
    fn test_content_lookup_survives_serialisation() {
        let blocks = blocks_from("# Title\n\nSame Text\n\nsame text\n\n日本語の段落\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();
        assert_eq!(restored.hash.by_content("SAME TEXT"), [1, 2]);
        assert_eq!(restored.hash.by_content("日本語の段落"), [3]);
        assert!(restored.hash.by_content("absent").is_empty());
    }

    #[test]
    fn test_content_key_ignores_case_including_non_ascii() {
        assert_eq!(HashIndex::content_key("ÄÖÜ"), HashIndex::content_key("äöü"));
        assert_eq!(
            HashIndex::content_key("İ"),
            HashIndex::content_key("i\u{307}")
        );
        assert_ne!(HashIndex::content_key("a"), HashIndex::content_key("b"));
    }

    #[test]
    fn test_colliding_keys_share_a_bucket_and_survive_serialisation() {
        let blocks = blocks_from("# Title\n\nAlpha\n\nBeta\n");
        let mut idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let alpha = HashIndex::content_key("alpha");
        let beta = HashIndex::content_key("beta");
        assert_eq!(idx.hash.by_content.find(|k| k.cmp(&beta)), [2]);
        idx.hash.by_content = Postings::default();
        idx.hash.by_content.push(alpha, [1, 2]);

        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();
        let candidates = restored.hash.by_content("alpha");
        assert_eq!(candidates, [1, 2]);
        assert!(restored.hash.by_content("beta").is_empty());
        let matched: Vec<_> = candidates
            .iter()
            .filter(|&&i| blocks[i as usize].content.eq_ignore_ascii_case("alpha"))
            .collect();
        assert_eq!(matched, [&1]);
    }

    #[test]
    fn test_large_content_lookup_survives_serialisation() {
        let big = "x".repeat(200_000);
        let blocks = blocks_from(&format!("# Title\n\n{big}\n"));
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();
        assert_eq!(restored.hash.by_content(&big.to_uppercase()), [1]);
    }

    #[test]
    fn test_truncated_content_index_is_an_error_not_a_panic() {
        let blocks = blocks_from("# Title\n\nSame Text\n\nother\n");
        let bytes = DocumentIndex::build(&blocks, TokenizerKind::Word).to_bytes();
        for len in 0..bytes.len() {
            let _ = DocumentIndex::from_bytes(&bytes[..len]);
        }
        assert!(DocumentIndex::from_bytes(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn test_document_index_to_bytes_from_bytes_roundtrip_includes_term_index() {
        let blocks =
            blocks_from("# Title\n\nSome prose here.\n\n```rust\nfn main() { let x = 1; }\n```\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Word);
        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();
        let (original, round_tripped) = (terms(&idx), terms(&restored));

        assert!(!original.is_empty());
        assert_eq!(original, round_tripped);
    }

    #[test]
    fn test_document_index_to_bytes_from_bytes_roundtrip_with_trigram() {
        let blocks = blocks_from("# 日記\n\n今日は良い天気です\n");
        let idx = DocumentIndex::build(&blocks, TokenizerKind::Trigram);
        let restored = DocumentIndex::from_bytes(&idx.to_bytes()).unwrap();

        let (original, round_tripped) = (terms(&idx), terms(&restored));

        assert!(!original.is_empty());
        assert_eq!(original, round_tripped);
    }

    #[test]
    fn pre_and_post_lookups_match_a_scan() {
        let blocks = blocks_from("# A\n\nx\n\n## B\n\ny\n\n# C\n\nz\n");
        let index = BTreeIndex::build(&blocks);
        let last = blocks.iter().map(|b| b.post).max().unwrap() + 1;
        let scan = |position: fn(&Block) -> u32, lo: u32, hi: u32| -> Vec<u32> {
            let mut found: Vec<(u32, u32)> = blocks.iter().map(position).zip(0..).collect();
            found.retain(|&(p, _)| (lo..=hi).contains(&p));
            found.sort_unstable();
            found.into_iter().map(|(_, idx)| idx).collect()
        };

        for lo in 0..=last {
            assert_eq!(
                index.get_by_pre(lo),
                scan(|b| b.pre, lo, lo).first().copied()
            );
            assert_eq!(
                index.get_by_post(lo),
                scan(|b| b.post, lo, lo).first().copied()
            );

            for hi in 0..=last {
                assert_eq!(
                    index.range_by_pre(lo, hi).collect::<Vec<_>>(),
                    scan(|b| b.pre, lo, hi)
                );
                assert_eq!(
                    index.range_by_post(lo, hi).collect::<Vec<_>>(),
                    scan(|b| b.post, lo, hi)
                );
            }
        }
    }

    #[test]
    fn intersect_keeps_only_blocks_with_every_term() {
        let blocks = blocks_from("a b\n\na\n\nb c\n\na c\n\na b c\n\nb\n");
        let index = TermIndex::build(&blocks, TokenizerKind::Word);
        let find = |terms: &[&str]| {
            let terms: Vec<String> = terms.iter().map(ToString::to_string).collect();
            index.intersect(&terms)
        };

        assert_eq!(find(&["a", "b"]), [0, 4]);
        assert_eq!(find(&["b", "a"]), [0, 4]);
        assert_eq!(find(&["a", "c"]), [3, 4]);
        assert_eq!(find(&["c", "b", "a"]), [4]);
        assert_eq!(find(&["a"]), [0, 1, 3, 4]);
    }

    #[test]
    fn sections_stored_out_of_order_are_sorted_when_read() {
        let index = |by_pre| DocumentIndex {
            btree: BTreeIndex {
                by_pre,
                by_post: Vec::new(),
            },
            ..DocumentIndex::default()
        };
        let bytes = index(vec![(5, 0), (1, 1), (3, 2)]).to_bytes();
        let read = DocumentIndex::from_bytes(&bytes).unwrap();

        assert_eq!(read.btree.by_pre, [(1, 1), (3, 2), (5, 0)]);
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
            let blocks = crate::index::build_blocks(crate::block::DocumentId::new(0), &md.nodes);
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

#[cfg(test)]
mod golden {
    use super::*;
    use mq_markdown::Markdown;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Covers every section: block types, pre/post order, content keys, languages,
    /// heading depths and terms.
    fn sample() -> DocumentIndex {
        let md = Markdown::from_markdown_str("# Hi\n\nab\n\n```rust\nfn\n```\n").unwrap();
        let blocks = crate::index::build_blocks(crate::block::DocumentId::new(0), &md.nodes);
        DocumentIndex::build(&blocks, TokenizerKind::Word)
    }

    /// The layout is pinned above, so decoding and writing back must be lossless.
    #[test]
    fn a_decoded_index_writes_back_the_same_bytes() {
        let pinned = sample().to_bytes();
        let decoded = DocumentIndex::from_bytes(&pinned).unwrap();
        assert_eq!(decoded.to_bytes(), pinned);
        assert_eq!(decoded.hash.by_lang["rust"], [2]);
        assert_eq!(decoded.hash.by_depth[&1], [0]);
        assert_eq!(decoded.term.block_count, 3);
        assert!(DocumentIndex::from_bytes(&pinned[..pinned.len() - 1]).is_err());
    }

    #[test]
    fn index_bytes_are_pinned() {
        assert_eq!(
            hex(&sample().to_bytes()),
            "03000000000100000000000000010100000001000000020100000002000000030000000100000000000000020000000100000004000000020000000300000003000000010000000500000002000000060000000000000003000000f5d441b5075a980801000000020000006a9845b507449c080100000001000000dac35eb5075fba08010000000000000001000000040000007275737401000000020000000100000001010000000000000003000000020000006162010000000100000002000000666e01000000020000000200000068690100000000000000030000000300000000000000"
        );
    }
}
