//! Date and time functions over [`crate::sql::datetime`].

use crate::sql::datetime::{
    current_datetime_utc, eval_date, eval_date_add, eval_date_diff, eval_date_trunc, eval_strftime,
    eval_unixepoch,
};
use crate::sql::value::Value;

pub(super) fn now(_: &[Value]) -> Value {
    Value::str(current_datetime_utc(true, true))
}

pub(super) fn current_date(_: &[Value]) -> Value {
    Value::str(current_datetime_utc(true, false))
}

pub(super) fn current_time(_: &[Value]) -> Value {
    Value::str(current_datetime_utc(false, true))
}

pub(super) fn date_trunc(args: &[Value]) -> Value {
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_str),
    ) {
        (Some(unit), Some(date)) => eval_date_trunc(unit, date),
        _ => Value::Null,
    }
}

pub(super) fn date_diff(args: &[Value]) -> Value {
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_str),
        args.get(2).and_then(Value::as_str),
    ) {
        (Some(unit), Some(d1), Some(d2)) => eval_date_diff(unit, d1, d2),
        _ => Value::Null,
    }
}

pub(super) fn date_add(args: &[Value]) -> Value {
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_i64),
        args.get(2).and_then(Value::as_str),
    ) {
        (Some(date), Some(n), Some(unit)) => eval_date_add(date, n, unit),
        (Some(date), Some(n), None) => eval_date_add(date, n, "day"),
        _ => Value::Null,
    }
}

pub(super) fn date_sub(args: &[Value]) -> Value {
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_i64),
        args.get(2).and_then(Value::as_str),
    ) {
        (Some(date), Some(n), Some(unit)) => eval_date_add(date, n.saturating_neg(), unit),
        (Some(date), Some(n), None) => eval_date_add(date, n.saturating_neg(), "day"),
        _ => Value::Null,
    }
}

pub(super) fn strftime(args: &[Value]) -> Value {
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_str),
    ) {
        (Some(fmt), Some(date)) => eval_strftime(fmt, date),
        _ => Value::Null,
    }
}

pub(super) fn date(args: &[Value]) -> Value {
    match args {
        [Value::Str(s)] => eval_date(s),
        _ => Value::Null,
    }
}

pub(super) fn unixepoch(args: &[Value]) -> Value {
    match args {
        [] => eval_unixepoch("now"),
        [Value::Str(s)] => eval_unixepoch(s),
        _ => Value::Null,
    }
}
