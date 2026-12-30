//! Scalar values and result rows.

use super::column::{ColumnRef, Columns};
use std::hash::{Hash, Hasher};

/// A SQL value. Query results keep these types end to end; text is produced
/// only when rendering (see [`Value::display`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Shared so cloning a cell (column reads, joins, sort keys) never copies text.
    Str(std::sync::Arc<str>),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
}

macro_rules! value_from {
    ($($t:ty => $variant:ident),*) => {$(
        impl From<$t> for Value {
            fn from(v: $t) -> Self {
                Value::$variant(v.into())
            }
        }
    )*};
}

value_from!(&str => Str, String => Str, i32 => Int, u32 => Int, i64 => Int, f64 => Float, bool => Bool);

/// `None` is `NULL`.
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Value::Null, Into::into)
    }
}

impl Value {
    pub fn str(s: impl Into<std::sync::Arc<str>>) -> Value {
        Value::Str(s.into())
    }
    pub(super) fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Str(s) => serde_json::Value::from(&**s),
            Value::Int(i) => serde_json::Value::from(*i),
            Value::Float(f) => serde_json::Value::from(*f),
            Value::Bool(b) => serde_json::Value::from(*b),
            Value::Null => serde_json::Value::Null,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        if let Value::Str(s) = self {
            Some(s)
        } else {
            None
        }
    }
    /// The text of a string or number, as the text functions and `LIKE` read it.
    pub(super) fn as_text(&self) -> Option<std::borrow::Cow<'_, str>> {
        match self {
            Value::Str(s) => Some(std::borrow::Cow::Borrowed(s)),
            Value::Int(_) | Value::Float(_) => Some(std::borrow::Cow::Owned(self.display())),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            Value::Float(f) => Some(*f as i64),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::Int(n) => Some(*n as f64),
            _ => None,
        }
    }
    pub(super) fn is_truthy(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Int(n) => *n != 0,
            Value::Float(f) => *f != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::Null => false,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    /// Text form used by the table/CSV renderers; `NULL` for a null.
    pub fn display(&self) -> String {
        match self {
            Value::Str(s) => s.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => "NULL".to_string(),
        }
    }
    /// SQL `=`: like `==`, but `1` also equals `'1'` (table cells are text).
    pub(super) fn sql_eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Int(i), Value::Str(s)) | (Value::Str(s), Value::Int(i)) => {
                canonical_int(s) == Some(*i)
            }
            (Value::Float(f), Value::Str(s)) | (Value::Str(s), Value::Float(f)) => {
                canonical_float(s) == Some(*f)
            }
            (Value::Int(i), Value::Float(f)) | (Value::Float(f), Value::Int(i)) => {
                exact_int(*f) == Some(*i)
            }
            _ => self == other,
        }
    }

    /// Total order for `ORDER BY`: `NULL`, booleans, numbers (incl. canonical
    /// integer strings, `NaN` last), other strings.
    pub(super) fn sort_cmp(&self, other: &Value) -> std::cmp::Ordering {
        fn rank(v: &Value) -> u8 {
            match v {
                Value::Null => 0,
                Value::Bool(_) => 1,
                _ if sort_number(v).is_some() => 2,
                _ => 3,
            }
        }
        match (self, other) {
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (Value::Str(a), Value::Str(b)) if rank(self) == 3 && rank(other) == 3 => a.cmp(b),
            _ => match (sort_number(self), sort_number(other)) {
                (Some(a), Some(b)) => cmp_num(a, b),
                _ => rank(self).cmp(&rank(other)),
            },
        }
    }

    /// The number that `text` compares as with a number.
    pub(crate) fn number_in(text: &str) -> Option<Value> {
        canonical_int(text)
            .map(Value::Int)
            .or_else(|| canonical_float(text).map(Value::Float))
    }

    pub(crate) fn cmp_val(&self, other: &Value) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Str(s)) => canonical_int(s).map_or_else(
                || (*a as f64).partial_cmp(&canonical_float(s)?),
                |b| Some(a.cmp(&b)),
            ),
            (Value::Str(s), Value::Int(b)) => canonical_int(s).map_or_else(
                || canonical_float(s)?.partial_cmp(&(*b as f64)),
                |a| Some(a.cmp(b)),
            ),
            (Value::Float(a), Value::Str(s)) => a.partial_cmp(&canonical_float(s)?),
            (Value::Str(s), Value::Float(b)) => canonical_float(s)?.partial_cmp(b),
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Int(a), Value::Float(b)) => (!b.is_nan()).then(|| cmp_i64_f64(*a, *b)),
            (Value::Float(a), Value::Int(b)) => {
                (!a.is_nan()).then(|| cmp_i64_f64(*b, *a).reverse())
            }
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
            (Value::Null, Value::Null) => Some(std::cmp::Ordering::Equal),
            _ => None,
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Str(s) => f.write_str(s),
            other => f.write_str(&other.display()),
        }
    }
}

/// Hashable identity of a value for `DISTINCT`, set operations and recursive
/// CTE dedup: same type and same value, except that a float equal to an integer
/// is that integer.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum ValueKey {
    Str(std::sync::Arc<str>),
    Int(i64),
    Float(u64),
    Bool(bool),
    Null,
}

pub(super) fn value_key(v: &Value) -> ValueKey {
    match v {
        Value::Str(s) => ValueKey::Str(std::sync::Arc::clone(s)),
        Value::Int(i) => ValueKey::Int(*i),
        Value::Float(f) => match exact_int(*f) {
            Some(i) => ValueKey::Int(i),
            None => ValueKey::Float(f.to_bits()),
        },
        Value::Bool(b) => ValueKey::Bool(*b),
        Value::Null => ValueKey::Null,
    }
}

pub(super) fn row_key(row: &[Value]) -> Vec<ValueKey> {
    row.iter().map(value_key).collect()
}

/// A numeric `ORDER BY` key.
#[derive(Clone, Copy)]
enum SortNum {
    Int(i64),
    Float(f64),
}

fn sort_number(v: &Value) -> Option<SortNum> {
    match v {
        Value::Int(i) => Some(SortNum::Int(*i)),
        Value::Float(f) => Some(SortNum::Float(*f)),
        Value::Str(s) => canonical_int(s).map(SortNum::Int),
        _ => None,
    }
}

/// Exact numeric comparison, with `NaN` above everything (including infinity).
fn cmp_num(a: SortNum, b: SortNum) -> std::cmp::Ordering {
    match (a, b) {
        (SortNum::Int(a), SortNum::Int(b)) => a.cmp(&b),
        (SortNum::Int(a), SortNum::Float(b)) => cmp_i64_f64(a, b),
        (SortNum::Float(a), SortNum::Int(b)) => cmp_i64_f64(b, a).reverse(),
        (SortNum::Float(a), SortNum::Float(b)) => match (a.is_nan(), b.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal),
        },
    }
}

fn cmp_i64_f64(i: i64, f: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

    if f.is_nan() || f >= TWO_POW_63 {
        return Less;
    }

    if f < -TWO_POW_63 {
        return Greater;
    }

    // In range, so the truncation is exact.
    let t = f.trunc();

    match i.cmp(&(t as i64)) {
        Equal => 0.0f64.partial_cmp(&(f - t)).unwrap_or(Equal),
        o => o,
    }
}

/// The integer `s` spells in canonical form (no sign prefix, padding or spaces).
pub(super) fn canonical_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    let canonical = s == "0" || digits.starts_with(|c: char| matches!(c, '1'..='9'));
    canonical.then(|| s.parse().ok()).flatten()
}

/// `s` as a finite float, if it is written the way one is displayed.
pub(super) fn canonical_float(s: &str) -> Option<f64> {
    s.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && f.to_string() == s)
}

/// Truncates toward zero; `None` for non-finite or outside `[-2^63, 2^63)`.
pub(super) fn float_to_i64(f: f64) -> Option<i64> {
    let t = f.trunc();
    (-9223372036854775808.0..9223372036854775808.0)
        .contains(&t)
        .then_some(t as i64)
}

/// `f` as an integer, or unchanged if it does not fit one.
pub(super) fn whole_number(f: f64) -> Value {
    float_to_i64(f).map_or(Value::Float(f), Value::Int)
}

/// `f` as an integer, if it is one exactly.
pub(super) fn exact_int(f: f64) -> Option<i64> {
    // `i64::MAX as f64` rounds up to 2^63, which is out of range.
    (f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64).then_some(f as i64)
}

/// Hash key for [`Value::sql_eq`]: equal values share one, and unequal ones may,
/// so a match must be confirmed. `NULL` has none, as it equals nothing.
///
/// A large float is keyed by the integer it displays as, which may not be the
/// one it holds, so that it meets its own text.
#[derive(PartialEq, Eq, Hash)]
pub(super) enum JoinKey {
    Str(String),
    Int(i64),
    Bool(bool),
    FloatBits(u64),
}

pub(super) fn value_join_key(v: &Value) -> Option<JoinKey> {
    match v {
        Value::Str(s) => Some(match canonical_int(s) {
            Some(i) => int_join_key(i),
            None => match canonical_float(s) {
                Some(f) => float_join_key(f),
                None => JoinKey::Str(s.to_string()),
            },
        }),
        Value::Int(i) => Some(int_join_key(*i)),
        Value::Bool(b) => Some(JoinKey::Bool(*b)),
        Value::Null => None,                   // NULL matches nothing
        Value::Float(f) if f.is_nan() => None, // NaN matches nothing
        Value::Float(f) => Some(float_join_key(*f)),
    }
}

/// Hashes `text` like every value it is equal to by [`Value::sql_eq`].
pub(crate) fn hash_key_text(text: &str, state: &mut impl Hasher) {
    let number = match canonical_int(text) {
        Some(i) => Some(int_join_key(i)),
        None => canonical_float(text).map(float_join_key),
    };

    // `None` keeps text apart from numbers.
    number.hash(state);

    if number.is_none() {
        text.hash(state);
    }
}

/// [`hash_key_text`] for a value; `false` if it equals nothing.
pub(crate) fn hash_key_value(v: &Value, state: &mut impl Hasher) -> bool {
    if let Value::Str(s) = v {
        hash_key_text(s, state);
        return true;
    }

    let key = value_join_key(v);
    key.hash(state);
    key.is_some()
}

fn int_join_key(i: i64) -> JoinKey {
    // A float holds every integer up to here exactly.
    if i.unsigned_abs() <= 1 << 53 {
        return JoinKey::Int(i);
    }

    let f = i as f64;

    // Only an integer that a float holds exactly can equal that float.
    if exact_int(f) == Some(i) {
        float_join_key(f)
    } else {
        JoinKey::Int(i)
    }
}

fn float_join_key(f: f64) -> JoinKey {
    match exact_int(f) {
        // Past 2^53 the displayed digits can differ from the value held.
        Some(i) if i.unsigned_abs() > 1 << 53 => JoinKey::Int(f.to_string().parse().unwrap_or(i)),
        Some(i) => JoinKey::Int(i),
        None => JoinKey::FloatBits(f.to_bits()),
    }
}

#[derive(Debug, Clone)]
pub(super) struct Row {
    pub(super) columns: Columns,
    pub(super) values: Vec<Value>,
}

impl Row {
    /// A row to be filled again and again, without values yet.
    pub(super) fn with_columns(columns: Columns) -> Self {
        Self {
            values: Vec::with_capacity(columns.len()),
            columns,
        }
    }

    pub(super) fn get(&self, column: ColumnRef) -> Option<&Value> {
        column.find(&self.columns).and_then(|i| self.values.get(i))
    }
}

/// `v`, with text that reads as a number turned into one.
pub(super) fn numeric(v: Value) -> Value {
    match &v {
        Value::Str(s) => {
            let t = s.trim();

            if let Ok(n) = t.parse::<i64>() {
                Value::Int(n)
            } else if let Some(f) = t.parse::<f64>().ok().filter(|f| f.is_finite()) {
                Value::Float(f)
            } else {
                v
            }
        }
        _ => v,
    }
}

/// `v` as `DECIMAL(precision, scale)`, rounded half away from zero on its
/// decimal digits, or `NULL` if it does not fit.
pub(super) fn cast_decimal(v: &Value, precision: u64, scale: i64) -> Value {
    /// Sign, integer digits, fraction digits and exponent.
    fn split(text: &str) -> Option<(bool, &str, &str, i64)> {
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            Some((mantissa, e)) => {
                let digits = e.strip_prefix(['-', '+']).unwrap_or(e);

                if digits.is_empty() || !all_digits(digits) {
                    return None;
                }

                // Capped far past any value that fits, so it can't overflow.
                let size = digits.bytes().fold(0i64, |n, d| {
                    (n * 10 + i64::from(d - b'0')).min(1_000_000_000_000)
                });
                (mantissa, if e.starts_with('-') { -size } else { size })
            }
            None => (text, 0),
        };
        let negative = mantissa.starts_with('-');
        let digits = mantissa.strip_prefix(['-', '+']).unwrap_or(mantissa);
        let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));

        (all_digits(int) && all_digits(frac) && !(int.is_empty() && frac.is_empty()))
            .then_some((negative, int, frac, exponent))
    }

    // Text is read as written; a float by its shortest form, as a literal was.
    let text = match v {
        Value::Str(s) if split(s.trim()).is_some() => s.trim().to_string(),
        _ => match numeric(v.clone()) {
            n @ (Value::Int(_) | Value::Float(_)) => n.display(),
            _ => return Value::Null,
        },
    };
    let Some((negative, int, frac, exponent)) = split(&text) else {
        return Value::Null;
    };
    let scale = scale.clamp(-400, 400);
    let mut digits: Vec<u8> = int.bytes().chain(frac.bytes()).collect();
    let zeros = digits.iter().take_while(|&&d| d == b'0').count();
    digits.drain(..zeros);
    // How many of the digits are kept.
    let keep = int.len() as i64 - zeros as i64 + exponent + scale;

    if keep < 0 || digits.is_empty() {
        digits.clear();
    } else if keep as u64 > precision.min(800) {
        // Too long, and not worth padding out: no float is this large.
        return Value::Null;
    } else {
        let keep = keep as usize;
        let round_up = digits.get(keep).is_some_and(|&d| d >= b'5');
        digits.resize(keep, b'0');

        if round_up {
            match digits.iter().rposition(|&d| d != b'9') {
                Some(i) => {
                    digits[i] += 1;
                    digits[i + 1..].fill(b'0');
                }
                None => {
                    digits.fill(b'0');
                    digits.insert(0, b'1');
                }
            }
        }
    }

    let start = digits.iter().position(|&d| d != b'0');
    let digits = start.map_or(&[][..], |i| &digits[i..]);

    if digits.len() as u64 > precision {
        return Value::Null;
    }

    if scale >= 0
        && let n @ Value::Int(_) = numeric(v.clone())
    {
        return n;
    }

    let sign = if negative && !digits.is_empty() {
        "-"
    } else {
        ""
    };
    let unscaled = if digits.is_empty() {
        "0"
    } else {
        std::str::from_utf8(digits).unwrap_or("0")
    };
    let number = format!("{sign}{unscaled}e{}", -scale);
    let Some(float) = number.parse::<f64>().ok().filter(|f| f.is_finite()) else {
        return Value::Null;
    };

    if scale > 0 {
        return Value::Float(float);
    }

    let zeros = "0".repeat(if digits.is_empty() {
        0
    } else {
        scale.unsigned_abs() as usize
    });
    format!("{sign}{unscaled}{zeros}")
        .parse()
        .map_or_else(|_| whole_number(float), Value::Int)
}

pub(super) fn eval_sql_value(v: &sqlparser::ast::Value) -> Value {
    match v {
        sqlparser::ast::Value::Number(n, _) => {
            if let Ok(i) = n.parse::<i64>() {
                Value::Int(i)
            } else if let Ok(f) = n.parse::<f64>() {
                Value::Float(f)
            } else {
                Value::Null
            }
        }
        sqlparser::ast::Value::SingleQuotedString(s)
        | sqlparser::ast::Value::DoubleQuotedString(s) => Value::str(s.clone()),
        sqlparser::ast::Value::Boolean(b) => Value::Bool(*b),
        sqlparser::ast::Value::Null => Value::Null,
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::{Value, value_join_key};
    use std::cmp::Ordering::*;

    fn s(x: &str) -> Value {
        Value::Str(x.into())
    }

    #[test]
    fn values_that_are_sql_equal_share_a_join_key() {
        let ints = [
            0,
            1,
            (1 << 53) - 1,
            1 << 53,
            (1 << 53) + 1,
            1 << 60,
            // What 2^60 is displayed as.
            1_152_921_504_606_847_000,
            -(1 << 60),
            i64::MAX,
            i64::MIN,
        ];
        let floats = [0.0, -0.0, 1.0, 1.5, 9007199254740992.0, 1e19, 1e300];
        let mut values: Vec<Value> = ints.map(Value::Int).into();
        values.extend(floats.map(Value::Float));
        values.extend(ints.iter().map(|&i| Value::Float(i as f64)));
        let texts: Vec<Value> = values.iter().map(|v| s(&v.display())).collect();
        values.extend(texts);

        for a in &values {
            for b in values.iter().filter(|b| a.sql_eq(b)) {
                assert!(value_join_key(a) == value_join_key(b), "{a:?} = {b:?}");
            }
        }
    }

    #[test]
    fn neighbouring_large_integers_do_not_pile_up_in_one_join_key() {
        let mut sizes = std::collections::HashMap::new();

        for i in 0..10_000 {
            let key = value_join_key(&Value::Int(1_750_000_000_000_000_000 + i));
            *sizes.entry(key).or_insert(0) += 1;
        }

        assert!(sizes.values().all(|&n| n <= 2));
    }

    #[test]
    fn sort_cmp_orders_integers_and_canonical_strings_numerically() {
        assert_eq!(Value::Int(10).sort_cmp(&s("2")), Greater);
        assert_eq!(s("2").sort_cmp(&Value::Int(10)), Less);
        assert_eq!(Value::Int(2).sort_cmp(&s("2")), Equal);
        assert_eq!(Value::Float(2.5).sort_cmp(&s("10")), Less);
        // Non-canonical and non-numeric strings stay above all numbers.
        assert_eq!(Value::Int(10).sort_cmp(&s("02")), Less);
        assert_eq!(s("02").sort_cmp(&s("abc")), Less);
    }

    #[test]
    fn sort_cmp_is_exact_beyond_f64_precision() {
        let a = Value::Int(9_007_199_254_740_992);
        let b = Value::Int(9_007_199_254_740_993);
        let f = Value::Float(9_007_199_254_740_992.0);
        assert_eq!(a.sort_cmp(&f), Equal);
        assert_eq!(b.sort_cmp(&f), Greater);
        assert_eq!(f.sort_cmp(&b), Less);
        assert_eq!(a.sort_cmp(&b), Less);
        assert_eq!(
            Value::Int(i64::MAX).sort_cmp(&Value::Float(2f64.powi(63))),
            Less
        );
        assert_eq!(
            Value::Int(i64::MIN).sort_cmp(&Value::Float(-(2f64.powi(63)))),
            Equal
        );
        assert_eq!(Value::Int(0).sort_cmp(&Value::Float(0.5)), Less);
        assert_eq!(Value::Int(-1).sort_cmp(&Value::Float(-0.5)), Less);
    }

    #[test]
    fn sort_cmp_handles_nan_and_infinities() {
        let nan = Value::Float(f64::NAN);
        let inf = Value::Float(f64::INFINITY);
        assert_eq!(nan.sort_cmp(&inf), Greater);
        assert_eq!(nan.sort_cmp(&Value::Int(i64::MAX)), Greater);
        assert_eq!(Value::Int(i64::MAX).sort_cmp(&inf), Less);
        assert_eq!(
            Value::Int(i64::MIN).sort_cmp(&Value::Float(f64::NEG_INFINITY)),
            Greater
        );
        assert_eq!(nan.sort_cmp(&Value::Float(f64::NAN)), Equal);
        assert_eq!(nan.sort_cmp(&s("x")), Less);
    }

    #[test]
    fn sort_cmp_is_transitive_over_mixed_values() {
        let vals = vec![
            Value::Null,
            Value::Bool(false),
            Value::Bool(true),
            Value::Int(-3),
            Value::Int(2),
            Value::Int(10),
            Value::Int(9_007_199_254_740_992),
            Value::Int(9_007_199_254_740_993),
            Value::Int(i64::MAX),
            Value::Int(i64::MIN),
            Value::Float(-0.0),
            Value::Float(2.0),
            Value::Float(2.5),
            Value::Float(9_007_199_254_740_992.0),
            Value::Float(f64::INFINITY),
            Value::Float(f64::NEG_INFINITY),
            Value::Float(f64::NAN),
            s("2"),
            s("10"),
            s("02"),
            s("abc"),
            s(""),
        ];
        for a in &vals {
            for b in &vals {
                assert_eq!(a.sort_cmp(b), b.sort_cmp(a).reverse(), "{a:?} {b:?}");
                for c in &vals {
                    if a.sort_cmp(b).is_le() && b.sort_cmp(c).is_le() {
                        assert!(a.sort_cmp(c).is_le(), "{a:?} {b:?} {c:?}");
                    }
                }
            }
        }
    }
}
