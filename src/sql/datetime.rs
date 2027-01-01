//! Date/time functions.

use super::value::Value;
use crate::platform::{SystemTime, UNIX_EPOCH};
use sqlparser::ast::DateTimeField;
use sqlparser::ast::{Expr, Interval, Value as SqlValue};

/// A unit of the date functions, `INTERVAL` and `generate_series`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DateUnit {
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
}

impl DateUnit {
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "year" => Self::Year,
            "quarter" => Self::Quarter,
            "month" => Self::Month,
            "week" => Self::Week,
            "day" => Self::Day,
            "hour" => Self::Hour,
            "minute" => Self::Minute,
            "second" => Self::Second,
            _ => return None,
        })
    }

    /// Whether it is shorter than a day.
    pub(super) fn is_time(self) -> bool {
        matches!(self, Self::Hour | Self::Minute | Self::Second)
    }
}

/// Current UTC time for `now()`, `current_date` etc.
pub(super) fn current_datetime_utc(with_date: bool, with_time: bool) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let time_of_day = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s) = (
        time_of_day / 3600,
        (time_of_day / 60) % 60,
        time_of_day % 60,
    );
    match (with_date, with_time) {
        (true, true) => format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}"),
        (true, false) => format!("{y:04}-{m:02}-{d:02}"),
        _ => format!("{h:02}:{mi:02}:{s:02}"),
    }
}

/// Days since the Unix epoch to (year, month, day) (Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 30,
    }
}

/// Bounds what is read from a date string, so the arithmetic cannot overflow.
const MAX_FIELD: u64 = 999_999;

/// Bounds the amount `date_add` takes, for the same reason.
const MAX_ADDEND: u64 = 1_000_000_000_000;

fn parse_datetime(s: &str) -> Option<(i64, i64)> {
    let s = s.trim();
    let (date_part, time_part) = match s.find(['T', ' ']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };
    let mut parts = date_part.splitn(3, '-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;

    if y.unsigned_abs() > MAX_FIELD || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }

    let days = days_from_civil(y, m, d);
    let secs = match time_part {
        Some(tp) => {
            let tp = tp.trim_end_matches('Z');
            let tp = tp.split(['+']).next().unwrap_or(tp);
            let tp = match tp.rfind('-') {
                Some(pos) => &tp[..pos],
                None => tp,
            };
            let tp = tp.split('.').next().unwrap_or(tp);
            let mut tparts = tp.splitn(3, ':');
            let h: i64 = tparts.next()?.parse().ok()?;
            let mi: i64 = tparts.next().unwrap_or("0").parse().ok()?;
            let se: i64 = tparts.next().unwrap_or("0").parse().ok()?;
            if [h, mi, se].iter().any(|v| v.unsigned_abs() > MAX_FIELD) {
                return None;
            }
            h * 3600 + mi * 60 + se
        }
        None => 0,
    };
    Some((days, secs))
}

fn format_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn format_datetime(days: i64, secs: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn weekday_from_days(days: i64) -> u32 {
    (((days % 7) + 11) % 7) as u32
}

const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Monday is 1 and Sunday 7.
fn iso_weekday(days: i64) -> i64 {
    (i64::from(weekday_from_days(days)) + 6) % 7 + 1
}

fn monday_of(days: i64) -> i64 {
    days - (iso_weekday(days) - 1)
}

/// The ISO 8601 year and week. A week belongs to the year of its Thursday.
fn iso_week(days: i64) -> (i64, i64) {
    let thursday = monday_of(days) + 3;
    let (year, _, _) = civil_from_days(thursday);
    (year, (thursday - days_from_civil(year, 1, 1)) / 7 + 1)
}

pub(super) fn extract_value(field: &DateTimeField, v: &Value) -> Value {
    let Some(s) = v.as_str() else {
        return Value::Null;
    };
    let Some((days, secs)) = parse_datetime(s) else {
        return Value::Null;
    };
    let (y, m, d) = civil_from_days(days);

    match field {
        DateTimeField::Year | DateTimeField::Years => Value::Int(y),
        DateTimeField::Month | DateTimeField::Months => Value::Int(m as i64),
        DateTimeField::Day | DateTimeField::Days => Value::Int(d as i64),
        DateTimeField::Hour | DateTimeField::Hours => Value::Int(secs / 3600),
        DateTimeField::Minute | DateTimeField::Minutes => Value::Int((secs / 60) % 60),
        DateTimeField::Second | DateTimeField::Seconds => Value::Int(secs % 60),
        DateTimeField::Dow => Value::Int(weekday_from_days(days) as i64),
        DateTimeField::Doy => Value::Int(days - days_from_civil(y, 1, 1) + 1),
        DateTimeField::Quarter => Value::Int(i64::from((m - 1) / 3 + 1)),
        DateTimeField::Week(None) | DateTimeField::Weeks | DateTimeField::IsoWeek => {
            Value::Int(iso_week(days).1)
        }
        DateTimeField::Isoyear => Value::Int(iso_week(days).0),
        DateTimeField::Isodow => Value::Int(iso_weekday(days)),
        DateTimeField::Epoch => Value::Int(days * 86400 + secs),
        _ => Value::Null,
    }
}

fn add_months(days: i64, n: i64) -> i64 {
    let (y, m, d) = civil_from_days(days);
    let total_months = y * 12 + (m as i64 - 1) + n;
    let ny = total_months.div_euclid(12);
    let nm = (total_months.rem_euclid(12) + 1) as u32;
    let nd = d.min(days_in_month(ny, nm));
    days_from_civil(ny, nm, nd)
}

/// `s`, or the current time for `'now'`, as `(days, seconds)`.
fn parse_or_now(s: &str) -> Option<(i64, i64)> {
    if s.eq_ignore_ascii_case("now") {
        parse_datetime(&current_datetime_utc(true, true))
    } else {
        parse_datetime(s)
    }
}

pub(super) fn eval_date(s: &str) -> Value {
    parse_or_now(s).map_or(Value::Null, |(days, _)| Value::str(format_date(days)))
}

pub(super) fn eval_dayname(s: &str) -> Value {
    parse_datetime(s).map_or(Value::Null, |(days, _)| {
        Value::str(WEEKDAY_NAMES[weekday_from_days(days) as usize])
    })
}

pub(super) fn eval_monthname(s: &str) -> Value {
    parse_datetime(s).map_or(Value::Null, |(days, _)| {
        let (_, m, _) = civil_from_days(days);
        Value::str(MONTH_NAMES[m as usize - 1])
    })
}

pub(super) fn eval_last_day(s: &str) -> Value {
    parse_or_now(s).map_or(Value::Null, |(days, _)| {
        let (y, m, _) = civil_from_days(days);
        Value::str(format_date(days_from_civil(y, m, days_in_month(y, m))))
    })
}

pub(super) fn eval_datetime(s: &str) -> Value {
    parse_or_now(s).map_or(Value::Null, |(days, secs)| {
        eval_from_unixtime(days * 86_400 + secs)
    })
}

/// What follows the date in `s`.
fn time_text(s: &str) -> &str {
    s.trim().split_once(['T', ' ']).map_or("", |(_, time)| time)
}

/// The digits after the point of the seconds in `time`.
fn fraction_digits(time: &str) -> &str {
    let after = time.split_once('.').map_or("", |(_, after)| after);
    let end = after.find(|c: char| !c.is_ascii_digit());
    &after[..end.unwrap_or(after.len())]
}

/// Seconds east of UTC that `time` ends with, as in `+09:00`, `+0900` or `+09`;
/// `None` if malformed.
fn offset_secs(time: &str) -> Option<i64> {
    let Some(at) = time.find(['+', '-']) else {
        return Some(0);
    };
    let digits = match &time.as_bytes()[at + 1..] {
        [h1, h2] => [*h1, *h2, b'0', b'0'],
        [h1, h2, b':', m1, m2] | [h1, h2, m1, m2] => [*h1, *h2, *m1, *m2],
        _ => return None,
    };

    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }

    let [h1, h2, m1, m2] = digits.map(|d| i64::from(d - b'0'));
    let (hours, minutes) = (h1 * 10 + h2, m1 * 10 + m2);

    if hours > 14 || minutes > 59 {
        return None;
    }

    let secs = hours * 3600 + minutes * 60;
    Some(if time[at..].starts_with('-') {
        -secs
    } else {
        secs
    })
}

/// `s` as a timestamp keeping up to `precision` fraction digits, all if `None`.
pub(super) fn cast_datetime(s: &str, precision: Option<u64>) -> Value {
    let Value::Str(whole) = eval_datetime(s) else {
        return Value::Null;
    };
    let fraction: String = fraction_digits(time_text(s))
        .chars()
        .take(precision.map_or(usize::MAX, |p| p.min(64) as usize))
        .collect();

    match fraction.trim_end_matches('0') {
        "" => Value::Str(whole),
        fraction => Value::str(format!("{whole}.{fraction}")),
    }
}

/// The UTC date and time `secs` after 1970-01-01.
pub(super) fn eval_from_unixtime(secs: i64) -> Value {
    if secs.unsigned_abs() > MAX_ADDEND * 100 {
        return Value::Null;
    }

    Value::str(format_datetime(
        secs.div_euclid(86_400),
        secs.rem_euclid(86_400),
    ))
}

pub(super) fn eval_unixepoch(s: &str) -> Value {
    parse_or_now(s).map_or(Value::Null, |(days, secs)| Value::Int(days * 86_400 + secs))
}

/// Days since noon UTC on 24 November 4714 BC, as SQLite counts them. `clock`
/// is read once, and only for `'now'`.
pub(super) fn eval_julianday(s: &str, clock: impl FnOnce() -> SystemTime) -> Value {
    if s.eq_ignore_ascii_case("now") {
        let now = clock().duration_since(UNIX_EPOCH).unwrap_or_default();

        return julian_day(now.as_secs() as i64, f64::from(now.subsec_nanos()) / 1e9);
    }

    let time = time_text(s);
    let (Some((days, secs)), Some(offset)) = (parse_datetime(s), offset_secs(time)) else {
        return Value::Null;
    };
    let fraction = format!("0.{}", fraction_digits(time))
        .parse()
        .unwrap_or(0.0);

    julian_day(days * 86_400 + secs - offset, fraction)
}

/// The Julian day `secs` and `fraction` of a second after 1970-01-01.
fn julian_day(secs: i64, fraction: f64) -> Value {
    /// Seconds from the first Julian day to 1970.
    const TO_UNIX_EPOCH: i64 = 210_866_760_000;

    Value::Float(((secs + TO_UNIX_EPOCH) as f64 + fraction) / 86_400.0)
}

/// The amount of an `INTERVAL`. Months are kept apart: their length varies.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct IntervalSpan {
    months: i64,
    days: i64,
    secs: i64,
}

/// Bounds each amount so the date arithmetic cannot overflow.
const MAX_AMOUNT: i64 = 1_000_000;

impl IntervalSpan {
    /// Reads `INTERVAL '1 day 2 hours'`, `INTERVAL '30' DAY` or `INTERVAL 30 DAY`.
    pub(super) fn parse(interval: &Interval) -> Option<Self> {
        if interval.last_field.is_some()
            || interval.leading_precision.is_some()
            || interval.fractional_seconds_precision.is_some()
        {
            return None;
        }

        let text = match interval.value.as_ref() {
            Expr::Value(v) => match &v.value {
                SqlValue::SingleQuotedString(s) | SqlValue::Number(s, _) => s.clone(),
                _ => return None,
            },
            _ => return None,
        };
        let mut span = Self::default();

        if let Some(unit) = &interval.leading_field {
            span.add(text.trim().parse().ok()?, &unit.to_string())?;
        } else {
            let mut words = text.split_whitespace().peekable();
            words.peek()?;

            while let Some(amount) = words.next() {
                span.add(amount.parse().ok()?, words.next()?)?;
            }
        }

        Some(span)
    }

    fn add(&mut self, amount: i64, unit: &str) -> Option<()> {
        // `abs` would overflow for the smallest integer.
        if amount.unsigned_abs() > MAX_AMOUNT.unsigned_abs() {
            return None;
        }

        let unit = unit.to_ascii_lowercase();
        let unit = match unit.strip_suffix('s').unwrap_or(&unit) {
            "min" => DateUnit::Minute,
            "sec" => DateUnit::Second,
            name => DateUnit::parse(name)?,
        };
        let (slot, factor) = match unit {
            DateUnit::Year => (&mut self.months, 12),
            DateUnit::Quarter => return None,
            DateUnit::Month => (&mut self.months, 1),
            DateUnit::Week => (&mut self.days, 7),
            DateUnit::Day => (&mut self.days, 1),
            DateUnit::Hour => (&mut self.secs, 3600),
            DateUnit::Minute => (&mut self.secs, 60),
            DateUnit::Second => (&mut self.secs, 1),
        };
        *slot += amount * factor;
        (slot.abs() <= MAX_AMOUNT * 3600).then_some(())
    }

    pub(super) fn negated(self) -> Self {
        Self {
            months: -self.months,
            days: -self.days,
            secs: -self.secs,
        }
    }

    /// `date` moved by this span, as a date unless either has a time of day;
    /// `NULL` if `date` is not a date string.
    pub(super) fn shift(self, date: &Value) -> Value {
        let Some(date) = date.as_str() else {
            return Value::Null;
        };
        let Some((days, secs)) = parse_datetime(date) else {
            return Value::Null;
        };
        let secs = secs + self.secs;
        let days = add_months(days, self.months) + self.days + secs.div_euclid(86_400);
        let secs = secs.rem_euclid(86_400);

        if self.secs != 0 || date.trim().contains([' ', 'T']) {
            Value::str(format_datetime(days, secs))
        } else {
            Value::str(format_date(days))
        }
    }
}

pub(super) fn eval_date_trunc(unit: DateUnit, date: &str) -> Value {
    let Some((days, secs)) = parse_datetime(date) else {
        return Value::Null;
    };
    let (y, m, _) = civil_from_days(days);

    match unit {
        DateUnit::Year => Value::str(format_date(days_from_civil(y, 1, 1))),
        DateUnit::Quarter => Value::str(format_date(days_from_civil(y, (m - 1) / 3 * 3 + 1, 1))),
        DateUnit::Month => Value::str(format_date(days_from_civil(y, m, 1))),
        DateUnit::Week => Value::str(format_date(monday_of(days))),
        DateUnit::Day => Value::str(format_date(days)),
        DateUnit::Hour => Value::str(format_datetime(days, (secs / 3600) * 3600)),
        DateUnit::Minute => Value::str(format_datetime(days, (secs / 60) * 60)),
        DateUnit::Second => Value::str(format_datetime(days, secs)),
    }
}

pub(super) fn eval_date_diff(unit: DateUnit, date1: &str, date2: &str) -> Value {
    let (Some((days1, secs1)), Some((days2, secs2))) =
        (parse_datetime(date1), parse_datetime(date2))
    else {
        return Value::Null;
    };
    match unit {
        DateUnit::Day => Value::Int(days2 - days1),
        DateUnit::Week => Value::Int((monday_of(days2) - monday_of(days1)) / 7),
        DateUnit::Hour => Value::Int((days2 - days1) * 24 + (secs2 / 3600 - secs1 / 3600)),
        DateUnit::Minute => Value::Int((days2 - days1) * 1440 + (secs2 / 60 - secs1 / 60)),
        DateUnit::Second => Value::Int((days2 - days1) * 86400 + (secs2 - secs1)),
        DateUnit::Quarter => {
            let quarter = |days| {
                let (y, m, _) = civil_from_days(days);
                y * 4 + i64::from((m - 1) / 3)
            };
            Value::Int(quarter(days2) - quarter(days1))
        }
        DateUnit::Month => {
            let (y1, m1, _) = civil_from_days(days1);
            let (y2, m2, _) = civil_from_days(days2);
            Value::Int((y2 * 12 + m2 as i64) - (y1 * 12 + m1 as i64))
        }
        DateUnit::Year => {
            let (y1, _, _) = civil_from_days(days1);
            let (y2, _, _) = civil_from_days(days2);
            Value::Int(y2 - y1)
        }
    }
}

pub(super) fn eval_date_add(date: &str, n: i64, unit: DateUnit) -> Value {
    let parsed = parse_datetime(date).filter(|_| n.unsigned_abs() <= MAX_ADDEND);
    let Some((days, secs)) = parsed else {
        return Value::Null;
    };
    let (days, added_secs) = match unit {
        DateUnit::Day => (days + n, 0),
        DateUnit::Week => (days + n * 7, 0),
        DateUnit::Month => (add_months(days, n), 0),
        DateUnit::Quarter => (add_months(days, n * 3), 0),
        DateUnit::Year => (add_months(days, n * 12), 0),
        DateUnit::Hour => (days, n * 3600),
        DateUnit::Minute => (days, n * 60),
        DateUnit::Second => (days, n),
    };
    // Whole days in the time of day carry into the date.
    let total = secs + added_secs;
    let (days, secs) = (days + total.div_euclid(86_400), total.rem_euclid(86_400));

    if unit.is_time() || secs != 0 || date.contains([' ', 'T']) {
        Value::str(format_datetime(days, secs))
    } else {
        Value::str(format_date(days))
    }
}

pub(super) fn eval_strftime(format: &str, date: &str) -> Value {
    let Some((days, secs)) = parse_datetime(date) else {
        return Value::Null;
    };
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    let wd = weekday_from_days(days) as usize;
    let doy = days - days_from_civil(y, 1, 1) + 1;
    let mut out = String::new();
    let mut chars = format.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }

        match chars.next() {
            Some('Y') => out.push_str(&format!("{y:04}")),
            Some('y') => out.push_str(&format!("{:02}", y.rem_euclid(100))),
            Some('B') => out.push_str(MONTH_NAMES[m as usize - 1]),
            Some('b') => out.push_str(&MONTH_NAMES[m as usize - 1][..3]),
            Some('e') => out.push_str(&format!("{d:>2}")),
            Some('F') => out.push_str(&format!("{y:04}-{m:02}-{d:02}")),
            Some('T') => out.push_str(&format!("{h:02}:{mi:02}:{s:02}")),
            Some('I') => out.push_str(&format!("{:02}", (h + 11) % 12 + 1)),
            Some('p') => out.push_str(if h % 24 < 12 { "AM" } else { "PM" }),
            Some('s') => out.push_str(&(days * 86_400 + secs).to_string()),
            Some('u') => out.push_str(&iso_weekday(days).to_string()),
            Some('V') => out.push_str(&format!("{:02}", iso_week(days).1)),
            Some('G') => out.push_str(&iso_week(days).0.to_string()),
            Some('m') => out.push_str(&format!("{m:02}")),
            Some('d') => out.push_str(&format!("{d:02}")),
            Some('H') => out.push_str(&format!("{h:02}")),
            Some('M') => out.push_str(&format!("{mi:02}")),
            Some('S') => out.push_str(&format!("{s:02}")),
            Some('j') => out.push_str(&format!("{doy:03}")),
            Some('w') => out.push_str(&wd.to_string()),
            Some('A') => out.push_str(WEEKDAY_NAMES[wd]),
            Some('a') => out.push_str(&WEEKDAY_NAMES[wd][..3]),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }

    Value::str(out)
}

const TO_CHAR_PATTERNS: [(&str, &str); 19] = [
    ("MONTH", "%B"),
    ("YYYY", "%Y"),
    ("IYYY", "%G"),
    ("HH24", "%H"),
    ("HH12", "%I"),
    ("MON", "%b"),
    ("DAY", "%A"),
    ("DDD", "%j"),
    ("YY", "%y"),
    ("MM", "%m"),
    ("DY", "%a"),
    ("DD", "%d"),
    ("HH", "%I"),
    ("MI", "%M"),
    ("SS", "%S"),
    ("IW", "%V"),
    ("ID", "%u"),
    ("AM", "%p"),
    ("PM", "%p"),
];

/// `date` written as `format`; `NULL` for a letter that is no pattern and not
/// in double quotes. `FM` drops the padding of the pattern after it.
pub(super) fn eval_to_char(date: &str, format: &str) -> Value {
    let mut out = String::new();
    let mut rest = format;

    while let Some(c) = rest.chars().next() {
        if let Some(quoted) = rest.strip_prefix('"') {
            let (text, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
            out.push_str(text);
            rest = tail;
            continue;
        }

        if !c.is_ascii_alphabetic() {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }

        let unpadded = strip_prefix_ignore_case(rest, "FM");
        rest = unpadded.unwrap_or(rest);
        let found = TO_CHAR_PATTERNS.iter().find_map(|(pattern, strftime)| {
            let tail = strip_prefix_ignore_case(rest, pattern)?;
            Some((&rest[..pattern.len()], *strftime, tail))
        });
        let Some((pattern, strftime, tail)) = found else {
            return Value::Null;
        };
        let Value::Str(text) = eval_strftime(strftime, date) else {
            return Value::Null;
        };
        let text = match_case(&text, pattern);

        if unpadded.is_some() {
            let trimmed = text.trim_start_matches('0');
            out.push_str(if trimmed.is_empty() { "0" } else { trimmed });
        } else if matches!(strftime, "%A" | "%B") {
            out.push_str(&format!("{text:<9}"));
        } else {
            out.push_str(&text);
        }

        rest = tail;
    }

    Value::str(out)
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn match_case(text: &str, pattern: &str) -> String {
    if pattern.chars().all(|c| !c.is_ascii_lowercase()) {
        text.to_ascii_uppercase()
    } else if pattern.starts_with(|c: char| c.is_ascii_lowercase()) {
        text.to_ascii_lowercase()
    } else {
        text.to_string()
    }
}

pub(super) fn eval_make_date(y: i64, m: i64, d: i64) -> Value {
    let (Ok(month @ 1..=12), Ok(day @ 1..)) = (u32::try_from(m), u32::try_from(d)) else {
        return Value::Null;
    };

    if !(1..=9999).contains(&y) || day > days_in_month(y, month) {
        return Value::Null;
    }

    Value::str(format_date(days_from_civil(y, month, day)))
}
