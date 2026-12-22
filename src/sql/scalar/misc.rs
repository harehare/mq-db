//! Functions that fit no other group.

use crate::sql::value::Value;

pub(super) fn under(args: &[Value]) -> Value {
    if args.len() < 4 {
        return Value::Bool(false);
    }

    let (pre, post) = (args[0].as_i64().unwrap_or(0), args[1].as_i64().unwrap_or(0));
    let (ap, aq) = (args[2].as_i64().unwrap_or(0), args[3].as_i64().unwrap_or(0));
    Value::Bool(pre > ap && post < aq)
}

pub(super) fn coalesce(args: &[Value]) -> Value {
    args.iter()
        .find(|v| !matches!(v, Value::Null))
        .cloned()
        .unwrap_or(Value::Null)
}

pub(super) fn nullif(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    if args[0].sql_eq(&args[1]) {
        Value::Null
    } else {
        args[0].clone()
    }
}

pub(super) fn type_of(args: &[Value]) -> Value {
    Value::str(
        match args.first() {
            Some(Value::Str(_)) => "text",
            Some(Value::Int(_)) => "integer",
            Some(Value::Float(_)) => "float",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Null) | None => "null",
        }
        .to_string(),
    )
}

pub(super) fn iif(args: &[Value]) -> Value {
    match args {
        [condition, then, _] if condition.is_truthy() => then.clone(),
        [_, _, other] => other.clone(),
        _ => Value::Null,
    }
}
