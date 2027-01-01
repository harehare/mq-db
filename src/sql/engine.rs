//! `SqlEngine` and statement dispatch.

use super::aggregate::PERCENTILE_FRACTION;
use super::cancel::{CancelScope, CommitScope, cancelled};
use super::context::ContextScope;
use super::fts::BM25_CACHE;
use super::limits::{self, LimitScope, QueryLimits};
use super::memo::SubqueryMemo;
use super::output::QueryOutput;
use super::output::ok_result;
use super::parsed::{Kind, ParsedStatement, StatementClass};
use super::plan::expr_str_val;
use super::user_function::{self, Functions, UserFunction};
use super::value::Value;
use crate::indexes::{DocumentIndex, TokenizerKind};
use crate::stats;
use crate::store::lazy::DocView;
use crate::store::{Catalog, CatalogGuard, DatabaseAlias, DocumentVersion};
use crate::{DocumentStore, MqdbError};
use rustc_hash::{FxHashMap, FxHashSet};
use sqlparser::ast::{ObjectType, Statement, TransactionAccessMode, TransactionMode};
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Clears the BM25 corpora of the statement on drop.
struct Bm25CacheScope;

impl Drop for Bm25CacheScope {
    fn drop(&mut self) {
        BM25_CACHE.with(|c| c.borrow_mut().clear());
    }
}

/// The documents a statement reads, with the indexes `version` has none for.
pub(super) struct PinnedDocuments {
    version: Arc<DocumentVersion>,
    /// By position, of documents in memory.
    built_indexes: FxHashMap<usize, DocumentIndex>,
}

impl PinnedDocuments {
    fn new(version: Arc<DocumentVersion>, tokenizer: TokenizerKind) -> Self {
        let built_indexes = (0..version.documents.len())
            .filter(|&i| version.indexes[i].is_none() && !version.is_lazy_doc(i))
            .map(|i| {
                let index = DocumentIndex::build(&version.documents[i].blocks, tokenizer);
                (i, index)
            })
            .collect();

        Self {
            version,
            built_indexes,
        }
    }
}

impl Deref for PinnedDocuments {
    type Target = DocumentVersion;

    fn deref(&self) -> &DocumentVersion {
        &self.version
    }
}

/// Lets go of the statement's version on drop.
struct PinScope<'e>(&'e std::cell::RefCell<Option<Arc<Catalog>>>);

impl Drop for PinScope<'_> {
    fn drop(&mut self) {
        self.0.take();
    }
}

/// SQL engine over a [`DocumentStore`]; secondary indexes are built once per version
/// of the documents.
pub struct SqlEngine<'a> {
    pub(super) store: &'a DocumentStore,
    /// The documents this session saw when the last statement started.
    docs: std::cell::RefCell<Arc<PinnedDocuments>>,
    /// CTE scopes, one frame per nested query, searched innermost first.
    pub(super) cte_scopes: std::cell::RefCell<Vec<FxHashMap<String, std::rc::Rc<QueryOutput>>>>,
    /// CTEs (keyed by `Rc` address) read exactly once by their query, so the
    /// read can move the rows out; `true` once moved.
    pub(super) cte_single_use: std::cell::RefCell<FxHashMap<usize, bool>>,
    pub(super) view_stack: std::cell::RefCell<Vec<String>>,
    /// Results of the subqueries of each row loop running, innermost last.
    pub(super) subquery_memos: std::cell::RefCell<Vec<SubqueryMemo>>,
    /// Lazy documents the statement has read, so each counts once in the cache
    /// statistics.
    read_docs: std::cell::RefCell<FxHashSet<usize>>,
    cache_lookups: std::cell::Cell<(u64, u64)>,
    /// Identifies this engine as a transaction owner; `ThreadId` can't, since
    /// engines may share a thread or a session may move between threads.
    pub(super) session_id: u64,
    /// Set by [`Self::new`], whose session ends with the engine. Not a `Drop` impl,
    /// which would extend every caller's borrow of the store.
    pub(super) alive: Option<Arc<()>>,
    /// The version the running statement reads throughout.
    pub(super) pinned: std::cell::RefCell<Option<Arc<Catalog>>>,
    deny_files: bool,
    /// Most threads a scan may use; `None` for one per core.
    pub(super) threads: Option<usize>,
    pub(super) parallel_min_blocks: usize,
    functions: Functions,
    pub(super) limits: Option<QueryLimits>,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl<'a> SqlEngine<'a> {
    /// Builds the engine, reusing cached indexes where available. It has a session
    /// of its own: a transaction left open when it is dropped is rolled back.
    pub fn new(store: &'a DocumentStore) -> Result<Self, MqdbError> {
        let mut engine = Self::with_session(store, DocumentStore::new_session_id())?;
        engine.alive = Some(Arc::new(()));

        Ok(engine)
    }

    /// Like [`new`](Self::new), but runs as an existing session (see
    /// [`DocumentStore::new_session_id`]), so a transaction opened by one
    /// engine can be continued or rolled back by a later one. While it is open,
    /// changes by other sessions fail with [`MqdbError::Busy`].
    pub fn with_session(store: &'a DocumentStore, session_id: u64) -> Result<Self, MqdbError> {
        let docs = PinnedDocuments::new(store.documents_for(session_id), store.tokenizer());
        Ok(Self {
            store,
            docs: std::cell::RefCell::new(Arc::new(docs)),
            cte_scopes: std::cell::RefCell::new(Vec::new()),
            cte_single_use: std::cell::RefCell::new(FxHashMap::default()),
            view_stack: std::cell::RefCell::new(Vec::new()),
            subquery_memos: Default::default(),
            read_docs: Default::default(),
            cache_lookups: Default::default(),
            session_id,
            alive: None,
            pinned: Default::default(),
            deny_files: false,
            threads: None,
            parallel_min_blocks: super::parallel_scan::MIN_PARALLEL_BLOCKS,
            functions: Functions::default(),
            limits: None,
            cancel: None,
        })
    }

    /// Refuses anything that reads or writes files named in SQL, for servers
    /// running remote SQL.
    #[must_use]
    pub fn deny_files(mut self) -> Self {
        self.deny_files = true;
        self
    }

    /// Bound the time, intermediate rows and text of each statement.
    #[must_use]
    pub fn with_limits(mut self, limits: QueryLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Makes statements fail soon after `flag` becomes true. A change is aborted
    /// only before it is applied, so it is never half applied; once applying has
    /// started it runs to the end and succeeds.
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

    /// The documents the statement reads.
    pub(super) fn docs(&self) -> Arc<PinnedDocuments> {
        Arc::clone(&self.docs.borrow())
    }

    /// Follows the session to other documents, as when its transaction has ended.
    fn pin_documents(&self) {
        let version = self.store.documents_for(self.session_id);

        if !Arc::ptr_eq(&version, &self.docs.borrow().version) {
            let docs = PinnedDocuments::new(version, self.store.tokenizer());
            *self.docs.borrow_mut() = Arc::new(docs);
        }
    }

    /// Document `i` of `docs`, whose blocks and index are read from disk on first use if
    /// the store is lazy.
    pub(super) fn doc_view<'d>(
        &self,
        docs: &'d PinnedDocuments,
        i: usize,
    ) -> Result<DocView<'d>, MqdbError> {
        if docs.is_unloaded_doc(i) {
            return Err(MqdbError::Storage(
                "blocks are not loaded; call `DocumentStore::load_all_blocks` first".into(),
            ));
        }

        let doc = &docs.documents[i];
        let index = docs.indexes[i]
            .as_deref()
            .filter(|_| !docs.is_lazy_doc(i))
            .or_else(|| docs.built_indexes.get(&i));

        match index {
            Some(index) => Ok(DocView::Resident { doc, index }),
            None => {
                let (view, cached) = docs.lazy_view(i, self.store.tokenizer())?;

                if self.read_docs.borrow_mut().insert(i) {
                    let (hits, misses) = self.cache_lookups.get();
                    self.cache_lookups
                        .set((hits + u64::from(cached), misses + u64::from(!cached)));
                }

                Ok(view)
            }
        }
    }

    /// The tables, views and vector indexes the statement reads.
    pub(super) fn catalog(&self) -> Arc<Catalog> {
        let pinned = self.pinned.borrow().clone();
        pinned.unwrap_or_else(|| self.store.catalog_for(self.session_id))
    }

    /// Starts a change: keeps other writers out while the guard lives, and returns
    /// the version to change and pass to [`DocumentStore::store_catalog`]. The rest
    /// of the statement reads the version it was copied from.
    pub(super) fn start_change(&self) -> Result<(CatalogGuard<'a>, Catalog), MqdbError> {
        let guard = self.store.lock_catalog(self.session_id)?;
        let current = self.store.catalog_for(self.session_id);
        let next = Catalog::clone(&current);

        *self.pinned.borrow_mut() = Some(current);
        Ok((guard, next))
    }

    pub(super) fn store_change(&self, next: Catalog) -> Result<(), MqdbError> {
        self.store.store_catalog(self.session_id, next)
    }

    /// Most threads one statement may filter blocks or compare vectors with; `1` keeps it on the
    /// calling thread. The default is one per core.
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads.max(1));
        self
    }

    /// Scans in parallel however small the store is.
    #[cfg(test)]
    pub(super) fn parallel_always(mut self) -> Self {
        self.parallel_min_blocks = 1;
        self
    }

    /// Adds the scalar function `name` of `args` arguments for the statements of
    /// this engine. It should depend on its arguments only, and may run on several
    /// threads. Views and column defaults cannot call it.
    ///
    /// ```
    /// # use mq_db::{DocumentStore, SqlEngine, Value};
    /// # let store = DocumentStore::new();
    /// let engine = SqlEngine::new(&store)?.with_function("twice", 1, |args| {
    ///     args[0].as_i64().map_or(Value::Null, |n| Value::Int(n.saturating_mul(2)))
    /// })?;
    /// assert_eq!(engine.execute("SELECT twice(21)")?.rows[0][0], Value::Int(42));
    /// # Ok::<(), mq_db::MqdbError>(())
    /// ```
    pub fn with_function(
        mut self,
        name: &str,
        args: usize,
        body: impl Fn(&[Value]) -> Value + Send + Sync + 'static,
    ) -> Result<Self, MqdbError> {
        let name = user_function::checked_name(name)?;
        let body = Arc::new(body);
        Arc::make_mut(&mut self.functions).insert(name, UserFunction { args, body });
        Ok(self)
    }

    /// [`ParsedStatement::parse`] that also knows the registered functions.
    pub fn prepare(&self, sql: &str) -> Result<ParsedStatement, MqdbError> {
        ParsedStatement::parse_with(sql, &self.functions)
    }

    /// Execute a SQL statement against the store.
    pub fn execute(&self, sql: &str) -> Result<QueryOutput, MqdbError> {
        self.execute_parsed(&self.prepare(sql)?)
    }

    /// Runs a prepared statement, replacing `$1`, `$2`, ... with `params`. Prepare
    /// once with [`ParsedStatement::parse`] to skip parsing on every call.
    ///
    /// ```
    /// # use mq_db::{DocumentStore, ParsedStatement, SqlEngine, Value};
    /// # let store = DocumentStore::new();
    /// let engine = SqlEngine::new(&store)?;
    /// let stmt = ParsedStatement::parse("SELECT $1 + 1")?;
    /// let out = engine.execute_with(&stmt, &[Value::Int(2)])?;
    /// assert_eq!(out.rows[0][0], Value::Int(3));
    /// # Ok::<(), mq_db::MqdbError>(())
    /// ```
    pub fn execute_with(
        &self,
        stmt: &ParsedStatement,
        params: &[Value],
    ) -> Result<QueryOutput, MqdbError> {
        // With nothing to bind, a placeholder left in the statement is still refused.
        self.execute_parsed(&stmt.bind_values(params)?)
    }

    /// [`execute`](Self::execute) for an already parsed statement.
    pub fn execute_parsed(&self, parsed: &ParsedStatement) -> Result<QueryOutput, MqdbError> {
        // A statement run by another one shares its version.
        let outermost = self.pinned.borrow().is_none();

        if outermost {
            *self.pinned.borrow_mut() = Some(self.store.catalog_for(self.session_id));
            self.pin_documents();
        }

        let _pin = outermost.then_some(PinScope(&self.pinned));
        self.read_docs.borrow_mut().clear();
        let _commit_scope = CommitScope::enter();
        let _cancel_scope = self
            .cancel
            .as_ref()
            .map(|f| CancelScope::enter(Arc::clone(f)));
        let result = self.execute_scoped(parsed);
        let (hits, misses) = self.cache_lookups.take();
        stats::DOC_CACHE_HITS.fetch_add(hits, Ordering::Relaxed);
        stats::DOC_CACHE_MISSES.fetch_add(misses, Ordering::Relaxed);
        // Changes check at their commit point instead.
        if parsed.class() == StatementClass::Read && cancelled() {
            return Err(MqdbError::SqlExec("query cancelled".into()));
        }

        result
    }

    fn execute_scoped(&self, parsed: &ParsedStatement) -> Result<QueryOutput, MqdbError> {
        // Reads too: memory may hold rows that a reopen would not.
        self.store.check_commit_certain()?;
        let _limit_scope = self.limits.map(LimitScope::enter);
        let _file_scope = super::external::MarkdownQueryScope::enter();

        for call in &parsed.user_functions {
            call.check(&self.functions)?;
        }

        let _tokenizer_scope = ContextScope::enter(|c| {
            c.tokenizer = self.store.tokenizer();
            c.functions = Arc::clone(&self.functions);
        });
        let (stmt, facts) = match &parsed.kind {
            Kind::Meta(text) => return self.exec_meta(text),
            Kind::Sql(stmt, facts) => (stmt.as_ref(), facts),
        };

        // Up front: a row path that evaluates nothing would let a view save it.
        if facts.bad_percentile {
            return Err(MqdbError::SqlExec(PERCENTILE_FRACTION.into()));
        }

        let _bm25_cache = Bm25CacheScope;
        let _facts_scope = ContextScope::enter(|c| {
            c.has_bm25 = facts.uses_bm25;
            c.needs = facts.needs;
            c.columns.clone_from(&facts.referenced);
        });

        match stmt {
            Statement::Query(q) => self.exec_query(q).and_then(limits::check_result),
            Statement::CreateTable(ct) => self.exec_create_table(ct),
            Statement::AlterTable(alter) => self.exec_alter_table(alter),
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
            Statement::Pragma { .. } if parsed.is_integrity_check() => {
                let path = self.store.backing_path().ok_or_else(|| {
                    MqdbError::SqlExec(
                        "PRAGMA integrity_check needs a store opened from a file".into(),
                    )
                })?;
                super::pragma::report_rows(path)
            }
            Statement::Vacuum(_) => Err(MqdbError::SqlExec(
                "VACUUM is a CLI command, not a SQL statement here — run `mq-db vacuum --db <path>`".into(),
            )),
            // Every isolation level is met, as transactions are serializable.
            Statement::StartTransaction { modes, .. } => {
                let read_only = TransactionMode::AccessMode(TransactionAccessMode::ReadOnly);
                let alive = self.alive.as_ref();

                if modes.contains(&read_only) {
                    self.store.begin_read_transaction(self.session_id, alive)?;
                } else {
                    self.store.begin_transaction(self.session_id, alive)?;
                }

                Ok(ok_result())
            }
            Statement::Commit { .. } => {
                self.store.commit_transaction(self.session_id)?;
                Ok(ok_result())
            }
            Statement::Rollback {
                savepoint: Some(name),
                ..
            } => {
                self.store
                    .roll_back_tables_to(self.session_id, &name.value)?;
                Ok(ok_result())
            }
            Statement::Rollback { .. } => {
                self.store.rollback_transaction_tables_only(self.session_id)?;
                Ok(ok_result())
            }
            Statement::Savepoint { name } => {
                self.store.add_savepoint(self.session_id, &name.value)?;
                Ok(ok_result())
            }
            Statement::ReleaseSavepoint { name } => {
                self.store.release_savepoint(self.session_id, &name.value)?;
                Ok(ok_result())
            }
            Statement::AttachDatabase {
                schema_name,
                database_file_name,
                ..
            } => {
                self.check_files_allowed("ATTACH DATABASE")?;
                self.store
                    .check_not_read_only(self.session_id, "attach a database")?;
                let path = expr_str_val(database_file_name).ok_or_else(|| {
                    MqdbError::SqlExec(
                        "ATTACH DATABASE: file path must be a string literal".into(),
                    )
                })?;
                let alias = DatabaseAlias::parse(&schema_name.value)?;
                super::limits::commit_point()?;
                self.store.attach(alias, std::path::Path::new(&path))?;
                Ok(ok_result())
            }
            _ => Err(MqdbError::SqlExec(
                "unsupported statement; supported: SELECT, COPY ... TO, CREATE TABLE, ALTER TABLE ... ADD COLUMN, INSERT INTO, UPDATE, DELETE, DROP TABLE, CREATE VIEW, DROP VIEW, CREATE INDEX, DROP INDEX, ATTACH DATABASE, DETACH, DESC, SHOW TABLES, SHOW INDEXES, EXPLAIN, BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE, PRAGMA integrity_check".into(),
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
