//! Window functions and `QUALIFY`. Each call is computed into a hidden column
//! that the rest of the query reads.

use super::aggregate::{AggCall, agg_kind};
use super::aggregate_kind::AggKind;
use super::compiled::{CompiledExpr, eval_const};
use super::function::{arg_expr, args, function_name};
use super::limits;
use super::result_ops::SortDir;
use super::value::numeric;
use super::value::{Row, Value, ValueKey, row_key};
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, Ident, NamedWindowExpr, OrderBy, OrderByExpr,
    Query, Select, SelectItem, Visit, Visitor, WindowFrame, WindowFrameBound, WindowFrameUnits,
    WindowSpec, WindowType, visit_expressions_mut,
};
use std::ops::ControlFlow;
use std::sync::Arc;

/// Functions that only exist with `OVER`.
pub(super) fn is_window_only_name(name: &str) -> bool {
    matches!(
        name,
        "row_number"
            | "rank"
            | "dense_rank"
            | "percent_rank"
            | "cume_dist"
            | "ntile"
            | "lag"
            | "lead"
            | "first_value"
            | "last_value"
            | "nth_value"
    )
}

const MAX_WINDOW_TEXT: usize = 100_000_000;

pub(super) const HIDDEN_PREFIX: &str = "__window_";

/// Calls `f` on every expression of `node`, leaving nested queries to their own SELECT.
pub(super) fn visit_own_expressions<N: Visit>(
    node: &N,
    f: impl FnMut(&Expr) -> ControlFlow<()>,
) -> ControlFlow<()> {
    struct Own<F> {
        depth: usize,
        f: F,
    }

    impl<F: FnMut(&Expr) -> ControlFlow<()>> Visitor for Own<F> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
            if self.depth == 0 {
                (self.f)(e)
            } else {
                ControlFlow::Continue(())
            }
        }
    }

    node.visit(&mut Own { depth: 0, f })
}

pub(super) fn has_window_or_qualify(select: &Select, order_by: &Option<OrderBy>) -> bool {
    if select.qualify.is_some() {
        return true;
    }

    let is_window = |e: &Expr| {
        if matches!(e, Expr::Function(f) if f.over.is_some()) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    visit_own_expressions(&select.projection, is_window).is_break()
        || visit_own_expressions(order_by, is_window).is_break()
}

/// Rewritten SELECT, ORDER BY, rows and the schema they resolve against.
pub(super) type Windowed = (Select, Option<OrderBy>, Vec<Row>, Vec<String>);

pub(super) fn apply(
    select: &Select,
    order_by: &Option<OrderBy>,
    mut rows: Vec<Row>,
    known_columns: Vec<String>,
) -> Result<Windowed, MqdbError> {
    let mut select = select.clone();
    let mut order_by = order_by.clone();
    let named = named_windows(&select)?;

    // Replace window calls with references to hidden columns.
    let mut calls: Vec<Function> = Vec::new();
    let mut replace = |e: &mut Expr| {
        if let Expr::Function(f) = e
            && f.over.is_some()
        {
            let idx = calls.iter().position(|c| c == &*f).unwrap_or_else(|| {
                calls.push(f.clone());
                calls.len() - 1
            });
            *e = Expr::Identifier(Ident::new(format!("{HIDDEN_PREFIX}{idx}")));
        }
        ControlFlow::<()>::Continue(())
    };
    for (i, item) in select.projection.iter_mut().enumerate() {
        if let SelectItem::UnnamedExpr(e) = item
            && matches!(e, Expr::Function(f) if f.over.is_some())
        {
            // Keep the column name the un-rewritten item would have had.
            let name = match e {
                Expr::Function(f) => function_name(f).to_string(),
                _ => format!("col{i}"),
            };
            *item = SelectItem::ExprWithAlias {
                expr: e.clone(),
                alias: Ident::new(name),
            };
        }
    }

    let _ = visit_expressions_mut(&mut select.projection, &mut replace);
    let _ = visit_expressions_mut(&mut order_by, &mut replace);
    let _ = visit_expressions_mut(&mut select.qualify, &mut replace);

    // Includes hidden columns, even with no rows.
    let mut schema = rows.first().map_or(known_columns, |r| r.columns.to_vec());

    if !schema.is_empty() {
        schema.extend((0..calls.len()).map(|i| format!("{HIDDEN_PREFIX}{i}")));
    }

    if !calls.is_empty() && !rows.is_empty() {
        let base = Arc::clone(&rows[0].columns);
        let mut values: Vec<Vec<Value>> = Vec::with_capacity(calls.len());

        for f in &calls {
            values.push(compute(f, &named, &rows, &base)?);
        }

        let columns: Arc<[String]> = base
            .iter()
            .cloned()
            .chain((0..calls.len()).map(|i| format!("{HIDDEN_PREFIX}{i}")))
            .collect();
        for (r, row) in rows.iter_mut().enumerate() {
            row.columns = Arc::clone(&columns);
            row.values.extend(values.iter().map(|v| v[r].clone()));
        }
    }

    if let Some(q) = select.qualify.take() {
        let q = resolve_aliases(q, &select.projection);

        if let Some(first) = rows.first() {
            let pred = CompiledExpr::new(&q, &Arc::clone(&first.columns));
            rows.retain(|row| pred.is_truthy(row));
        }
    }

    Ok((select, order_by, rows, schema))
}

/// `QUALIFY rn = 1` may name a SELECT alias; substitute the aliased expression.
fn resolve_aliases(mut expr: Expr, projection: &[SelectItem]) -> Expr {
    let _ = visit_expressions_mut(&mut expr, |e: &mut Expr| {
        if let Expr::Identifier(id) = e
            && let Some(inner) = projection.iter().find_map(|item| match item {
                SelectItem::ExprWithAlias { expr, alias }
                    if alias.value.eq_ignore_ascii_case(&id.value) =>
                {
                    Some(expr.clone())
                }
                _ => None,
            })
        {
            *e = inner;
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

fn named_windows(select: &Select) -> Result<FxHashMap<String, WindowSpec>, MqdbError> {
    let mut out: FxHashMap<String, WindowSpec> = FxHashMap::default();

    for def in &select.named_window {
        let spec = match &def.1 {
            NamedWindowExpr::WindowSpec(spec) => spec.clone(),
            NamedWindowExpr::NamedWindow(other) => out
                .get(&other.value.to_lowercase())
                .cloned()
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown window '{}'", other.value)))?,
        };
        out.insert(def.0.value.to_lowercase(), spec);
    }

    Ok(out)
}

fn window_spec(
    f: &Function,
    named: &FxHashMap<String, WindowSpec>,
) -> Result<WindowSpec, MqdbError> {
    let lookup = |name: &Ident| {
        named
            .get(&name.value.to_lowercase())
            .cloned()
            .ok_or_else(|| MqdbError::SqlExec(format!("unknown window '{}'", name.value)))
    };
    match f.over.as_ref().expect("window call") {
        WindowType::NamedWindow(name) => lookup(name),
        WindowType::WindowSpec(spec) => match &spec.window_name {
            // `OVER (w ORDER BY x)` extends a named window.
            Some(name) => {
                let mut base = lookup(name)?;

                if !spec.partition_by.is_empty() {
                    base.partition_by = spec.partition_by.clone();
                }

                if !spec.order_by.is_empty() {
                    base.order_by = spec.order_by.clone();
                }

                if spec.window_frame.is_some() {
                    base.window_frame = spec.window_frame.clone();
                }

                Ok(base)
            }
            None => Ok(spec.clone()),
        },
    }
}

fn const_int(e: Option<&Expr>, default: i64) -> Result<i64, MqdbError> {
    let Some(e) = e else {
        return Ok(default);
    };
    eval_const(e)
        .as_i64()
        .ok_or_else(|| MqdbError::SqlExec(format!("expected an integer constant, got {e}")))
}

/// One partition, its rows in window order, and where each peer group ends.
struct Partition {
    order: Vec<usize>,
    // peer_end[i]: one past the last position sharing position i's ORDER BY key.
    peer_end: Vec<usize>,
    // peer_start[i]: first position sharing position i's ORDER BY key.
    peer_start: Vec<usize>,
}

fn partitions(spec: &WindowSpec, rows: &[Row], columns: &Arc<[String]>) -> Vec<Partition> {
    let part_exprs: Vec<CompiledExpr> = spec
        .partition_by
        .iter()
        .map(|e| CompiledExpr::new(e, columns))
        .collect();
    let mut groups: FxHashMap<Vec<ValueKey>, usize> = FxHashMap::default();
    let mut members: Vec<Vec<usize>> = Vec::new();

    for (i, row) in rows.iter().enumerate() {
        let key: Vec<Value> = part_exprs.iter().map(|e| e.eval(row)).collect();
        let g = *groups.entry(row_key(&key)).or_insert_with(|| {
            members.push(Vec::new());
            members.len() - 1
        });
        members[g].push(i);
    }

    let order_exprs: Vec<(CompiledExpr, &OrderByExpr)> = spec
        .order_by
        .iter()
        .map(|o| (CompiledExpr::new(&o.expr, columns), o))
        .collect();
    members
        .into_iter()
        .map(|mut order| {
            let keys: FxHashMap<usize, Vec<Value>> = order
                .iter()
                .map(|&i| {
                    (
                        i,
                        order_exprs.iter().map(|(e, _)| e.eval(&rows[i])).collect(),
                    )
                })
                .collect();
            let cmp = |a: &usize, b: &usize| {
                for (k, (_, o)) in order_exprs.iter().enumerate() {
                    let (x, y) = (&keys[a][k], &keys[b][k]);
                    let ord = SortDir::new(o).cmp(x, y);

                    if ord.is_ne() {
                        return ord;
                    }
                }

                std::cmp::Ordering::Equal
            };
            order.sort_by(cmp);
            let n = order.len();
            let mut peer_start = vec![0; n];
            let mut peer_end = vec![n; n];
            let mut start = 0;

            for pos in 1..=n {
                if pos == n || cmp(&order[pos - 1], &order[pos]).is_ne() {
                    for p in start..pos {
                        peer_start[p] = start;
                        peer_end[p] = pos;
                    }

                    start = pos;
                }
            }

            Partition {
                order,
                peer_end,
                peer_start,
            }
        })
        .collect()
}

/// The `[start, end)` positions of the frame for position `pos`.
fn frame_bounds(
    frame: Option<&WindowFrame>,
    has_order: bool,
    part: &Partition,
    pos: usize,
) -> Result<(usize, usize), MqdbError> {
    let n = part.order.len();
    let Some(frame) = frame else {
        // Default frame: up to current peers with ORDER BY, else the whole partition.
        return Ok(if has_order {
            (0, part.peer_end[pos])
        } else {
            (0, n)
        });
    };
    let end_bound = frame
        .end_bound
        .clone()
        .unwrap_or(WindowFrameBound::CurrentRow);
    let resolve = |b: &WindowFrameBound, is_start: bool| -> Result<usize, MqdbError> {
        Ok(match (b, &frame.units) {
            (WindowFrameBound::Preceding(None), _) => 0,
            (WindowFrameBound::Following(None), _) => n,
            (WindowFrameBound::CurrentRow, WindowFrameUnits::Rows) => {
                if is_start {
                    pos
                } else {
                    pos + 1
                }
            }
            (WindowFrameBound::CurrentRow, WindowFrameUnits::Range | WindowFrameUnits::Groups) => {
                if is_start {
                    part.peer_start[pos]
                } else {
                    part.peer_end[pos]
                }
            }
            (WindowFrameBound::Preceding(Some(k)), WindowFrameUnits::Rows) => {
                let k = usize::try_from(const_int(Some(k), 0)?).unwrap_or(0);

                if is_start {
                    pos.saturating_sub(k)
                } else {
                    (pos + 1).saturating_sub(k)
                }
            }
            (WindowFrameBound::Following(Some(k)), WindowFrameUnits::Rows) => {
                let k = usize::try_from(const_int(Some(k), 0)?).unwrap_or(0);

                if is_start {
                    (pos + k).min(n)
                } else {
                    (pos + k + 1).min(n)
                }
            }
            _ => {
                return Err(MqdbError::SqlExec(
                    "only ROWS frames take an offset; use ROWS BETWEEN n PRECEDING AND ...".into(),
                ));
            }
        })
    };
    let start = resolve(&frame.start_bound, true)?;
    let end = resolve(&end_bound, false)?;
    Ok((start, end.max(start)))
}

fn compute(
    f: &Function,
    named: &FxHashMap<String, WindowSpec>,
    rows: &[Row],
    columns: &Arc<[String]>,
) -> Result<Vec<Value>, MqdbError> {
    let spec = window_spec(f, named)?;
    let name = function_name(f).to_ascii_lowercase();
    let has_order = !spec.order_by.is_empty();
    let arg0 = arg_expr(f, 0).map(|e| CompiledExpr::new(e, columns));
    let star = matches!(
        args(f).first(),
        Some(FunctionArg::Unnamed(FunctionArgExpr::Wildcard))
    );
    let eval0 = |i: usize| arg0.as_ref().map_or(Value::Null, |e| e.eval(&rows[i]));

    let mut out = vec![Value::Null; rows.len()];
    let mut text_len = 0;

    for part in partitions(&spec, rows, columns) {
        if limits::stop() {
            break;
        }

        let n = part.order.len();

        match name.as_str() {
            "row_number" => {
                for (pos, &i) in part.order.iter().enumerate() {
                    out[i] = Value::Int(pos as i64 + 1);
                }
            }
            "rank" => {
                for (pos, &i) in part.order.iter().enumerate() {
                    out[i] = Value::Int(part.peer_start[pos] as i64 + 1);
                }
            }
            "dense_rank" => {
                let mut rank = 0;

                for (pos, &i) in part.order.iter().enumerate() {
                    if part.peer_start[pos] == pos {
                        rank += 1;
                    }

                    out[i] = Value::Int(rank);
                }
            }
            "percent_rank" => {
                for (pos, &i) in part.order.iter().enumerate() {
                    out[i] = Value::Float(if n <= 1 {
                        0.0
                    } else {
                        part.peer_start[pos] as f64 / (n - 1) as f64
                    });
                }
            }
            "cume_dist" => {
                for (pos, &i) in part.order.iter().enumerate() {
                    out[i] = Value::Float(part.peer_end[pos] as f64 / n as f64);
                }
            }
            "ntile" => {
                let buckets = const_int(arg_expr(f, 0), 1)?.max(1) as usize;

                for (pos, &i) in part.order.iter().enumerate() {
                    // Earlier buckets take the remainder, as in PostgreSQL.
                    let (q, r) = (n / buckets, n % buckets);
                    let bucket = if pos < r * (q + 1) {
                        pos / (q + 1)
                    } else {
                        r + (pos - r * (q + 1)) / q.max(1)
                    };
                    out[i] = Value::Int(bucket as i64 + 1);
                }
            }
            "lag" | "lead" => {
                let offset = const_int(arg_expr(f, 1), 1)?;
                let default = arg_expr(f, 2).map(|e| CompiledExpr::new(e, columns));

                for (pos, &i) in part.order.iter().enumerate() {
                    let target = if name == "lag" {
                        (pos as i64).saturating_sub(offset)
                    } else {
                        (pos as i64).saturating_add(offset)
                    };
                    out[i] = match usize::try_from(target).ok().filter(|&t| t < n) {
                        Some(t) => eval0(part.order[t]),
                        None => default.as_ref().map_or(Value::Null, |d| d.eval(&rows[i])),
                    };
                }
            }
            "first_value" | "last_value" | "nth_value" => {
                let nth = if name == "nth_value" {
                    Some(const_int(arg_expr(f, 1), 1)?.max(1) as usize)
                } else {
                    None
                };
                for pos in 0..n {
                    let (s, e) = frame_bounds(spec.window_frame.as_ref(), has_order, &part, pos)?;
                    let target = match (name.as_str(), nth) {
                        ("first_value", _) => (s < e).then_some(s),
                        ("last_value", _) => (s < e).then(|| e - 1),
                        (_, Some(k)) => (s + k - 1 < e).then(|| s + k - 1),
                        _ => None,
                    };
                    out[part.order[pos]] = target.map_or(Value::Null, |t| eval0(part.order[t]));
                }
            }
            "count" | "sum" | "avg" | "min" | "max" if f.filter.is_none() => {
                let vals: Vec<Value> = part
                    .order
                    .iter()
                    .map(|&i| if star { Value::Int(1) } else { eval0(i) })
                    .collect();
                let frames = (0..n)
                    .map(|pos| frame_bounds(spec.window_frame.as_ref(), has_order, &part, pos));
                for (pos, v) in frame_aggregates(&name, &vals, frames)?
                    .into_iter()
                    .enumerate()
                {
                    out[part.order[pos]] = v;
                }
            }
            _ if agg_kind(f).is_some_and(AggKind::takes_window) => {
                let call = AggCall::new(f, columns);
                let frames = (0..n)
                    .map(|pos| frame_bounds(spec.window_frame.as_ref(), has_order, &part, pos));
                let part_rows = |pos: usize| &rows[part.order[pos]];

                for (pos, v) in running_aggregate(&call, part_rows, frames, &mut text_len)?
                    .into_iter()
                    .enumerate()
                {
                    out[part.order[pos]] = v;
                }
            }
            other => {
                return Err(MqdbError::SqlExec(format!(
                    "unsupported window function: {other}"
                )));
            }
        }
    }

    Ok(out)
}

fn running_aggregate<'r>(
    call: &AggCall<'_>,
    row_at: impl Fn(usize) -> &'r Row,
    frames: impl Iterator<Item = Result<(usize, usize), MqdbError>>,
    text_len: &mut usize,
) -> Result<Vec<Value>, MqdbError> {
    let mut acc = call.accumulator();
    let (mut start, mut end) = (0, 0);
    let mut results: Vec<Value> = Vec::new();

    for frame in frames {
        let (s, e) = frame?;

        if let Some(last) = results.last()
            && (s, e) == (start, end)
        {
            results.push(last.clone());
            continue;
        }

        if s != start || e < end {
            acc = call.accumulator();
            (start, end) = (s, s);
        }

        for pos in end..e {
            if limits::stop() {
                limits::check()?;
            }

            call.push(&mut acc, row_at(pos));
        }

        end = e;
        limits::check()?;
        let value = acc.value();
        *text_len += value.as_str().map_or(0, str::len);

        if *text_len > MAX_WINDOW_TEXT {
            return Err(MqdbError::SqlExec(format!(
                "a window aggregate built more than {MAX_WINDOW_TEXT} bytes of text; \
                 narrow its frame or partitions"
            )));
        }

        results.push(value);
    }

    Ok(results)
}

/// Running state of `count`/`sum`/`avg`/`min`/`max` over a frame, so a frame
/// that only grows is extended instead of rescanned.
#[derive(Default)]
struct FrameAcc {
    start: usize,
    end: usize,
    count: i64,
    any: bool,
    sum_any: bool,
    int_sum: Option<i64>,
    nums: usize,
    num_sum: f64,
    min: Option<Value>,
    max: Option<Value>,
}

impl FrameAcc {
    fn new(start: usize) -> Self {
        Self {
            start,
            end: start,
            int_sum: Some(0),
            ..Self::default()
        }
    }

    fn add(&mut self, v: &Value) {
        self.end += 1;

        if v.is_null() {
            return;
        }

        self.count += 1;
        self.any = true;
        // Text that reads as a number sums as one.
        let num = numeric(v.clone());

        if let Some(x) = num.as_f64() {
            self.sum_any = true;

            match &num {
                Value::Int(i) => self.int_sum = self.int_sum.and_then(|s| s.checked_add(*i)),
                _ => self.int_sum = None,
            }

            self.nums += 1;
            self.num_sum += x;
        }

        // Ties keep the first minimum and the last maximum, as `min_by`/`max_by` do.
        if self.min.as_ref().is_none_or(|m| v.sort_cmp(m).is_lt()) {
            self.min = Some(v.clone());
        }

        if self.max.as_ref().is_none_or(|m| v.sort_cmp(m).is_ge()) {
            self.max = Some(v.clone());
        }
    }

    fn value(&self, name: &str) -> Value {
        match name {
            "count" => Value::Int(self.count),
            "sum" => match (self.sum_any, self.int_sum) {
                (false, _) => Value::Null,
                (true, Some(i)) => Value::Int(i),
                (true, None) => Value::Float(self.num_sum),
            },
            "avg" if self.nums > 0 => Value::Float(self.num_sum / self.nums as f64),
            "min" => self.min.clone().unwrap_or(Value::Null),
            "max" => self.max.clone().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }
}

/// `name` over `vals[s..e]` for each position, reusing the previous frame's
/// result when the frame is unchanged and extending it when only `e` grew.
fn frame_aggregates(
    name: &str,
    vals: &[Value],
    frames: impl Iterator<Item = Result<(usize, usize), MqdbError>>,
) -> Result<Vec<Value>, MqdbError> {
    let mut acc = FrameAcc::new(0);
    let mut results = Vec::new();

    for frame in frames {
        if limits::stop() {
            limits::check()?;
        }

        let (s, e) = frame?;

        if acc.start != s || e < acc.end {
            acc = FrameAcc::new(s);
        }

        for v in &vals[acc.end..e] {
            acc.add(v);
        }

        results.push(acc.value(name));
    }

    Ok(results)
}
