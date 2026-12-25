//! Date and time functions over [`crate::sql::datetime`].

use crate::sql::datetime::{
    current_datetime_utc, eval_date, eval_date_add, eval_date_diff, eval_date_trunc, eval_datetime,
    eval_from_unixtime, eval_last_day, eval_make_date, eval_strftime, eval_to_char, eval_unixepoch,
    extract_value,
};
use crate::sql::value::Value;
use sqlparser::ast::DateTimeField;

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

/// `to_char(date, 'YYYY-MM-DD')`, with the patterns of PostgreSQL.
pub(super) fn to_char(args: &[Value]) -> Value {
    match args {
        [Value::Str(date), Value::Str(format)] => eval_to_char(date, format),
        _ => Value::Null,
    }
}

/// The date of a year, month and day; `NULL` if there is no such day.
pub(super) fn make_date(args: &[Value]) -> Value {
    match args {
        [Value::Int(y), Value::Int(m), Value::Int(d)] => eval_make_date(*y, *m, *d),
        _ => Value::Null,
    }
}

pub(super) fn date(args: &[Value]) -> Value {
    match args {
        [Value::Str(s)] => eval_date(s),
        _ => Value::Null,
    }
}

/// The last day of the date's month.
pub(super) fn last_day(args: &[Value]) -> Value {
    match args {
        [Value::Str(s)] => eval_last_day(s),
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

pub(super) fn datetime(args: &[Value]) -> Value {
    match args {
        [Value::Str(s)] => eval_datetime(s),
        _ => Value::Null,
    }
}

pub(super) fn from_unixtime(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_i64)
        .map_or(Value::Null, eval_from_unixtime)
}

/// `date_part('year', date)`: `EXTRACT` with the field as text.
pub(super) fn date_part(args: &[Value]) -> Value {
    let [Value::Str(field), date] = args else {
        return Value::Null;
    };
    let field = match field.to_ascii_lowercase().as_str() {
        "year" => DateTimeField::Year,
        "quarter" => DateTimeField::Quarter,
        "month" => DateTimeField::Month,
        "week" => DateTimeField::Week(None),
        "day" => DateTimeField::Day,
        "hour" => DateTimeField::Hour,
        "minute" => DateTimeField::Minute,
        "second" => DateTimeField::Second,
        "dow" => DateTimeField::Dow,
        "isodow" => DateTimeField::Isodow,
        "isoyear" => DateTimeField::Isoyear,
        "doy" => DateTimeField::Doy,
        "epoch" => DateTimeField::Epoch,
        _ => return Value::Null,
    };
    extract_value(&field, date)
}
