//! The state of the statement being run, for code that takes no engine, such as
//! scalar functions.

use super::fts::Bm25Corpus;
use super::rows::{ColumnNeeds, ReferencedColumns};
use super::user_function::Functions;
use crate::indexes::TokenizerKind;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct QueryContext {
    /// For `match`/`score`/`bm25`: that of `FROM`'s first table.
    pub(super) tokenizer: TokenizerKind,
    /// Overrides of `tokenizer` by table alias.
    pub(super) table_tokenizers: Arc<FxHashMap<String, TokenizerKind>>,
    pub(super) bm25: Option<Rc<Bm25Corpus>>,
    pub(super) table_bm25: Rc<FxHashMap<String, Rc<Bm25Corpus>>>,
    /// Whether the statement uses `bm25()`.
    pub(super) has_bm25: bool,
    /// Everything outside a statement, so no query is given a placeholder.
    pub(super) needs: ColumnNeeds,
    /// `None` unless the statement is a `SELECT` whose columns are all named,
    /// so the rows joined may be cut down to them.
    pub(super) columns: Option<ReferencedColumns>,
    /// Those registered with the engine running the statement.
    pub(super) functions: Functions,
}

impl Default for QueryContext {
    fn default() -> Self {
        Self {
            tokenizer: TokenizerKind::Word,
            table_tokenizers: Arc::default(),
            bm25: None,
            table_bm25: Rc::default(),
            has_bm25: false,
            needs: ColumnNeeds::ALL,
            columns: None,
            functions: Functions::default(),
        }
    }
}

thread_local! {
    static CONTEXT: RefCell<QueryContext> = RefCell::new(QueryContext::default());
}

/// Reads the context. `f` must not enter a [`ContextScope`].
pub(super) fn with<R>(f: impl FnOnce(&QueryContext) -> R) -> R {
    CONTEXT.with(|c| f(&c.borrow()))
}

pub(super) fn tokenizer() -> TokenizerKind {
    with(|c| c.tokenizer)
}

/// Changes the context until dropped. Scopes must be dropped in reverse order.
pub(super) struct ContextScope(QueryContext);

impl ContextScope {
    pub(super) fn enter(change: impl FnOnce(&mut QueryContext)) -> Self {
        CONTEXT.with(|c| {
            let previous = c.borrow().clone();
            change(&mut c.borrow_mut());
            Self(previous)
        })
    }
}

impl Drop for ContextScope {
    fn drop(&mut self) {
        CONTEXT.with(|c| std::mem::swap(&mut *c.borrow_mut(), &mut self.0));
    }
}
