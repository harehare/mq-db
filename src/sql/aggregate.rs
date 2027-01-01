//! Projection, `GROUP BY`, aggregates and `HAVING`.

use super::aggregate_kind::AggKind;
use super::analysis::ident_value;
use super::analysis::{validate_expr_columns, value_to_expr};
use super::column::{Column, Columns};
use super::compiled::{CompiledExpr, column_index, eval_const};
use super::engine::SqlEngine;
use super::function::function_name;
use super::limits;
use super::median::Median;
use super::output::QueryOutput;
use super::result_ops::{
    RowKey, SortDir, apply_limit_offset, apply_order_by, limit_offset_counts, reorder, sorted_order,
};
use super::value::eval_sql_value;
use super::value::numeric;
use super::value::{Row, Value, ValueKey, row_key, value_key};
use super::volatile::{OutputValues, volatile_output};
use super::wildcard::Wildcard;
use crate::MqdbError;
use rustc_hash::{FxHashMap, FxHashSet};
use sqlparser::ast::{
    Distinct, DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentClause, FunctionArguments, GroupByExpr, OrderByExpr, OrderByKind, Query,
    Select, SelectItem, Visit, VisitMut, Visitor, VisitorMut,
};
use std::ops::ControlFlow;

/// The names of the output columns of `projection` over rows of `columns`,
/// which are empty when unknown.
pub(super) fn projection_columns(projection: &[SelectItem], columns: &[Column]) -> Vec<String> {
    let is_lone_star = matches!(projection, [SelectItem::Wildcard(_)]);
    let mut names = Vec::with_capacity(projection.len());

    for (i, item) in projection.iter().enumerate() {
        match item {
            // With no known columns, a `*` among other items stands for itself.
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
                if !columns.is_empty() || is_lone_star =>
            {
                let shown = Wildcard::of(item).positions(columns);
                names.extend(shown.into_iter().map(|i| columns[i].name().to_string()));
            }
            _ => names.push(projection_col_name(item, i)),
        }
    }

    names
}

pub(super) fn projection_col_name(item: &SelectItem, idx: usize) -> String {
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
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => "*".to_string(),
        _ => format!("col{}", idx),
    }
}

enum ProjItem<'e> {
    Expr(CompiledExpr<'e>),
    Column(usize),
}

pub(super) struct Projector<'e> {
    items: Vec<ProjItem<'e>>,
}

impl<'e> Projector<'e> {
    pub(super) fn new(projection: &'e [SelectItem], columns: &Columns) -> Self {
        Self::with_values(projection, columns, &OutputValues::default())
    }

    fn with_values(projection: &'e [SelectItem], columns: &Columns, values: &OutputValues) -> Self {
        let mut items = Vec::with_capacity(projection.len());

        for (i, item) in projection.iter().enumerate() {
            if let Some(at) = values.position(i) {
                items.push(ProjItem::Column(at));
                continue;
            }

            match item {
                SelectItem::UnnamedExpr(e)
                | SelectItem::ExprWithAlias { expr: e, .. }
                | SelectItem::ExprWithAliases { expr: e, .. } => {
                    items.push(ProjItem::Expr(CompiledExpr::new(e, columns)));
                }
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                    let shown = Wildcard::of(item).positions(columns);
                    items.extend(shown.into_iter().map(ProjItem::Column));
                }
            }
        }

        Self { items }
    }

    pub(super) fn project(&self, row: &Row) -> Vec<Value> {
        let cells: Vec<Value> = self
            .items
            .iter()
            .map(|item| match item {
                ProjItem::Expr(e) => e.eval(row),
                ProjItem::Column(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
            })
            .collect();
        limits::hold_built(&cells);
        cells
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
                        if !contains_aggregate(e) && !matches!(e, Expr::Value(_)) =>
                    {
                        Some(e.clone())
                    }
                    _ => None,
                })
                .collect()
        }
    }
}

/// [`group_by_of`], with a name that is not among `columns` read as a SELECT alias.
pub(super) fn group_keys(select: &Select, columns: &[Column]) -> Vec<Expr> {
    group_by_of(select)
        .into_iter()
        .map(|key| {
            let name = unnested(&key);

            if !matches!(name, Expr::Identifier(_)) {
                return key;
            }

            if column_index(name, columns).is_some() {
                return name.clone();
            }

            let aliased = resolve_order_expr_alias(name, &select.projection);

            // An aggregate cannot be a key, so its alias stays an unknown column.
            if contains_aggregate(&aliased) {
                key
            } else {
                aliased
            }
        })
        .collect()
}

/// `expr` without the parentheses around it.
fn unnested(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => unnested(inner),
        other => other,
    }
}

/// The SELECT item an integer literal `n` names (1-based), as in `ORDER BY 2`.
fn ordinal_item(expr: &Expr, projection: &[SelectItem]) -> Option<usize> {
    let Expr::Value(v) = expr else {
        return None;
    };
    let sqlparser::ast::Value::Number(n, _) = &v.value else {
        return None;
    };
    let idx = n.parse::<usize>().ok()?.checked_sub(1)?;

    matches!(
        projection.get(idx)?,
        SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
    )
    .then_some(idx)
}

/// The SELECT item that `expr` names by position or alias.
pub(super) fn order_item(expr: &Expr, projection: &[SelectItem]) -> Option<usize> {
    if let Some(i) = ordinal_item(expr, projection) {
        return Some(i);
    }

    let Expr::Identifier(id) = expr else {
        return None;
    };

    projection.iter().position(|item| {
        matches!(item, SelectItem::ExprWithAlias { alias, .. }
            if alias.value.eq_ignore_ascii_case(&id.value))
    })
}

fn item_expr(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => Some(e),
        _ => None,
    }
}

fn projection_ordinal(expr: &Expr, projection: &[SelectItem]) -> Option<Expr> {
    item_expr(&projection[ordinal_item(expr, projection)?]).cloned()
}

pub(super) fn has_aggregate(projection: &[SelectItem]) -> bool {
    projection.iter().any(|item| match item {
        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
            contains_aggregate(e)
        }
        _ => false,
    })
}

pub(super) fn contains_aggregate(expr: &Expr) -> bool {
    let mut calls = Vec::new();
    collect_aggregates(expr, &mut calls);
    !calls.is_empty()
}

fn is_agg_expr(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(f) if f.over.is_none() && {
        let name = f.name.0.last().map(ident_value).unwrap_or("").to_lowercase();
        is_aggregate_name(&name)
    })
}

pub(super) fn is_aggregate_name(name: &str) -> bool {
    AggKind::from_name(name).is_some()
}

/// Rejects a column of `expr`, written as `shown`, that is neither grouped nor
/// aggregated, instead of silently picking a row.
fn validate_grouped(expr: &Expr, shown: &Expr, group_by: &[Expr]) -> Result<(), MqdbError> {
    if has_free_column(&substitute_grouped(expr, group_by, &[], &|_| Value::Null)) {
        return Err(MqdbError::SqlExec(format!(
            "column \"{shown}\" must appear in the GROUP BY clause or be used in an aggregate function"
        )));
    }

    Ok(())
}

/// Spells each column in `expr` in one way, so that `x`, `X` and `t.x` compare
/// equal when they read the same one of `columns`.
fn canonical(expr: &Expr, columns: &[Column]) -> Expr {
    struct Canonical<'c> {
        columns: &'c [Column],
        in_subquery: usize,
    }

    impl VisitorMut for Canonical<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.in_subquery += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.in_subquery -= 1;
            ControlFlow::Continue(())
        }

        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if self.in_subquery == 0
                && let Some(at) = column_index(expr, self.columns)
            {
                *expr = self.columns[at].to_expr();
            }

            ControlFlow::Continue(())
        }
    }

    let mut out = expr.clone();
    let _ = VisitMut::visit(
        &mut out,
        &mut Canonical {
            columns,
            in_subquery: 0,
        },
    );
    out
}

/// `expr` with each output column it names replaced by that item of
/// `projection`. A grouped column goes first, and an aggregate reads only the
/// columns of its input.
fn substitute_outputs(
    expr: &Expr,
    projection: &[SelectItem],
    group_by: &[Expr],
    columns: &[Column],
) -> Expr {
    struct Outputs<'p> {
        projection: &'p [SelectItem],
        group_by: &'p [Expr],
        columns: &'p [Column],
        /// Open subqueries and aggregate calls.
        depth: usize,
    }

    impl VisitorMut for Outputs<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            self.depth += usize::from(is_agg_expr(expr));
            ControlFlow::Continue(())
        }

        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if is_agg_expr(expr) {
                self.depth -= 1;
            } else if self.depth == 0
                && let Expr::Identifier(name) = &*expr
                && !self.group_by.contains(&canonical(expr, self.columns))
                && let Some(output) = output_expr(&name.value, self.projection)
            {
                *expr = output;
            }

            ControlFlow::Continue(())
        }
    }

    let mut out = expr.clone();
    let _ = VisitMut::visit(
        &mut out,
        &mut Outputs {
            projection,
            group_by,
            columns,
            depth: 0,
        },
    );
    out
}

/// The SELECT item whose output column is called `name`.
fn output_expr(name: &str, projection: &[SelectItem]) -> Option<Expr> {
    projection
        .iter()
        .enumerate()
        .find_map(|(i, item)| match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }
                if projection_col_name(item, i).eq_ignore_ascii_case(name) =>
            {
                Some(expr.clone())
            }
            _ => None,
        })
}

enum AggArg<'e> {
    Expr(CompiledExpr<'e>),
    Pair(CompiledExpr<'e>, CompiledExpr<'e>),
    Star,
    Missing,
}

impl<'e> AggArg<'e> {
    fn new(f: &'e Function, columns: &Columns) -> Self {
        // The values are those of `ORDER BY`; the argument is the fraction.
        if let [key] = f.within_group.as_slice() {
            return AggArg::Expr(CompiledExpr::new(&key.expr, columns));
        }

        let FunctionArguments::List(al) = &f.args else {
            return AggArg::Missing;
        };
        if matches!(agg_kind(f), Some(AggKind::Object | AggKind::Extreme { .. }))
            && let [
                FunctionArg::Unnamed(FunctionArgExpr::Expr(key)),
                FunctionArg::Unnamed(FunctionArgExpr::Expr(value)),
            ] = al.args.as_slice()
        {
            return AggArg::Pair(
                CompiledExpr::new(key, columns),
                CompiledExpr::new(value, columns),
            );
        }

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
            AggArg::Pair(..) | AggArg::Missing => Value::Null,
        }
    }
}

pub(super) const PERCENTILE_FRACTION: &str =
    "percentile_cont() or percentile_disc() needs one constant fraction between 0 and 1";

/// The constant fraction of `percentile_cont(p)`, if within 0 to 1.
pub(super) fn percentile_fraction(f: &Function) -> Option<f64> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v)))] = list.args.as_slice() else {
        return None;
    };
    match &v.value {
        sqlparser::ast::Value::Number(n, _) => n.parse().ok().filter(|p| (0.0..=1.0).contains(p)),
        _ => None,
    }
}

/// The position in `len` sorted values of the first one that reaches `fraction`.
fn discrete_index(len: usize, fraction: f64) -> usize {
    ((fraction * len as f64).ceil() as usize)
        .saturating_sub(1)
        .min(len - 1)
}

/// The value at `fraction` of the sorted values, interpolated between two.
fn percentile_cont(values: &[f64], fraction: f64, desc: bool) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);

    if desc {
        sorted.reverse();
    }

    let Some(last) = sorted.len().checked_sub(1) else {
        return Value::Null;
    };
    let at = fraction * last as f64;
    let (low, high) = (sorted[at.floor() as usize], sorted[at.ceil() as usize]);

    Value::Float(low + (high - low) * at.fract())
}

/// The first of the sorted values that reaches `fraction`, unchanged.
fn percentile_disc(values: &[Value], fraction: f64, desc: bool) -> Value {
    if values.is_empty() {
        return Value::Null;
    }

    let mut sorted: Vec<&Value> = values.iter().collect();
    sorted.sort_by(|a, b| {
        let order = a.sort_cmp(b);
        if desc { order.reverse() } else { order }
    });

    sorted[discrete_index(sorted.len(), fraction)].clone()
}

fn empty_f64_sum() -> f64 {
    std::iter::empty::<f64>().sum()
}

/// The running state of one aggregate over one group or window frame.
#[derive(Clone)]
pub(super) enum Acc {
    Count(i64),
    // Passes each value to the inner accumulator once.
    Distinct(FxHashSet<ValueKey>, Box<Acc>),
    Array(Vec<serde_json::Value>),
    Object(serde_json::Map<String, serde_json::Value>),
    Median(Median),
    Percentile {
        values: Vec<f64>,
        fraction: f64,
        desc: bool,
    },
    DiscretePercentile {
        values: Vec<Value>,
        fraction: f64,
        desc: bool,
    },
    CountIf(i64),
    // The value of the greatest or least non-`NULL` key so far.
    Extreme {
        max: bool,
        best: Option<(Value, Value)>,
    },
    AnyValue(Option<Value>),
    // Values with their counts, in order of first appearance.
    Mode(FxHashMap<ValueKey, usize>, Vec<(Value, usize)>, usize),
    // Welford's running count, mean and sum of squared deviations.
    Spread {
        n: usize,
        mean: f64,
        m2: f64,
        sample: bool,
        sqrt: bool,
    },
    Bool {
        all: bool,
        value: Option<bool>,
    },
    Concat(String, String, bool),
    // Float total, plus the exact integer total while every input is an integer.
    Sum(f64, Option<i64>, bool),
    Min(Option<Value>),
    Max(Option<Value>),
    Avg(f64, usize),
    // Holds back `(ORDER BY keys, argument, second argument)` until all are in.
    Ordered {
        dirs: Vec<SortDir>,
        keys: Vec<Value>,
        args: Vec<(Value, Option<Value>)>,
        inner: Box<Acc>,
    },
}

/// The `ORDER BY` written inside an aggregate's parentheses.
fn agg_order_by(f: &Function) -> &[OrderByExpr] {
    let FunctionArguments::List(list) = &f.args else {
        return &[];
    };
    list.clauses
        .iter()
        .find_map(|c| match c {
            FunctionArgumentClause::OrderBy(exprs) => Some(exprs.as_slice()),
            _ => None,
        })
        .unwrap_or_default()
}

impl Acc {
    fn new(f: &Function) -> Self {
        let kind = agg_kind(f).expect("only aggregate calls get an accumulator");
        let acc = match kind {
            AggKind::Count => Acc::Count(0),
            AggKind::Array => Acc::Array(Vec::new()),
            AggKind::Object => Acc::Object(serde_json::Map::new()),
            AggKind::Median => Acc::Median(Median::default()),
            AggKind::Percentile { disc } => {
                let fraction = percentile_fraction(f).expect("checked before execution");
                let desc = f.within_group.iter().any(|k| SortDir::new(k).is_desc());

                if disc {
                    Acc::DiscretePercentile {
                        values: Vec::new(),
                        fraction,
                        desc,
                    }
                } else {
                    Acc::Percentile {
                        values: Vec::new(),
                        fraction,
                        desc,
                    }
                }
            }
            AggKind::CountIf => Acc::CountIf(0),
            AggKind::Extreme { max } => Acc::Extreme { max, best: None },
            AggKind::AnyValue => Acc::AnyValue(None),
            AggKind::Mode => Acc::Mode(FxHashMap::default(), Vec::new(), 0),
            AggKind::Spread { sample, sqrt } => Acc::Spread {
                n: 0,
                mean: 0.0,
                m2: 0.0,
                sample,
                sqrt,
            },
            AggKind::Bool { all } => Acc::Bool { all, value: None },
            AggKind::Concat => Acc::Concat(String::new(), agg_separator(f), false),
            AggKind::Sum => Acc::Sum(empty_f64_sum(), Some(0), false),
            AggKind::Min => Acc::Min(None),
            AggKind::Max => Acc::Max(None),
            AggKind::Avg => Acc::Avg(empty_f64_sum(), 0),
        };

        let acc = if is_distinct(f) {
            Acc::Distinct(FxHashSet::default(), Box::new(acc))
        } else {
            acc
        };
        let order_by = agg_order_by(f);

        if order_by.is_empty() {
            acc
        } else {
            Acc::Ordered {
                dirs: order_by.iter().map(SortDir::new).collect(),
                keys: Vec::new(),
                args: Vec::new(),
                inner: Box::new(acc),
            }
        }
    }

    fn push(&mut self, v: Value) {
        match self {
            Acc::Count(n) => *n += i64::from(!v.is_null()),
            Acc::CountIf(n) => *n += i64::from(v.is_truthy()),
            Acc::Distinct(seen, inner) => {
                let built = limits::built_len(&v);

                if seen.insert(value_key(&v)) {
                    limits::hold(built);
                    inner.push(v);
                }
            }
            Acc::Array(items) => {
                limits::hold(v.as_str().map_or(0, str::len));
                items.push(v.to_json());
            }
            // Takes two arguments, through `push_pair`.
            Acc::Object(_) => {}
            Acc::Median(median) => {
                if let Some(x) = numeric(v).as_f64() {
                    median.push(x);
                }
            }
            Acc::Percentile { values, .. } => {
                values.extend(numeric(v).as_f64());
            }
            Acc::DiscretePercentile { values, .. } => {
                if !v.is_null() {
                    limits::hold_built([&v]);
                    values.push(v);
                }
            }
            // Takes two arguments, through `push_pair`.
            Acc::Extreme { .. } => {}
            Acc::AnyValue(seen) => {
                if seen.is_none() && !v.is_null() {
                    limits::hold_built([&v]);
                    *seen = Some(v);
                }
            }
            Acc::Mode(index, counts, leader) => {
                if !v.is_null() {
                    let built = limits::built_len(&v);
                    let at = *index.entry(value_key(&v)).or_insert(counts.len());
                    match counts.get_mut(at) {
                        Some((_, n)) => *n += 1,
                        None => {
                            limits::hold(built);
                            counts.push((v, 1));
                        }
                    }

                    // Of equally frequent values, the one seen first leads.
                    let (n, best) = (counts[at].1, counts[*leader].1);

                    if n > best || (n == best && at < *leader) {
                        *leader = at;
                    }
                }
            }
            Acc::Spread { n, mean, m2, .. } => {
                if let Some(x) = numeric(v).as_f64() {
                    *n += 1;
                    let delta = x - *mean;
                    *mean += delta / *n as f64;
                    *m2 += delta * (x - *mean);
                }
            }
            Acc::Bool { all, value } => {
                if !v.is_null() {
                    let truthy = v.is_truthy();
                    *value = Some(match *value {
                        Some(seen) if *all => seen && truthy,
                        Some(seen) => seen || truthy,
                        None => truthy,
                    });
                }
            }
            Acc::Concat(out, sep, any) => {
                if !matches!(v, Value::Null) {
                    if *any {
                        out.push_str(sep);
                    }

                    let text = v.display();
                    limits::hold(text.len());
                    out.push_str(&text);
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
                let keep = cur.as_ref().is_some_and(|c| c.sort_cmp(&v).is_le());

                if !keep {
                    hold_growth(cur.as_ref(), &v);
                    *cur = Some(v);
                }
            }
            Acc::Max(cur) => {
                let keep = cur.as_ref().is_some_and(|c| c.sort_cmp(&v).is_gt());

                if !keep {
                    hold_growth(cur.as_ref(), &v);
                    *cur = Some(v);
                }
            }
            Acc::Avg(sum, n) => {
                if let Some(x) = numeric(v).as_f64() {
                    *sum += x;
                    *n += 1;
                }
            }
            // Fed through `push_ordered`.
            Acc::Ordered { .. } => {}
        }
    }

    /// The two arguments of `json_object_agg(key, value)` or `max_by(value, key)`.
    /// `NULL` keys are skipped. In an object a later value replaces an earlier one
    /// of the same key; for `max_by` and `min_by` the first of a tie stays.
    fn push_pair(&mut self, first: Value, second: Value) {
        match self {
            Acc::Extreme { max, best } => {
                let (value, key) = (first, second);
                let wins = !key.is_null()
                    && best.as_ref().is_none_or(|(_, held)| {
                        let order = key.sort_cmp(held);
                        if *max { order.is_gt() } else { order.is_lt() }
                    });
                if wins {
                    hold_growth(best.as_ref().map(|b| &b.0), &value);
                    hold_growth(best.as_ref().map(|b| &b.1), &key);
                    *best = Some((value, key));
                }
            }
            Acc::Object(map) if !first.is_null() => {
                let key = first.display();
                limits::hold(key.len() + second.as_str().map_or(0, str::len));
                map.insert(key, second.to_json());
            }
            Acc::Distinct(_, inner) => inner.push_pair(first, second),
            _ => {}
        }
    }

    pub(super) fn add(&mut self, input: AggInput) {
        match input {
            AggInput::One(value) => self.push(value),
            AggInput::Pair(first, second) => self.push_pair(first, second),
            AggInput::Ordered(input) => self.push_ordered(input.keys, input.first, input.second),
        }
    }

    fn push_ordered(&mut self, sort_keys: Vec<Value>, arg: Value, second: Option<Value>) {
        if let Acc::Ordered { keys, args, .. } = self {
            limits::hold_built(sort_keys.iter().chain([&arg]).chain(&second));
            keys.extend(sort_keys);
            args.push((arg, second));
        }
    }

    pub(super) fn value(&self) -> Value {
        match self {
            Acc::Count(n) => Value::Int(*n),
            Acc::Distinct(_, inner) => inner.value(),
            Acc::Array(items) if items.is_empty() => Value::Null,
            Acc::Array(items) => Value::str(serde_json::Value::from(items.clone()).to_string()),
            Acc::Object(map) if map.is_empty() => Value::Null,
            Acc::Object(map) => Value::str(serde_json::Value::from(map.clone()).to_string()),
            Acc::Median(median) => median.value().map_or(Value::Null, Value::Float),
            Acc::Percentile {
                values,
                fraction,
                desc,
            } => percentile_cont(values, *fraction, *desc),
            Acc::DiscretePercentile {
                values,
                fraction,
                desc,
            } => percentile_disc(values, *fraction, *desc),
            Acc::CountIf(n) => Value::Int(*n),
            Acc::Extreme { best, .. } => best.as_ref().map_or(Value::Null, |(v, _)| v.clone()),
            Acc::AnyValue(seen) => seen.clone().unwrap_or(Value::Null),
            Acc::Mode(_, counts, leader) => {
                counts.get(*leader).map_or(Value::Null, |(v, _)| v.clone())
            }
            Acc::Spread {
                n,
                m2,
                sample,
                sqrt,
                ..
            } => match n.checked_sub(usize::from(*sample)) {
                Some(dof) if dof > 0 => {
                    let variance = *m2 / dof as f64;
                    Value::Float(if *sqrt { variance.sqrt() } else { variance })
                }
                _ => Value::Null,
            },
            Acc::Bool { value, .. } => value.map_or(Value::Null, Value::Bool),
            Acc::Concat(out, _, _) => Value::str(out.as_str()),
            Acc::Sum(_, _, false) => Value::Null,
            Acc::Sum(_, Some(i), true) => Value::Int(*i),
            Acc::Sum(sum, _, true) => Value::Float(*sum),
            Acc::Min(v) | Acc::Max(v) => v.clone().unwrap_or(Value::Null),
            Acc::Avg(_, 0) => Value::Null,
            Acc::Avg(sum, n) => Value::Float(*sum / *n as f64),
            Acc::Ordered {
                dirs,
                keys,
                args,
                inner,
            } => {
                let mut acc = inner.clone();

                for i in sorted_order(keys, dirs, args.len(), None) {
                    match &args[i] {
                        (key, Some(value)) => acc.push_pair(key.clone(), value.clone()),
                        (arg, None) => acc.push(arg.clone()),
                    }
                }

                acc.value()
            }
        }
    }
}

/// Rewrites grouped expressions and aggregate calls to their values.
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
                .position(|g| *g == *other)
                .map(|i| self.keys.get(i).cloned().unwrap_or(Value::Null)),
        };
        if let Some(value) = value {
            *expr = value_to_expr(&value);
        }

        ControlFlow::Continue(())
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

/// Counts open subqueries; breaks on a column read outside any.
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

/// Whether `expr` still names a column outside any subquery.
fn has_free_column(expr: &Expr) -> bool {
    expr.visit(&mut Free(0)).is_break()
}

/// Collects aggregate calls outside any subquery (`.1` is the subquery depth).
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

/// Adds the aggregate calls in `expr`, outside any subquery, to `out`.
fn collect_aggregates(expr: &Expr, out: &mut Vec<Function>) {
    let _ = expr.visit(&mut Collect(out, 0));
}

/// How one expression of an aggregate query gets its value from a group, told
/// apart once rather than for every group.
enum Output<'p> {
    Null,
    Call(usize),
    Key(usize),
    Computed(&'p Expr),
}

impl<'p> Output<'p> {
    fn new(expr: &'p Expr, plan: &AggPlan) -> Self {
        // The common items need no rewriting.
        if let Expr::Function(f) = expr
            && is_agg_expr(expr)
        {
            return plan.call_index(f).map_or(Self::Null, Self::Call);
        }

        match plan.group_by.iter().position(|g| g == expr) {
            Some(i) => Self::Key(i),
            None => Self::Computed(expr),
        }
    }

    fn eval(&self, plan: &AggPlan, group: &Group) -> Value {
        match *self {
            Self::Null => Value::Null,
            Self::Call(i) => group.accs[i].value(),
            Self::Key(i) => group.key.get(i).cloned().unwrap_or(Value::Null),
            Self::Computed(expr) => {
                let agg_value = |f: &Function| {
                    plan.call_index(f)
                        .map_or(Value::Null, |i| group.accs[i].value())
                };

                eval_const(&substitute_grouped(
                    expr,
                    &plan.group_by,
                    &group.key,
                    &agg_value,
                ))
            }
        }
    }
}

/// What a `GROUP BY` / aggregate query computes, resolved once before any row is read.
/// Every column in it is spelled as [`canonical`] does.
pub(super) struct AggPlan {
    /// Names of the output columns.
    names: Vec<String>,
    /// `None` for a wildcard.
    projection: Vec<Option<Expr>>,
    group_by: Vec<Expr>,
    having: Option<Expr>,
    order_by: Vec<(Expr, SortDir, Option<usize>)>,
    specs: Vec<Function>,
}

impl AggPlan {
    /// `columns` are those of the rows read, empty when unknown.
    pub(super) fn new(
        select: &Select,
        group_by: &[Expr],
        order_by: &Option<sqlparser::ast::OrderBy>,
        columns: &[Column],
    ) -> Result<Self, MqdbError> {
        let names = select
            .projection
            .iter()
            .enumerate()
            .map(|(i, item)| projection_col_name(item, i))
            .collect();
        let group_by: Vec<Expr> = group_by.iter().map(|e| canonical(e, columns)).collect();
        let mut projection = Vec::with_capacity(select.projection.len());

        for item in &select.projection {
            projection.push(match item {
                SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                    let expr = canonical(e, columns);
                    validate_grouped(&expr, e, &group_by)?;
                    Some(expr)
                }
                _ => None,
            });
        }

        // `HAVING` and `ORDER BY` may name an output column too.
        let resolve = |e: &Expr| {
            let expr = substitute_outputs(e, &select.projection, &group_by, columns);

            if !columns.is_empty() {
                validate_expr_columns(&expr, columns)?;
            }

            let expr = canonical(&expr, columns);
            validate_grouped(&expr, e, &group_by)?;
            Ok::<_, MqdbError>(expr)
        };
        let having = select.having.as_ref().map(resolve).transpose()?;
        let order_by = match order_by.as_ref().map(|ob| &ob.kind) {
            Some(OrderByKind::Expressions(exprs)) => exprs
                .iter()
                .map(|oe| {
                    let expr = resolve_order_expr_alias(&oe.expr, &select.projection);
                    // An alias already replaced may share its name with a column.
                    let expr = if expr == oe.expr {
                        resolve(&expr)?
                    } else {
                        canonical(&expr, columns)
                    };
                    let output = volatile_output(&oe.expr, &select.projection);
                    Ok((expr, SortDir::new(oe), output))
                })
                .collect::<Result<Vec<_>, MqdbError>>()?,
            _ => Vec::new(),
        };
        let mut specs: Vec<Function> = Vec::new();
        let exprs = projection.iter().flatten().chain(&having);

        for e in exprs.chain(order_by.iter().map(|(e, ..)| e)) {
            collect_aggregates(e, &mut specs);
        }

        // Here rather than at parse time, where `$1` is not bound yet.
        for f in &specs {
            if matches!(agg_kind(f), Some(AggKind::Percentile { .. }))
                && percentile_fraction(f).is_none()
            {
                return Err(MqdbError::SqlExec(PERCENTILE_FRACTION.into()));
            }
        }

        Ok(Self {
            names,
            projection,
            group_by,
            having,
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
            empty: self.specs.iter().map(Acc::new).collect(),
            key_buf: Vec::new(),
            val_buf: Vec::new(),
        };
        if self.group_by.is_empty() {
            agg.groups.push(agg.new_group(Vec::new()));
        }

        agg
    }

    fn call_index(&self, f: &Function) -> Option<usize> {
        self.specs.iter().position(|s| s == f)
    }
}

struct Group {
    key: Vec<Value>,
    accs: Vec<Acc>,
}

/// What an aggregate reads from one row.
#[derive(Clone)]
pub(super) enum AggInput {
    One(Value),
    Pair(Value, Value),
    Ordered(Box<OrderedInput>),
}

/// The input of an aggregate with an `ORDER BY` of its own.
#[derive(Clone)]
pub(super) struct OrderedInput {
    keys: Vec<Value>,
    first: Value,
    second: Option<Value>,
}

impl AggInput {
    /// The bytes of text built for it.
    pub(super) fn built_len(&self) -> usize {
        match self {
            Self::One(value) => limits::built_len(value),
            Self::Pair(first, second) => limits::built_len(first) + limits::built_len(second),
            Self::Ordered(input) => {
                let values = input.keys.iter().chain([&input.first]).chain(&input.second);
                values.map(limits::built_len).sum()
            }
        }
    }
}

/// Counts what `new` holds beyond the value it replaces.
fn hold_growth(old: Option<&Value>, new: &Value) {
    let freed = old.map_or(0, limits::built_len);
    limits::hold(limits::built_len(new).saturating_sub(freed));
}

/// An aggregate call compiled against the columns of its input rows.
pub(super) struct AggCall<'f> {
    function: &'f Function,
    arg: AggArg<'f>,
    order: Vec<CompiledExpr<'f>>,
    filter: Option<CompiledExpr<'f>>,
}

impl<'f> AggCall<'f> {
    pub(super) fn new(function: &'f Function, columns: &Columns) -> Self {
        Self {
            function,
            arg: AggArg::new(function, columns),
            order: agg_order_by(function)
                .iter()
                .map(|o| CompiledExpr::new(&o.expr, columns))
                .collect(),
            filter: function
                .filter
                .as_deref()
                .map(|e| CompiledExpr::new(e, columns)),
        }
    }

    pub(super) fn builds_text(&self) -> bool {
        agg_kind(self.function).is_some_and(AggKind::builds_text)
    }

    pub(super) fn accumulator(&self) -> Acc {
        Acc::new(self.function)
    }

    /// The input `row` gives, or `None` if the `FILTER` rejects it.
    pub(super) fn input(&self, row: &Row) -> Option<AggInput> {
        if self.filter.as_ref().is_some_and(|f| !f.is_truthy(row)) {
            return None;
        }

        let (first, second) = match &self.arg {
            AggArg::Pair(first, second) => (first.eval(row), Some(second.eval(row))),
            arg => (arg.eval(row), None),
        };

        Some(if !self.order.is_empty() {
            AggInput::Ordered(Box::new(OrderedInput {
                keys: self.order.iter().map(|e| e.eval(row)).collect(),
                first,
                second,
            }))
        } else if let Some(second) = second {
            AggInput::Pair(first, second)
        } else {
            AggInput::One(first)
        })
    }
}

struct Compiled<'p> {
    keys: Vec<CompiledExpr<'p>>,
    calls: Vec<AggCall<'p>>,
}

/// Folds rows into per-group accumulators without keeping the rows.
pub(super) struct Aggregator<'p> {
    plan: &'p AggPlan,
    compiled: Option<Compiled<'p>>,
    groups: Vec<Group>,
    single: FxHashMap<ValueKey, usize>,
    multi: FxHashMap<Vec<ValueKey>, usize>,
    /// The accumulators every group starts from.
    empty: Vec<Acc>,
    /// Reused by each row's `GROUP BY` of several keys.
    key_buf: Vec<ValueKey>,
    val_buf: Vec<Value>,
}

impl<'p> Aggregator<'p> {
    fn new_group(&self, key: Vec<Value>) -> Group {
        Group {
            key,
            accs: self.empty.clone(),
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
            calls: plan
                .specs
                .iter()
                .map(|f| AggCall::new(f, &row.columns))
                .collect(),
        });
        let idx = if plan.group_by.is_empty() {
            0
        } else {
            let next = self.groups.len();
            // The group's key values are built only for a new group.
            let (found, key) = if let [k] = compiled.keys.as_slice() {
                let value = k.eval(row);
                let built = limits::built_len(&value);
                let found = *self.single.entry(value_key(&value)).or_insert(next);

                if found == next {
                    limits::hold(built);
                }

                (found, (found == next).then(|| vec![value]))
            } else {
                // Evaluated once: a key such as `random()` differs each time.
                self.val_buf.clear();
                self.val_buf
                    .extend(compiled.keys.iter().map(|e| e.eval(row)));
                let built: usize = self.val_buf.iter().map(limits::built_len).sum();
                self.key_buf.clear();
                self.key_buf.extend(self.val_buf.iter().map(value_key));
                match self.multi.get(self.key_buf.as_slice()) {
                    Some(&found) => (found, None),
                    None => {
                        limits::hold(built);
                        self.multi.insert(self.key_buf.clone(), next);
                        (next, Some(std::mem::take(&mut self.val_buf)))
                    }
                }
            };
            if let Some(key) = key {
                let group = self.new_group(key);
                self.groups.push(group);
            }

            found
        };
        let compiled = self.compiled.as_ref().expect("compiled above");
        let group = &mut self.groups[idx];

        for (acc, call) in group.accs.iter_mut().zip(&compiled.calls) {
            if let Some(input) = call.input(row) {
                acc.add(input);
            }
        }
    }

    /// Counts `rows` at once if every aggregate is a plain `count(*)` with no
    /// `GROUP BY`; `false`, counting nothing, otherwise.
    pub(super) fn count_rows(&mut self, rows: usize) -> bool {
        let countable = self.plan.group_by.is_empty()
            && !self.plan.specs.is_empty()
            && self.plan.specs.iter().all(is_count_star);

        if countable {
            for acc in &mut self.groups[0].accs {
                if let Acc::Count(n) = acc {
                    *n += rows as i64;
                }
            }
        }

        countable
    }

    pub(super) fn finish(
        self,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<QueryOutput, MqdbError> {
        let plan = self.plan;
        let having = plan.having.as_ref().map(|h| Output::new(h, plan));
        let kept: Vec<&Group> = self
            .groups
            .iter()
            .take_while(|_| !limits::stop())
            .filter(|g| having.as_ref().is_none_or(|h| h.eval(plan, g).is_truthy()))
            .collect();
        let projection: Vec<Output> = plan
            .projection
            .iter()
            .map(|item| item.as_ref().map_or(Output::Null, |e| Output::new(e, plan)))
            .collect();
        let mut out_rows: Vec<Vec<Value>> = kept
            .iter()
            .take_while(|_| !limits::stop())
            .map(|g| {
                let cells: Vec<Value> = projection.iter().map(|o| o.eval(plan, g)).collect();
                limits::hold_built(&cells);
                cells
            })
            .collect();

        if !plan.order_by.is_empty() {
            let sort_keys: Vec<Output> = plan
                .order_by
                .iter()
                .map(|(e, ..)| Output::new(e, plan))
                .collect();
            let keys: Vec<Vec<Value>> = kept
                .iter()
                .zip(&out_rows)
                .map(|(g, row)| {
                    plan.order_by
                        .iter()
                        .zip(&sort_keys)
                        .map(|((_, _, output), key)| match output {
                            Some(i) => row[*i].clone(),
                            None => key.eval(plan, g),
                        })
                        .collect()
                })
                .collect();
            let mut order: Vec<usize> = (0..out_rows.len()).collect();
            order.sort_by(|&a, &b| {
                for (i, (_, dir, _)) in plan.order_by.iter().enumerate() {
                    let ord = dir.cmp(&keys[a][i], &keys[b][i]);

                    if ord.is_ne() {
                        return ord;
                    }
                }

                std::cmp::Ordering::Equal
            });
            reorder(&mut out_rows, order);
        }

        Ok(QueryOutput {
            columns: plan.names.clone(),
            rows: apply_limit_offset(out_rows, limit, offset),
        })
    }
}

/// Resolves an `ORDER BY` name referring to a `SELECT ... AS` alias.
pub(super) fn resolve_order_expr_alias(expr: &Expr, projection: &[SelectItem]) -> Expr {
    order_item(expr, projection)
        .and_then(|i| item_expr(&projection[i]))
        .unwrap_or(expr)
        .clone()
}

/// The bound value `key` reads, or the expression it stands for.
fn resolve_row_key(
    key: &Expr,
    projection: &[SelectItem],
    values: &OutputValues,
    known_columns: &[Column],
) -> Result<Result<usize, Expr>, MqdbError> {
    if let Some(at) = volatile_output(key, projection).and_then(|i| values.position(i)) {
        return Ok(Ok(at));
    }

    let expr = resolve_order_expr_alias(key, projection);

    if !known_columns.is_empty() {
        validate_expr_columns(&expr, known_columns)?;
    }

    Ok(Err(expr))
}

fn row_keys<'e>(resolved: &'e [Result<usize, Expr>], columns: &Columns) -> Vec<RowKey<'e>> {
    resolved
        .iter()
        .map(|key| match key {
            Ok(at) => RowKey::Value(*at),
            Err(e) => RowKey::Expr(CompiledExpr::new(e, columns)),
        })
        .collect()
}

/// `DISTINCT ON`: the first row, in the current order, of each value of `exprs`.
fn keep_first_per_key(rows: &mut Vec<Row>, keys: &[RowKey]) {
    let mut seen = std::collections::HashSet::new();
    rows.retain(|row| {
        let key: Vec<Value> = keys.iter().map(|k| k.eval(row)).collect();
        seen.insert(row_key(&key))
    });
}

/// `count(*)`, with no `DISTINCT`, `FILTER` or ordering.
fn is_count_star(f: &Function) -> bool {
    agg_kind(f) == Some(AggKind::Count)
        && f.filter.is_none()
        && !is_distinct(f)
        && agg_order_by(f).is_empty()
        && matches!(
            &f.args,
            FunctionArguments::List(al) if al.clauses.is_empty()
                && matches!(al.args.as_slice(), [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)])
        )
}

pub(super) fn agg_kind(f: &Function) -> Option<AggKind> {
    AggKind::from_name(&function_name(f).to_ascii_lowercase())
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
        known_columns: &[Column],
    ) -> Result<QueryOutput, MqdbError> {
        let columns = rows.first().map_or(known_columns, |row| &row.columns[..]);
        let group_by_exprs = group_keys(select, columns);
        let is_agg = has_aggregate(&select.projection);

        if is_agg || !group_by_exprs.is_empty() {
            if !known_columns.is_empty() {
                for e in &group_by_exprs {
                    validate_expr_columns(e, known_columns)?;
                }
            }

            return self.aggregate(
                select,
                rows,
                order_by,
                limit,
                offset,
                &group_by_exprs,
                known_columns,
            );
        }

        let columns = projection_columns(&select.projection, columns);
        let mut rows = rows;
        let values = OutputValues::bind(select, order_by, &mut rows, known_columns)?;
        let distinct_on = match &select.distinct {
            Some(Distinct::On(exprs)) => exprs.as_slice(),
            _ => &[],
        };
        let distinct = select.distinct.is_some() && distinct_on.is_empty();
        let (skip, take) = limit_offset_counts(limit, offset);

        // A plain identifier may name a SELECT alias.
        if let Some(ob) = order_by
            && let OrderByKind::Expressions(exprs) = &ob.kind
        {
            let resolved = exprs
                .iter()
                .map(|oe| resolve_row_key(&oe.expr, &select.projection, &values, known_columns))
                .collect::<Result<Vec<_>, _>>()?;
            let dirs: Vec<SortDir> = exprs.iter().map(SortDir::new).collect();

            // Rows that `DISTINCT` will drop must not count towards the limit.
            let keep = take
                .filter(|_| select.distinct.is_none())
                .map(|t| t.saturating_add(skip));

            if let Some(first) = rows.first() {
                let keys = row_keys(&resolved, &first.columns);
                apply_order_by(&mut rows, &keys, &dirs, keep);
            }
        }

        if !distinct_on.is_empty() {
            let resolved = distinct_on
                .iter()
                .map(|e| resolve_row_key(e, &select.projection, &values, known_columns))
                .collect::<Result<Vec<_>, _>>()?;

            if let Some(first) = rows.first() {
                let keys = row_keys(&resolved, &first.columns);
                keep_first_per_key(&mut rows, &keys);
            }
        }

        let project = |rows: Vec<Row>| -> Vec<Vec<Value>> {
            let Some(first) = rows.first() else {
                return Vec::new();
            };
            let projector = Projector::with_values(&select.projection, &first.columns, &values);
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

    #[allow(clippy::too_many_arguments)]
    fn aggregate(
        &self,
        select: &Select,
        rows: Vec<Row>,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
        group_by_exprs: &[Expr],
        known_columns: &[Column],
    ) -> Result<QueryOutput, MqdbError> {
        let plan = AggPlan::new(select, group_by_exprs, order_by, known_columns)?;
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
