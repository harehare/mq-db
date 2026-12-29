//! Date and time functions over [`crate::sql::datetime`].

use crate::platform::SystemTime;
use crate::sql::datetime::{
    DateUnit, current_datetime_utc, eval_date, eval_date_add, eval_date_diff, eval_date_trunc,
    eval_datetime, eval_dayname, eval_from_unixtime, eval_julianday, eval_last_day, eval_make_date,
    eval_monthname, eval_strftime, eval_to_char, eval_unixepoch, extract_value,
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

fn unit_arg(args: &[Value], at: usize) -> Option<DateUnit> {
    DateUnit::parse(args.get(at)?.as_str()?)
}

pub(super) fn date_trunc(args: &[Value]) -> Value {
    match (unit_arg(args, 0), args.get(1).and_then(Value::as_str)) {
        (Some(unit), Some(date)) => eval_date_trunc(unit, date),
        _ => Value::Null,
    }
}

pub(super) fn date_diff(args: &[Value]) -> Value {
    match (
        unit_arg(args, 0),
        args.get(1).and_then(Value::as_str),
        args.get(2).and_then(Value::as_str),
    ) {
        (Some(unit), Some(d1), Some(d2)) => eval_date_diff(unit, d1, d2),
        _ => Value::Null,
    }
}

pub(super) fn date_add(args: &[Value]) -> Value {
    move_date(args, |n| n)
}

pub(super) fn date_sub(args: &[Value]) -> Value {
    move_date(args, i64::saturating_neg)
}

fn move_date(args: &[Value], signed: impl Fn(i64) -> i64) -> Value {
    let unit = match args.get(2) {
        Some(Value::Str(_)) => unit_arg(args, 2),
        _ => Some(DateUnit::Day),
    };
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_i64),
        unit,
    ) {
        (Some(date), Some(n), Some(unit)) => eval_date_add(date, signed(n), unit),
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

pub(super) fn julianday(args: &[Value]) -> Value {
    julianday_at(args, SystemTime::now)
}

/// `julianday` with `clock` for the current time.
fn julianday_at(args: &[Value], clock: impl FnOnce() -> SystemTime) -> Value {
    match args {
        [] => eval_julianday("now", clock),
        [Value::Str(s)] => eval_julianday(s, clock),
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

fn field(args: &[Value], field: DateTimeField) -> Value {
    args.first()
        .map_or(Value::Null, |date| extract_value(&field, date))
}

pub(super) fn year(args: &[Value]) -> Value {
    field(args, DateTimeField::Year)
}

pub(super) fn quarter(args: &[Value]) -> Value {
    field(args, DateTimeField::Quarter)
}

pub(super) fn month(args: &[Value]) -> Value {
    field(args, DateTimeField::Month)
}

pub(super) fn day(args: &[Value]) -> Value {
    field(args, DateTimeField::Day)
}

pub(super) fn hour(args: &[Value]) -> Value {
    field(args, DateTimeField::Hour)
}

pub(super) fn minute(args: &[Value]) -> Value {
    field(args, DateTimeField::Minute)
}

pub(super) fn second(args: &[Value]) -> Value {
    field(args, DateTimeField::Second)
}

pub(super) fn dayname(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_str)
        .map_or(Value::Null, eval_dayname)
}

pub(super) fn monthname(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_str)
        .map_or(Value::Null, eval_monthname)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[rstest::rstest]
    #[case::no_argument(&[])]
    #[case::now(&[Value::str("now")])]
    #[case::upper_case_now(&[Value::str("NOW")])]
    fn current_julian_day_keeps_the_fraction_of_a_second(#[case] args: &[Value]) {
        let noon = UNIX_EPOCH + Duration::from_secs(946_728_000);

        let now = julianday_at(args, || noon + Duration::from_millis(750));
        let earlier = julianday(&[Value::str("2000-01-01T12:00:00.500Z")]);

        let elapsed = (now.as_f64().unwrap() - earlier.as_f64().unwrap()) * 86_400.0;
        assert!((elapsed - 0.25).abs() < 1e-3, "{elapsed}");
    }
}
