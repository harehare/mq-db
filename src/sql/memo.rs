//! Reuse of correlated subquery results between the rows of one loop.

use super::analysis::collect_subqueries;
use super::engine::SqlEngine;
use super::function::function_name;
use super::output::QueryOutput;
use super::value::Value;
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::{Expr, Query, visit_expressions};
use std::fmt::Write;
use std::ops::ControlFlow;
use std::rc::Rc;

/// Bounds the approximate bytes of the queries and results a loop keeps.
const MAX_KEPT_BYTES: usize = 128 << 20;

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

        if let Some(memo) = self.subquery_memos.borrow_mut().last_mut()
            && !memo.volatile
        {
            let size = kept_size(&query, &out);

            if memo.kept + size <= MAX_KEPT_BYTES {
                memo.kept += size;
                memo.results.insert(query, Rc::clone(&out));
            }
        }

        Ok(out)
    }
}

/// The approximate bytes that keeping `out` under `query` holds.
fn kept_size(query: &Query, out: &QueryOutput) -> usize {
    struct Len(usize);

    impl Write for Len {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }

    // The query's text stands in for the literals bound into it.
    let mut key = Len(size_of::<Query>());
    let _ = write!(key, "{query}");
    let cells: usize = out
        .rows
        .iter()
        .flatten()
        .map(|v| size_of::<Value>() + v.as_str().map_or(0, str::len))
        .sum();

    key.0 + cells + out.rows.len() * size_of::<Vec<Value>>()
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;

    #[test]
    fn kept_size_counts_text_in_the_key_and_the_result() {
        let long = "x".repeat(100_000);
        let query = |sql: &str| {
            *Parser::new(&GenericDialect {})
                .try_with_sql(sql)
                .unwrap()
                .parse_query()
                .unwrap()
        };
        let out = |text: &str| QueryOutput {
            columns: vec!["v".into()],
            rows: vec![vec![Value::str(text)]],
        };
        let short = query("SELECT 'a'");

        assert!(kept_size(&short, &out(&long)) > long.len());
        assert!(kept_size(&query(&format!("SELECT '{long}'")), &out("a")) > long.len());
    }
}
