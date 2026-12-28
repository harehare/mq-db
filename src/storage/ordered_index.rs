//! The rows of a table in the order of a column, for range conditions. Kept in
//! memory only, and dropped by every change.

use std::cmp::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use rustc_hash::FxHashMap;

use crate::sql::Value;

/// One side of a range: the column compares with `value` in one of the ways in
/// `allowed`.
#[derive(Debug, Clone)]
pub(crate) struct Bound {
    pub value: Value,
    pub allowed: &'static [Ordering],
}

struct Column {
    /// Cells that are numbers, in numeric order.
    numbers: Vec<(Value, u32)>,
    /// Text that compares with a number as `numbers` do, in that order.
    numeric_texts: Vec<(Value, u32)>,
    /// All text, in text order.
    texts: Vec<(Arc<str>, u32)>,
}

#[derive(Default)]
pub(crate) struct OrderedIndexes {
    /// By column; `None` once asked for but not yet built.
    columns: Mutex<FxHashMap<usize, Option<Arc<Column>>>>,
}

/// The part of `sorted` that may satisfy every bound `compare` can judge.
fn range<T>(
    sorted: &[(T, u32)],
    bounds: &[Bound],
    compare: impl Fn(&T, &Value) -> Option<Ordering>,
) -> std::ops::Range<usize> {
    let (mut start, mut end) = (0, sorted.len());

    for bound in bounds {
        let lower = bound.allowed.contains(&Ordering::Greater);
        let upper = bound.allowed.contains(&Ordering::Less);
        let inclusive = bound.allowed.contains(&Ordering::Equal);
        // How many entries come before the first one past `edge`.
        let before = |edge: bool| {
            sorted.partition_point(|(key, _)| match compare(key, &bound.value) {
                Some(Ordering::Less) => true,
                Some(Ordering::Equal) => edge,
                _ => false,
            })
        };

        if lower {
            start = start.max(before(!inclusive));
        }

        if upper {
            end = end.min(before(inclusive));
        }
    }

    start..end.max(start)
}

impl OrderedIndexes {
    /// Positions, unordered, of every row whose `column` can be within `bounds`,
    /// and maybe of others. `None` the first time after a change, when sorting
    /// would cost more than the scan it saves, and if more than `most` rows are
    /// found. `values` gives the column of each row.
    pub(crate) fn lookup(
        &self,
        column: usize,
        bounds: &[Bound],
        most: usize,
        values: impl Iterator<Item = Value>,
    ) -> Option<Vec<usize>> {
        let sorted = {
            let mut columns = self.columns.lock().unwrap_or_else(PoisonError::into_inner);

            match columns.get_mut(&column) {
                None => {
                    columns.insert(column, None);
                    return None;
                }
                Some(built) => Arc::clone(built.get_or_insert_with(|| Arc::new(sort(values)))),
            }
        };

        // A number bound judges numbers and numeric text alike. A text bound judges
        // text in text order and numbers in numeric order.
        let numeric: Vec<Bound> = bounds
            .iter()
            .filter(|b| matches!(b.value, Value::Int(_) | Value::Float(_)))
            .cloned()
            .collect();
        let by_number = |sorted: &[(Value, u32)], bounds: &[Bound]| {
            range(sorted, bounds, |key, value| key.cmp_val(value))
        };
        let found = if numeric.is_empty() {
            let numbers = by_number(&sorted.numbers, bounds);
            let texts = range(&sorted.texts, bounds, |key, value| {
                value.as_str().map(|v| (**key).cmp(v))
            });
            sorted.numbers[numbers]
                .iter()
                .map(|(_, at)| *at)
                .chain(sorted.texts[texts].iter().map(|(_, at)| *at))
                .collect::<Vec<_>>()
        } else {
            let numbers = by_number(&sorted.numbers, &numeric);
            let texts = by_number(&sorted.numeric_texts, &numeric);
            sorted.numbers[numbers]
                .iter()
                .chain(&sorted.numeric_texts[texts])
                .map(|(_, at)| *at)
                .collect()
        };

        (found.len() <= most).then(|| found.into_iter().map(|at| at as usize).collect())
    }
}

fn sort(values: impl Iterator<Item = Value>) -> Column {
    let mut column = Column {
        numbers: Vec::new(),
        numeric_texts: Vec::new(),
        texts: Vec::new(),
    };

    for (at, value) in values.enumerate() {
        let at = at as u32;

        match value {
            Value::Int(_) | Value::Float(_) => column.numbers.push((value, at)),
            Value::Str(text) => {
                if let Some(number) = Value::number_in(&text) {
                    column.numeric_texts.push((number, at));
                }

                column.texts.push((text, at));
            }
            Value::Bool(_) | Value::Null => {}
        }
    }

    let by_number =
        |a: &(Value, u32), b: &(Value, u32)| a.0.cmp_val(&b.0).unwrap_or(Ordering::Equal);
    column.numbers.sort_by(by_number);
    column.numeric_texts.sort_by(by_number);
    column.texts.sort();
    column
}
