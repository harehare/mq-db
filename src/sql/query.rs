//! `SELECT` execution: CTEs, set expressions and subqueries.

use super::aggregate::{
    AggPlan, Projector, group_by_of, has_aggregate, projection_columns, resolve_order_expr_alias,
};
use super::analysis::{
    collect_subqueries, expr_has_subquery, validate_expr_columns, validate_projection_columns,
    value_to_expr,
};
use super::compiled::CompiledExpr;
use super::engine::SqlEngine;
use super::expr::{eval_expr, retain_matching};
use super::external::table_factor_ident;
use super::fts::{
    Bm25CorpusScope, QUERY_HAS_BM25, TableBm25Scope, TableTokenizersScope, TokenizerScope,
};
use super::output::QueryOutput;
use super::plan::{candidate_hints_for_where, from_names_unshadowed_blocks};
use super::result_ops::{
    TopK, apply_limit_offset, apply_order_by_exprs, combine_set_operation, limit_expr_of,
    limit_offset_counts, offset_expr_of, unwrap_nested,
};
use super::rewrite::{fold_constants, substitute_outer_refs_query};
use super::rows::{ident_value, qualified_block_columns};
use super::value::{Row, Value, ValueKey, row_key};
use super::window;
use crate::MqdbError;
use crate::indexes::IndexHint;
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, InTarget, OrderByExpr,
    OrderByKind, Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, TableFactor,
    TableWithJoins, Value as SqlValue, Values,
};
use std::ops::ControlFlow;
use std::sync::Arc;

const MAX_RECURSIVE_CTE_ITERATIONS: usize = 10_000;

fn select_references_table(select: &Select, name: &str) -> bool {
    select.from.iter().any(|twj| {
        table_factor_ident(&twj.relation).as_deref() == Some(name)
            || twj
                .joins
                .iter()
                .any(|j| table_factor_ident(&j.relation).as_deref() == Some(name))
    })
}

/// CTEs of `query` whose only reference anywhere is one plain table in the
/// top-level `FROM` of a single-`SELECT` body, which runs once per `WITH`
/// materialisation, so that read may take the rows. A name any saved view
/// mentions is excluded: the view body resolves it against the same scopes.
fn single_use_ctes(query: &Query, views: &FxHashMap<String, String>) -> Vec<String> {
    use sqlparser::ast::visit_relations;
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Vec::new();
    };
    let Some(with) = &query.with else {
        return Vec::new();
    };
    let view_text: Vec<String> = views.values().map(|v| v.to_lowercase()).collect();
    let mut refs: FxHashMap<String, usize> = FxHashMap::default();
    let _ = visit_relations(query, |name| {
        if let Some(last) = name.0.last() {
            *refs.entry(ident_value(last).to_lowercase()).or_insert(0) += 1;
        }
        ControlFlow::<()>::Continue(())
    });
    with.cte_tables
        .iter()
        .map(|c| c.alias.name.value.to_lowercase())
        .filter(|name| {
            refs.get(name) == Some(&1)
                && !view_text.iter().any(|v| v.contains(name.as_str()))
                && select.from.iter().any(|twj| {
                    std::iter::once(&twj.relation)
                        .chain(twj.joins.iter().map(|j| &j.relation))
                        .any(|f| {
                            matches!(f, TableFactor::Table { args: None, .. })
                                && table_factor_ident(f).as_deref() == Some(name)
                        })
                })
        })
        .collect()
}

/// Renames `out`'s columns to `aliases` (`WITH name(a, b) AS ...`); no-op if empty.
fn apply_column_aliases(
    name: &str,
    out: &mut QueryOutput,
    aliases: &[String],
) -> Result<(), MqdbError> {
    if aliases.is_empty() {
        return Ok(());
    }
    if aliases.len() != out.columns.len() {
        return Err(MqdbError::SqlExec(format!(
            "CTE '{name}' has {} column aliases but its query returns {} columns",
            aliases.len(),
            out.columns.len()
        )));
    }
    out.columns = aliases.to_vec();
    Ok(())
}

/// `ORDER BY` over a set operation's output, which only its column names and
/// positions can refer to.
fn order_set_output(
    mut out: QueryOutput,
    order_by: &sqlparser::ast::OrderBy,
    keep: Option<usize>,
) -> Result<QueryOutput, MqdbError> {
    let OrderByKind::Expressions(exprs) = &order_by.kind else {
        return Ok(out);
    };
    // Repeated names get a positional one, so an ordinal can still reach them.
    let mut names: Vec<String> = Vec::with_capacity(out.columns.len());
    for (i, name) in out.columns.iter().enumerate() {
        let repeated = names.contains(name);
        names.push(if repeated {
            format!("#{i}")
        } else {
            name.clone()
        });
    }
    let mut resolved = Vec::with_capacity(exprs.len());
    for oe in exprs {
        let ordinal = match &oe.expr {
            Expr::Value(v) => match &v.value {
                SqlValue::Number(n, _) => n.parse::<usize>().ok(),
                _ => None,
            },
            _ => None,
        };
        let expr = match ordinal.and_then(|n| names.get(n.checked_sub(1)?)) {
            Some(name) => Expr::Identifier(Ident::new(name.clone())),
            None => {
                validate_expr_columns(&oe.expr, &names)?;
                oe.expr.clone()
            }
        };
        resolved.push(OrderByExpr { expr, ..oe.clone() });
    }
    let columns: Arc<[String]> = names.into();
    let mut rows: Vec<Row> = out
        .rows
        .into_iter()
        .map(|values| Row {
            columns: Arc::clone(&columns),
            values,
        })
        .collect();
    apply_order_by_exprs(&mut rows, &resolved, keep);
    out.rows = rows.into_iter().map(|r| r.values).collect();
    Ok(out)
}

impl<'a> SqlEngine<'a> {
    /// Materialises any `WITH` clause's CTEs into a new scope frame, then
    /// delegates to [`Self::exec_query_body`].
    pub(super) fn exec_query(&self, query: &Query) -> Result<QueryOutput, MqdbError> {
        let Some(with) = &query.with else {
            return self.exec_query_body(query);
        };

        self.cte_scopes.borrow_mut().push(FxHashMap::default());
        let mut keys: Vec<usize> = Vec::new();
        let result = (|| {
            let single_use = if with.recursive {
                Vec::new()
            } else {
                single_use_ctes(query, &self.store.views.read().unwrap())
            };
            for cte in &with.cte_tables {
                let name = cte.alias.name.value.to_lowercase();
                let aliases: Vec<String> = cte
                    .alias
                    .columns
                    .iter()
                    .map(|c| c.name.value.clone())
                    .collect();
                // `name` isn't in scope yet, so no self-reference outside
                // `exec_cte_body`'s own recursive-CTE handling.
                let mut out = self.exec_cte_body(&name, &cte.query, with.recursive, &aliases)?;
                apply_column_aliases(&name, &mut out, &aliases)?;
                let rc = std::rc::Rc::new(out);
                if single_use.contains(&name) {
                    self.cte_single_use
                        .borrow_mut()
                        .insert(std::rc::Rc::as_ptr(&rc) as usize, false);
                    keys.push(std::rc::Rc::as_ptr(&rc) as usize);
                }
                self.cte_scopes
                    .borrow_mut()
                    .last_mut()
                    .expect("scope frame just pushed above")
                    .insert(name, rc);
            }
            self.exec_query_body(query)
        })();
        for k in keys {
            self.cte_single_use.borrow_mut().remove(&k);
        }
        self.cte_scopes.borrow_mut().pop();
        result
    }

    /// Dispatches a `WITH [RECURSIVE]` CTE body: the recursive fixed-point
    /// driver ([`Self::exec_recursive_cte`]) if `recursive` is set and
    /// `query.body` has the standard `<anchor> UNION [ALL] <term
    /// referencing name>` shape, otherwise the plain evaluate-once path
    /// (also covers a `WITH RECURSIVE` block containing a CTE that doesn't
    /// actually self-reference).
    fn exec_cte_body(
        &self,
        name: &str,
        query: &Query,
        recursive: bool,
        aliases: &[String],
    ) -> Result<QueryOutput, MqdbError> {
        if recursive
            && let SetExpr::SetOperation {
                left,
                op: SetOperator::Union,
                set_quantifier,
                right,
            } = query.body.as_ref()
            && let (SetExpr::Select(anchor), SetExpr::Select(term)) =
                (left.as_ref(), right.as_ref())
            && select_references_table(term, name)
        {
            if select_references_table(anchor, name) {
                return Err(MqdbError::SqlExec(format!(
                    "recursive CTE '{name}': the anchor (first) branch must not reference '{name}' itself"
                )));
            }
            let all = matches!(set_quantifier, SetQuantifier::All);
            return self.exec_recursive_cte(name, query, anchor, term, all, aliases);
        }
        self.exec_query(query)
    }

    /// Iterative fixed-point evaluation of a recursive CTE: run `anchor`
    /// once to seed the result, then repeatedly bind `name` to only the
    /// *previous iteration's new rows* (not the whole accumulated result;
    /// standard recursive-CTE semantics) and run `recursive` again, until it
    /// produces no new rows. `all` selects `UNION ALL` (no dedup) vs. `UNION`
    /// (dedup against everything produced so far, which is also what drives
    /// termination for a query that would otherwise cycle).
    ///
    /// `query`'s `ORDER BY` sorts the finished result. Without one, its
    /// `LIMIT` also ends the recursion once enough rows exist.
    fn exec_recursive_cte(
        &self,
        name: &str,
        query: &Query,
        anchor: &Select,
        recursive: &Select,
        all: bool,
        aliases: &[String],
    ) -> Result<QueryOutput, MqdbError> {
        let mut anchor_out = self.exec_select(anchor, &None, None, None)?;
        apply_column_aliases(name, &mut anchor_out, aliases)?;
        let columns = anchor_out.columns.clone();
        let mut result_rows = anchor_out.rows.clone();
        let mut working = anchor_out.rows;
        let mut seen: rustc_hash::FxHashSet<Vec<ValueKey>> = if all {
            Default::default()
        } else {
            result_rows.iter().map(|r| row_key(r)).collect()
        };

        let limit_expr = limit_expr_of(query);
        let offset_expr = offset_expr_of(query);
        let (skip, take) = limit_offset_counts(limit_expr.as_ref(), offset_expr.as_ref());
        let keep = take.map(|t| t.saturating_add(skip));
        let stop_at = keep.filter(|_| query.order_by.is_none());

        let mut iterations = 0usize;
        while !working.is_empty() && stop_at.is_none_or(|n| result_rows.len() < n) {
            iterations += 1;
            if iterations > MAX_RECURSIVE_CTE_ITERATIONS {
                return Err(MqdbError::SqlExec(format!(
                    "recursive CTE '{name}' exceeded {MAX_RECURSIVE_CTE_ITERATIONS} iterations \
                     — check that the recursive branch's WHERE clause terminates"
                )));
            }

            self.cte_scopes.borrow_mut().push(
                [(
                    name.to_string(),
                    std::rc::Rc::new(QueryOutput {
                        columns: columns.clone(),
                        rows: working.clone(),
                    }),
                )]
                .into_iter()
                .collect(),
            );
            let step = self.exec_select(recursive, &None, None, None);
            self.cte_scopes.borrow_mut().pop();
            let step_out = step?;

            if step_out.columns.len() != columns.len() {
                return Err(MqdbError::SqlExec(format!(
                    "recursive CTE '{name}': anchor and recursive branch select \
                     different numbers of columns"
                )));
            }

            working = step_out
                .rows
                .into_iter()
                .filter(|row| all || seen.insert(row_key(row)))
                .collect();
            result_rows.extend(working.iter().cloned());
        }

        let mut out = QueryOutput {
            columns,
            rows: result_rows,
        };
        if let Some(order_by) = &query.order_by {
            out = order_set_output(out, order_by, keep)?;
        }
        out.rows = apply_limit_offset(out.rows, limit_expr.as_ref(), offset_expr.as_ref());
        Ok(out)
    }

    fn exec_query_body(&self, query: &Query) -> Result<QueryOutput, MqdbError> {
        if let SetExpr::Select(select) = query.body.as_ref() {
            let limit_expr = limit_expr_of(query);
            let offset_expr = offset_expr_of(query);
            return self.exec_select(
                select,
                &query.order_by,
                limit_expr.as_ref(),
                offset_expr.as_ref(),
            );
        }
        let out = self.exec_set_expr(&query.body)?;
        let limit_expr = limit_expr_of(query);
        let offset_expr = offset_expr_of(query);
        let out = match &query.order_by {
            Some(order_by) => {
                let (skip, take) = limit_offset_counts(limit_expr.as_ref(), offset_expr.as_ref());
                order_set_output(out, order_by, take.map(|t| t.saturating_add(skip)))?
            }
            None => out,
        };
        Ok(QueryOutput {
            columns: out.columns,
            rows: apply_limit_offset(out.rows, limit_expr.as_ref(), offset_expr.as_ref()),
        })
    }

    fn exec_set_expr(&self, body: &SetExpr) -> Result<QueryOutput, MqdbError> {
        match body {
            SetExpr::Select(select) => self.exec_select(select, &None, None, None),
            SetExpr::Values(Values { rows, .. }) => {
                let empty = Row {
                    columns: vec![].into(),
                    values: vec![],
                };
                let out: Vec<Vec<Value>> = rows
                    .iter()
                    .map(|row| row.iter().map(|e| eval_expr(e, &empty)).collect())
                    .collect();
                let width = out.first().map_or(0, Vec::len);
                if let Some(bad) = out.iter().position(|r| r.len() != width) {
                    return Err(MqdbError::SqlExec(format!(
                        "VALUES row {} has {} values, expected {width}",
                        bad + 1,
                        out[bad].len()
                    )));
                }
                Ok(QueryOutput {
                    columns: (1..=width).map(|i| format!("column{i}")).collect(),
                    rows: out,
                })
            }
            SetExpr::Query(q) => self.exec_query(q),
            SetExpr::SetOperation {
                left,
                op,
                set_quantifier,
                right,
            } => {
                let left_out = self.exec_set_expr(left)?;
                let right_out = self.exec_set_expr(right)?;
                combine_set_operation(left_out, right_out, op, set_quantifier)
            }
            _ => Err(MqdbError::SqlExec("unsupported query type".into())),
        }
    }

    fn exec_select(
        &self,
        select: &Select,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<QueryOutput, MqdbError> {
        if let Some(resolved) = self.resolve_projection_subqueries(select)? {
            return self.exec_select(&resolved, order_by, limit, offset);
        }
        // Match FROM's own tokenizer, not necessarily this engine's; the
        // default for an unqualified column, overridden per-alias below for
        // `match`/`score`/`bm25` calls against a non-driving joined table.
        let _tokenizer_scope = TokenizerScope::set(self.tokenizer_for_from(&select.from));
        let _table_tokenizers_scope =
            TableTokenizersScope::set(self.tokenizer_map_for_from(&select.from));

        // Same driving-table-default + per-alias-override split for
        // `bm25()`'s corpus, gated on whether the statement uses `bm25()` at
        // all (set once in `execute()`) so a plain query never pays for
        // resolving/building a corpus it doesn't need.
        let (default_bm25, table_bm25) = if QUERY_HAS_BM25.with(std::cell::Cell::get) {
            (
                Some(self.bm25_corpus_for_from(&select.from)?),
                self.bm25_corpus_map_for_from(&select.from)?,
            )
        } else {
            (None, FxHashMap::default())
        };
        let _bm25_scope = Bm25CorpusScope::set(default_bm25);
        let _table_bm25_scope = TableBm25Scope::set(table_bm25);

        // 1. Materialise FROM, with cost-based index predicate pushdown
        let where_expr = select.selection.as_ref();
        // A hint built from the whole WHERE clause is only sound to push
        // into `from[0]`'s own scan when there's exactly one FROM table: a
        // JOIN's WHERE may reference a same-named column on a *different*
        // table (e.g. `match(o.content, …)` when `from[0]` also has a
        // `content` column), and pre-filtering `from[0]` by a predicate
        // that isn't actually about `from[0]` can drop rows that should
        // have survived the join. Same reasoning as `zone_filter` below.
        let single_unjoined_from = select.from.len() == 1 && select.from[0].joins.is_empty();
        let hint = if single_unjoined_from {
            where_expr
                .map(|we| self.choose_best_hint(candidate_hints_for_where(we)))
                .unwrap_or(IndexHint::FullScan)
        } else {
            IndexHint::FullScan
        };
        // Unlike `hint`, a skip has no later row-by-row recheck, so only
        // allow it for a single un-joined FROM table (no alias ambiguity).
        let zone_filter = where_expr.filter(|_| single_unjoined_from);
        let windowed = window::has_window_or_qualify(select, order_by);
        if !windowed
            && let Some(prefix) = self.streamable_blocks_prefix(select)
            && let Some(out) = self.select_blocks_streaming(
                select,
                &prefix,
                &hint,
                zone_filter,
                order_by,
                limit,
                offset,
            )?
        {
            return Ok(out);
        }
        let mut rows = self.materialise_from_with_hint(&select.from, &hint, zone_filter)?;

        // Best-effort "does this column exist" check, against the schema of
        // whatever FROM actually materialised (joins included). Skipped when
        // that's empty: a `FROM`-less `SELECT` (no schema at all) or a
        // table with zero rows whose schema is not declared, rather than
        // false-reject.
        let known_columns: Vec<String> = match rows.first() {
            Some(r) => r.columns.to_vec(),
            None => self.declared_columns(&select.from),
        };
        if !known_columns.is_empty() {
            if let Some(where_expr) = &select.selection {
                validate_expr_columns(where_expr, &known_columns)?;
            }
            validate_projection_columns(&select.projection, &known_columns)?;
        }

        // 2. WHERE (full predicate evaluation; index only pre-filtered)
        //
        // Exception: `WHERE match(content, 'q')` with nothing else ANDed in,
        // against a plain (un-shadowed, un-joined) `blocks` table, is already
        // an *exact* result; `TermIndex::intersect` and `match()` share the
        // same `tokenize()` (see its doc comment), so there's no false
        // positive to filter out. Re-tokenizing every matched block's
        // content here would be pure waste, and for a common query term that
        // can mean re-scanning most of the table.
        let where_fully_indexed = matches!(hint, IndexHint::TermMatch(_))
            && single_unjoined_from
            && matches!(where_expr.map(unwrap_nested), Some(Expr::Function(_)))
            && from_names_unshadowed_blocks(&select.from[0], &self.cte_scopes.borrow());
        if !where_fully_indexed && let Some(where_expr) = &select.selection {
            let schema_sample;
            let sample = match rows.first() {
                Some(r) => Some(r),
                None if !known_columns.is_empty() => {
                    schema_sample = Row {
                        columns: known_columns.clone().into(),
                        values: vec![Value::Null; known_columns.len()],
                    };
                    Some(&schema_sample)
                }
                None => None,
            };
            if expr_has_subquery(where_expr) && self.where_is_correlated(where_expr, sample) {
                if rows.is_empty() {
                    // No row will execute the subquery, so an unknown table
                    // in it would otherwise go unreported.
                    let mut subqueries = Vec::new();
                    collect_subqueries(where_expr, &mut subqueries);
                    let mut ctes = Vec::new();
                    for q in subqueries {
                        self.check_query_relations(q, &mut ctes)?;
                    }
                }
                // A subquery may be correlated (reference this row's
                // columns), so it must be re-resolved per row rather than
                // once up front.
                let mut err = None;
                rows.retain(|row| {
                    if err.is_some() {
                        return false;
                    }
                    match self.resolve_subqueries(where_expr, Some(row)) {
                        Ok(resolved) => eval_expr(&fold_constants(&resolved), row).is_truthy(),
                        Err(e) => {
                            err = Some(e);
                            false
                        }
                    }
                });
                if let Some(e) = err {
                    return Err(e);
                }
            } else {
                let resolved = fold_constants(&self.resolve_subqueries(where_expr, None)?);
                retain_matching(&mut rows, &resolved);
            }
        }

        // 3. WINDOW / QUALIFY, then PROJECT / GROUP / ORDER / LIMIT
        if windowed {
            if has_aggregate(&select.projection) || !group_by_of(select).is_empty() {
                return Err(MqdbError::SqlExec(
                    "window functions cannot be combined with GROUP BY or aggregates in one SELECT; \
                     aggregate in a subquery or CTE first"
                        .into(),
                ));
            }
            let (select, order_by, rows, known_columns) =
                window::apply(select, order_by, rows, known_columns)?;
            return self.project_and_aggregate(
                &select,
                rows,
                &order_by,
                limit,
                offset,
                &known_columns,
            );
        }
        self.project_and_aggregate(select, rows, order_by, limit, offset, &known_columns)
    }

    /// `select` with each uncorrelated subquery in its SELECT list replaced by
    /// its value, or `None` when the list has none.
    fn resolve_projection_subqueries(&self, select: &Select) -> Result<Option<Select>, MqdbError> {
        let has_subquery = select.projection.iter().any(|item| match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                expr_has_subquery(e)
            }
            _ => false,
        });
        if !has_subquery {
            return Ok(None);
        }
        let mut resolved = select.clone();
        for item in &mut resolved.projection {
            match item {
                SelectItem::UnnamedExpr(e) if expr_has_subquery(e) => {
                    // Keep the subquery text as the column name, as before resolving.
                    let alias = Ident::new(e.to_string());
                    *item = SelectItem::ExprWithAlias {
                        expr: self.resolve_subqueries(e, None)?,
                        alias,
                    };
                }
                SelectItem::ExprWithAlias { expr, .. } if expr_has_subquery(expr) => {
                    *expr = self.resolve_subqueries(expr, None)?;
                }
                _ => {}
            }
        }
        Ok(Some(resolved))
    }

    /// Qualified columns of a `CREATE TABLE` table that is the whole FROM
    /// clause, so an empty one still has a schema for `*` and column checks.
    fn declared_columns(&self, from: &[TableWithJoins]) -> Vec<String> {
        let [twj] = from else { return Vec::new() };
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &twj.relation
        else {
            return Vec::new();
        };
        let [ident] = name.0.as_slice() else {
            return Vec::new();
        };
        let table = ident_value(ident).to_lowercase();
        let shadowed = !twj.joins.is_empty()
            || self
                .cte_scopes
                .borrow()
                .iter()
                .any(|scope| scope.contains_key(&table))
            || self.store.views.read().unwrap().contains_key(&table);
        if shadowed {
            return Vec::new();
        }
        let prefix = alias
            .as_ref()
            .map_or(table.as_str(), |a| a.name.value.as_str());
        self.store
            .custom_tables
            .read()
            .unwrap()
            .get(&table)
            .map(|state| {
                state
                    .columns
                    .iter()
                    .map(|c| format!("{prefix}.{c}"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn streamable_blocks_prefix(&self, select: &Select) -> Option<String> {
        let [twj] = select.from.as_slice() else {
            return None;
        };
        let TableFactor::Table {
            name, alias, args, ..
        } = &twj.relation
        else {
            return None;
        };
        let streamable = twj.joins.is_empty()
            && args.is_none()
            && name.0.len() == 1
            && from_names_unshadowed_blocks(twj, &self.cte_scopes.borrow());
        streamable.then(|| {
            alias
                .as_ref()
                .map_or_else(|| "blocks".to_string(), |a| a.name.value.clone())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn select_blocks_streaming(
        &self,
        select: &Select,
        prefix: &str,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<Option<QueryOutput>, MqdbError> {
        let columns = qualified_block_columns(prefix);
        let mut nonempty = false;
        self.scan_blocks(&columns, hint, zone_filter, &mut |_| {
            nonempty = true;
            ControlFlow::Break(())
        });
        let where_expr = select.selection.as_ref();
        if nonempty
            && let Some(we) = where_expr
            && expr_has_subquery(we)
        {
            let sample = Row {
                columns: Arc::clone(&columns),
                values: vec![Value::Null; columns.len()],
            };
            if self.where_is_correlated(we, Some(&sample)) {
                return Ok(None);
            }
        }

        let known_columns: Vec<String> = if nonempty {
            columns.to_vec()
        } else {
            Vec::new()
        };
        if !known_columns.is_empty() {
            if let Some(we) = where_expr {
                validate_expr_columns(we, &known_columns)?;
            }
            validate_projection_columns(&select.projection, &known_columns)?;
        }

        let where_fully_indexed = matches!(hint, IndexHint::TermMatch(_))
            && matches!(where_expr.map(unwrap_nested), Some(Expr::Function(_)));
        let resolved = match where_expr {
            Some(we) if !where_fully_indexed => {
                Some(fold_constants(&self.resolve_subqueries(we, None)?))
            }
            _ => None,
        };
        let filter = resolved.as_ref().map(|e| CompiledExpr::new(e, &columns));
        let passes = |row: &Row| filter.as_ref().is_none_or(|f| f.is_truthy(row));

        let group_by_exprs = group_by_of(select);
        if has_aggregate(&select.projection) || !group_by_exprs.is_empty() {
            if !known_columns.is_empty() {
                for e in &group_by_exprs {
                    validate_expr_columns(e, &known_columns)?;
                }
            }
            let plan = AggPlan::new(select, &group_by_exprs, order_by)?;
            let mut agg = plan.aggregator();
            self.scan_blocks(&columns, hint, zone_filter, &mut |row| {
                if passes(row) {
                    agg.push(row);
                }
                ControlFlow::Continue(())
            });
            return agg.finish(limit, offset).map(Some);
        }

        let (skip, take) = limit_offset_counts(limit, offset);
        let stop_at = take
            .filter(|_| order_by.is_none() && select.distinct.is_none())
            .map(|t| t.saturating_add(skip));
        // Without ORDER BY/DISTINCT, project each passing row straight from
        // the scan's scratch row instead of cloning it first.
        if order_by.is_none() && select.distinct.is_none() {
            let projector = Projector::new(&select.projection, &columns);
            let mut out = Vec::new();
            let mut passed = 0usize;
            self.scan_blocks(&columns, hint, zone_filter, &mut |row| {
                if stop_at.is_some_and(|n| passed >= n) {
                    return ControlFlow::Break(());
                }
                if passes(row) {
                    passed += 1;
                    if passed > skip {
                        out.push(projector.project(row));
                    }
                }
                ControlFlow::Continue(())
            });
            return Ok(Some(QueryOutput {
                columns: projection_columns(&select.projection, None, &known_columns),
                rows: out,
            }));
        }
        // ORDER BY with a literal LIMIT: keep only the best rows while scanning.
        if select.distinct.is_none()
            && let Some(ob) = order_by
            && let OrderByKind::Expressions(exprs) = &ob.kind
            && let Some(keep) = take.map(|t| t.saturating_add(skip)).filter(|&k| k > 0)
        {
            let resolved: Vec<OrderByExpr> = exprs
                .iter()
                .map(|oe| OrderByExpr {
                    expr: resolve_order_expr_alias(&oe.expr, &select.projection),
                    ..oe.clone()
                })
                .collect();
            if !known_columns.is_empty() {
                for oe in &resolved {
                    validate_expr_columns(&oe.expr, &known_columns)?;
                }
            }
            let mut top = TopK::new(&resolved, &columns, keep);
            self.scan_blocks(&columns, hint, zone_filter, &mut |row| {
                if passes(row) {
                    top.offer(row);
                }
                ControlFlow::Continue(())
            });
            return self
                .project_and_aggregate(
                    select,
                    top.finish(),
                    order_by,
                    limit,
                    offset,
                    &known_columns,
                )
                .map(Some);
        }
        let mut rows = Vec::new();
        self.scan_blocks(&columns, hint, zone_filter, &mut |row| {
            if stop_at.is_some_and(|n| rows.len() >= n) {
                return ControlFlow::Break(());
            }
            if passes(row) {
                rows.push(row.clone());
            }
            ControlFlow::Continue(())
        });
        self.project_and_aggregate(select, rows, order_by, limit, offset, &known_columns)
            .map(Some)
    }

    /// Whether `expr` must be resolved per row: some subquery references the
    /// outer row's columns. Substitution depends only on column names, which are identical for
    /// every row, so one sample row (or a null row of the declared schema)
    /// decides it for all of them. Without either, nothing is known to
    /// correlate.
    fn where_is_correlated(&self, expr: &Expr, sample: Option<&Row>) -> bool {
        let Some(sample) = sample else {
            return false;
        };
        let mut subqueries = Vec::new();
        collect_subqueries(expr, &mut subqueries);
        subqueries
            .into_iter()
            .any(|q| substitute_outer_refs_query(q, sample) != *q)
    }

    /// Errors on a plain table name in `query` (and its nested WHERE
    /// subqueries) that no CTE, view, built-in or custom table provides.
    /// Names only; nothing is executed.
    fn check_query_relations(
        &self,
        query: &Query,
        ctes: &mut Vec<String>,
    ) -> Result<(), MqdbError> {
        let before = ctes.len();
        if let Some(with) = &query.with {
            ctes.extend(
                with.cte_tables
                    .iter()
                    .map(|c| c.alias.name.value.to_lowercase()),
            );
        }
        let result = match query.body.as_ref() {
            SetExpr::Select(select) => self.check_select_relations(select, ctes),
            _ => Ok(()),
        };
        ctes.truncate(before);
        result
    }

    fn check_select_relations(
        &self,
        select: &Select,
        ctes: &mut Vec<String>,
    ) -> Result<(), MqdbError> {
        for twj in &select.from {
            let factors =
                std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation));
            for factor in factors {
                let TableFactor::Table {
                    name, args: None, ..
                } = factor
                else {
                    continue;
                };
                let [ident] = name.0.as_slice() else { continue };
                let table = ident_value(ident).to_lowercase();
                let known = matches!(table.as_str(), "blocks" | "links" | "documents")
                    || ctes.contains(&table)
                    || self
                        .cte_scopes
                        .borrow()
                        .iter()
                        .any(|s| s.contains_key(&table))
                    || self.store.views.read().unwrap().contains_key(&table)
                    || self
                        .store
                        .custom_tables
                        .read()
                        .unwrap()
                        .contains_key(&table);
                if !known {
                    return Err(MqdbError::SqlExec(format!("unknown table: {table}")));
                }
            }
        }
        if let Some(where_expr) = &select.selection {
            let mut nested = Vec::new();
            collect_subqueries(where_expr, &mut nested);
            for q in nested {
                self.check_query_relations(q, ctes)?;
            }
        }
        Ok(())
    }

    /// Resolves scalar subqueries, `[NOT] IN (SELECT ...)`, and
    /// `[NOT] EXISTS (SELECT ...)` into constant `Expr`s so the rest of the
    /// evaluator never has to know about them. When `outer_row` is given,
    /// the subquery is first correlated against it (see
    /// [`substitute_outer_refs_query`]) before being executed.
    pub(super) fn resolve_subqueries(
        &self,
        expr: &Expr,
        outer_row: Option<&Row>,
    ) -> Result<Expr, MqdbError> {
        match expr {
            Expr::BinaryOp { left, op, right } => Ok(Expr::BinaryOp {
                left: Box::new(self.resolve_subqueries(left, outer_row)?),
                op: op.clone(),
                right: Box::new(self.resolve_subqueries(right, outer_row)?),
            }),
            Expr::UnaryOp { op, expr: inner } => Ok(Expr::UnaryOp {
                op: *op,
                expr: Box::new(self.resolve_subqueries(inner, outer_row)?),
            }),
            Expr::IsNull(inner) => Ok(Expr::IsNull(Box::new(
                self.resolve_subqueries(inner, outer_row)?,
            ))),
            Expr::IsNotNull(inner) => Ok(Expr::IsNotNull(Box::new(
                self.resolve_subqueries(inner, outer_row)?,
            ))),
            Expr::In {
                expr: e,
                target: InTarget::List(list),
                negated,
                global,
            } => Ok(Expr::In {
                expr: Box::new(self.resolve_subqueries(e, outer_row)?),
                target: InTarget::List(
                    list.iter()
                        .map(|x| self.resolve_subqueries(x, outer_row))
                        .collect::<Result<_, _>>()?,
                ),
                negated: *negated,
                global: *global,
            }),
            Expr::Between {
                expr: e,
                negated,
                low,
                high,
            } => Ok(Expr::Between {
                expr: Box::new(self.resolve_subqueries(e, outer_row)?),
                negated: *negated,
                low: Box::new(self.resolve_subqueries(low, outer_row)?),
                high: Box::new(self.resolve_subqueries(high, outer_row)?),
            }),
            Expr::Subquery(q) => {
                let q = self.correlate_subquery(q, outer_row);
                let out = self.exec_query(&q)?;
                if out.columns.len() != 1 {
                    return Err(MqdbError::SqlExec(format!(
                        "scalar subquery must return one column, got {}",
                        out.columns.len()
                    )));
                }
                if out.rows.len() > 1 {
                    return Err(MqdbError::SqlExec(format!(
                        "scalar subquery returned {} rows, expected at most one",
                        out.rows.len()
                    )));
                }
                Ok(out
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .map_or(Expr::Value(SqlValue::Null.with_empty_span()), value_to_expr))
            }
            Expr::In {
                expr: e,
                target: InTarget::Subquery(subquery),
                negated,
                global,
            } => {
                let q = self.correlate_subquery(subquery, outer_row);
                let out = self.exec_query(&q)?;
                let needle_expr = self.resolve_subqueries(e, outer_row)?;
                let Some(row) = outer_row else {
                    // No row to evaluate the left-hand side against yet (the
                    // subquery is uncorrelated and resolved once), so expand
                    // into a literal list evaluated per row later.
                    let list = out
                        .rows
                        .iter()
                        .filter_map(|r| r.first())
                        .map(value_to_expr)
                        .collect();
                    return Ok(Expr::In {
                        expr: Box::new(needle_expr),
                        target: InTarget::List(list),
                        negated: *negated,
                        global: *global,
                    });
                };
                let needle_val = eval_expr(&needle_expr, row);
                let found = !needle_val.is_null()
                    && out
                        .rows
                        .iter()
                        .any(|r| r.first().is_some_and(|v| v.sql_eq(&needle_val)));
                let result = if *negated { !found } else { found };
                Ok(Expr::Value(SqlValue::Boolean(result).with_empty_span()))
            }
            Expr::Exists { subquery, negated } => {
                let q = self.correlate_subquery(subquery, outer_row);
                let out = self.exec_query(&q)?;
                let exists = !out.rows.is_empty();
                let result = if *negated { !exists } else { exists };
                Ok(Expr::Value(SqlValue::Boolean(result).with_empty_span()))
            }
            Expr::Nested(inner) => Ok(Expr::Nested(Box::new(
                self.resolve_subqueries(inner, outer_row)?,
            ))),
            Expr::Function(f) => {
                let new_args = match &f.args {
                    FunctionArguments::List(al) => {
                        let resolved: Result<Vec<_>, _> = al
                            .args
                            .iter()
                            .map(|a| match a {
                                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                                    Ok::<FunctionArg, MqdbError>(FunctionArg::Unnamed(
                                        FunctionArgExpr::Expr(
                                            self.resolve_subqueries(e, outer_row)?,
                                        ),
                                    ))
                                }
                                _ => Ok(a.clone()),
                            })
                            .collect();
                        FunctionArguments::List(sqlparser::ast::FunctionArgumentList {
                            args: resolved?,
                            ..al.clone()
                        })
                    }
                    other => other.clone(),
                };
                Ok(Expr::Function(Function {
                    args: new_args,
                    ..f.clone()
                }))
            }
            other => Ok(other.clone()),
        }
    }

    /// Binds a nested query's free references to the outer row it's
    /// correlated against (a no-op clone when there is no outer row, i.e.
    /// this subquery sits somewhere that isn't evaluated per-row).
    fn correlate_subquery(&self, query: &Query, outer_row: Option<&Row>) -> Query {
        match outer_row {
            Some(row) => substitute_outer_refs_query(query, row),
            None => query.clone(),
        }
    }
}
