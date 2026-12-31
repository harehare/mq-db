//! Row-level join helpers.

use super::column::{Column, ColumnRef, Columns, qualified_columns};
use super::compiled::{CompiledExpr, columns_read};
use super::limits;
use super::output::QueryOutput;
use super::plan::equi_join_keys;
use super::value::{Row, Value, hash_key_value};
use crate::MqdbError;
use rustc_hash::{FxHashMap, FxHasher};
use sqlparser::ast::{BinaryOperator, Expr};
use std::cell::RefCell;
use std::hash::Hasher;
use std::ops::ControlFlow;
use std::sync::Arc;

/// The rows of `out` as a `FROM` item called `prefix`.
pub(super) fn output_to_rows(out: &QueryOutput, prefix: &str) -> Vec<Row> {
    rows_of(&out.columns, out.rows.iter().cloned(), prefix)
}

/// [`output_to_rows`] for an output nobody else holds: moves the cells.
pub(super) fn into_rows(out: QueryOutput, prefix: &str) -> Vec<Row> {
    rows_of(&out.columns, out.rows.into_iter(), prefix)
}

fn rows_of(
    names: &[String],
    rows: impl ExactSizeIterator<Item = Vec<Value>>,
    prefix: &str,
) -> Vec<Row> {
    let columns = qualified_columns(prefix, names);

    // A `*` left unexpanded stands for columns nobody knows.
    if rows.len() == 0 && !names.iter().any(|n| n == "*") {
        EMPTY_SCHEMA.with(|s| *s.borrow_mut() = Some(Arc::clone(&columns)));
    }

    rows.map(|values| Row {
        columns: Arc::clone(&columns),
        values,
    })
    .collect()
}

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
pub(super) fn null_extend_row(l: &Row, columns: &Columns) -> Row {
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

/// Hashed right side of a join, in one bucket without keys. `full_predicate` is
/// still checked per pair, so buckets may share a hash; `outer` emits unmatched left rows NULL-extended.
pub(super) struct HashProbe<'e> {
    left_keys: Vec<CompiledExpr<'e>>,
    right_keys: Vec<CompiledExpr<'e>>,
    predicate: CompiledExpr<'e>,
    predicate_columns: Vec<usize>,
    right: Vec<Row>,
    buckets: FxHashMap<u64, Vec<usize>>,
    ext: Columns,
    scratch: Row,
    outer: bool,
    matched_right: Vec<bool>,
}

impl<'e> HashProbe<'e> {
    /// `right_cols` is the schema of `right`, which may be empty.
    pub(super) fn new(
        left_cols: &Columns,
        right: Vec<Row>,
        right_cols: &Columns,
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
            right_keys,
            left_keys: keys.iter().map(|(l, _)| compile(l, left_cols)).collect(),
            predicate: CompiledExpr::new(full_predicate, &columns),
            predicate_columns: columns_read(full_predicate, &columns)
                .into_iter()
                .filter_map(|at| at.checked_sub(left_cols.len()))
                .collect(),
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

    /// Adds right rows of the schema given to [`Self::new`].
    pub(super) fn extend(&mut self, rows: Vec<Row>) {
        for row in rows {
            if let Some(key) = hash_keys(&self.right_keys, &row) {
                self.buckets.entry(key).or_default().push(self.right.len());
            }

            self.matched_right.push(false);
            self.right.push(row);
        }
    }

    /// The columns of every row [`Self::probe`] emits.
    pub(super) fn columns(&self) -> &Columns {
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
            let joined = &mut self.scratch.values;
            joined.clear();
            joined.extend(l.values.iter().cloned());
            joined.resize(self.scratch.columns.len(), Value::Null);

            for &i in candidates {
                // The caller reports this through `limits::check`.
                if limits::stop() {
                    return ControlFlow::Break(());
                }

                let right = &self.right[i].values;
                let (_, joined) = self.scratch.values.split_at_mut(l.values.len());

                // Copying the other columns waits until the pair is known to match.
                for &at in &self.predicate_columns {
                    joined[at].clone_from(&right[at]);
                }

                if self.predicate.is_truthy(&self.scratch) {
                    let (_, joined) = self.scratch.values.split_at_mut(l.values.len());
                    joined.clone_from_slice(right);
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
        if !hash_key_value(&key.eval_ref(row), &mut hasher) {
            return None;
        }
    }

    Some(hasher.finish())
}

thread_local! {
    /// Columns of the last relation that came out empty, so its schema survives.
    pub(super) static EMPTY_SCHEMA: RefCell<Option<Columns>> = const { RefCell::new(None) };
}

/// The `ON` form of `USING (keys)`, comparing each side's column of that name.
pub(super) fn using_predicate(
    keys: &[String],
    left_cols: &[Column],
    right_cols: &[Column],
) -> Result<(Expr, Vec<(usize, usize)>), MqdbError> {
    let mut predicate = Expr::value(sqlparser::ast::Value::Boolean(true));
    let mut pairs = Vec::new();

    for key in keys {
        let find = |columns: &[Column]| {
            ColumnRef::bare(key)
                .find(columns)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown column in USING: {key}")))
        };
        let (l, r) = (find(left_cols)?, find(right_cols)?);
        let equal = Expr::BinaryOp {
            left: Box::new(left_cols[l].to_expr()),
            op: BinaryOperator::Eq,
            right: Box::new(right_cols[r].to_expr()),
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

/// The column names both sides have, for `NATURAL JOIN`. Unlisted ones do not count.
pub(super) fn natural_keys(left_cols: &[Column], right_cols: &[Column]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();

    for column in left_cols.iter().filter(|c| !c.is_unlisted()) {
        let name = column.name();

        if right_cols
            .iter()
            .any(|r| !r.is_unlisted() && r.is_named(name))
            && !keys.iter().any(|k| k.eq_ignore_ascii_case(name))
        {
            keys.push(name.to_string());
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
    left_cols: &[Column],
    right_cols: &[Column],
    start: usize,
) -> (Vec<Row>, Columns, usize) {
    let combined: Vec<&Column> = left_cols.iter().chain(right_cols).collect();
    // A key merged by an earlier join gives way to the new one.
    let is_kept = |c: &Column| c.is_qualified() || !keys.iter().any(|k| c.is_named(k));
    let is_source = |i: usize| {
        pairs
            .iter()
            .any(|&(l, r)| i == l || i == left_cols.len() + r)
    };
    // Each output column is a merged key (`Ok`) or a combined column (`Err`).
    let mut layout: Vec<Result<usize, usize>> = Vec::with_capacity(keys.len() + combined.len());
    let mut new_start = 0;
    for (i, column) in combined.iter().enumerate() {
        if i == start {
            new_start = layout.len();
        }
        layout.extend(
            (0..pairs.len())
                .filter(|&k| pairs[k].0.min(start) == i)
                .map(Ok),
        );
        if is_kept(column) {
            layout.push(Err(i));
        }
    }
    let columns: Columns = layout
        .iter()
        .map(|&slot| match slot {
            Ok(k) => Column::bare(&keys[k]),
            Err(i) if is_source(i) => combined[i].clone().hide(),
            Err(i) => combined[i].clone(),
        })
        .collect();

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
pub(super) fn predicate_join(
    left: Vec<Row>,
    left_cols: &Columns,
    right: Vec<Row>,
    right_cols: &Columns,
    predicate: &Expr,
    keep: Keep,
) -> Result<Vec<Row>, MqdbError> {
    let columns = combined_columns(left_cols, right_cols);
    let mut out = Vec::new();
    let mut push = |row: Row| -> Result<(), MqdbError> {
        out.push(row);
        limits::check_rows(out.len())
    };

    let keys = equi_join_keys(predicate, left_cols, right_cols);
    let mut probe = HashProbe::new(left_cols, right, right_cols, &keys, predicate, keep.left);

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

    if keep.right {
        for (r, _) in probe
            .right
            .iter()
            .zip(probe.matched_right)
            .filter(|(_, m)| !m)
        {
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
