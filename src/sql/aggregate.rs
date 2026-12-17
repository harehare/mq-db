//! Projection, `GROUP BY`, aggregates and `HAVING`.

use super::analysis::{validate_expr_columns, value_to_expr};
use super::compiled::CompiledExpr;
use super::engine::SqlEngine;
use super::expr::{eval_expr, numeric};
use super::limits;
use super::output::QueryOutput;
use super::result_ops::{
    SortDir, apply_limit_offset, apply_order_by_exprs, expr_structurally_eq, limit_offset_counts,
};
use super::rows::{eval_sql_value, ident_value};
use super::value::{Row, Value, ValueKey, row_key, value_key};
use super::window::HIDDEN_PREFIX;
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    GroupByExpr, OrderByExpr, OrderByKind, Query, Select, SelectItem, Visit, VisitMut, Visitor,
    VisitorMut,
};
use std::ops::ControlFlow;
use std::sync::Arc;

/// `known_columns` keeps wildcard names when WHERE filters out every row.
pub(super) fn projection_columns(
    projection: &[SelectItem],
    first_row: Option<&Row>,
    known_columns: &[String],
) -> Vec<String> {
    if projection.len() == 1 && matches!(projection[0], SelectItem::Wildcard(_)) {
        let cols: &[String] = first_row.map_or(known_columns, |r| &r.columns);
        return cols
            .iter()
            .filter(|c| !c.starts_with(HIDDEN_PREFIX))
            .map(|c| c.split('.').next_back().unwrap_or(c).to_string())
            .collect();
    }
    projection
        .iter()
        .enumerate()
        .map(|(i, item)| projection_col_name(item, i))
        .collect()
}

fn projection_col_name(item: &SelectItem, idx: usize) -> String {
    match item {
        SelectItem::UnnamedExpr(Expr::Identifier(i)) => i.value.clone(),
        SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => parts
            .last()
            .map(|i| i.value.as_str())
            .unwrap_or("")
            .to_string(),
        SelectItem::UnnamedExpr(Expr::Function(f)) => {
            f.name.0.last().map(ident_value).unwrap_or("").to_string()
        }
        SelectItem::ExprWithAlias { alias, .. } => alias.value.clone(),
        SelectItem::Wildcard(_) => "*".to_string(),
        _ => format!("col{}", idx),
    }
}

enum ProjItem<'e> {
    Expr(CompiledExpr<'e>),
    Other(&'e SelectItem),
}

pub(super) struct Projector<'e> {
    wildcard_only: bool,
    // Window results computed for this SELECT live in trailing hidden columns.
    visible: usize,
    items: Vec<ProjItem<'e>>,
}

impl<'e> Projector<'e> {
    pub(super) fn new(projection: &'e [SelectItem], columns: &Arc<[String]>) -> Self {
        Self {
            visible: columns
                .iter()
                .position(|c| c.starts_with(HIDDEN_PREFIX))
                .unwrap_or(columns.len()),
            wildcard_only: projection.len() == 1
                && matches!(projection[0], SelectItem::Wildcard(_)),
            items: projection
                .iter()
                .map(|item| match item {
                    SelectItem::UnnamedExpr(e)
                    | SelectItem::ExprWithAlias { expr: e, .. }
                    | SelectItem::ExprWithAliases { expr: e, .. } => {
                        ProjItem::Expr(CompiledExpr::new(e, columns))
                    }
                    other => ProjItem::Other(other),
                })
                .collect(),
        }
    }

    pub(super) fn project(&self, row: &Row) -> Vec<Value> {
        if self.wildcard_only {
            return row.values[..self.visible.min(row.values.len())].to_vec();
        }
        self.items
            .iter()
            .map(|item| match item {
                ProjItem::Expr(e) => e.eval(row),
                ProjItem::Other(SelectItem::QualifiedWildcard(kind, _)) => {
                    let prefix = match kind {
                        sqlparser::ast::SelectItemQualifiedWildcardKind::ObjectName(name) => {
                            name.0.last().map(ident_value).unwrap_or("").to_string()
                        }
                        _ => String::new(),
                    };
                    let prefix = format!("{prefix}.");
                    Value::str(
                        row.columns
                            .iter()
                            .zip(row.values.iter())
                            .filter(|(c, _)| c.starts_with(&prefix))
                            .map(|(_, v)| v.display())
                            .collect::<Vec<_>>()
                            .join(","),
                    )
                }
                ProjItem::Other(_) => Value::str(
                    row.values
                        .iter()
                        .map(Value::display)
                        .collect::<Vec<_>>()
                        .join(","),
                ),
            })
            .collect()
    }
}

/// The `GROUP BY` expressions of `select`, with `GROUP BY 2` read as the
/// second SELECT item and `GROUP BY ALL` as every non-aggregate item.
pub(super) fn group_by_of(select: &Select) -> Vec<Expr> {
    match &select.group_by {
        GroupByExpr::Expressions(exprs, _) => exprs
            .iter()
            .map(|e| projection_ordinal(e, &select.projection).unwrap_or_else(|| e.clone()))
            .collect(),
        GroupByExpr::All(_) => {
            if !has_aggregate(&select.projection) {
                return vec![];
            }
            select
                .projection
                .iter()
                .filter_map(|item| match item {
                    SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. }
                        if !is_agg_expr(e) && !matches!(e, Expr::Value(_)) =>
                    {
                        Some(e.clone())
                    }
                    _ => None,
                })
                .collect()
        }
    }
}

/// The SELECT item an integer literal `n` names (1-based), as in `ORDER BY 2`.
fn projection_ordinal(expr: &Expr, projection: &[SelectItem]) -> Option<Expr> {
    let Expr::Value(v) = expr else {
        return None;
    };
    let sqlparser::ast::Value::Number(n, _) = &v.value else {
        return None;
    };
    let idx = n.parse::<usize>().ok()?.checked_sub(1)?;
    match projection.get(idx)? {
        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => Some(e.clone()),
        _ => None,
    }
}

pub(super) fn has_aggregate(projection: &[SelectItem]) -> bool {
    projection.iter().any(|item| match item {
        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => is_agg_expr(e),
        _ => false,
    })
}

fn is_agg_expr(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(f) if f.over.is_none() && {
        let name = f.name.0.last().map(ident_value).unwrap_or("").to_lowercase();
        is_aggregate_name(&name)
    })
}

pub(super) fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name,
        "count" | "sum" | "min" | "max" | "avg" | "group_concat" | "string_agg"
    )
}

/// Rejects non-aggregate columns not covered by GROUP BY (PostgreSQL-style), instead of silently picking a row.
fn validate_agg_projection(
    projection: &[SelectItem],
    group_by_exprs: &[Expr],
) -> Result<(), MqdbError> {
    for item in projection {
        let expr = match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => e,
            _ => continue,
        };
        let covered = substitute_grouped(expr, group_by_exprs, &[], &|_| Value::Null);
        if has_free_column(&covered) {
            return Err(MqdbError::SqlExec(format!(
                "column \"{expr}\" must appear in the GROUP BY clause or be used in an aggregate function"
            )));
        }
    }
    Ok(())
}

fn eval_agg_row(
    projection: &[SelectItem],
    group_by_exprs: &[Expr],
    key_vals: &[Value],
    agg_value: &dyn Fn(&Function) -> Value,
) -> Vec<Value> {
    projection
        .iter()
        .map(|item| match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                eval_agg_expr_value(e, group_by_exprs, key_vals, agg_value)
            }
            _ => Value::Null,
        })
        .collect()
}

enum AggArg<'e> {
    Expr(CompiledExpr<'e>),
    Star,
    Missing,
}

impl<'e> AggArg<'e> {
    fn new(f: &'e Function, columns: &Arc<[String]>) -> Self {
        let FunctionArguments::List(al) = &f.args else {
            return AggArg::Missing;
        };
        al.args
            .iter()
            .find_map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                    Some(AggArg::Expr(CompiledExpr::new(e, columns)))
                }
                FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => Some(AggArg::Star),
                _ => None,
            })
            .unwrap_or(AggArg::Missing)
    }

    fn eval(&self, row: &Row) -> Value {
        match self {
            AggArg::Expr(e) => e.eval(row),
            AggArg::Star => Value::Int(1),
            AggArg::Missing => Value::Null,
        }
    }
}

fn empty_f64_sum() -> f64 {
    std::iter::empty::<f64>().sum()
}

fn cmp_or_equal(a: &Value, b: &Value) -> std::cmp::Ordering {
    a.cmp_val(b).unwrap_or(std::cmp::Ordering::Equal)
}

#[derive(Clone)]
enum Acc {
    Count(i64),
    CountDistinct(Vec<Value>),
    Concat(String, String, bool),
    // Float total, plus the exact integer total while every input is an integer.
    Sum(f64, Option<i64>, bool),
    Min(Option<Value>),
    Max(Option<Value>),
    Avg(f64, usize),
    Null,
}

impl Acc {
    fn new(f: &Function) -> Self {
        match func_name(f).as_str() {
            "count" if is_distinct(f) => Acc::CountDistinct(Vec::new()),
            "count" => Acc::Count(0),
            "group_concat" | "string_agg" => Acc::Concat(String::new(), agg_separator(f), false),
            "sum" => Acc::Sum(empty_f64_sum(), Some(0), false),
            "min" => Acc::Min(None),
            "max" => Acc::Max(None),
            "avg" => Acc::Avg(empty_f64_sum(), 0),
            _ => Acc::Null,
        }
    }

    fn needs_arg(&self) -> bool {
        !matches!(self, Acc::Null)
    }

    fn push(&mut self, v: Value) {
        match self {
            Acc::Count(n) => *n += i64::from(!v.is_null()),
            Acc::CountDistinct(seen) => {
                if !matches!(v, Value::Null) && !seen.contains(&v) {
                    seen.push(v);
                }
            }
            Acc::Concat(out, sep, any) => {
                if !matches!(v, Value::Null) {
                    if *any {
                        out.push_str(sep);
                    }
                    out.push_str(&v.display());
                    *any = true;
                }
            }
            Acc::Sum(sum, int_sum, any) => {
                let v = numeric(v);
                if let Some(x) = v.as_f64() {
                    *sum += x;
                    *any = true;
                    *int_sum = match v {
                        Value::Int(i) => int_sum.and_then(|s| s.checked_add(i)),
                        _ => None,
                    };
                }
            }
            Acc::Min(_) | Acc::Max(_) if v.is_null() => {}
            Acc::Min(cur) => {
                let keep = cur.as_ref().is_some_and(|c| cmp_or_equal(c, &v).is_le());
                if !keep {
                    *cur = Some(v);
                }
            }
            Acc::Max(cur) => {
                let keep = cur.as_ref().is_some_and(|c| cmp_or_equal(c, &v).is_gt());
                if !keep {
                    *cur = Some(v);
                }
            }
            Acc::Avg(sum, n) => {
                if let Some(x) = numeric(v).as_f64() {
                    *sum += x;
                    *n += 1;
                }
            }
            Acc::Null => {}
        }
    }

    fn value(&self) -> Value {
        match self {
            Acc::Count(n) => Value::Int(*n),
            Acc::CountDistinct(seen) => Value::Int(seen.len() as i64),
            Acc::Concat(out, _, _) => Value::str(out.as_str()),
            Acc::Sum(_, _, false) => Value::Null,
            Acc::Sum(_, Some(i), true) => Value::Int(*i),
            Acc::Sum(sum, _, true) => Value::Float(*sum),
            Acc::Min(v) | Acc::Max(v) => v.clone().unwrap_or(Value::Null),
            Acc::Avg(_, 0) => Value::Null,
            Acc::Avg(sum, n) => Value::Float(*sum / *n as f64),
            Acc::Null => Value::Null,
        }
    }
}

/// Replaces each aggregate call and each subexpression equal to a `GROUP BY`
/// expression by its value, so what is left reads no column. Subqueries are
/// left alone.
fn substitute_grouped(
    expr: &Expr,
    group_by_exprs: &[Expr],
    key_vals: &[Value],
    agg_value: &dyn Fn(&Function) -> Value,
) -> Expr {
    struct Subst<'a> {
        group_by: &'a [Expr],
        keys: &'a [Value],
        agg_value: &'a dyn Fn(&Function) -> Value,
        in_subquery: usize,
    }
    impl VisitorMut for Subst<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.in_subquery += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.in_subquery -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if self.in_subquery > 0 {
                return ControlFlow::Continue(());
            }
            let value = match &*expr {
                Expr::Function(f) if is_agg_expr(expr) => Some((self.agg_value)(f)),
                other => self
                    .group_by
                    .iter()
                    .position(|g| expr_structurally_eq(g, other))
                    .map(|i| self.keys.get(i).cloned().unwrap_or(Value::Null)),
            };
            if let Some(value) = value {
                *expr = value_to_expr(&value);
            }
            ControlFlow::Continue(())
        }
    }
    let mut out = expr.clone();
    let _ = VisitMut::visit(
        &mut out,
        &mut Subst {
            group_by: group_by_exprs,
            keys: key_vals,
            agg_value,
            in_subquery: 0,
        },
    );
    out
}

/// Whether `expr` still names a column outside any subquery.
fn has_free_column(expr: &Expr) -> bool {
    struct Free(usize);
    impl Visitor for Free {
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
            if self.0 == 0 && matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    expr.visit(&mut Free(0)).is_break()
}

/// Adds the aggregate calls in `expr`, outside any subquery, to `out`.
fn collect_aggregates(expr: &Expr, out: &mut Vec<Function>) {
    struct Collect<'a>(&'a mut Vec<Function>, usize);
    impl Visitor for Collect<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.1 += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.1 -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if self.1 == 0
                && let Expr::Function(f) = expr
                && is_agg_expr(expr)
                && !self.0.contains(f)
            {
                self.0.push(f.clone());
            }
            ControlFlow::Continue(())
        }
    }
    let _ = expr.visit(&mut Collect(out, 0));
}

fn eval_agg_expr_value(
    expr: &Expr,
    group_by_exprs: &[Expr],
    key_vals: &[Value],
    agg_value: &dyn Fn(&Function) -> Value,
) -> Value {
    // The common items need no rewriting.
    if let Expr::Function(f) = expr
        && is_agg_expr(expr)
    {
        return agg_value(f);
    }
    if let Some(i) = group_by_exprs
        .iter()
        .position(|g| expr_structurally_eq(g, expr))
    {
        return key_vals.get(i).cloned().unwrap_or(Value::Null);
    }
    let substituted = substitute_grouped(expr, group_by_exprs, key_vals, agg_value);
    let dummy = Row {
        columns: vec![].into(),
        values: vec![],
    };
    eval_expr(&substituted, &dummy)
}

/// What a `GROUP BY` / aggregate query computes, resolved once before any row is read.
pub(super) struct AggPlan<'q> {
    select: &'q Select,
    group_by: &'q [Expr],
    order_by: Vec<(Expr, SortDir)>,
    specs: Vec<Function>,
}

impl<'q> AggPlan<'q> {
    pub(super) fn new(
        select: &'q Select,
        group_by: &'q [Expr],
        order_by: &Option<sqlparser::ast::OrderBy>,
    ) -> Result<Self, MqdbError> {
        validate_agg_projection(&select.projection, group_by)?;
        let order_by: Vec<(Expr, SortDir)> = match order_by.as_ref().map(|ob| &ob.kind) {
            Some(OrderByKind::Expressions(exprs)) => exprs
                .iter()
                .map(|oe| {
                    (
                        resolve_order_expr_alias(&oe.expr, &select.projection),
                        SortDir::new(oe),
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut specs: Vec<Function> = Vec::new();
        for item in &select.projection {
            if let SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } = item {
                collect_aggregates(e, &mut specs);
            }
        }
        if let Some(h) = &select.having {
            collect_aggregates(h, &mut specs);
        }
        for (e, _) in &order_by {
            collect_aggregates(e, &mut specs);
        }
        Ok(Self {
            select,
            group_by,
            order_by,
            specs,
        })
    }

    pub(super) fn aggregator(&self) -> Aggregator<'_> {
        let mut agg = Aggregator {
            plan: self,
            compiled: None,
            groups: Vec::new(),
            single: FxHashMap::default(),
            multi: FxHashMap::default(),
        };
        if self.group_by.is_empty() {
            agg.groups.push(agg.new_group(Vec::new()));
        }
        agg
    }
}

struct Group {
    key: Vec<Value>,
    accs: Vec<Acc>,
}

struct Compiled<'p> {
    keys: Vec<CompiledExpr<'p>>,
    args: Vec<AggArg<'p>>,
}

/// Folds rows into per-group accumulators without keeping the rows.
pub(super) struct Aggregator<'p> {
    plan: &'p AggPlan<'p>,
    compiled: Option<Compiled<'p>>,
    groups: Vec<Group>,
    single: FxHashMap<ValueKey, usize>,
    multi: FxHashMap<Vec<ValueKey>, usize>,
}

impl<'p> Aggregator<'p> {
    fn new_group(&self, key: Vec<Value>) -> Group {
        Group {
            key,
            accs: self.plan.specs.iter().map(Acc::new).collect(),
        }
    }

    pub(super) fn push(&mut self, row: &Row) {
        let plan = self.plan;
        let compiled = self.compiled.get_or_insert_with(|| Compiled {
            keys: plan
                .group_by
                .iter()
                .map(|e| CompiledExpr::new(e, &row.columns))
                .collect(),
            args: plan
                .specs
                .iter()
                .map(|f| AggArg::new(f, &row.columns))
                .collect(),
        });
        let idx = if plan.group_by.is_empty() {
            0
        } else {
            let key: Vec<Value> = compiled.keys.iter().map(|e| e.eval(row)).collect();
            let next = self.groups.len();
            let found = if let [k] = key.as_slice() {
                *self.single.entry(value_key(k)).or_insert(next)
            } else {
                *self.multi.entry(row_key(&key)).or_insert(next)
            };
            match found {
                i if i < next => i,
                _ => {
                    let g = self.new_group(key);
                    self.groups.push(g);
                    self.groups.len() - 1
                }
            }
        };
        let compiled = self.compiled.as_ref().expect("compiled above");
        let group = &mut self.groups[idx];
        for (acc, arg) in group.accs.iter_mut().zip(&compiled.args) {
            let v = if acc.needs_arg() {
                arg.eval(row)
            } else {
                Value::Null
            };
            acc.push(v);
        }
    }

    pub(super) fn finish(
        self,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<QueryOutput, MqdbError> {
        let plan = self.plan;
        let select = plan.select;
        let group_by = plan.group_by;
        let columns: Vec<String> = select
            .projection
            .iter()
            .enumerate()
            .map(|(i, item)| projection_col_name(item, i))
            .collect();
        let agg_value = |g: &Group, f: &Function| {
            plan.specs
                .iter()
                .position(|s| s == f)
                .map_or(Value::Null, |i| g.accs[i].value())
        };
        let mut kept: Vec<&Group> = self
            .groups
            .iter()
            .take_while(|_| !limits::stop())
            .filter(|g| {
                select.having.as_ref().is_none_or(|h| {
                    eval_agg_expr_value(h, group_by, &g.key, &|f| agg_value(g, f)).is_truthy()
                })
            })
            .collect();
        if !plan.order_by.is_empty() {
            let keys: Vec<Vec<Value>> = kept
                .iter()
                .map(|g| {
                    plan.order_by
                        .iter()
                        .map(|(e, _)| {
                            eval_agg_expr_value(e, group_by, &g.key, &|f| agg_value(g, f))
                        })
                        .collect()
                })
                .collect();
            let mut order: Vec<usize> = (0..kept.len()).collect();
            order.sort_by(|&a, &b| {
                for (i, (_, dir)) in plan.order_by.iter().enumerate() {
                    let ord = dir.cmp(&keys[a][i], &keys[b][i]);
                    if ord.is_ne() {
                        return ord;
                    }
                }
                std::cmp::Ordering::Equal
            });
            kept = order.into_iter().map(|i| kept[i]).collect();
        }
        let out_rows: Vec<Vec<Value>> = kept
            .iter()
            .take_while(|_| !limits::stop())
            .map(|g| eval_agg_row(&select.projection, group_by, &g.key, &|f| agg_value(g, f)))
            .collect();
        Ok(QueryOutput {
            columns,
            rows: apply_limit_offset(out_rows, limit, offset),
        })
    }
}

/// Resolves an `ORDER BY` name referring to a `SELECT ... AS` alias.
pub(super) fn resolve_order_expr_alias(expr: &Expr, projection: &[SelectItem]) -> Expr {
    if let Some(e) = projection_ordinal(expr, projection) {
        return e;
    }
    if let Expr::Identifier(id) = expr {
        for item in projection {
            if let SelectItem::ExprWithAlias { expr: inner, alias } = item
                && alias.value.eq_ignore_ascii_case(&id.value)
            {
                return inner.clone();
            }
        }
    }
    expr.clone()
}

fn func_name(f: &Function) -> String {
    f.name
        .0
        .last()
        .map(ident_value)
        .unwrap_or("")
        .to_lowercase()
}

fn is_distinct(f: &Function) -> bool {
    matches!(
        &f.args,
        FunctionArguments::List(al) if al.duplicate_treatment == Some(DuplicateTreatment::Distinct)
    )
}

/// Separator of `group_concat`/`string_agg`, read as a literal from the AST.
fn agg_separator(f: &Function) -> String {
    if let FunctionArguments::List(al) = &f.args
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v)))) = al.args.get(1)
        && let Value::Str(s) = eval_sql_value(&v.value)
    {
        return s.to_string();
    }
    ",".to_string()
}

impl<'a> SqlEngine<'a> {
    pub(super) fn project_and_aggregate(
        &self,
        select: &Select,
        rows: Vec<Row>,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
        known_columns: &[String],
    ) -> Result<QueryOutput, MqdbError> {
        let group_by_exprs = group_by_of(select);
        let is_agg = has_aggregate(&select.projection);

        if is_agg || !group_by_exprs.is_empty() {
            if !known_columns.is_empty() {
                for e in &group_by_exprs {
                    validate_expr_columns(e, known_columns)?;
                }
            }
            return self.aggregate(select, rows, order_by, limit, offset, &group_by_exprs);
        }

        let columns = projection_columns(&select.projection, rows.first(), known_columns);
        let mut rows = rows;
        let distinct = select.distinct.is_some();
        let (skip, take) = limit_offset_counts(limit, offset);

        // A plain identifier may name a SELECT alias.
        if let Some(ob) = order_by
            && let OrderByKind::Expressions(exprs) = &ob.kind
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
            let keep = take.filter(|_| !distinct).map(|t| t.saturating_add(skip));
            apply_order_by_exprs(&mut rows, &resolved, keep);
        }

        let project = |rows: Vec<Row>| -> Vec<Vec<Value>> {
            let Some(first) = rows.first() else {
                return Vec::new();
            };
            let projector = Projector::new(&select.projection, &first.columns);
            rows.iter()
                .take_while(|_| !limits::stop())
                .map(|row| projector.project(row))
                .collect()
        };
        let result = if distinct {
            let mut seen = std::collections::HashSet::new();
            let cells: Vec<Vec<Value>> = project(rows)
                .into_iter()
                .filter(|cells| seen.insert(row_key(cells)))
                .collect();
            apply_limit_offset(cells, limit, offset)
        } else {
            project(apply_limit_offset(rows, limit, offset))
        };

        Ok(QueryOutput {
            columns,
            rows: result,
        })
    }

    fn aggregate(
        &self,
        select: &Select,
        rows: Vec<Row>,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
        group_by_exprs: &[Expr],
    ) -> Result<QueryOutput, MqdbError> {
        let plan = AggPlan::new(select, group_by_exprs, order_by)?;
        let mut agg = plan.aggregator();
        for row in &rows {
            if limits::stop() {
                limits::check()?;
            }
            agg.push(row);
        }
        agg.finish(limit, offset)
    }
}
