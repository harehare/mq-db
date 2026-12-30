//! `SELECT` execution: CTEs, set expressions and subqueries.

use super::aggregate::Aggregator;
use super::aggregate::{
    AggPlan, Projector, group_by_of, group_keys, has_aggregate, projection_columns,
    resolve_order_expr_alias,
};
use super::analysis::ident_value;
use super::analysis::{
    collect_subqueries, expr_has_subquery, from_aliases, has_correlated_subquery, output_names,
    select_own_aliases, validate_columns_with, validate_expr_columns, validate_projection_columns,
    value_to_expr,
};
use super::cancel::cancelled;
use super::column::{Column, ColumnRef, Columns};
use super::compiled::{CompiledExpr, eval_const, eval_once};
use super::compiled::{in_values, retain_matching};
use super::context::{self, ContextScope};
use super::engine::SqlEngine;
use super::expand::{expanded_columns, is_expansion};
use super::external::{csv_columns, table_factor_ident};
use super::plan::flatten_and_conjuncts;
use super::scan::prune_to_referenced;
use sqlparser::ast::BinaryOperator;

use super::join::{EMPTY_SCHEMA, HashProbe};
use super::limits;
use super::output::QueryOutput;
use super::plan::{candidate_hints_for_where, equi_join_keys, from_names_unshadowed_blocks};
use super::profile;
use super::pushdown::Pushdown;
use super::result_ops::{
    SortDir, TopK, apply_limit_offset, combine_set_operation, limit_expr_of, limit_offset_counts,
    offset_expr_of, reorder, sorted_order, unwrap_nested, validate_limit_offset,
};
use super::rewrite::{fold_constants, substitute_outer_refs_query};
use super::rows::{BLOCK_COLUMNS, DocumentColumn, LINK_COLUMNS, block_columns};
use super::table_function::TableFunction;
use super::value::{Row, Value, ValueKey, row_key};
use super::volatile::sorts_by_volatile_output;
use super::window;
use super::window::HIDDEN_PREFIX;
use crate::MqdbError;
use crate::indexes::IndexHint;
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    CaseWhen, Distinct, Expr, FunctionArg, FunctionArgExpr, FunctionArgumentClause,
    FunctionArguments, Ident, InTarget, JoinConstraint, JoinOperator, LimitClause, OrderByExpr,
    OrderByKind, Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement,
    TableFactor, TableWithJoins, Value as SqlValue, Values, Visit, VisitMut, Visitor, VisitorMut,
    WindowType, visit_expressions, visit_expressions_mut,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use std::ops::ControlFlow;
use std::rc::Rc;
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

/// The anchor and the recursive term of `query`, the body of the CTE `name` under
/// `WITH RECURSIVE`, and whether it is `UNION ALL`. Only the term sees `name`.
pub(super) fn recursive_union<'q>(
    name: &str,
    query: &'q Query,
) -> Option<(&'q Select, &'q Select, bool)> {
    let SetExpr::SetOperation {
        left,
        op: SetOperator::Union,
        set_quantifier,
        right,
    } = query.body.as_ref()
    else {
        return None;
    };
    let (SetExpr::Select(anchor), SetExpr::Select(term)) = (left.as_ref(), right.as_ref()) else {
        return None;
    };

    select_references_table(term, name).then_some((
        anchor,
        term,
        matches!(set_quantifier, SetQuantifier::All),
    ))
}

/// CTEs referenced exactly once, by the top-level `FROM` of a plain `SELECT`,
/// so that read may take the rows. Names used by saved views are excluded.
fn single_use_ctes(query: &Query, views: &FxHashMap<String, String>) -> Vec<String> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Vec::new();
    };
    let Some(with) = &query.with else {
        return Vec::new();
    };
    let view_text: Vec<String> = views.values().map(|v| v.to_lowercase()).collect();
    let refs = relation_refs(query);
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

/// One join of a streamed chain.
struct Stage<'e> {
    probe: HashProbe<'e>,
    /// Rows it has made.
    produced: usize,
}

/// Feeds `row` through each join in turn, ending at `emit`. If `limited`, stops
/// once a join has made more rows than allowed, which its `produced` then tells.
fn probe_chain(
    stages: &mut [Stage],
    row: &Row,
    limited: bool,
    emit: &mut dyn FnMut(&Row) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let Some((Stage { probe, produced }, rest)) = stages.split_first_mut() else {
        return emit(row);
    };

    probe.probe(row, &mut |joined| {
        *produced += 1;

        if limited && limits::check_rows(*produced).is_err() {
            return ControlFlow::Break(());
        }

        probe_chain(rest, joined, limited, emit)
    })
}

/// How often each table name is referenced anywhere in `query`.
fn relation_refs(query: &Query) -> FxHashMap<String, usize> {
    let mut refs: FxHashMap<String, usize> = FxHashMap::default();
    let _ = sqlparser::ast::visit_relations(query, |name| {
        if let Some(last) = name.0.last() {
            *refs.entry(ident_value(last).to_lowercase()).or_insert(0) += 1;
        }

        ControlFlow::<()>::Continue(())
    });
    refs
}

/// CTEs (by position) that only need their first `n` rows, limited to `n`.
fn capped_ctes(query: &Query, views: &FxHashMap<String, String>) -> FxHashMap<usize, Query> {
    let mut capped = FxHashMap::default();
    let Some(with) = query.with.as_ref().filter(|w| !w.recursive) else {
        return capped;
    };
    let SetExpr::Select(body) = query.body.as_ref() else {
        return capped;
    };
    let (limit, offset) = (limit_expr_of(query), offset_expr_of(query));
    let Some(cap) = row_cap(body, &query.order_by, limit.as_ref(), offset.as_ref()) else {
        return capped;
    };
    let refs = relation_refs(query);
    let mut target = sole_table(body);

    for (i, cte) in with.cte_tables.iter().enumerate().rev() {
        let name = cte.alias.name.value.to_lowercase();

        if target.as_ref() != Some(&name) {
            continue;
        }

        if refs.get(&name) != Some(&1) || views.values().any(|v| v.to_lowercase().contains(&name)) {
            break;
        }

        let Some(limited) = with_limit(&cte.query, cap) else {
            break;
        };
        capped.insert(i, limited);
        target = match cte.query.body.as_ref() {
            SetExpr::Select(select)
                if cte.query.with.is_none()
                    && row_cap(select, &cte.query.order_by, Some(&int_expr(cap)), None)
                        .is_some() =>
            {
                sole_table(select)
            }
            _ => None,
        };
    }

    capped
}

/// The lowercased name of the one plain table in `select`'s `FROM`.
fn sole_table(select: &Select) -> Option<String> {
    match select.from.as_slice() {
        [twj] if matches!(twj.relation, TableFactor::Table { args: None, .. }) => {
            table_factor_ident(&twj.relation)
        }
        _ => None,
    }
}

pub(super) fn int_expr(n: i64) -> Expr {
    value_to_expr(&Value::Int(n))
}

fn sorts_by_subquery(order_by: &Option<sqlparser::ast::OrderBy>) -> bool {
    matches!(
        order_by.as_ref().map(|ob| &ob.kind),
        Some(OrderByKind::Expressions(keys)) if keys.iter().any(|k| expr_has_subquery(&k.expr))
    )
}

fn has_select_subquery(select: &Select, order_by: &Option<sqlparser::ast::OrderBy>) -> bool {
    sorts_by_subquery(order_by)
        || select
            .projection
            .iter()
            .filter_map(projected_expr)
            .chain(&select.having)
            .chain(&select.qualify)
            .any(expr_has_subquery)
}

/// `LIMIT` + `OFFSET` of a `SELECT` mapping each input row to one output row.
fn row_cap(
    select: &Select,
    order_by: &Option<sqlparser::ast::OrderBy>,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
) -> Option<i64> {
    let (skip, take) = limit_offset_counts(limit, offset);
    // At least one row, so the outer query still sees the column names.
    let cap = i64::try_from(take?.saturating_add(skip).max(1)).ok()?;
    let [twj] = select.from.as_slice() else {
        return None;
    };
    let row_for_row = twj.joins.is_empty()
        && select.selection.is_none()
        && select.distinct.is_none()
        && order_by.is_none()
        && group_by_of(select).is_empty()
        && !has_aggregate(&select.projection)
        && !window::has_window_or_qualify(select, order_by);
    row_for_row.then_some(cap)
}

/// A copy of `query` limited to `cap` rows, unless it already has a limit.
fn with_limit(query: &Query, cap: i64) -> Option<Query> {
    if query.limit_clause.is_some() || query.fetch.is_some() {
        return None;
    }

    let mut query = query.clone();
    query.limit_clause = Some(LimitClause::LimitOffset {
        limit: Some(int_expr(cap)),
        offset: None,
        limit_by: Vec::new(),
    });
    Some(query)
}

/// `ORDER BY` over a set operation, resolving names against `names` then the
/// output columns (they differ for a CTE with a column list).
fn order_set_output(
    mut out: QueryOutput,
    names: &[String],
    order_by: &sqlparser::ast::OrderBy,
    keep: Option<usize>,
) -> Result<QueryOutput, MqdbError> {
    let OrderByKind::Expressions(exprs) = &order_by.kind else {
        return Ok(out);
    };
    // One unique name per output position, which keys are rewritten to use.
    let slots: Columns = (0..out.columns.len())
        .map(|i| Column::bare(&format!("\0{i}")))
        .collect();
    if exprs.iter().any(|oe| expr_has_subquery(&oe.expr)) {
        return Err(MqdbError::SqlExec(
            "unsupported: a correlated subquery in the ORDER BY of a set operation".into(),
        ));
    }
    let bound = exprs
        .iter()
        .map(|oe| bind_to_slots(&oe.expr, names, &out.columns, &slots))
        .collect::<Result<Vec<_>, _>>()?;
    let keys: Vec<CompiledExpr> = bound.iter().map(|e| CompiledExpr::new(e, &slots)).collect();
    let mut values = Vec::with_capacity(out.rows.len() * keys.len());
    let mut row = Row {
        columns: Arc::clone(&slots),
        values: Vec::new(),
    };
    for r in &mut out.rows {
        row.values = std::mem::take(r);
        values.extend(keys.iter().map(|key| key.eval(&row)));
        *r = std::mem::take(&mut row.values);
    }

    let dirs: Vec<SortDir> = exprs.iter().map(SortDir::new).collect();
    let order = sorted_order(&values, &dirs, out.rows.len(), keep);
    reorder(&mut out.rows, order);
    Ok(out)
}

/// Moves what `expr` needs evaluated per row into `exprs`, leaving a hidden
/// column in its place. That is all of `expr`, unless it calls a window
/// function: then only its subquery nodes, so the window pass sees the call.
fn bind_to_hidden(
    expr: &mut Expr,
    tag: &str,
    names: &mut Vec<String>,
    exprs: &mut Vec<Expr>,
) -> Result<(), MqdbError> {
    let mut take = |e: &mut Expr| {
        let name = format!("{HIDDEN_PREFIX}{tag}_{}", names.len());
        let column = Expr::Identifier(Ident::new(name.clone()));
        exprs.push(std::mem::replace(e, column));
        names.push(name);
    };

    if !calls_window(expr) {
        take(expr);
        return Ok(());
    }

    /// Takes the outermost subquery nodes, never looking inside a query.
    struct Outermost<F>(usize, F);

    impl<F: FnMut(&mut Expr)> VisitorMut for Outermost<F> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.0 += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
            let subquery = matches!(
                e,
                Expr::Subquery(_)
                    | Expr::Exists { .. }
                    | Expr::In {
                        target: InTarget::Subquery(_),
                        ..
                    }
            );

            if self.0 == 0 && subquery && !calls_window(e) {
                (self.1)(e);
            }

            ControlFlow::Continue(())
        }
    }

    let _ = VisitMut::visit(expr, &mut Outermost(0, take));

    if expr_has_subquery(expr) {
        return Err(MqdbError::SqlExec(format!(
            "unsupported: window function and subquery in {expr}"
        )));
    }

    Ok(())
}

/// Whether `expr` itself, outside its subqueries, calls a window function.
fn calls_window(expr: &Expr) -> bool {
    #[derive(Default)]
    struct FindWindow(usize);

    impl Visitor for FindWindow {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(f) if self.0 == 0 && f.over.is_some() => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
    }

    expr.visit(&mut FindWindow::default()).is_break()
}

/// Rewrites a sort key's positions and column names to `slots`.
fn bind_to_slots(
    expr: &Expr,
    names: &[String],
    columns: &[String],
    slots: &[Column],
) -> Result<Expr, MqdbError> {
    let slot = |i: usize| Expr::Identifier(Ident::new(slots[i].name()));
    if let Expr::Value(v) = expr
        && let SqlValue::Number(n, _) = &v.value
        && let Some(i) = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
        && i < slots.len()
    {
        return Ok(slot(i));
    }
    let find = |column: ColumnRef| {
        let named = |n: &String| n.eq_ignore_ascii_case(column.name);
        names
            .iter()
            .position(named)
            .or_else(|| columns.iter().position(named))
    };
    validate_columns_with(expr, |column| find(column).is_some())?;

    let mut bound = expr.clone();
    let _ = visit_expressions_mut(&mut bound, |e| {
        if let Some(i) = ColumnRef::of(e).and_then(find) {
            *e = slot(i);
        }

        ControlFlow::<()>::Continue(())
    });
    Ok(bound)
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

/// The `LIMIT` + `OFFSET` row count to push into a set operation's branches.
fn set_row_cap(query: &Query) -> Option<Expr> {
    if query.order_by.is_some() {
        return None;
    }

    let (skip, take) = limit_offset_counts(
        limit_expr_of(query).as_ref(),
        offset_expr_of(query).as_ref(),
    );
    let cap = i64::try_from(take?.saturating_add(skip)).ok()?;
    Some(value_to_expr(&Value::Int(cap)))
}

/// For `SELECT ... FROM (subquery) LIMIT n`, a copy of the `FROM` item whose
/// subquery stops after the rows needed.
fn capped_derived_from(
    select: &Select,
    order_by: &Option<sqlparser::ast::OrderBy>,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
) -> Option<TableWithJoins> {
    let cap = row_cap(select, order_by, limit, offset)?;
    let mut twj = select.from[0].clone();
    let TableFactor::Derived { subquery, .. } = &mut twj.relation else {
        return None;
    };
    **subquery = with_limit(subquery, cap)?;
    Some(twj)
}

fn project_ranked(
    select: &Select,
    top: TopK,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    known_columns: &[Column],
) -> QueryOutput {
    let rows = top.finish();
    let first = rows.first().map(|row| Arc::clone(&row.columns));
    let columns = projection_columns(
        &select.projection,
        first.as_deref().unwrap_or(known_columns),
    );
    let rows = first.map_or_else(Vec::new, |first| {
        let projector = Projector::new(&select.projection, &first);

        apply_limit_offset(rows, limit, offset)
            .iter()
            .take_while(|_| !limits::stop())
            .map(|row| projector.project(row))
            .collect()
    });

    QueryOutput { columns, rows }
}

/// Where the rows of a streamed join go.
enum Sink<'p> {
    Groups(Aggregator<'p>),
    Best(TopK<'p>),
    Rows {
        seen: Option<rustc_hash::FxHashSet<Vec<ValueKey>>>,
        out: Vec<Vec<Value>>,
        passed: usize,
    },
}

fn projected_expr(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => Some(e),
        _ => None,
    }
}

impl<'a> SqlEngine<'a> {
    /// The value of an item of `VALUES`, which has no row to read.
    fn eval_inserted(&self, expr: &Expr) -> Result<Value, MqdbError> {
        // `DEFAULT` parses as a name. No column has a default, so it is `NULL`.
        validate_columns_with(expr, |c| c.name.eq_ignore_ascii_case("default"))?;

        if expr_has_subquery(expr) {
            return Ok(eval_const(&self.resolve_subqueries(expr, None)?));
        }

        Ok(eval_const(expr))
    }

    /// Materialises `WITH` CTEs into a new scope, then runs the body.
    pub(super) fn exec_query(&self, query: &Query) -> Result<QueryOutput, MqdbError> {
        validate_limit_offset(query)?;

        let Some(with) = &query.with else {
            return self.exec_query_body(query);
        };

        self.cte_scopes.borrow_mut().push(FxHashMap::default());
        let mut keys: Vec<usize> = Vec::new();
        let result = (|| {
            let single_use = if with.recursive {
                Vec::new()
            } else {
                single_use_ctes(query, &self.catalog().views)
            };
            let capped = capped_ctes(query, &self.catalog().views);

            for (i, cte) in with.cte_tables.iter().enumerate() {
                let name = cte.alias.name.value.to_lowercase();
                let aliases: Vec<String> = cte
                    .alias
                    .columns
                    .iter()
                    .map(|c| c.name.value.clone())
                    .collect();
                // `name` isn't in scope yet, so only `exec_cte_body` handles self-reference.
                let body = capped.get(&i).unwrap_or(&cte.query);
                let mut out = self.exec_cte_body(&name, body, with.recursive, &aliases)?;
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

    /// Runs a CTE body, using [`Self::exec_recursive_cte`] for
    /// `<anchor> UNION [ALL] <term referencing name>` under `WITH RECURSIVE`.
    fn exec_cte_body(
        &self,
        name: &str,
        query: &Query,
        recursive: bool,
        aliases: &[String],
    ) -> Result<QueryOutput, MqdbError> {
        if recursive && let Some((anchor, term, all)) = recursive_union(name, query) {
            if select_references_table(anchor, name) {
                return Err(MqdbError::SqlExec(format!(
                    "recursive CTE '{name}': the anchor (first) branch must not reference '{name}' itself"
                )));
            }

            return self.exec_recursive_cte(name, query, anchor, term, all, aliases);
        }
        self.exec_query(query)
    }

    /// Fixed-point evaluation of a recursive CTE; each step sees only the previous
    /// step's new rows. Without `ORDER BY`, `LIMIT` also ends the recursion.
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
        let anchor_names = anchor_out.columns.clone();
        apply_column_aliases(name, &mut anchor_out, aliases)?;
        let columns = anchor_out.columns.clone();
        let mut seen: rustc_hash::FxHashSet<Vec<ValueKey>> = Default::default();
        let mut working = anchor_out.rows;
        working.retain(|row| all || seen.insert(row_key(row)));
        let mut result_rows = working.clone();

        let limit_expr = limit_expr_of(query);
        let offset_expr = offset_expr_of(query);
        let (skip, take) = limit_offset_counts(limit_expr.as_ref(), offset_expr.as_ref());
        let keep = take.map(|t| t.saturating_add(skip));
        let stop_at = keep.filter(|_| query.order_by.is_none());

        let mut iterations = 0usize;

        while !cancelled() && !working.is_empty() && stop_at.is_none_or(|n| result_rows.len() < n) {
            iterations += 1;
            limits::check()?;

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
            limits::check_rows(result_rows.len() + working.len())?;
            result_rows.extend(working.iter().cloned());
        }

        let mut out = QueryOutput {
            columns,
            rows: result_rows,
        };
        if let Some(order_by) = &query.order_by {
            let resolved = self.resolve_order_subqueries(&query.order_by, &[])?;
            let order_by = resolved.as_ref().unwrap_or(order_by);
            out = order_set_output(out, &anchor_names, order_by, keep)?;
        }

        out.rows = apply_limit_offset(out.rows, limit_expr.as_ref(), offset_expr.as_ref());
        Ok(out)
    }

    fn exec_query_body(&self, query: &Query) -> Result<QueryOutput, MqdbError> {
        limits::check()?;
        let out = self.eval_query_body(query)?;
        limits::check()?;
        Ok(out)
    }

    fn eval_query_body(&self, query: &Query) -> Result<QueryOutput, MqdbError> {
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

        let out = match set_row_cap(query) {
            Some(cap) => self.exec_set_expr_capped(&query.body, &cap)?,
            None => self.exec_set_expr(&query.body)?,
        };
        let limit_expr = limit_expr_of(query);
        let offset_expr = offset_expr_of(query);
        let out = match &query.order_by {
            Some(order_by) => {
                let (skip, take) = limit_offset_counts(limit_expr.as_ref(), offset_expr.as_ref());
                let names = out.columns.clone();
                let resolved = self.resolve_order_subqueries(&query.order_by, &[])?;
                let order_by = resolved.as_ref().unwrap_or(order_by);
                order_set_output(out, &names, order_by, take.map(|t| t.saturating_add(skip)))?
            }
            None => out,
        };
        Ok(QueryOutput {
            columns: out.columns,
            rows: apply_limit_offset(out.rows, limit_expr.as_ref(), offset_expr.as_ref()),
        })
    }

    /// Like [`Self::exec_set_expr`], but each `UNION ALL` branch stops after
    /// `cap` rows. Both branches still run, so their errors are reported.
    fn exec_set_expr_capped(&self, body: &SetExpr, cap: &Expr) -> Result<QueryOutput, MqdbError> {
        match body {
            SetExpr::Select(select) => self.exec_select(select, &None, Some(cap), None),
            SetExpr::SetOperation {
                left,
                op: op @ SetOperator::Union,
                set_quantifier: quantifier @ SetQuantifier::All,
                right,
            } => combine_set_operation(
                self.exec_set_expr_capped(left, cap)?,
                self.exec_set_expr_capped(right, cap)?,
                op,
                quantifier,
            ),
            other => self.exec_set_expr(other),
        }
    }

    fn exec_set_expr(&self, body: &SetExpr) -> Result<QueryOutput, MqdbError> {
        match body {
            SetExpr::Select(select) => self.exec_select(select, &None, None, None),
            SetExpr::Values(Values { rows, .. }) => {
                let out: Vec<Vec<Value>> = rows
                    .iter()
                    .map(|row| row.iter().map(|e| self.eval_inserted(e)).collect())
                    .collect::<Result<_, MqdbError>>()?;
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
        let timer = profile::Timer::start();
        let out = self.exec_select_inner(select, order_by, limit, offset)?;
        timer.finish("select", out.rows.len() as u64, String::new);
        Ok(out)
    }

    fn exec_select_inner(
        &self,
        select: &Select,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<QueryOutput, MqdbError> {
        // A sequential producer needs pipes read in execution order, so subqueries
        // wait until a `FROM` that may read one is materialised.
        let deferred = has_select_subquery(select, order_by) && self.may_read_pipes(&select.from);
        if !deferred
            && let Some((select, order_by)) = self.resolve_uncorrelated(select, order_by)?
        {
            return self.exec_select_inner(&select, &order_by, limit, offset);
        }

        // FROM's tokenizer is the default; aliases of other tables override it.
        let tokenizer = self.tokenizer_for_from(&select.from);
        let table_tokenizers = Arc::new(self.tokenizer_map_for_from(&select.from));
        let _tokenizer_scope = ContextScope::enter(|c| {
            c.tokenizer = tokenizer;
            c.table_tokenizers = table_tokenizers;
        });

        // Likewise for the `bm25()` corpus, built only if the statement uses it.
        let (bm25, table_bm25) = if context::with(|c| c.has_bm25) {
            (
                Some(self.bm25_corpus_for_from(&select.from)?),
                self.bm25_corpus_map_for_from(&select.from)?,
            )
        } else {
            (None, FxHashMap::default())
        };
        let _bm25_scope = ContextScope::enter(|c| {
            c.bm25 = bm25;
            c.table_bm25 = std::rc::Rc::new(table_bm25);
        });

        // 1. Materialise FROM, with cost-based index pushdown
        let where_expr = select.selection.as_ref();
        // Only for an un-joined FROM: a JOIN's WHERE may name another table's
        // same-named column, and pre-filtering by it would drop rows.
        let single_unjoined_from = select.from.len() == 1 && select.from[0].joins.is_empty();
        // A skip is never rechecked, so the same restriction applies.
        let zone_filter = where_expr.filter(|_| single_unjoined_from);
        let hint = if single_unjoined_from {
            match where_expr {
                Some(we) => self.choose_best_hint(candidate_hints_for_where(we), zone_filter)?,
                None => IndexHint::FullScan,
            }
        } else {
            IndexHint::FullScan
        };
        let pushdown = self.plan_pushdown(&select.from, where_expr);
        let windowed = window::has_window_or_qualify(select, order_by);
        let correlated = sorts_by_subquery(order_by)
            || select
                .projection
                .iter()
                .filter_map(projected_expr)
                .any(expr_has_subquery);
        // `DISTINCT ON` needs every row sorted before it picks any.
        let streaming = !deferred
            && !windowed
            && !correlated
            && !matches!(select.distinct, Some(Distinct::On(_)));
        if streaming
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
        if streaming
            && let Some(out) =
                self.select_streaming(select, pushdown.as_ref(), order_by, limit, offset)?
        {
            return Ok(out);
        }
        let capped_from = capped_derived_from(select, order_by, limit, offset);
        let from = capped_from
            .as_ref()
            .map_or(&select.from[..], std::slice::from_ref);
        let timer = profile::Timer::start();
        EMPTY_SCHEMA.with(|s| s.borrow_mut().take());
        let mut rows =
            self.materialise_from_with_hint(from, &hint, zone_filter, pushdown.as_ref())?;
        timer.finish("materialise", rows.len() as u64, String::new);
        limits::check()?;
        let joined_schema = EMPTY_SCHEMA
            .with(|s| s.borrow_mut().take())
            .filter(|_| rows.is_empty());

        let late = if deferred {
            self.resolve_uncorrelated(select, order_by)?
        } else {
            None
        };
        let (select, order_by) = late.as_ref().map_or((select, order_by), |(s, o)| (s, o));
        // Only correlated subqueries are left in either clause by now.
        let sorts_by_subquery = sorts_by_subquery(order_by);
        if sorts_by_subquery
            && (has_aggregate(&select.projection)
                || select.having.is_some()
                || !group_by_of(select).is_empty())
        {
            return Err(MqdbError::SqlExec(
                "unsupported: a correlated subquery in an aggregate query".into(),
            ));
        }
        let correlated = sorts_by_subquery
            || select
                .projection
                .iter()
                .filter_map(projected_expr)
                .any(expr_has_subquery);

        // Skipped when empty (no FROM, or no rows and no declared schema).
        let known_columns: Vec<Column> = match rows.first() {
            Some(r) => r.columns.to_vec(),
            None => match (joined_schema, &pushdown) {
                (Some(columns), _) => columns.to_vec(),
                (None, Some(p)) => p.columns.clone(),
                (None, None) => Vec::new(),
            },
        };
        // Without a `FROM` there is no column to name at all.
        if !known_columns.is_empty() || select.from.is_empty() {
            if let Some(where_expr) = &select.selection {
                validate_expr_columns(where_expr, &known_columns)?;
            }

            validate_projection_columns(&select.projection, &known_columns)?;
        }

        // 2. WHERE (index only pre-filtered)
        //
        // A lone `match()` on plain `blocks` is already exact, since the index and
        // `match()` share `tokenize()`, so don't re-tokenize.
        let where_fully_indexed = matches!(hint, IndexHint::TermMatch(_))
            && single_unjoined_from
            && matches!(where_expr.map(unwrap_nested), Some(Expr::Function(_)))
            && from_names_unshadowed_blocks(&select.from[0], &self.cte_scopes.borrow());
        let filter_timer = profile::Timer::start();
        let rows_before_filter = rows.len();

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
            if expr_has_subquery(where_expr)
                && (sample.is_none() || self.where_is_correlated(where_expr, sample))
            {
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

                // May be correlated, so resolve per row.
                let _memo = self.memoize_subqueries([where_expr]);
                let mut err = None;
                rows.retain(|row| {
                    if err.is_some() || limits::stop() {
                        return false;
                    }

                    match self.resolve_subqueries(where_expr, Some(row)) {
                        Ok(resolved) => eval_once(&fold_constants(&resolved), row).is_truthy(),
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

        if !where_fully_indexed && select.selection.is_some() {
            filter_timer.finish("filter", rows.len() as u64, || {
                format!("{rows_before_filter} in")
            });
        }

        let mut known_columns = known_columns;
        let bound = correlated
            .then(|| self.bind_row_subqueries(select, order_by, &mut rows, &mut known_columns))
            .transpose()?;
        let (select, order_by) = match &bound {
            Some((select, order_by)) => (select, order_by),
            None => (select, order_by),
        };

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
            return self.timed_project(&select, rows, &order_by, limit, offset, &known_columns);
        }

        self.timed_project(select, rows, order_by, limit, offset, &known_columns)
    }

    /// [`project_and_aggregate`](Self::project_and_aggregate), profiled as `project`.
    fn timed_project(
        &self,
        select: &Select,
        rows: Vec<Row>,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
        known_columns: &[Column],
    ) -> Result<QueryOutput, MqdbError> {
        let timer = profile::Timer::start();
        let out =
            self.project_and_aggregate(select, rows, order_by, limit, offset, known_columns)?;
        timer.finish("project", out.rows.len() as u64, String::new);
        Ok(out)
    }

    /// Whether materialising `from` may read a file: it holds more than base
    /// tables, or an `ON` that runs a subquery.
    fn may_read_pipes(&self, from: &[TableWithJoins]) -> bool {
        let is_local_table = |factor: &TableFactor| {
            let TableFactor::Table {
                name, args: None, ..
            } = factor
            else {
                return false;
            };
            let [ident] = name.0.as_slice() else {
                return false;
            };
            let table = ident_value(ident).to_lowercase();
            let is_cte = self
                .cte_scopes
                .borrow()
                .iter()
                .any(|scope| scope.contains_key(&table));

            is_cte || !self.catalog().views.contains_key(&table)
        };

        from.iter().any(|twj| {
            !is_local_table(&twj.relation)
                || twj.joins.iter().any(|join| {
                    !is_local_table(&join.relation)
                        || visit_expressions(&join.join_operator, |e| {
                            if expr_has_subquery(e) {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        })
                        .is_break()
                })
        })
    }

    /// The SELECT list, `HAVING`, `QUALIFY` and `ORDER BY` with uncorrelated subqueries
    /// replaced by their values, or `None` when there are none.
    #[allow(clippy::type_complexity)]
    fn resolve_uncorrelated(
        &self,
        select: &Select,
        order_by: &Option<sqlparser::ast::OrderBy>,
    ) -> Result<Option<(Select, Option<sqlparser::ast::OrderBy>)>, MqdbError> {
        let resolved = self.resolve_projection_subqueries(select)?;
        let outer = select_own_aliases(select);
        let resolved_order = self.resolve_order_subqueries(order_by, &outer)?;

        Ok((resolved.is_some() || resolved_order.is_some()).then(|| {
            (
                resolved.unwrap_or_else(|| select.clone()),
                resolved_order.or_else(|| order_by.clone()),
            )
        }))
    }

    /// Whether a subquery in `expr` reads a table of `from`.
    pub(super) fn is_correlated(&self, expr: &Expr, from: &[TableWithJoins]) -> bool {
        has_correlated_subquery(expr, &from_aliases(from), &|f| self.factor_columns(f))
    }

    /// Whether a subquery in `expr` reads the table called `alias`.
    pub(super) fn is_correlated_with(&self, expr: &Expr, alias: &str) -> bool {
        has_correlated_subquery(expr, &[alias.to_lowercase()], &|f| self.factor_columns(f))
    }

    /// The `ON` condition of a join in `from`, with its subqueries replaced by their
    /// values. Nothing binds correlated ones per row, so those are an error.
    pub(super) fn resolve_on(&self, on: &Expr, from: &[TableWithJoins]) -> Result<Expr, MqdbError> {
        if self.is_correlated(on, from) {
            return Err(MqdbError::SqlExec(
                "unsupported: a correlated subquery in ON".into(),
            ));
        }

        Ok(fold_constants(&self.resolve_subqueries(on, None)?))
    }

    /// `select` with each uncorrelated subquery in its SELECT list, `HAVING` and
    /// `QUALIFY` replaced by its value, or `None` when there are none. Correlated ones are
    /// left for [`bind_row_subqueries`](Self::bind_row_subqueries).
    fn resolve_projection_subqueries(&self, select: &Select) -> Result<Option<Select>, MqdbError> {
        let in_projection = select.projection.iter().any(|item| match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                expr_has_subquery(e)
            }
            _ => false,
        });
        let in_having = select.having.as_ref().is_some_and(expr_has_subquery);

        let in_qualify = select.qualify.as_ref().is_some_and(expr_has_subquery);

        if !in_projection && !in_having && !in_qualify {
            return Ok(None);
        }

        let outer = select_own_aliases(select);
        let lookup = |f: &TableFactor| self.factor_columns(f);
        let correlated = |e: &Expr| has_correlated_subquery(e, &outer, &lookup);
        let aggregated = has_aggregate(&select.projection)
            || select.having.is_some()
            || !group_by_of(select).is_empty();
        if aggregated
            && select
                .projection
                .iter()
                .filter_map(projected_expr)
                .chain(&select.having)
                .any(correlated)
        {
            return Err(MqdbError::SqlExec(
                "unsupported: a correlated subquery in an aggregate query".into(),
            ));
        }

        // Nothing binds these per row, and unresolved ones would match no row.
        if select.qualify.as_ref().is_some_and(correlated) {
            return Err(MqdbError::SqlExec(
                "unsupported: a correlated subquery in QUALIFY".into(),
            ));
        }

        let mut changed = false;
        let mut resolved = select.clone();
        if let Some(qualify) = &mut resolved.qualify
            && in_qualify
        {
            *qualify = self.resolve_subqueries(qualify, None)?;

            // Reporting progress with one left would retry forever.
            if expr_has_subquery(qualify) {
                return Err(MqdbError::SqlExec(format!(
                    "unsupported: subquery inside {qualify}"
                )));
            }

            changed = true;
        }
        if let Some(having) = &mut resolved.having
            && in_having
        {
            *having = self.resolve_subqueries(having, None)?;
            changed = true;
        }
        for item in &mut resolved.projection {
            match item {
                SelectItem::UnnamedExpr(e) if expr_has_subquery(e) && !correlated(e) => {
                    // Keep the subquery text as the column name, as before resolving.
                    let alias = Ident::new(e.to_string());
                    *item = SelectItem::ExprWithAlias {
                        expr: self.resolve_subqueries(e, None)?,
                        alias,
                    };
                    changed = true;
                }
                SelectItem::ExprWithAlias { expr, .. }
                    if expr_has_subquery(expr) && !correlated(expr) =>
                {
                    *expr = self.resolve_subqueries(expr, None)?;
                    changed = true;
                }
                _ => {}
            }
        }

        Ok(changed.then_some(resolved))
    }

    /// `order_by` with each uncorrelated subquery replaced by its value, or
    /// `None` when there are none. `outer` holds the sorted rows' `FROM` aliases.
    fn resolve_order_subqueries(
        &self,
        order_by: &Option<sqlparser::ast::OrderBy>,
        outer: &[String],
    ) -> Result<Option<sqlparser::ast::OrderBy>, MqdbError> {
        let mut resolved = order_by.clone();
        let mut changed = false;

        if let Some(ob) = &mut resolved
            && let OrderByKind::Expressions(exprs) = &mut ob.kind
        {
            for oe in exprs {
                if expr_has_subquery(&oe.expr)
                    && !has_correlated_subquery(&oe.expr, outer, &|f| self.factor_columns(f))
                {
                    // Nested, so that a resolved number is not read as a position.
                    let value = self.resolve_subqueries(&oe.expr, None)?;
                    oe.expr = Expr::Nested(Box::new(value));
                    changed = true;
                }
            }
        }

        Ok(resolved.filter(|_| changed))
    }

    /// Evaluates each correlated subquery in the SELECT list and `ORDER BY` once
    /// per row into a hidden column, and returns both reading those columns.
    fn bind_row_subqueries(
        &self,
        select: &Select,
        order_by: &Option<sqlparser::ast::OrderBy>,
        rows: &mut [Row],
        known_columns: &mut Vec<Column>,
    ) -> Result<(Select, Option<sqlparser::ast::OrderBy>), MqdbError> {
        let mut bound = select.clone();
        let mut bound_order = order_by.clone();
        let mut names = Vec::new();
        let mut exprs = Vec::new();

        for (i, item) in bound.projection.iter_mut().enumerate() {
            let Some(mut expr) = projected_expr(item)
                .filter(|e| expr_has_subquery(e))
                .cloned()
            else {
                continue;
            };
            let alias = match &*item {
                SelectItem::ExprWithAlias { alias, .. } => alias.clone(),
                _ => Ident::new(expr.to_string()),
            };
            bind_to_hidden(&mut expr, &format!("sub{i}"), &mut names, &mut exprs)?;
            *item = SelectItem::ExprWithAlias { expr, alias };
        }

        if let Some(ob) = &mut bound_order
            && let OrderByKind::Expressions(keys) = &mut ob.kind
        {
            for (i, oe) in keys.iter_mut().enumerate() {
                if expr_has_subquery(&oe.expr) {
                    bind_to_hidden(&mut oe.expr, &format!("ord{i}"), &mut names, &mut exprs)?;
                }
            }
        }

        if rows.is_empty() {
            // No row will run them, so an unknown table would go unreported.
            let mut subqueries = Vec::new();
            for e in &exprs {
                collect_subqueries(e, &mut subqueries);
            }
            let mut ctes = Vec::new();

            for q in subqueries {
                self.check_query_relations(q, &mut ctes)?;
            }
        }
        let hidden: Vec<Column> = names.iter().map(|n| Column::internal(n)).collect();

        if !known_columns.is_empty() {
            known_columns.extend(hidden.iter().cloned());
        }

        let _memo = self.memoize_subqueries(&exprs);
        let mut columns: Option<Columns> = None;
        for row in rows {
            limits::check()?;
            let values = exprs
                .iter()
                .map(|e| {
                    let resolved = self.resolve_subqueries(e, Some(row))?;
                    Ok(eval_once(&fold_constants(&resolved), row))
                })
                .collect::<Result<Vec<_>, MqdbError>>()?;
            row.values.extend(values);
            row.columns = Arc::clone(
                columns.get_or_insert_with(|| row.columns.iter().chain(&hidden).cloned().collect()),
            );
        }

        Ok((bound, bound_order))
    }

    /// The column names `factor` provides, or `None` when they can't be told
    /// without running it.
    fn factor_columns(&self, factor: &TableFactor) -> Option<Vec<String>> {
        let owned = |columns: &[&str]| Some(columns.iter().map(ToString::to_string).collect());

        match factor {
            TableFactor::Table {
                name, args: None, ..
            } => {
                let [ident] = name.0.as_slice() else {
                    return None;
                };
                let table = ident_value(ident).to_lowercase();

                if let Some(out) = self
                    .cte_scopes
                    .borrow()
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(&table))
                {
                    return Some(out.columns.clone());
                }

                match table.as_str() {
                    "blocks" => owned(&BLOCK_COLUMNS).map(|mut names: Vec<String>| {
                        // Hidden from `*`, but still a column of the table.
                        names.push("section_path".to_string());
                        names
                    }),
                    "links" => owned(&LINK_COLUMNS),
                    "documents" => owned(&DocumentColumn::names()),
                    _ => {
                        if let Some(sql) = self.catalog().views.get(&table) {
                            let statements = Parser::parse_sql(&GenericDialect {}, sql).ok()?;

                            return match statements.first()? {
                                Statement::Query(query) => output_names(query),
                                _ => None,
                            };
                        }

                        self.catalog()
                            .tables
                            .get(&table)
                            .map(|state| state.columns.clone())
                    }
                }
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => match alias {
                Some(a) if !a.columns.is_empty() => {
                    Some(a.columns.iter().map(|c| c.name.value.clone()).collect())
                }
                _ => output_names(subquery),
            },
            TableFactor::Table {
                name,
                args: Some(args),
                ..
            } if TableFunction::of(name) == Some(TableFunction::ReadCsv) => {
                self.check_files_allowed("read_csv").ok()?;
                csv_columns(args)
            }
            _ => expanded_columns(factor),
        }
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
        let columns = block_columns(prefix);
        let where_expr = select.selection.as_ref();
        if let Some(we) = where_expr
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

        if let Some(we) = where_expr {
            validate_expr_columns(we, &columns)?;
        }
        validate_projection_columns(&select.projection, &columns)?;

        let known_columns = &columns[..];
        let where_fully_indexed = matches!(hint, IndexHint::TermMatch(_))
            && matches!(where_expr.map(unwrap_nested), Some(Expr::Function(_)));
        let resolved = match where_expr {
            Some(we) if !where_fully_indexed => {
                Some(fold_constants(&self.resolve_subqueries(we, None)?))
            }
            _ => None,
        };
        let filter = resolved.as_ref().map(|e| CompiledExpr::new(e, &columns));
        // With its subqueries resolved, it may rule out more documents.
        let zone_filter = zone_filter.map(|we| resolved.as_ref().unwrap_or(we));

        let group_by_exprs = group_keys(select, &columns);

        if has_aggregate(&select.projection) || !group_by_exprs.is_empty() {
            for e in &group_by_exprs {
                validate_expr_columns(e, &columns)?;
            }

            let plan = AggPlan::new(select, &group_by_exprs, order_by, &columns)?;
            let mut agg = plan.aggregator();

            // Without WHERE the block counts answer `count(*)` unread.
            if where_expr.is_none() {
                let timer = profile::Timer::start();
                let docs = self.docs();
                let rows = (0..docs.documents.len()).map(|i| docs.block_len(i)).sum();

                if agg.count_rows(rows) {
                    timer.finish("scan", rows as u64, || "block counts only".to_string());
                    return agg.finish(limit, offset).map(Some);
                }
            }

            self.scan_blocks_filtered(&columns, hint, zone_filter, filter.as_ref(), &mut |row| {
                agg.push(row);

                ControlFlow::Continue(())
            })?;
            return agg.finish(limit, offset).map(Some);
        }

        let (skip, take) = limit_offset_counts(limit, offset);
        // Without ORDER BY, project each passing row straight from the scan's
        // scratch row and stop once enough (distinct) rows are out.
        if order_by.is_none() {
            let stop_at = take.map(|t| t.saturating_add(skip));
            let columns_out = projection_columns(&select.projection, known_columns);

            if take == Some(0) {
                return Ok(Some(QueryOutput {
                    columns: columns_out,
                    rows: Vec::new(),
                }));
            }

            let distinct = select.distinct.is_some();
            let projector = Projector::new(&select.projection, &columns);
            let mut seen = rustc_hash::FxHashSet::default();
            let mut out = Vec::new();
            let mut passed = 0usize;
            self.scan_blocks_filtered(&columns, hint, zone_filter, filter.as_ref(), &mut |row| {
                if distinct {
                    let cells = projector.project(row);

                    if seen.insert(row_key(&cells)) {
                        passed += 1;

                        if passed > skip {
                            out.push(cells);
                        }
                    }
                } else {
                    passed += 1;

                    if passed > skip {
                        out.push(projector.project(row));
                    }
                }

                if stop_at.is_some_and(|n| passed >= n) {
                    return ControlFlow::Break(());
                }

                ControlFlow::Continue(())
            })?;
            return Ok(Some(QueryOutput {
                columns: columns_out,
                rows: out,
            }));
        }

        // ORDER BY with a literal LIMIT: keep only the best rows while scanning.
        if select.distinct.is_none()
            && !sorts_by_volatile_output(select, order_by)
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
                    validate_expr_columns(&oe.expr, known_columns)?;
                }
            }

            let mut top = TopK::new(&resolved, &columns, keep);
            self.scan_blocks_filtered(&columns, hint, zone_filter, filter.as_ref(), &mut |row| {
                top.offer(row);

                ControlFlow::Continue(())
            })?;
            return Ok(Some(project_ranked(
                select,
                top,
                limit,
                offset,
                known_columns,
            )));
        }
        let mut rows = Vec::new();
        self.scan_blocks_filtered(&columns, hint, zone_filter, filter.as_ref(), &mut |row| {
            rows.push(row.clone());

            ControlFlow::Continue(())
        })?;
        self.project_and_aggregate(select, rows, order_by, limit, offset, known_columns)
            .map(Some)
    }

    /// Runs equi-joins without holding the joined rows: each goes on to the
    /// aggregate, the best rows or the output as it is made. Also runs a query of
    /// one custom table, and a `LIMIT` of any. `None` falls back to materialising.
    fn select_streaming(
        &self,
        select: &Select,
        pushdown: Option<&Pushdown>,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<Option<QueryOutput>, MqdbError> {
        let (skip, take) = limit_offset_counts(limit, offset);
        let keep = take.map(|t| t.saturating_add(skip));
        if keep == Some(0) {
            return Ok(None);
        }
        let [twj] = select.from.as_slice() else {
            return Ok(None);
        };
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &twj.relation
        else {
            return Ok(None);
        };
        let [ident] = name.0.as_slice() else {
            return Ok(None);
        };
        let table = ident_value(ident).to_lowercase();
        let grouped = !group_by_of(select).is_empty() || has_aggregate(&select.projection);
        // Sorting every row needs them all.
        let sorts_all = order_by.is_some() && !grouped;
        let best_only = sorts_all
            && keep.is_some()
            && select.distinct.is_none()
            && !sorts_by_volatile_output(select, order_by);
        // Alone, only a custom table gains from streaming more than a `LIMIT`.
        if twj.joins.is_empty()
            && (order_by.is_some() || grouped || keep.is_none())
            && !self.catalog().tables.contains_key(&table)
        {
            return Ok(None);
        }
        let shadowed = self
            .cte_scopes
            .borrow()
            .iter()
            .any(|scope| scope.contains_key(&table));
        if shadowed
            || (sorts_all && !best_only)
            || (!grouped && select.having.is_some())
            || select.selection.as_ref().is_some_and(expr_has_subquery)
        {
            return Ok(None);
        }

        let mut joins = Vec::with_capacity(twj.joins.len());

        for join in &twj.joins {
            let (on, outer) = match &join.join_operator {
                JoinOperator::Inner(JoinConstraint::On(on))
                | JoinOperator::Join(JoinConstraint::On(on)) => (on, false),
                JoinOperator::Left(JoinConstraint::On(on))
                | JoinOperator::LeftOuter(JoinConstraint::On(on)) => (on, true),
                _ => return Ok(None),
            };
            // An expansion needs its left row, which a hashed side never sees.
            if !matches!(join.relation, TableFactor::Table { .. }) || is_expansion(&join.relation) {
                return Ok(None);
            }

            let on = self.resolve_on(on, &select.from)?;
            let equates = flatten_and_conjuncts(&on).iter().any(|c| {
                matches!(
                    c,
                    Expr::BinaryOp {
                        op: BinaryOperator::Eq,
                        ..
                    }
                )
            });
            if !equates {
                return Ok(None);
            }

            joins.push((&join.relation, on, outer));
        }

        // Each join's keys are found against the columns joined so far.
        let alias = alias.as_ref().map(|a| a.name.value.as_str());
        let mut left_cols: Option<Columns> = None;
        self.scan_table_counted(
            &table,
            alias,
            &IndexHint::FullScan,
            None,
            false,
            &mut |row| {
                left_cols = Some(Arc::clone(&row.columns));
                ControlFlow::Break(())
            },
        )?;
        let Some(mut columns) = left_cols else {
            return Ok(None);
        };
        // Only narrows the base scan: `emit` applies the whole WHERE.
        let base = pushdown.and_then(|p| p.tables.first());
        let base_hint = match base {
            Some(t) => self.pushed_hint_with(t, false)?,
            None => IndexHint::FullScan,
        };
        let base_filter = match base {
            Some(t) => t.filter.as_ref(),
            None => select.selection.as_ref().filter(|_| joins.is_empty()),
        };
        let mut stages = Vec::with_capacity(joins.len());

        for (i, (relation, on, outer)) in joins.iter().enumerate() {
            // A CTE's rows can only be taken once, so leave them to the fallback.
            if table_factor_ident(relation).is_some_and(|n| {
                self.cte_scopes
                    .borrow()
                    .iter()
                    .any(|scope| scope.contains_key(&n))
            }) {
                return Ok(None);
            }
            let pushed = pushdown.and_then(|p| p.tables.get(i + 1));
            let mut right = match pushed.and_then(|t| Some((t, t.filter.as_ref()?))) {
                Some((table, filter)) => self.pushed_rows(table, filter)?,
                None => self.materialise_from_with_hint(
                    &[TableWithJoins {
                        relation: (*relation).clone(),
                        joins: Vec::new(),
                    }],
                    &IndexHint::FullScan,
                    None,
                    None,
                )?,
            };
            // A pushed filter may empty the right side; its planned schema remains.
            let Some(right_cols) = right
                .first()
                .map(|r| Arc::clone(&r.columns))
                .or_else(|| pushed.map(|t| t.columns.clone()))
            else {
                return Ok(None);
            };
            prune_to_referenced(&mut right);
            let right_cols = right.first().map_or(right_cols, |r| Arc::clone(&r.columns));
            let keys = equi_join_keys(on, &columns, &right_cols);

            if keys.is_empty() {
                return Ok(None);
            }

            let probe = HashProbe::new(&columns, right, &right_cols, &keys, on, *outer);
            columns = Arc::clone(probe.columns());
            validate_expr_columns(on, &columns)?;
            stages.push(Stage { probe, produced: 0 });
        }

        let filter = match &select.selection {
            Some(we) => Some(fold_constants(&self.resolve_subqueries(we, None)?)),
            None => None,
        };
        let predicate = filter.as_ref().map(|e| CompiledExpr::new(e, &columns));
        let joined = !stages.is_empty();
        let validate = || {
            select
                .selection
                .as_ref()
                .map_or(Ok(()), |we| validate_expr_columns(we, &columns))
                .and_then(|()| validate_projection_columns(&select.projection, &columns))
        };
        let group_by_exprs = group_keys(select, &columns);
        let plan = match grouped {
            true => {
                validate()?;

                for e in &group_by_exprs {
                    validate_expr_columns(e, &columns)?;
                }

                Some(AggPlan::new(select, &group_by_exprs, order_by, &columns)?)
            }
            false => None,
        };
        let resolved_order: Vec<OrderByExpr> = match order_by.as_ref().map(|o| &o.kind) {
            Some(OrderByKind::Expressions(exprs)) if best_only => exprs
                .iter()
                .map(|oe| OrderByExpr {
                    expr: resolve_order_expr_alias(&oe.expr, &select.projection),
                    ..oe.clone()
                })
                .collect(),
            _ => Vec::new(),
        };
        let projector = Projector::new(&select.projection, &columns);
        let mut sink = match (&plan, keep) {
            (Some(plan), _) => Sink::Groups(plan.aggregator()),
            (None, Some(keep)) if best_only => {
                for oe in &resolved_order {
                    validate_expr_columns(&oe.expr, &columns)?;
                }

                Sink::Best(TopK::new(&resolved_order, &columns, keep))
            }
            (None, _) => Sink::Rows {
                seen: select.distinct.is_some().then(Default::default),
                out: Vec::new(),
                passed: 0,
            },
        };
        let mut joined_any = false;
        let mut invalid = None;
        let mut capped = Ok(());
        let (mut produced, mut matched) = (0usize, 0u64);
        let filter_timer = profile::Timer::start();
        let mut emit = |row: &Row| {
            if !joined_any {
                joined_any = true;

                if let Err(e) = validate() {
                    invalid = Some(e);
                    return ControlFlow::Break(());
                }
            }

            produced += 1;

            if predicate.as_ref().is_some_and(|p| !p.is_truthy(row)) {
                return ControlFlow::Continue(());
            }

            matched += 1;

            match &mut sink {
                Sink::Groups(agg) => agg.push(row),
                Sink::Best(top) => top.offer(row),
                Sink::Rows { seen, out, passed } => {
                    let cells = match seen {
                        Some(seen) => {
                            let cells = projector.project(row);

                            if !seen.insert(row_key(&cells)) {
                                return ControlFlow::Continue(());
                            }

                            Some(cells)
                        }
                        None => None,
                    };
                    *passed += 1;

                    if *passed > skip {
                        out.push(cells.unwrap_or_else(|| projector.project(row)));

                        if joined {
                            capped = limits::check_rows(out.len());
                        }
                    }

                    if keep.is_some_and(|n| *passed >= n) || capped.is_err() {
                        return ControlFlow::Break(());
                    }
                }
            }

            ControlFlow::Continue(())
        };
        let reads_all = grouped || best_only || keep.is_none();
        // Joined rows count against the limit, held or not. A `LIMIT` alone holds
        // only what it returns.
        let mut drive = |row: &Row| {
            if limits::stop() {
                return ControlFlow::Break(());
            }

            probe_chain(&mut stages, row, reads_all, &mut emit)
        };
        // Reading every row anyway, so read only those the pushed filter keeps.
        match base.and_then(|t| Some((t, t.filter.as_ref()?))) {
            Some((table, filter)) if reads_all => {
                let _ = self
                    .pushed_rows(table, filter)?
                    .iter()
                    .try_for_each(&mut drive);
            }
            _ => {
                self.scan_table(&table, alias, &base_hint, base_filter, &mut drive)?;
            }
        }
        if let Some(e) = invalid {
            return Err(e);
        }

        if reads_all {
            for stage in &stages {
                limits::check_rows(stage.produced)?;
            }
        }

        capped?;
        limits::check()?;

        if !joined_any {
            // Under a `LIMIT` alone the fallback names the columns.
            if !reads_all {
                return Ok(None);
            }

            validate()?;
        }

        if predicate.is_some() {
            filter_timer.finish("filter", matched, || format!("{produced} in, streamed"));
        }

        let timer = profile::Timer::start();
        let out = match sink {
            Sink::Groups(agg) => agg.finish(limit, offset),
            Sink::Best(top) => Ok(project_ranked(select, top, limit, offset, &columns)),
            Sink::Rows { out, .. } => Ok(QueryOutput {
                columns: projection_columns(&select.projection, &columns),
                rows: out,
            }),
        }?;
        timer.finish("project", out.rows.len() as u64, String::new);
        Ok(Some(out))
    }

    /// Whether some subquery references outer columns. Only column names matter,
    /// so one sample row (or a null row of the schema) decides for all rows.
    fn where_is_correlated(&self, expr: &Expr, sample: Option<&Row>) -> bool {
        let Some(sample) = sample else {
            return false;
        };
        let mut subqueries = Vec::new();
        collect_subqueries(expr, &mut subqueries);
        subqueries
            .into_iter()
            .any(|q| self.correlate_subquery(q, Some(sample)) != *q)
    }

    /// Errors on an unknown table name in `query`, its CTEs, derived tables or
    /// subqueries.
    fn check_query_relations(
        &self,
        query: &Query,
        ctes: &mut Vec<String>,
    ) -> Result<(), MqdbError> {
        let before = ctes.len();

        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let name = cte.alias.name.value.to_lowercase();

                // Only a recursive CTE can name itself.
                if with.recursive {
                    ctes.push(name.clone());
                    self.check_query_relations(&cte.query, ctes)?;
                } else {
                    self.check_query_relations(&cte.query, ctes)?;
                    ctes.push(name);
                }
            }
        }

        let result = self.check_body_relations(&query.body, ctes);
        ctes.truncate(before);
        result
    }

    fn check_body_relations(
        &self,
        body: &SetExpr,
        ctes: &mut Vec<String>,
    ) -> Result<(), MqdbError> {
        match body {
            SetExpr::Select(select) => self.check_select_relations(select, ctes),
            SetExpr::SetOperation { left, right, .. } => {
                self.check_body_relations(left, ctes)?;
                self.check_body_relations(right, ctes)
            }
            SetExpr::Query(query) => self.check_query_relations(query, ctes),
            _ => Ok(()),
        }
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
                if let TableFactor::Derived { subquery, .. } = factor {
                    self.check_query_relations(subquery, ctes)?;
                }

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
                    || self.catalog().views.contains_key(&table)
                    || self.catalog().tables.contains_key(&table);
                if !known {
                    return Err(MqdbError::SqlExec(format!("unknown table: {table}")));
                }
            }
        }

        let mut nested = Vec::new();
        let exprs = select.projection.iter().filter_map(projected_expr);

        let clauses = [&select.selection, &select.having, &select.qualify];

        for e in exprs.chain(clauses.into_iter().flatten()) {
            collect_subqueries(e, &mut nested);
        }

        for q in nested {
            self.check_query_relations(q, ctes)?;
        }

        Ok(())
    }

    /// Replaces scalar, `IN` and `EXISTS` subqueries with constant `Expr`s,
    /// correlating against `outer_row` if given.
    pub(super) fn resolve_subqueries(
        &self,
        expr: &Expr,
        outer_row: Option<&Row>,
    ) -> Result<Expr, MqdbError> {
        if let Some(r) = super::analysis::map_null_safe_operands(expr, &mut |e| {
            self.resolve_subqueries(e, outer_row)
        }) {
            return r;
        }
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
                let out = self.exec_subquery(self.correlate_subquery(q, outer_row), outer_row)?;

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
                let out = self.exec_subquery(q, outer_row)?;

                if out.columns.len() != 1 {
                    return Err(MqdbError::SqlExec(format!(
                        "IN subquery must return one column, got {}",
                        out.columns.len()
                    )));
                }

                let needle_expr = self.resolve_subqueries(e, outer_row)?;
                let Some(row) = outer_row else {
                    // Uncorrelated: expand into a literal list.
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
                let needle_val = eval_once(&needle_expr, row);
                let result = in_values(
                    &needle_val,
                    out.rows.iter().filter_map(|r| r.first().cloned()),
                    *negated,
                );
                Ok(super::analysis::value_to_expr(&result))
            }
            Expr::Exists { subquery, negated } => {
                let mut q = self.correlate_subquery(subquery, outer_row);
                // One row settles it.
                if let Some(limited) = with_limit(&q, 1) {
                    q = limited;
                }

                let out = self.exec_subquery(q, outer_row)?;
                let exists = !out.rows.is_empty();
                let result = if *negated { !exists } else { exists };
                Ok(Expr::Value(SqlValue::Boolean(result).with_empty_span()))
            }
            Expr::Nested(inner) => Ok(Expr::Nested(Box::new(
                self.resolve_subqueries(inner, outer_row)?,
            ))),
            Expr::Function(f) => {
                let mut out = f.clone();
                if let FunctionArguments::List(al) = &mut out.args {
                    for arg in &mut al.args {
                        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg {
                            *e = self.resolve_subqueries(e, outer_row)?;
                        }
                    }
                    for clause in &mut al.clauses {
                        if let FunctionArgumentClause::OrderBy(exprs) = clause {
                            for o in exprs {
                                o.expr = self.resolve_subqueries(&o.expr, outer_row)?;
                            }
                        }
                    }
                }
                if let Some(WindowType::WindowSpec(spec)) = &mut out.over {
                    let order = spec.order_by.iter_mut().map(|o| &mut o.expr);

                    for e in spec.partition_by.iter_mut().chain(order) {
                        *e = self.resolve_subqueries(e, outer_row)?;
                    }
                }

                let out = Expr::Function(out);
                // A subquery left behind would be rewritten again forever.
                if expr_has_subquery(&out) {
                    return Err(MqdbError::SqlExec(format!(
                        "unsupported: subquery inside {out}"
                    )));
                }
                Ok(out)
            }
            Expr::Cast {
                kind,
                expr: e,
                data_type,
                format,
            } => Ok(Expr::Cast {
                kind: kind.clone(),
                expr: Box::new(self.resolve_subqueries(e, outer_row)?),
                data_type: data_type.clone(),
                format: format.clone(),
            }),
            Expr::Case {
                case_token,
                end_token,
                operand,
                conditions,
                else_result,
            } => {
                let boxed = |e: &Option<Box<Expr>>| {
                    e.as_ref()
                        .map(|e| self.resolve_subqueries(e, outer_row).map(Box::new))
                        .transpose()
                };

                Ok(Expr::Case {
                    case_token: case_token.clone(),
                    end_token: end_token.clone(),
                    operand: boxed(operand)?,
                    conditions: conditions
                        .iter()
                        .map(|w| {
                            Ok::<_, MqdbError>(CaseWhen {
                                condition: self.resolve_subqueries(&w.condition, outer_row)?,
                                result: self.resolve_subqueries(&w.result, outer_row)?,
                            })
                        })
                        .collect::<Result<_, _>>()?,
                    else_result: boxed(else_result)?,
                })
            }
            Expr::Like {
                negated,
                any,
                expr: e,
                pattern,
                escape_char,
            } => Ok(Expr::Like {
                negated: *negated,
                any: *any,
                expr: Box::new(self.resolve_subqueries(e, outer_row)?),
                pattern: Box::new(self.resolve_subqueries(pattern, outer_row)?),
                escape_char: escape_char
                    .as_ref()
                    .map(|e| self.resolve_subqueries(e, outer_row).map(Box::new))
                    .transpose()?,
            }),
            other if expr_has_subquery(other) => Err(MqdbError::SqlExec(format!(
                "unsupported: subquery inside {other}"
            ))),
            other => Ok(other.clone()),
        }
    }

    /// Runs a subquery already bound to `outer_row`, if any.
    fn exec_subquery(
        &self,
        query: Query,
        outer_row: Option<&Row>,
    ) -> Result<Rc<QueryOutput>, MqdbError> {
        if outer_row.is_some() {
            self.exec_bound_subquery(query)
        } else {
            self.exec_query(&query).map(Rc::new)
        }
    }

    /// Binds `query`'s outer references to `outer_row`, if any.
    fn correlate_subquery(&self, query: &Query, outer_row: Option<&Row>) -> Query {
        match outer_row {
            Some(row) => substitute_outer_refs_query(query, row, &|f| self.factor_columns(f)),
            None => query.clone(),
        }
    }
}
