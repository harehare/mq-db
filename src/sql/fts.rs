//! Full-text search state: tokenizer scopes and BM25 corpus stats.

use super::analysis::ident_value;
use super::engine::SqlEngine;
use super::external::{markdown_store, read_markdown_pattern};
use super::limits;
use crate::indexes::{TokenizerKind, for_each_token, tokenize};
use crate::{DocumentStore, MqdbError};
use rustc_hash::FxHashMap;
use sqlparser::ast::TableFactor;

const BM25_K1: f64 = 1.2;

const BM25_B: f64 = 0.75;

// `bm25()` corpus of FROM's first table.
thread_local! {
    pub(super) static BM25_CORPUS: std::cell::RefCell<Option<std::rc::Rc<Bm25Corpus>>> =
        const { std::cell::RefCell::new(None) };
}

// Per-alias overrides for joined tables.
thread_local! {
    pub(super) static QUERY_TABLE_BM25: std::cell::RefCell<FxHashMap<String, std::rc::Rc<Bm25Corpus>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

// Keyed by `DocumentStore` address: a name would collide across nested engines.
thread_local! {
    pub(super) static BM25_CACHE: std::cell::RefCell<FxHashMap<usize, std::rc::Rc<Bm25Corpus>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

// Whether the statement uses `bm25()`.
thread_local! {
    pub(super) static QUERY_HAS_BM25: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Tokenizer for `match`/`score`/`bm25`: FROM's first table by default, with
// per-alias overrides for joined tables.
thread_local! {
    pub(super) static QUERY_TOKENIZER: std::cell::Cell<TokenizerKind> =
        const { std::cell::Cell::new(TokenizerKind::Word) };
}

thread_local! {
    pub(super) static QUERY_TABLE_TOKENIZERS: std::cell::RefCell<FxHashMap<String, TokenizerKind>> =
        std::cell::RefCell::new(FxHashMap::default());
}

pub(super) fn query_tokenizer() -> TokenizerKind {
    QUERY_TOKENIZER.with(std::cell::Cell::get)
}

/// Restores `QUERY_TOKENIZER` on drop.
pub(super) struct TokenizerScope(TokenizerKind);

impl TokenizerScope {
    pub(super) fn set(new: TokenizerKind) -> Self {
        let prev = query_tokenizer();
        QUERY_TOKENIZER.with(|c| c.set(new));
        Self(prev)
    }
}

impl Drop for TokenizerScope {
    fn drop(&mut self) {
        QUERY_TOKENIZER.with(|c| c.set(self.0));
    }
}

/// RAII override of `QUERY_TABLE_TOKENIZERS`, restored on drop.
pub(super) struct TableTokenizersScope(FxHashMap<String, TokenizerKind>);

impl TableTokenizersScope {
    pub(super) fn set(new: FxHashMap<String, TokenizerKind>) -> Self {
        let prev = QUERY_TABLE_TOKENIZERS.with(|c| c.replace(new));
        Self(prev)
    }
}

impl Drop for TableTokenizersScope {
    fn drop(&mut self) {
        QUERY_TABLE_TOKENIZERS.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// RAII override of `BM25_CORPUS`, restored on drop.
pub(super) struct Bm25CorpusScope(Option<std::rc::Rc<Bm25Corpus>>);

impl Bm25CorpusScope {
    pub(super) fn set(new: Option<std::rc::Rc<Bm25Corpus>>) -> Self {
        let prev = BM25_CORPUS.with(|c| c.replace(new));
        Self(prev)
    }
}

impl Drop for Bm25CorpusScope {
    fn drop(&mut self) {
        BM25_CORPUS.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// RAII override of `QUERY_TABLE_BM25`, restored on drop.
pub(super) struct TableBm25Scope(FxHashMap<String, std::rc::Rc<Bm25Corpus>>);

impl TableBm25Scope {
    pub(super) fn set(new: FxHashMap<String, std::rc::Rc<Bm25Corpus>>) -> Self {
        let prev = QUERY_TABLE_BM25.with(|c| c.replace(new));
        Self(prev)
    }
}

impl Drop for TableBm25Scope {
    fn drop(&mut self) {
        QUERY_TABLE_BM25.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
    }
}

pub(super) struct Bm25Corpus {
    pub(super) n: u64,
    avgdl: f64,
    df: FxHashMap<String, u32>,
    pub(super) tokenizer: TokenizerKind,
    /// Tokens of the last scored query; `score` runs once per row with the
    /// same query.
    last_query: std::cell::RefCell<Option<(String, std::rc::Rc<Vec<String>>)>>,
}

impl Bm25Corpus {
    /// Counts one document at a time, keeping one lazy document loaded.
    pub(super) fn from_engine(engine: &SqlEngine<'_>) -> Result<Self, MqdbError> {
        let mut n: u64 = 0;
        let mut total_tokens: u64 = 0;
        let mut df: FxHashMap<String, u32> = FxHashMap::default();

        for i in 0..engine.store.documents().len() {
            limits::check()?;
            let view = engine.doc_view(i)?;
            let idx = view.index()?;
            n += u64::from(idx.term.block_count);
            total_tokens += idx.term.total_token_count;

            for (term, count) in idx.term.document_frequencies() {
                // `entry()` would allocate the key on every call.
                if let Some(slot) = df.get_mut(term) {
                    *slot += count;
                } else {
                    df.insert(term.to_string(), count);
                }
            }
        }

        let tokenizer = engine.store.tokenizer();
        let avgdl = if n == 0 {
            0.0
        } else {
            total_tokens as f64 / n as f64
        };
        Ok(Self {
            n,
            avgdl,
            df,
            tokenizer,
            last_query: std::cell::RefCell::new(None),
        })
    }

    fn query_tokens(&self, query: &str) -> std::rc::Rc<Vec<String>> {
        if let Some((q, tokens)) = self.last_query.borrow().as_ref()
            && q == query
        {
            return tokens.clone();
        }
        let tokens = std::rc::Rc::new(tokenize(query, self.tokenizer));
        *self.last_query.borrow_mut() = Some((query.to_string(), tokens.clone()));
        tokens
    }

    pub(super) fn score(&self, content: &str, query: &str) -> f64 {
        if self.n == 0 {
            return 0.0;
        }

        let query_tokens = self.query_tokens(query);
        // Count only the query terms.
        let mut counts = vec![0u32; query_tokens.len()];
        let mut dl_tokens = 0u32;
        for_each_token(content, self.tokenizer, |tok| {
            dl_tokens += 1;

            for (count, qt) in counts.iter_mut().zip(query_tokens.iter()) {
                if qt == tok {
                    *count += 1;
                }
            }
        });
        let dl = f64::from(dl_tokens);

        if dl == 0.0 {
            return 0.0;
        }

        query_tokens
            .iter()
            .zip(&counts)
            .map(|(qt, &count)| {
                let f = f64::from(count);

                if f == 0.0 {
                    return 0.0;
                }

                let df = f64::from(*self.df.get(qt.as_str()).unwrap_or(&0));
                let idf = ((self.n as f64 - df + 0.5) / (df + 0.5) + 1.0).ln();
                let numer = f * (BM25_K1 + 1.0);
                let denom = f + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / self.avgdl);
                idf * numer / denom
            })
            .sum()
    }
}

impl<'a> SqlEngine<'a> {
    /// Scratch store behind `read_markdown()`; `None` otherwise or if unreadable.
    fn markdown_relation_store(&self, factor: &TableFactor) -> Option<std::rc::Rc<DocumentStore>> {
        let pattern = read_markdown_pattern(factor)?;
        self.check_files_allowed("read_markdown").ok()?;
        markdown_store(&pattern).ok()
    }

    fn markdown_relation_corpus(
        &self,
        store: &DocumentStore,
    ) -> Result<std::rc::Rc<Bm25Corpus>, MqdbError> {
        let engine = SqlEngine::new(store)?;
        Ok(std::rc::Rc::new(Bm25Corpus::from_engine(&engine)?))
    }

    /// Tokenizer of FROM's first table, which may be an attached store.
    pub(super) fn tokenizer_for_from(
        &self,
        from: &[sqlparser::ast::TableWithJoins],
    ) -> TokenizerKind {
        if let Some(twj) = from.first()
            && let Some(store) = self.markdown_relation_store(&twj.relation)
        {
            return store.tokenizer();
        }
        if let Some(twj) = from.first()
            && let TableFactor::Table { name, .. } = &twj.relation
            && name.0.len() >= 2
        {
            let schema = ident_value(&name.0[name.0.len() - 2]).to_lowercase();

            if let Some(other) = self.store.attached.read().unwrap().get(schema.as_str()) {
                return other.tokenizer();
            }
        }
        self.store.tokenizer()
    }

    /// `alias -> TokenizerKind` for every table in `from`.
    pub(super) fn tokenizer_map_for_from(
        &self,
        from: &[sqlparser::ast::TableWithJoins],
    ) -> FxHashMap<String, TokenizerKind> {
        let mut map = FxHashMap::default();
        let mut add = |factor: &TableFactor| {
            let TableFactor::Table { name, alias, .. } = factor else {
                return;
            };
            let key = match alias {
                Some(a) => a.name.value.to_lowercase(),
                None => name.0.last().map(ident_value).unwrap_or("").to_lowercase(),
            };
            if let Some(store) = self.markdown_relation_store(factor) {
                map.insert(key, store.tokenizer());
                return;
            }

            let tokenizer = if name.0.len() >= 2 {
                let schema = ident_value(&name.0[name.0.len() - 2]).to_lowercase();
                self.store
                    .attached
                    .read()
                    .unwrap()
                    .get(schema.as_str())
                    .map(|other| other.tokenizer())
            } else {
                None
            }
            .unwrap_or_else(|| self.store.tokenizer());
            map.insert(key, tokenizer);
        };
        for twj in from {
            add(&twj.relation);

            for j in &twj.joins {
                add(&j.relation);
            }
        }

        map
    }

    /// Cached corpus for `schema` (`None` = this store).
    fn bm25_corpus_for_schema(
        &self,
        schema: Option<&str>,
    ) -> Result<std::rc::Rc<Bm25Corpus>, MqdbError> {
        let key = match schema {
            None => self.store as *const DocumentStore as usize,
            Some(schema) => {
                let guard = self.store.attached.read().unwrap();
                let other = guard
                    .get(schema)
                    .ok_or_else(|| MqdbError::SqlExec(format!("unknown database '{schema}'")))?;
                other as *const DocumentStore as usize
            }
        };
        if let Some(cached) = BM25_CACHE.with(|c| c.borrow().get(&key).cloned()) {
            return Ok(cached);
        }

        let corpus = match schema {
            None => std::rc::Rc::new(Bm25Corpus::from_engine(self)?),
            Some(schema) => {
                let guard = self.store.attached.read().unwrap();
                let other = guard
                    .get(schema)
                    .ok_or_else(|| MqdbError::SqlExec(format!("unknown database '{schema}'")))?;
                let engine = SqlEngine::new(other)?;
                std::rc::Rc::new(Bm25Corpus::from_engine(&engine)?)
            }
        };
        BM25_CACHE.with(|c| c.borrow_mut().insert(key, corpus.clone()));
        Ok(corpus)
    }

    /// Default corpus: that of FROM's first table.
    pub(super) fn bm25_corpus_for_from(
        &self,
        from: &[sqlparser::ast::TableWithJoins],
    ) -> Result<std::rc::Rc<Bm25Corpus>, MqdbError> {
        if let Some(twj) = from.first()
            && let Some(store) = self.markdown_relation_store(&twj.relation)
        {
            return self.markdown_relation_corpus(&store);
        }
        if let Some(twj) = from.first()
            && let TableFactor::Table { name, .. } = &twj.relation
            && name.0.len() >= 2
        {
            let schema = ident_value(&name.0[name.0.len() - 2]).to_lowercase();
            if self
                .store
                .attached
                .read()
                .unwrap()
                .contains_key(schema.as_str())
            {
                return self.bm25_corpus_for_schema(Some(&schema));
            }
        }
        self.bm25_corpus_for_schema(None)
    }

    /// `alias -> Bm25Corpus` for every table in `from`.
    pub(super) fn bm25_corpus_map_for_from(
        &self,
        from: &[sqlparser::ast::TableWithJoins],
    ) -> Result<FxHashMap<String, std::rc::Rc<Bm25Corpus>>, MqdbError> {
        let mut map = FxHashMap::default();
        let mut add = |factor: &TableFactor| -> Result<(), MqdbError> {
            let TableFactor::Table { name, alias, .. } = factor else {
                return Ok(());
            };
            let key = match alias {
                Some(a) => a.name.value.to_lowercase(),
                None => name.0.last().map(ident_value).unwrap_or("").to_lowercase(),
            };
            if let Some(store) = self.markdown_relation_store(factor) {
                map.insert(key, self.markdown_relation_corpus(&store)?);
                return Ok(());
            }

            let schema = if name.0.len() >= 2 {
                let s = ident_value(&name.0[name.0.len() - 2]).to_lowercase();
                self.store
                    .attached
                    .read()
                    .unwrap()
                    .contains_key(s.as_str())
                    .then_some(s)
            } else {
                None
            };
            map.insert(key, self.bm25_corpus_for_schema(schema.as_deref())?);
            Ok(())
        };
        for twj in from {
            add(&twj.relation)?;

            for j in &twj.joins {
                add(&j.relation)?;
            }
        }

        Ok(map)
    }
}
