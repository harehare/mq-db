//! Math functions.

use crate::sql::value::{Value, whole_number};

pub(super) fn abs(args: &[Value]) -> Value {
    match args.first() {
        // The smallest integer has no positive counterpart.
        Some(Value::Int(n)) => n.checked_abs().map_or(Value::Null, Value::Int),
        _ => num_fn(args, |n| n, f64::abs),
    }
}

/// Applies `op` at `scale` decimal places. A scale of zero or less gives an
/// integer, unless the result does not fit one.
pub(in crate::sql) fn round_to_scale(v: &Value, scale: i64, op: fn(f64) -> f64) -> Value {
    if matches!(v, Value::Int(_)) && scale >= 0 {
        return v.clone();
    }

    let Some(n) = v.as_f64() else {
        return Value::Null;
    };
    // No float has a digit further than this from the point.
    let factor = 10f64.powi(scale.clamp(-400, 400) as i32);
    let scaled = n * factor;
    let result = if factor == 0.0 {
        0.0
    } else if scaled.is_finite() && factor.is_finite() {
        op(scaled) / factor
    } else {
        n
    };

    if scale <= 0 {
        whole_number(result)
    } else {
        Value::Float(result)
    }
}

fn round_args(args: &[Value], op: fn(f64) -> f64) -> Value {
    let scale = args.get(1).and_then(Value::as_i64).unwrap_or(0);
    args.first()
        .map_or(Value::Null, |v| round_to_scale(v, scale, op))
}

pub(super) fn round(args: &[Value]) -> Value {
    round_args(args, f64::round)
}

pub(super) fn trunc(args: &[Value]) -> Value {
    round_args(args, f64::trunc)
}

pub(super) fn ceil(args: &[Value]) -> Value {
    round_args(args, f64::ceil)
}

pub(super) fn floor(args: &[Value]) -> Value {
    round_args(args, f64::floor)
}

pub(super) fn modulo(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    match (&args[0], &args[1]) {
        (Value::Int(a), Value::Int(b)) if *b != 0 => Value::Int(a.wrapping_rem(*b)),
        _ => match (args[0].as_f64(), args[1].as_f64()) {
            (Some(a), Some(b)) if b != 0.0 => Value::Float(a % b),
            _ => Value::Null,
        },
    }
}

pub(super) fn power(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    match (args[0].as_f64(), args[1].as_f64()) {
        (Some(a), Some(b)) => Value::Float(a.powf(b)),
        _ => Value::Null,
    }
}

pub(super) fn sqrt(args: &[Value]) -> Value {
    float_fn(args, |n| n.sqrt())
}

pub(super) fn sign(args: &[Value]) -> Value {
    float_fn(args, |n| {
        if n > 0.0 {
            1.0
        } else if n < 0.0 {
            -1.0
        } else {
            0.0
        }
    })
}

pub(super) fn exp(args: &[Value]) -> Value {
    float_fn(args, |n| n.exp())
}

pub(super) fn ln(args: &[Value]) -> Value {
    float_fn(args, |n| n.ln())
}

pub(super) fn log10(args: &[Value]) -> Value {
    float_fn(args, |n| n.log10())
}

pub(super) fn log2(args: &[Value]) -> Value {
    float_fn(args, |n| n.log2())
}

pub(super) fn log(args: &[Value]) -> Value {
    let number = |i: usize| args.get(i).and_then(Value::as_f64);
    // `log(x)` is base 10; `log(base, x)` as in PostgreSQL and SQLite.
    match args.len() {
        1 => number(0).map_or(Value::Null, |x| Value::Float(x.log10())),
        _ => match (number(0), number(1)) {
            (Some(base), Some(x)) => Value::Float(x.log(base)),
            _ => Value::Null,
        },
    }
}

pub(super) fn pi(_: &[Value]) -> Value {
    Value::Float(std::f64::consts::PI)
}

pub(super) fn greatest(args: &[Value]) -> Value {
    args.iter()
        .filter(|v| !matches!(v, Value::Null))
        .cloned()
        .max_by(|a, b| a.cmp_val(b).unwrap_or(std::cmp::Ordering::Equal))
        .unwrap_or(Value::Null)
}

pub(super) fn least(args: &[Value]) -> Value {
    args.iter()
        .filter(|v| !matches!(v, Value::Null))
        .cloned()
        .min_by(|a, b| a.cmp_val(b).unwrap_or(std::cmp::Ordering::Equal))
        .unwrap_or(Value::Null)
}

pub(super) fn random(_: &[Value]) -> Value {
    getrandom::u64().map_or(Value::Null, |n| {
        // The top 53 bits give a uniform float in [0, 1).
        Value::Float((n >> 11) as f64 / (1u64 << 53) as f64)
    })
}

pub(super) fn cbrt(args: &[Value]) -> Value {
    float_fn(args, f64::cbrt)
}

pub(super) fn sin(args: &[Value]) -> Value {
    float_fn(args, f64::sin)
}

pub(super) fn cos(args: &[Value]) -> Value {
    float_fn(args, f64::cos)
}

pub(super) fn tan(args: &[Value]) -> Value {
    float_fn(args, f64::tan)
}

pub(super) fn asin(args: &[Value]) -> Value {
    float_fn(args, f64::asin)
}

pub(super) fn acos(args: &[Value]) -> Value {
    float_fn(args, f64::acos)
}

pub(super) fn atan(args: &[Value]) -> Value {
    float_fn(args, f64::atan)
}

pub(super) fn atan2(args: &[Value]) -> Value {
    match (
        args.first().and_then(Value::as_f64),
        args.get(1).and_then(Value::as_f64),
    ) {
        (Some(y), Some(x)) => Value::Float(y.atan2(x)),
        _ => Value::Null,
    }
}

pub(super) fn degrees(args: &[Value]) -> Value {
    float_fn(args, f64::to_degrees)
}

pub(super) fn radians(args: &[Value]) -> Value {
    float_fn(args, f64::to_radians)
}

fn num_fn(args: &[Value], int_f: impl Fn(i64) -> i64, flt_f: impl Fn(f64) -> f64) -> Value {
    match args.first() {
        Some(Value::Int(n)) => Value::Int(int_f(*n)),
        Some(v) => v
            .as_f64()
            .map(|n| Value::Float(flt_f(n)))
            .unwrap_or(Value::Null),
        None => Value::Null,
    }
}

fn float_fn(args: &[Value], f: impl Fn(f64) -> f64) -> Value {
    args.first()
        .and_then(|v| v.as_f64())
        .map(|n| Value::Float(f(n)))
        .unwrap_or(Value::Null)
}
