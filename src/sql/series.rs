//! `generate_series(start, stop [, step])`.

use super::datetime::{eval_date, eval_date_add};
use super::limits;
use super::value::Value;
use crate::MqdbError;
use std::cmp::Ordering;

const MAX_ROWS: usize = 1_000_000;

fn usage() -> MqdbError {
    MqdbError::SqlExec(
        "usage: generate_series(start, stop [, step]) with integers and an integer step, \
         or dates and a step of 'day', 'week', 'month', 'quarter' or 'year'"
            .into(),
    )
}

/// The values from `start` to `stop`, both included. A `NULL` argument gives none.
pub(super) fn generate_series(args: &[Value]) -> Result<Vec<Value>, MqdbError> {
    if args.iter().any(Value::is_null) {
        return Ok(Vec::new());
    }

    match args {
        [Value::Int(start), Value::Int(stop)] => integers(*start, *stop, 1),
        [Value::Int(start), Value::Int(stop), Value::Int(step)] => integers(*start, *stop, *step),
        [Value::Str(start), Value::Str(stop)] => dates(start, stop, "day"),
        [Value::Str(start), Value::Str(stop), Value::Str(unit)] => dates(start, stop, unit),
        _ => Err(usage()),
    }
}

fn integers(start: i64, stop: i64, step: i64) -> Result<Vec<Value>, MqdbError> {
    let past_stop = match step.cmp(&0) {
        Ordering::Greater => Ordering::Greater,
        Ordering::Less => Ordering::Less,
        Ordering::Equal => {
            return Err(MqdbError::SqlExec(
                "generate_series: step cannot be 0".into(),
            ));
        }
    };
    let values = std::iter::successors(Some(start), |n| n.checked_add(step))
        .take_while(|n| n.cmp(&stop) != past_stop)
        .map(Value::Int);

    collect(values)
}

fn dates(start: &str, stop: &str, unit: &str) -> Result<Vec<Value>, MqdbError> {
    let unit = unit.to_ascii_lowercase();
    let known_unit = matches!(unit.as_str(), "day" | "week" | "month" | "quarter" | "year");
    let (Value::Str(start), Value::Str(stop), true) =
        (eval_date(start), eval_date(stop), known_unit)
    else {
        return Err(usage());
    };
    let values = (0..)
        .map(|n| eval_date_add(&start, n, &unit))
        .take_while(|date| date.as_str().is_some_and(|date| *date <= *stop));

    collect(values)
}

fn collect(values: impl Iterator<Item = Value>) -> Result<Vec<Value>, MqdbError> {
    let mut out = Vec::new();

    for value in values {
        if out.len() == MAX_ROWS {
            return Err(MqdbError::SqlExec(format!(
                "generate_series: more than {MAX_ROWS} rows"
            )));
        }

        out.push(value);
        limits::check_rows(out.len())?;

        if limits::stop() {
            limits::check()?;
        }
    }

    Ok(out)
}
