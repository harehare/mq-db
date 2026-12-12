//! `SqlEngine` and statement dispatch.

use super::cancel::{CancelScope, cancelled};
use super::fts::{BM25_CACHE, QUERY_HAS_BM25, QUERY_TOKENIZER};
use super::limits::{LimitScope, QueryLimits};
use super::output::QueryOutput;
use super::parsed::{Kind, ParsedStatement, StatementClass};
use super::plan::expr_str_val;
use super::rows::{ColumnNeeds, QUERY_NEEDS, ok_result};
use crate::indexes::{DocumentIndex, TokenizerKind};
use crate::store::DatabaseAlias;
use crate::store::lazy::DocView;
use crate::{DocumentStore, MqdbError};
use rustc_hash::FxHashMap;
use sqlparser::ast::{ObjectType, Statement};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Custom SQL execution engine backed by a [`DocumentStore`] reference.
///
/// Secondary indexes are built once on construction (O(n) in total block count)
/// and reused for every query. Commands that do not create a `SqlEngine`
/// (mq, list, show, stats …) pay no index-construction cost.
pub struct SqlEngine<'a> {
    pub(super) store: &'a DocumentStore,
    /// One `DocumentIndex` per resident document, in the same order as
    /// `store.documents()`; `None` for a document the store loads on demand
    /// (see [`Self::doc_view`]). Borrowed from the store when it has them
    /// cached, so no clone per engine.
    pub(super) indexes: Vec<Option<std::borrow::Cow<'a, DocumentIndex>>>,
    /// Stack of CTE scopes from `WITH` clauses, one frame per nested
    /// `exec_query` call. Looked up innermost-first so a nested subquery's
    /// own `WITH` shadows an outer CTE of the same name.
    pub(super) cte_scopes: std::cell::RefCell<Vec<FxHashMap<String, std::rc::Rc<QueryOutput>>>>,
    /// CTEs (keyed by `Rc` address) read exactly once by their query, so the
    /// read can move the rows out; `true` once moved.
    pub(super) cte_single_use: std::cell::RefCell<FxHashMap<usize, bool>>,
    pub(super) view_stack: std::cell::RefCell<Vec<String>>,
    /// Identifies this engine as a transaction owner; `ThreadId` can't, since
    /// engines may share a thread or a session may move between threads.
    pub(super) session_id: u64,
    deny_files: bool,
    limits: Option<QueryLimits>,
    cancel: Option<Arc<AtomicBool>>,
}

impl<'a> SqlEngine<'a> {
    /// Build the engine and its secondary indexes.
    ///
    /// Uses cached indexes from [`DocumentStore::load_all_indexes`] when
    /// available (O(1) per document); otherwise rebuilds from blocks (O(n)).
    pub fn new(store: &'a DocumentStore) -> Result<Self, MqdbError> {
        Self::with_session(store, DocumentStore::new_session_id())
    }

    /// Like [`new`](Self::new), but runs as an existing session (see
    /// [`DocumentStore::new_session_id`]), so a transaction opened by one
    /// engine can be continued or rolled back by a later one.
    pub fn with_session(store: &'a DocumentStore, session_id: u64) -> Result<Self, MqdbError> {
        let indexes = store
            .documents()
            .iter()
            .enumerate()
            .map(|(i, doc)| {
                if store.is_lazy_doc(i) {
                    return None;
                }
                Some(match store.get_doc_index(i) {
                    Some(idx) => std::borrow::Cow::Borrowed(idx),
                    None => std::borrow::Cow::Owned(DocumentIndex::build(
                        &doc.blocks,
                        store.tokenizer(),
                    )),
                })
            })
            .collect();
        Ok(Self {
            store,
            indexes,
            cte_scopes: std::cell::RefCell::new(Vec::new()),
            cte_single_use: std::cell::RefCell::new(FxHashMap::default()),
            view_stack: std::cell::RefCell::new(Vec::new()),
            session_id,
            deny_files: false,
            limits: None,
            cancel: None,
        })
    }

    /// Refuse every operation that reads or writes files named in SQL
    /// (`read_csv`/`read_json`/`read_markdown`, `COPY ... TO 'file'`,
    /// `ATTACH DATABASE`), however execution reaches it: nested queries,
    /// `SUMMARIZE` and saved views included. For servers running SQL from
    /// remote clients.
    #[must_use]
    pub fn deny_files(mut self) -> Self {
        self.deny_files = true;
        self
    }

    /// Bound the time and intermediate rows of each statement.
    #[must_use]
    pub fn with_limits(mut self, limits: QueryLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Makes read statements fail soon after `flag` becomes true. Statements
    /// that change data ignore it, so a change is never half applied.
    #[must_use]
    pub fn cancel_on(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    pub(super) fn check_files_allowed(&self, what: &str) -> Result<(), MqdbError> {
        if self.deny_files {
            return Err(MqdbError::SqlExec(format!(
                "{what}: file access is disabled for this connection"
            )));
        }
        Ok(())
    }

    /// Document `i` with its blocks and index, reading them from disk first
    /// if the store is lazy.
    pub(super) fn doc_view(&self, i: usize) -> Result<DocView<'_>, MqdbError> {
        let doc = &self.store.documents()[i];
        match &self.indexes[i] {
            Some(index) => Ok(DocView::Resident { doc, index }),
            None => Ok(DocView::Lazy {
                doc,
                data: self.store.load_lazy_doc(i)?,
            }),
        }
    }

    /// Every document's view, loading all of them (for corpus-wide statistics).
    pub(super) fn all_doc_views(&self) -> Result<Vec<DocView<'_>>, MqdbError> {
        (0..self.store.documents().len())
            .map(|i| self.doc_view(i))
            .collect()
    }

    /// Execute a SQL statement against the store.
    pub fn execute(&self, sql: &str) -> Result<QueryOutput, MqdbError> {
        self.execute_parsed(&ParsedStatement::parse(sql)?)
    }

    /// [`execute`](Self::execute) for an already parsed statement.
    pub fn execute_parsed(&self, parsed: &ParsedStatement) -> Result<QueryOutput, MqdbError> {
        let _cancel_scope = self
            .cancel
            .as_ref()
            .filter(|_| parsed.class() == StatementClass::Read)
            .map(|f| CancelScope::enter(Arc::clone(f)));
        let result = self.execute_scoped(parsed);
        if cancelled() {
            return Err(MqdbError::SqlExec("query cancelled".into()));
        }
        result
    }

    fn execute_scoped(&self, parsed: &ParsedStatement) -> Result<QueryOutput, MqdbError> {
        // A nested engine (e.g. `read_markdown()`'s scratch store) must not
        // leave its tokenizer behind for the rest of the outer query.
        struct TokenizerRestore(TokenizerKind);
        impl Drop for TokenizerRestore {
            fn drop(&mut self) {
                QUERY_TOKENIZER.with(|c| c.set(self.0));
            }
        }
        let _limit_scope = self.limits.map(LimitScope::enter);
        let _tokenizer_guard = TokenizerRestore(QUERY_TOKENIZER.with(std::cell::Cell::get));
        QUERY_TOKENIZER.with(|c| c.set(self.store.tokenizer()));
        let (stmt, facts) = match &parsed.kind {
            Kind::Meta(text) => return self.exec_meta(text),
            Kind::Sql(stmt, facts) => (stmt.as_ref(), facts),
        };

        struct Bm25QueryScope(bool);
        impl Drop for Bm25QueryScope {
            fn drop(&mut self) {
                QUERY_HAS_BM25.with(|c| c.set(self.0));
                BM25_CACHE.with(|c| c.borrow_mut().clear());
            }
        }
        let prev_has_bm25 = QUERY_HAS_BM25.with(std::cell::Cell::get);
        QUERY_HAS_BM25.with(|c| c.set(facts.uses_bm25));
        let _bm25_guard = Bm25QueryScope(prev_has_bm25);
        let _markdown_scope = super::external::MarkdownQueryScope::enter();

        struct ColumnNeedsScope(ColumnNeeds);
        impl Drop for ColumnNeedsScope {
            fn drop(&mut self) {
                QUERY_NEEDS.with(|c| c.set(self.0));
            }
        }
        let prev_needs = QUERY_NEEDS.with(std::cell::Cell::get);
        QUERY_NEEDS.with(|c| c.set(facts.needs));
        let _needs_guard = ColumnNeedsScope(prev_needs);

        match stmt {
            Statement::Query(q) => self.exec_query(q),
            Statement::CreateTable(ct) => self.exec_create_table(ct),
            Statement::Insert(ins) => self.exec_insert(ins),
            Statement::Update(update) => self.exec_update(update),
            Statement::Delete(delete) => self.exec_delete(delete),
            Statement::Drop {
                object_type: ObjectType::Table,
                names,
                if_exists,
                ..
            } => self.exec_drop_tables(names, *if_exists),
            Statement::Drop {
                object_type: ObjectType::View,
                names,
                if_exists,
                ..
            } => self.exec_drop_views(names, *if_exists),
            Statement::Drop {
                object_type: ObjectType::Index,
                names,
                if_exists,
                ..
            } => self.exec_drop_indexes(names, *if_exists),
            Statement::CreateIndex(ci) => self.exec_create_index(ci),
            Statement::CreateView(cv) => self.exec_create_view(cv),
            Statement::Explain {
                analyze, statement, ..
            } => self.exec_explain(*analyze, statement),
            Statement::Copy {
                source,
                to,
                target,
                options,
                ..
            } => self.exec_copy(source, *to, target, options),
            Statement::Vacuum(_) => Err(MqdbError::SqlExec(
                "VACUUM is a CLI command, not a SQL statement here — run `mq-db vacuum --db <path>`".into(),
            )),
            Statement::StartTransaction { .. } => {
                self.store.begin_transaction(self.session_id)?;
                Ok(ok_result())
            }
            Statement::Commit { .. } => {
                self.store.commit_transaction()?;
                Ok(ok_result())
            }
            Statement::Rollback { .. } => {
                self.store.rollback_transaction_tables_only()?;
                Ok(ok_result())
            }
            Statement::AttachDatabase {
                schema_name,
                database_file_name,
                ..
            } => {
                self.check_files_allowed("ATTACH DATABASE")?;
                let path = expr_str_val(database_file_name).ok_or_else(|| {
                    MqdbError::SqlExec(
                        "ATTACH DATABASE: file path must be a string literal".into(),
                    )
                })?;
                let alias = DatabaseAlias::parse(&schema_name.value)?;
                self.store.attach(alias, std::path::Path::new(&path))?;
                Ok(ok_result())
            }
            _ => Err(MqdbError::SqlExec(
                "unsupported statement; supported: SELECT, COPY ... TO, CREATE TABLE, INSERT INTO, UPDATE, DELETE, DROP TABLE, CREATE VIEW, DROP VIEW, CREATE INDEX ... USING hnsw, DROP INDEX, ATTACH DATABASE, DETACH, DESC, SHOW TABLES, SHOW INDEXES, EXPLAIN, BEGIN, COMMIT, ROLLBACK".into(),
            )),
        }
    }

    fn exec_meta(&self, trimmed: &str) -> Result<QueryOutput, MqdbError> {
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("DESC ") || upper.starts_with("DESCRIBE ") {
            let name = trimmed
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_lowercase();
            return self.exec_desc(&name);
        }
        if let Some(target) = upper.strip_prefix("SUMMARIZE ").map(|_| &trimmed[10..]) {
            return self.exec_summarize(target);
        }
        if upper == "SHOW TABLES" {
            return self.exec_show_tables();
        }
        if upper == "SHOW INDEXES" || upper == "SHOW INDEX" {
            return self.exec_show_indexes();
        }
        self.exec_detach(trimmed)
    }
}
