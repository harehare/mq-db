//! Reuse of correlated subquery results between the rows of one loop.

use super::analysis::collect_subqueries;
use super::engine::SqlEngine;
use super::function::function_name;
use super::output::QueryOutput;
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::{Expr, Query, visit_expressions};
use std::ops::ControlFlow;
use std::rc::Rc;

/// Bounds the cells, plus one per result, that a loop keeps.
const MAX_KEPT: usize = 1_000_000;

/// Results by subquery, with the outer row's values already substituted.
#[derive(Default)]
pub(super) struct SubqueryMemo {
    results: FxHashMap<Query, Rc<QueryOutput>>,
    kept: usize,
    volatile: bool,
}

/// Ends the innermost loop's memo on drop.
pub(super) struct MemoScope<'s, 'a>(&'s SqlEngine<'a>);

impl Drop for MemoScope<'_, '_> {
    fn drop(&mut self) {
        self.0.subquery_memos.borrow_mut().pop();
    }
}

impl<'a> SqlEngine<'a> {
    /// Starts reusing results for a loop that resolves `exprs` against each row.
    pub(super) fn memoize_subqueries<'e>(
        &self,
        exprs: impl IntoIterator<Item = &'e Expr>,
    ) -> MemoScope<'_, 'a> {
        self.subquery_memos.borrow_mut().push(SubqueryMemo {
            volatile: exprs.into_iter().any(is_volatile),
            ..Default::default()
        });
        MemoScope(self)
    }

    /// Runs a subquery bound to an outer row, or reuses its result.
    pub(super) fn exec_bound_subquery(&self, query: Query) -> Result<Rc<QueryOutput>, MqdbError> {
        if let Some(memo) = self.subquery_memos.borrow().last()
            && let Some(out) = memo.results.get(&query)
        {
            return Ok(Rc::clone(out));
        }

        let out = Rc::new(self.exec_query(&query)?);

        if let Some(memo) = self.subquery_memos.borrow_mut().last_mut() {
            let size = 1 + out.rows.len() * out.columns.len().max(1);

            if !memo.volatile && memo.kept + size <= MAX_KEPT {
                memo.kept += size;
                memo.results.insert(query, Rc::clone(&out));
            }
        }

        Ok(out)
    }
}

/// Whether a subquery of `expr` may give another result each time it runs.
fn is_volatile(expr: &Expr) -> bool {
    let mut subqueries = Vec::new();
    collect_subqueries(expr, &mut subqueries);

    subqueries.into_iter().any(|q| {
        visit_expressions(q, |e| match e {
            Expr::Function(f) if function_name(f).eq_ignore_ascii_case("random") => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        })
        .is_break()
    })
}
