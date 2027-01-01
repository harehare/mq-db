//! Window functions and `QUALIFY`. Each call is computed into a hidden column
//! that the rest of the query reads.

use super::aggregate::{AggCall, AggInput, agg_kind};
use super::analysis::validate_expr_columns;
use super::column::{Column, Columns};
use super::compiled::{CompiledExpr, eval_const};
use super::function::{arg_expr, function_name};
use super::limits;
use super::result_ops::SortDir;
use super::value::{Row, Value, ValueKey, row_key};
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    Expr, Function, Ident, NamedWindowExpr, OrderBy, OrderByExpr, Query, Select, SelectItem, Visit,
    Visitor, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
    visit_expressions_mut,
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
const ROWS_PER_CHECK: usize = 64;

pub(super) const HIDDEN_PREFIX: &str = "__window_";

/// The name of the hidden column that holds window call `index`.
fn hidden_name(index: usize) -> String {
    format!("{HIDDEN_PREFIX}{index}")
}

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
pub(super) type Windowed = (Select, Option<OrderBy>, Vec<Row>, Vec<Column>);

pub(super) fn apply(
    select: &Select,
    order_by: &Option<OrderBy>,
    mut rows: Vec<Row>,
    known_columns: Vec<Column>,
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
            *e = Expr::Identifier(Ident::new(hidden_name(idx)));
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
        validate_expr_columns(&calls, &schema)?;
        validate_expr_columns(&select.named_window, &schema)?;
        schema.extend((0..calls.len()).map(|i| Column::internal(&hidden_name(i))));
    }

    if !calls.is_empty() && !rows.is_empty() {
        let base = Arc::clone(&rows[0].columns);
        let mut values: Vec<Vec<Value>> = Vec::with_capacity(calls.len());

        for f in &calls {
            values.push(compute(f, &named, &rows, &base)?);
        }

        let columns: Columns = base
            .iter()
            .cloned()
            .chain((0..calls.len()).map(|i| Column::internal(&hidden_name(i))))
            .collect();
        for (r, row) in rows.iter_mut().enumerate() {
            row.columns = Arc::clone(&columns);
            row.values.extend(values.iter().map(|v| v[r].clone()));
        }
    }

    if let Some(q) = select.qualify.take() {
        let q = resolve_aliases(q, &select.projection);

        if !schema.is_empty() {
            validate_expr_columns(&q, &schema)?;
        }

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

/// `n` as a count, at least 1; more than any partition holds if it does not fit.
fn positive_count(n: i64) -> usize {
    usize::try_from(n.max(1)).unwrap_or(usize::MAX)
}

/// The offset of a `ROWS` frame bound.
fn frame_offset(e: &Expr) -> Result<usize, MqdbError> {
    let offset = const_int(Some(e), 0)?;

    if offset < 0 {
        return Err(MqdbError::SqlExec(format!(
            "a window frame offset must not be negative, got {offset}"
        )));
    }

    Ok(usize::try_from(offset).unwrap_or(usize::MAX))
}

/// One partition, its rows in window order, and where each peer group ends.
struct Partition {
    order: Vec<usize>,
    // peer_end[i]: one past the last position sharing position i's ORDER BY key.
    peer_end: Vec<usize>,
    // peer_start[i]: first position sharing position i's ORDER BY key.
    peer_start: Vec<usize>,
}

fn partitions(spec: &WindowSpec, rows: &[Row], columns: &Columns) -> Vec<Partition> {
    let part_exprs: Vec<CompiledExpr> = spec
        .partition_by
        .iter()
        .map(|e| CompiledExpr::new(e, columns))
        .collect();
    let mut groups: FxHashMap<Vec<ValueKey>, usize> = FxHashMap::default();
    let mut members: Vec<Vec<usize>> = Vec::new();

    for (i, row) in rows.iter().enumerate() {
        if limits::stop() {
            return Vec::new();
        }

        let key: Vec<Value> = part_exprs.iter().map(|e| e.eval(row)).collect();
        let built: usize = key.iter().map(limits::built_len).sum();
        let g = *groups.entry(row_key(&key)).or_insert_with(|| {
            limits::hold(built);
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
                    if limits::stop() {
                        return (i, vec![Value::Null; order_exprs.len()]);
                    }

                    let key: Vec<Value> =
                        order_exprs.iter().map(|(e, _)| e.eval(&rows[i])).collect();
                    limits::hold_built(&key);
                    (i, key)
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
                let k = frame_offset(k)?;

                if is_start {
                    pos.saturating_sub(k)
                } else {
                    (pos + 1).saturating_sub(k)
                }
            }
            (WindowFrameBound::Following(Some(k)), WindowFrameUnits::Rows) => {
                let k = frame_offset(k)?;

                if is_start {
                    pos.saturating_add(k).min(n)
                } else {
                    pos.saturating_add(k).saturating_add(1).min(n)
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
    columns: &Columns,
) -> Result<Vec<Value>, MqdbError> {
    let spec = window_spec(f, named)?;
    let name = function_name(f).to_ascii_lowercase();
    let has_order = !spec.order_by.is_empty();
    let arg0 = arg_expr(f, 0).map(|e| CompiledExpr::new(e, columns));
    let aggregate = agg_kind(f)
        .filter(|kind| kind.takes_window())
        .map(|_| AggCall::new(f, columns));
    let eval0 = |i: usize| {
        let Some(e) = arg0.as_ref().filter(|_| !limits::stop()) else {
            return Value::Null;
        };
        let value = e.eval(&rows[i]);
        limits::hold_built([&value]);
        value
    };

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
                let buckets = positive_count(const_int(arg_expr(f, 0), 1)?);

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
                        None => default.as_ref().map_or(Value::Null, |d| {
                            let value = d.eval(&rows[i]);
                            limits::hold_built([&value]);
                            value
                        }),
                    };
                }
            }
            "first_value" | "last_value" | "nth_value" => {
                let nth = if name == "nth_value" {
                    Some(positive_count(const_int(arg_expr(f, 1), 1)?))
                } else {
                    None
                };
                for pos in 0..n {
                    let (s, e) = frame_bounds(spec.window_frame.as_ref(), has_order, &part, pos)?;
                    let target = match (name.as_str(), nth) {
                        ("first_value", _) => (s < e).then_some(s),
                        ("last_value", _) => (s < e).then(|| e - 1),
                        (_, Some(k)) => s.checked_add(k - 1).filter(|&at| at < e),
                        _ => None,
                    };
                    out[part.order[pos]] = target.map_or(Value::Null, |t| eval0(part.order[t]));
                }
            }
            other => {
                let Some(call) = &aggregate else {
                    return Err(MqdbError::SqlExec(format!(
                        "unsupported window function: {other}"
                    )));
                };
                let inputs: Vec<Option<AggInput>> = part
                    .order
                    .iter()
                    .map(|&i| {
                        if limits::stop() {
                            return None;
                        }

                        let input = call.input(&rows[i])?;
                        limits::hold(input.built_len());
                        Some(input)
                    })
                    .collect();
                let frames = (0..n)
                    .map(|pos| frame_bounds(spec.window_frame.as_ref(), has_order, &part, pos));
                let values = running_aggregate(call, &inputs, frames, &mut text_len)?;

                for (&i, value) in part.order.iter().zip(values) {
                    out[i] = value;
                }
            }
        }
    }

    Ok(out)
}

/// `call` over `inputs[s..e]` for each frame, reusing the previous frame's
/// result when the frame is unchanged and extending it when only `e` grew.
fn running_aggregate(
    call: &AggCall<'_>,
    inputs: &[Option<AggInput>],
    frames: impl Iterator<Item = Result<(usize, usize), MqdbError>>,
    text_len: &mut usize,
) -> Result<Vec<Value>, MqdbError> {
    let builds_text = call.builds_text();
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

        for chunk in inputs[end..e].chunks(ROWS_PER_CHECK) {
            if limits::stop() {
                limits::check()?;
            }

            for input in chunk.iter().flatten() {
                acc.add(input.clone());
            }
        }

        end = e;
        limits::check()?;
        let value = acc.value();

        if builds_text {
            *text_len += value.as_str().map_or(0, str::len);
        }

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
