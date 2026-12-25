//! Row-level join helpers.

use super::compiled::CompiledExpr;
use super::limits;
use super::output::QueryOutput;
use super::plan::equi_join_keys;
use super::rows::qualify_row;
use super::value::{Row, Value, resolve_column, value_join_key};
use crate::MqdbError;
use rustc_hash::{FxHashMap, FxHasher};
use sqlparser::ast::{BinaryOperator, Expr};
use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::sync::Arc;

pub(super) fn parse_display_value(s: &str) -> Value {
    if let Ok(n) = s.parse::<i64>() {
        Value::Int(n)
    } else if let Ok(f) = s.parse::<f64>() {
        Value::Float(f)
    } else {
        Value::str(s.to_string())
    }
}

pub(super) fn output_to_rows(out: &QueryOutput, prefix: &str) -> Vec<Row> {
    let columns: Arc<[String]> = out.columns.clone().into();
    note_schema(&columns, out.rows.is_empty(), prefix);
    out.rows
        .iter()
        .map(|r| {
            qualify_row(
                Row {
                    columns: Arc::clone(&columns),
                    values: r.clone(),
                },
                prefix,
            )
        })
        .collect()
}

/// [`output_to_rows`] for an output nobody else holds: moves the cells.
pub(super) fn into_rows(out: QueryOutput, prefix: &str) -> Vec<Row> {
    let columns: Arc<[String]> = out.columns.into();
    note_schema(&columns, out.rows.is_empty(), prefix);
    out.rows
        .into_iter()
        .map(|values| {
            qualify_row(
                Row {
                    columns: Arc::clone(&columns),
                    values,
                },
                prefix,
            )
        })
        .collect()
}

type Columns = Arc<[String]>;

thread_local! {
    /// Caches the last combined column set; owning the `Arc`s prevents pointer reuse.
    static LAST_COMBINED: RefCell<Option<(Columns, Columns, Columns)>> = const { RefCell::new(None) };
}

pub(super) fn combined_columns(l: &Columns, r: &Columns) -> Columns {
    LAST_COMBINED.with(|cell| {
        if let Some((cl, cr, out)) = cell.borrow().as_ref()
            && Arc::ptr_eq(cl, l)
            && Arc::ptr_eq(cr, r)
        {
            return out.clone();
        }
        let out: Columns = l.iter().chain(r.iter()).cloned().collect();
        *cell.borrow_mut() = Some((l.clone(), r.clone(), out.clone()));
        out
    })
}

pub(super) fn combine_rows(l: &Row, r: &Row) -> Row {
    let mut row = Row {
        columns: combined_columns(&l.columns, &r.columns),
        values: Vec::with_capacity(l.values.len() + r.values.len()),
    };
    combine_into(&mut row, l, r);
    row
}

/// Overwrites `row`'s values with `l`'s then `r`'s, keeping its allocation;
/// `row.columns` must already be the combined set.
pub(super) fn combine_into(row: &mut Row, l: &Row, r: &Row) {
    row.values.clear();
    row.values.extend(l.values.iter().cloned());
    row.values.extend(r.values.iter().cloned());
}

/// NULL-extends an unmatched `LEFT JOIN` row.
pub(super) fn null_extend_row(l: &Row, columns: &Arc<[String]>) -> Row {
    let mut vals = Vec::with_capacity(columns.len());
    vals.extend(l.values.iter().cloned());
    vals.resize(columns.len(), Value::Null);
    Row {
        columns: Arc::clone(columns),
        values: vals,
    }
}

pub(super) fn cross_join(left: Vec<Row>, right: Vec<Row>) -> Result<Vec<Row>, MqdbError> {
    let len = left.len().saturating_mul(right.len());
    limits::check_rows(len)?;
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| MqdbError::SqlExec(format!("not enough memory to join {len} rows")))?;
    for l in &left {
        for r in &right {
            if limits::stop() {
                limits::check()?;
            }

            out.push(combine_rows(l, r));
        }
    }

    Ok(out)
}

/// Hashed right side of an equi-join. `full_predicate` is still checked per
/// pair, so buckets may share a hash; `outer` emits unmatched left rows NULL-extended.
pub(super) struct HashProbe<'e> {
    left_keys: Vec<CompiledExpr<'e>>,
    predicate: CompiledExpr<'e>,
    right: Vec<Row>,
    buckets: FxHashMap<u64, Vec<usize>>,
    ext: Arc<[String]>,
    scratch: Row,
    outer: bool,
    matched_right: Vec<bool>,
}

impl<'e> HashProbe<'e> {
    /// `right_cols` is the schema of `right`, which may be empty.
    pub(super) fn new(
        left_cols: &Arc<[String]>,
        right: Vec<Row>,
        right_cols: &Arc<[String]>,
        keys: &[(&'e Expr, &'e Expr)],
        full_predicate: &'e Expr,
        outer: bool,
    ) -> Self {
        let compile = |expr, columns| CompiledExpr::new(expr, columns);
        let right_keys: Vec<_> = keys.iter().map(|(_, r)| compile(r, right_cols)).collect();
        let mut buckets: FxHashMap<u64, Vec<usize>> = FxHashMap::default();

        for (i, r) in right.iter().enumerate() {
            if let Some(key) = hash_keys(&right_keys, r) {
                buckets.entry(key).or_default().push(i);
            }
        }

        let columns = combined_columns(left_cols, right_cols);
        Self {
            left_keys: keys.iter().map(|(l, _)| compile(l, left_cols)).collect(),
            predicate: CompiledExpr::new(full_predicate, &columns),
            ext: left_cols.iter().chain(right_cols.iter()).cloned().collect(),
            matched_right: vec![false; right.len()],
            right,
            buckets,
            scratch: Row {
                columns,
                values: Vec::new(),
            },
            outer,
        }
    }

    /// The columns of every row [`Self::probe`] emits.
    pub(super) fn columns(&self) -> &Arc<[String]> {
        &self.scratch.columns
    }

    pub(super) fn probe(
        &mut self,
        l: &Row,
        emit: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut matched = false;
        if let Some(key) = hash_keys(&self.left_keys, l)
            && let Some(candidates) = self.buckets.get(&key)
        {
            for &i in candidates {
                // The caller reports this through `limits::check`.
                if limits::stop() {
                    return ControlFlow::Break(());
                }

                combine_into(&mut self.scratch, l, &self.right[i]);

                if self.predicate.is_truthy(&self.scratch) {
                    matched = true;
                    self.matched_right[i] = true;
                    emit(&self.scratch)?;
                }
            }
        }
        if self.outer && !matched {
            emit(&null_extend_row(l, &self.ext))?;
        }

        ControlFlow::Continue(())
    }
}

fn hash_keys(keys: &[CompiledExpr], row: &Row) -> Option<u64> {
    let mut hasher = FxHasher::default();

    for key in keys {
        value_join_key(&key.eval(row))?.hash(&mut hasher);
    }

    Some(hasher.finish())
}

thread_local! {
    /// Columns of the last relation that came out empty, so its schema survives.
    pub(super) static EMPTY_SCHEMA: RefCell<Option<Columns>> = const { RefCell::new(None) };
    /// Qualified `USING` columns that `*` leaves out in the running `SELECT`.
    pub(super) static USING_HIDDEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn note_schema(columns: &Columns, empty: bool, prefix: &str) {
    // A `*` left unexpanded stands for columns nobody knows.
    if empty && !columns.iter().any(|c| c == "*") {
        let qualified = columns.iter().map(|c| format!("{prefix}.{c}")).collect();
        EMPTY_SCHEMA.with(|s| *s.borrow_mut() = Some(qualified));
    }
}

/// Whether `*` shows `column`.
pub(super) fn in_wildcard(column: &str) -> bool {
    USING_HIDDEN.with(|h| !h.borrow().iter().any(|c| c == column))
}

/// The `ON` form of `USING (keys)`, comparing each side's column of that name.
pub(super) fn using_predicate(
    keys: &[String],
    left_cols: &[String],
    right_cols: &[String],
) -> Result<(Expr, Vec<(usize, usize)>), MqdbError> {
    let column = |name: &str| match name.rsplit_once('.') {
        Some((table, column)) => Expr::CompoundIdentifier(vec![table.into(), column.into()]),
        None => Expr::Identifier(name.into()),
    };
    let mut predicate = Expr::value(sqlparser::ast::Value::Boolean(true));
    let mut pairs = Vec::new();

    for key in keys {
        let find = |columns: &[String]| {
            resolve_column(columns, key)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown column in USING: {key}")))
        };
        let (l, r) = (find(left_cols)?, find(right_cols)?);
        let equal = Expr::BinaryOp {
            left: Box::new(column(&left_cols[l])),
            op: BinaryOperator::Eq,
            right: Box::new(column(&right_cols[r])),
        };
        predicate = if pairs.is_empty() {
            equal
        } else {
            Expr::BinaryOp {
                left: Box::new(predicate),
                op: BinaryOperator::And,
                right: Box::new(equal),
            }
        };
        pairs.push((l, r));
    }

    Ok((predicate, pairs))
}

/// The column names both sides have, for `NATURAL JOIN`.
pub(super) fn natural_keys(left_cols: &[String], right_cols: &[String]) -> Vec<String> {
    let short = |c: &String| c.rsplit('.').next().unwrap_or(c).to_string();
    let mut keys: Vec<String> = Vec::new();

    for name in left_cols.iter().map(short) {
        if right_cols
            .iter()
            .any(|r| short(r).eq_ignore_ascii_case(&name))
            && !keys.iter().any(|k| k.eq_ignore_ascii_case(&name))
        {
            keys.push(name);
        }
    }

    keys
}

/// Puts one coalesced column per `USING` key at `start`, where the join's comma
/// item begins, or at its left source if that is earlier. Hides both sources from
/// `*` and returns the new `start`.
pub(super) fn merge_using(
    rows: Vec<Row>,
    keys: &[String],
    pairs: &[(usize, usize)],
    left_cols: &[String],
    right_cols: &[String],
    start: usize,
) -> (Vec<Row>, Columns, usize) {
    let combined: Vec<&String> = left_cols.iter().chain(right_cols).collect();
    let kept: Vec<usize> = (0..combined.len())
        .filter(|&i| !keys.iter().any(|k| k.eq_ignore_ascii_case(combined[i])))
        .collect();
    // Each output column is a merged key (`Ok`) or a combined column (`Err`).
    let mut layout: Vec<Result<usize, usize>> = Vec::with_capacity(keys.len() + kept.len());
    let mut new_start = 0;
    for i in 0..combined.len() {
        if i == start {
            new_start = layout.len();
        }
        layout.extend(
            (0..pairs.len())
                .filter(|&k| pairs[k].0.min(start) == i)
                .map(Ok),
        );
        if kept.contains(&i) {
            layout.push(Err(i));
        }
    }
    let columns: Columns = layout
        .iter()
        .map(|&slot| match slot {
            Ok(k) => keys[k].clone(),
            Err(i) => combined[i].clone(),
        })
        .collect();

    USING_HIDDEN.with(|hidden| {
        for &(l, r) in pairs {
            for name in [&left_cols[l], &right_cols[r]] {
                if name.contains('.') {
                    hidden.borrow_mut().push(name.clone());
                }
            }
        }
    });

    let rows = rows
        .into_iter()
        .map(|row| {
            let values = layout
                .iter()
                .map(|&slot| match slot {
                    Ok(k) => {
                        let (l, r) = pairs[k];
                        match &row.values[l] {
                            Value::Null => row.values[left_cols.len() + r].clone(),
                            v => v.clone(),
                        }
                    }
                    Err(i) => row.values[i].clone(),
                })
                .collect();
            Row {
                columns: Arc::clone(&columns),
                values,
            }
        })
        .collect();

    (rows, columns, new_start)
}

/// Which unmatched rows a join keeps, NULL-extended.
#[derive(Clone, Copy)]
pub(super) struct Keep {
    pub(super) left: bool,
    pub(super) right: bool,
}

/// `ON` join of two relations whose schemas are given, as either may be empty.
/// Hashes the right side on an equi-key when the predicate has one.
pub(super) fn predicate_join(
    left: Vec<Row>,
    left_cols: &Arc<[String]>,
    right: Vec<Row>,
    right_cols: &Arc<[String]>,
    predicate: &Expr,
    keep: Keep,
) -> Result<Vec<Row>, MqdbError> {
    let columns = combined_columns(left_cols, right_cols);
    let mut out = Vec::new();
    let mut push = |row: Row| -> Result<(), MqdbError> {
        out.push(row);
        limits::check_rows(out.len())
    };

    let (right, matched_right) = match equi_join_keys(predicate, left_cols, right_cols) {
        keys if !keys.is_empty() => {
            let mut probe =
                HashProbe::new(left_cols, right, right_cols, &keys, predicate, keep.left);

            for l in &left {
                let mut capped = Ok(());
                let _ = probe.probe(l, &mut |row| {
                    capped = push(row.clone());

                    if capped.is_ok() {
                        ControlFlow::Continue(())
                    } else {
                        ControlFlow::Break(())
                    }
                });
                capped?;
                limits::check()?;
            }

            (probe.right, probe.matched_right)
        }
        _ => {
            let compiled = CompiledExpr::new(predicate, &columns);
            let mut matched_right = vec![false; right.len()];
            let mut scratch = Row {
                columns: Arc::clone(&columns),
                values: Vec::new(),
            };

            for l in &left {
                let mut matched = false;

                for (i, r) in right.iter().enumerate() {
                    if limits::stop() {
                        limits::check()?;
                    }

                    combine_into(&mut scratch, l, r);

                    if compiled.is_truthy(&scratch) {
                        matched = true;
                        matched_right[i] = true;
                        push(scratch.clone())?;
                    }
                }

                if keep.left && !matched {
                    push(null_extend_row(l, &columns))?;
                }
            }

            (right, matched_right)
        }
    };

    if keep.right {
        for (r, _) in right.iter().zip(matched_right).filter(|(_, m)| !m) {
            let mut values = vec![Value::Null; left_cols.len()];
            values.extend(r.values.iter().cloned());
            push(Row {
                columns: Arc::clone(&columns),
                values,
            })?;
        }
    }

    Ok(out)
}
