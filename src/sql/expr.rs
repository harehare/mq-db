//! Scalar expression evaluation.

use super::aggregate::is_aggregate_name;
use super::analysis::collect_column_names;
use super::compiled::CompiledExpr;
use super::datetime::extract_value;
use super::fts::{Bm25CorpusScope, QUERY_TABLE_BM25, QUERY_TABLE_TOKENIZERS, TokenizerScope};
use super::limits;
use super::pattern::{compile_regex, like_match_str};
use super::rows::{eval_sql_value, ident_value};
use super::scalar::{eval_scalar_function, json_arrow};
use super::value::{Row, Value};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CeilFloorKind, DataType, DateTimeField, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, InTarget, TrimWhereField, UnaryOperator, Value as SqlValue,
};
use std::sync::Arc;

/// Keeps the rows where `pred` is truthy.
pub(super) fn retain_matching(rows: &mut Vec<Row>, pred: &Expr) {
    let Some(first) = rows.first() else {
        return;
    };
    let pred = CompiledExpr::new(pred, &Arc::clone(&first.columns));
    rows.retain(|row| !limits::stop() && pred.is_truthy(row));
}

/// SQL truth value of `v`: `None` is unknown, i.e. `NULL`.
pub(super) fn truth(v: &Value) -> Option<bool> {
    (!v.is_null()).then(|| v.is_truthy())
}

fn from_truth(t: Option<bool>) -> Value {
    t.map_or(Value::Null, Value::Bool)
}

fn and3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// `NOT`: unknown stays unknown.
pub(super) fn not_value(v: &Value) -> Value {
    from_truth(truth(v).map(|b| !b))
}

/// `AND`, skipping the right side when the left is false.
pub(super) fn and_values(l: &Value, r: impl FnOnce() -> Value) -> Value {
    let l = truth(l);
    if l == Some(false) {
        return Value::Bool(false);
    }
    from_truth(and3(l, truth(&r())))
}

/// `OR`, skipping the right side when the left is true.
pub(super) fn or_values(l: &Value, r: impl FnOnce() -> Value) -> Value {
    let l = truth(l);
    if l == Some(true) {
        return Value::Bool(true);
    }
    let r = truth(&r());
    from_truth(match (l, r) {
        (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    })
}

/// `val [NOT] IN (items)`: a match is true; otherwise unknown if `val` or an
/// item is `NULL`, and false for an empty list.
pub(super) fn in_values(val: &Value, items: impl Iterator<Item = Value>, negated: bool) -> Value {
    let (mut any, mut unknown) = (false, false);
    for item in items {
        any = true;
        if item.is_null() || val.is_null() {
            unknown = true;
        } else if item.sql_eq(val) {
            return Value::Bool(!negated);
        }
    }
    if any && unknown {
        Value::Null
    } else {
        Value::Bool(negated)
    }
}

pub(super) fn lowercase(v: Value) -> Value {
    match v {
        Value::Str(s) => Value::str(s.to_lowercase()),
        other => other,
    }
}

/// `a IS NOT DISTINCT FROM b`: equal, counting two `NULL`s as equal.
pub(super) fn null_safe_eq(a: &Value, b: &Value) -> bool {
    match (a.is_null(), b.is_null()) {
        (true, true) => true,
        (false, false) => a.sql_eq(b),
        _ => false,
    }
}

pub(super) fn eval_expr(expr: &Expr, row: &Row) -> Value {
    match expr {
        Expr::Value(v) => eval_sql_value(&v.value),
        Expr::Identifier(i) => row.get(&i.value).cloned().unwrap_or(Value::Null),
        Expr::CompoundIdentifier(parts) => {
            let full = parts
                .iter()
                .map(|i| i.value.as_str())
                .collect::<Vec<_>>()
                .join(".");
            let short = parts.last().map(|i| i.value.as_str()).unwrap_or("");
            row.get(&full)
                .or_else(|| row.get(short))
                .cloned()
                .unwrap_or(Value::Null)
        }
        Expr::BinaryOp { left, op, right } => eval_binary(left, op, right, row),
        Expr::UnaryOp { op, expr } => match op {
            UnaryOperator::Not => not_value(&eval_expr(expr, row)),
            UnaryOperator::Minus => negate(eval_expr(expr, row)),
            _ => Value::Null,
        },
        Expr::IsNull(inner) => Value::Bool(matches!(eval_expr(inner, row), Value::Null)),
        Expr::IsNotNull(inner) => Value::Bool(!matches!(eval_expr(inner, row), Value::Null)),
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated,
            ..
        } => {
            let val = eval_expr(expr, row);
            in_values(&val, list.iter().map(|e| eval_expr(e, row)), *negated)
        }
        Expr::IsTrue(e) => Value::Bool(truth(&eval_expr(e, row)) == Some(true)),
        Expr::IsNotTrue(e) => Value::Bool(truth(&eval_expr(e, row)) != Some(true)),
        Expr::IsFalse(e) => Value::Bool(truth(&eval_expr(e, row)) == Some(false)),
        Expr::IsNotFalse(e) => Value::Bool(truth(&eval_expr(e, row)) != Some(false)),
        Expr::IsUnknown(e) => Value::Bool(eval_expr(e, row).is_null()),
        Expr::IsNotUnknown(e) => Value::Bool(!eval_expr(e, row).is_null()),
        Expr::ILike {
            expr,
            negated,
            pattern,
            escape_char: esc,
            ..
        } => like_values(
            &lowercase(eval_expr(expr, row)),
            &lowercase(eval_expr(pattern, row)),
            *negated,
            escape_char(esc),
        ),
        Expr::IsDistinctFrom(a, b) => {
            Value::Bool(!null_safe_eq(&eval_expr(a, row), &eval_expr(b, row)))
        }
        Expr::IsNotDistinctFrom(a, b) => {
            Value::Bool(null_safe_eq(&eval_expr(a, row), &eval_expr(b, row)))
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => between_values(
            &eval_expr(expr, row),
            &eval_expr(low, row),
            &eval_expr(high, row),
            *negated,
        ),
        Expr::Like {
            expr,
            negated,
            pattern,
            escape_char: esc,
            ..
        } => like_values(
            &eval_expr(expr, row),
            &eval_expr(pattern, row),
            *negated,
            escape_char(esc),
        ),
        Expr::RLike {
            expr,
            negated,
            pattern,
            ..
        } => rlike_values(&eval_expr(expr, row), &eval_expr(pattern, row), *negated),
        Expr::Function(f) => eval_function_call(f, row),
        Expr::Nested(inner) => eval_expr(inner, row),
        Expr::Cast {
            expr, data_type, ..
        } => eval_cast(eval_expr(expr, row), data_type),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => eval_case(operand.as_deref(), conditions, else_result.as_deref(), row),
        Expr::Trim {
            expr,
            trim_where,
            trim_what,
            trim_characters,
        } => eval_trim(expr, trim_where, trim_what, trim_characters, row),
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => eval_substring(expr, substring_from, substring_for, row),
        Expr::Position { expr, r#in } => eval_position(expr, r#in, row),
        Expr::Ceil { expr, field } => eval_ceil_floor(expr, field, row, true),
        Expr::Floor { expr, field } => eval_ceil_floor(expr, field, row, false),
        Expr::Extract { field, expr, .. } => extract_value(field, &eval_expr(expr, row)),
        // Subqueries are pre-resolved by resolve_subqueries before eval
        _ => Value::Null,
    }
}

/// The `ESCAPE` character of a `LIKE`, if it names one.
pub(super) fn escape_char(escape: &Option<Box<Expr>>) -> Option<char> {
    let e = escape.as_deref()?;
    eval_expr(
        e,
        &Row {
            columns: vec![].into(),
            values: vec![],
        },
    )
    .as_str()?
    .chars()
    .next()
}

pub(super) fn like_values(val: &Value, pat: &Value, negated: bool, escape: Option<char>) -> Value {
    if val.is_null() || pat.is_null() {
        return Value::Null;
    }
    match (val, pat) {
        (Value::Str(s), Value::Str(p)) => Value::Bool(like_match_str(s, p, escape) != negated),
        _ => Value::Bool(false),
    }
}

pub(super) fn rlike_values(val: &Value, pat: &Value, negated: bool) -> Value {
    if val.is_null() || pat.is_null() {
        return Value::Null;
    }
    match (val, pat) {
        (Value::Str(s), Value::Str(p)) => {
            Value::Bool(compile_regex(p).is_some_and(|re| re.is_match(s)) != negated)
        }
        _ => Value::Bool(false),
    }
}

/// `lo <= val <= hi` under [`Value::cmp_val`], negated if asked; unknown if
/// a bound can not be told from `NULL`.
pub(super) fn between_values(val: &Value, lo: &Value, hi: &Value, negated: bool) -> Value {
    let le = |a: &Value, b: &Value| {
        (!a.is_null() && !b.is_null()).then(|| a.cmp_val(b).is_some_and(|o| o.is_le()))
    };
    let in_range = and3(le(lo, val), le(val, hi));
    from_truth(in_range.map(|b| b != negated))
}

fn eval_case(
    operand: Option<&Expr>,
    conditions: &[CaseWhen],
    else_result: Option<&Expr>,
    row: &Row,
) -> Value {
    let operand_val = operand.map(|o| eval_expr(o, row));
    for when in conditions {
        let matched = match &operand_val {
            Some(ov) => !ov.is_null() && ov.sql_eq(&eval_expr(&when.condition, row)),
            None => eval_expr(&when.condition, row).is_truthy(),
        };
        if matched {
            return eval_expr(&when.result, row);
        }
    }
    else_result
        .map(|e| eval_expr(e, row))
        .unwrap_or(Value::Null)
}

fn eval_trim(
    expr: &Expr,
    trim_where: &Option<TrimWhereField>,
    trim_what: &Option<Box<Expr>>,
    trim_characters: &Option<Vec<Expr>>,
    row: &Row,
) -> Value {
    trim_value(
        &eval_expr(expr, row),
        trim_where,
        trim_what.as_ref().map(|w| eval_expr(w, row)),
        trim_characters
            .as_ref()
            .map(|cs| cs.iter().map(|e| eval_expr(e, row)).collect()),
    )
}

/// `TRIM`: `what` wins over `characters`; with neither, whitespace is trimmed.
pub(super) fn trim_value(
    v: &Value,
    trim_where: &Option<TrimWhereField>,
    what: Option<Value>,
    characters: Option<Vec<Value>>,
) -> Value {
    let Some(s) = v.as_str() else {
        return Value::Null;
    };
    let chars: Vec<char> = if let Some(w) = what {
        w.as_str().map(|s| s.chars().collect()).unwrap_or_default()
    } else if let Some(cs) = characters {
        cs.iter()
            .filter_map(Value::as_str)
            .flat_map(str::chars)
            .collect()
    } else {
        vec![' ', '\t', '\n', '\r']
    };
    let is_trim_char = |c: char| chars.contains(&c);
    let trimmed = match trim_where {
        Some(TrimWhereField::Leading) => s.trim_start_matches(is_trim_char),
        Some(TrimWhereField::Trailing) => s.trim_end_matches(is_trim_char),
        _ => s.trim_matches(is_trim_char),
    };
    Value::str(trimmed.to_string())
}

fn eval_substring(
    expr: &Expr,
    substring_from: &Option<Box<Expr>>,
    substring_for: &Option<Box<Expr>>,
    row: &Row,
) -> Value {
    substring_value(
        &eval_expr(expr, row),
        substring_from.as_ref().map(|e| eval_expr(e, row)),
        substring_for.as_ref().map(|e| eval_expr(e, row)),
    )
}

pub(super) fn substring_value(v: &Value, from: Option<Value>, take: Option<Value>) -> Value {
    let Some(s) = v.as_str() else {
        return Value::Null;
    };
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len() as i64;
    let start_1based = from.map_or(1, |v| v.as_i64().unwrap_or(1));
    let take = take.map(|v| v.as_i64().unwrap_or(len));
    // 1-based; a start before 1 consumes from the length.
    let start_0based = (start_1based - 1).max(0) as usize;
    let end_0based = match take {
        Some(n) => {
            let end = start_1based - 1 + n.max(0);
            end.clamp(0, len) as usize
        }
        None => len as usize,
    };
    if start_0based >= chars.len() || end_0based <= start_0based {
        return Value::str(String::new());
    }
    Value::str(chars[start_0based..end_0based].iter().collect::<String>())
}

fn eval_position(expr: &Expr, r#in: &Expr, row: &Row) -> Value {
    position_value(&eval_expr(expr, row), &eval_expr(r#in, row))
}

pub(super) fn position_value(needle: &Value, haystack: &Value) -> Value {
    match (needle.as_str(), haystack.as_str()) {
        (Some(needle), Some(haystack)) => {
            let hay_chars: Vec<char> = haystack.chars().collect();
            let needle_chars: Vec<char> = needle.chars().collect();
            if needle_chars.is_empty() || needle_chars.len() > hay_chars.len() {
                return Value::Int(0);
            }
            hay_chars
                .windows(needle_chars.len())
                .position(|w| w == needle_chars.as_slice())
                .map_or(Value::Int(0), |i| Value::Int(i as i64 + 1))
        }
        _ => Value::Null,
    }
}

fn eval_ceil_floor(expr: &Expr, field: &CeilFloorKind, row: &Row, is_ceil: bool) -> Value {
    ceil_floor_value(&eval_expr(expr, row), field, is_ceil)
}

pub(super) fn ceil_floor_value(v: &Value, field: &CeilFloorKind, is_ceil: bool) -> Value {
    let Some(n) = v.as_f64() else {
        return Value::Null;
    };
    let scale = match field {
        CeilFloorKind::Scale(v) => match &v.value {
            SqlValue::Number(s, _) => s.parse::<i32>().unwrap_or(0),
            _ => 0,
        },
        CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) => 0,
        // Date-truncation forms (`CEIL(x TO DAY)`) need calendar data we don't track.
        _ => return Value::Null,
    };
    let factor = 10f64.powi(scale);
    let scaled = n * factor;
    let rounded = if is_ceil {
        scaled.ceil()
    } else {
        scaled.floor()
    };
    let result = rounded / factor;
    if scale <= 0 && result.fract() == 0.0 {
        Value::Int(result as i64)
    } else {
        Value::Float(result)
    }
}

fn eval_binary(left: &Expr, op: &BinaryOperator, right: &Expr, row: &Row) -> Value {
    match op {
        BinaryOperator::And => and_values(&eval_expr(left, row), || eval_expr(right, row)),
        BinaryOperator::Or => or_values(&eval_expr(left, row), || eval_expr(right, row)),
        _ => binary_values(op, eval_expr(left, row), eval_expr(right, row)),
    }
}

/// A non-short-circuiting binary operator applied to evaluated operands.
pub(super) fn binary_values(op: &BinaryOperator, l: Value, r: Value) -> Value {
    if (l.is_null() || r.is_null())
        && matches!(
            op,
            BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        )
    {
        return Value::Null;
    }
    let cmp = |f: fn(std::cmp::Ordering) -> bool| Value::Bool(l.cmp_val(&r).is_some_and(f));
    match op {
        BinaryOperator::Eq => Value::Bool(l.sql_eq(&r)),
        BinaryOperator::NotEq => Value::Bool(!l.sql_eq(&r)),
        BinaryOperator::Lt => cmp(std::cmp::Ordering::is_lt),
        BinaryOperator::LtEq => cmp(std::cmp::Ordering::is_le),
        BinaryOperator::Gt => cmp(std::cmp::Ordering::is_gt),
        BinaryOperator::GtEq => cmp(std::cmp::Ordering::is_ge),
        BinaryOperator::Plus => arith_op(l, r, |a, b| a + b, |a, b| a + b),
        BinaryOperator::Minus => arith_op(l, r, |a, b| a - b, |a, b| a - b),
        BinaryOperator::Multiply => arith_op(l, r, |a, b| a * b, |a, b| a * b),
        BinaryOperator::Modulo => match (numeric(l), numeric(r)) {
            (Value::Int(a), Value::Int(b)) if b != 0 => Value::Int(a.wrapping_rem(b)),
            (l, r) => match (l.as_f64(), r.as_f64()) {
                (Some(a), Some(b)) if b != 0.0 => Value::Float(a % b),
                _ => Value::Null,
            },
        },
        BinaryOperator::Divide => {
            let (l, r) = (numeric(l), numeric(r));
            match (&l, &r) {
                (Value::Int(a), Value::Int(b)) if *b != 0 => Value::Int(a / b),
                _ => match (l.as_f64(), r.as_f64()) {
                    (Some(a), Some(b)) if b != 0.0 => Value::Float(a / b),
                    _ => Value::Null,
                },
            }
        }
        BinaryOperator::Arrow | BinaryOperator::LongArrow => {
            json_arrow(&l, &r, matches!(op, BinaryOperator::LongArrow))
        }
        BinaryOperator::StringConcat => Value::str(format!("{}{}", l.display(), r.display())),
        _ => Value::Null,
    }
}

/// `CAST(v AS ty)`; `NULL` when the value cannot convert. Other types pass through.
pub(super) fn eval_cast(v: Value, ty: &DataType) -> Value {
    if matches!(v, Value::Null) {
        return v;
    }
    match ty {
        DataType::Int(_)
        | DataType::Integer(_)
        | DataType::BigInt(_)
        | DataType::SmallInt(_)
        | DataType::TinyInt(_) => match int_cast_operand(v) {
            Value::Int(i) => Value::Int(i),
            Value::Float(f) => match float_to_i64(f) {
                Some(i) => Value::Int(i),
                None => Value::Null,
            },
            Value::Bool(b) => Value::Int(i64::from(b)),
            _ => Value::Null,
        },
        DataType::Float(_) | DataType::Real | DataType::Double(_) | DataType::DoublePrecision => {
            match numeric(v) {
                Value::Int(i) => Value::Float(i as f64),
                f @ Value::Float(_) => f,
                _ => Value::Null,
            }
        }
        DataType::Text
        | DataType::String(_)
        | DataType::Varchar(_)
        | DataType::Char(_)
        | DataType::CharVarying(_) => Value::str(v.display()),
        DataType::Boolean | DataType::Bool => match &v {
            Value::Bool(_) => v,
            Value::Int(i) => Value::Bool(*i != 0),
            Value::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" => Value::Bool(true),
                "false" | "f" | "0" => Value::Bool(false),
                _ => Value::Null,
            },
            _ => Value::Null,
        },
        _ => v,
    }
}

/// Truncates toward zero; `None` for non-finite or outside `[-2^63, 2^63)`.
fn float_to_i64(f: f64) -> Option<i64> {
    let t = f.trunc();
    (t.is_finite() && (-9223372036854775808.0..9223372036854775808.0).contains(&t))
        .then_some(t as i64)
}

/// A string holding a number, such as a custom table cell, as that number.
/// Anything else is returned unchanged.
/// `-v`; `-i64::MIN` has no integer form, so it becomes a float.
pub(super) fn negate(v: Value) -> Value {
    match numeric(v) {
        Value::Int(n) => n
            .checked_neg()
            .map_or_else(|| Value::Float(-(n as f64)), Value::Int),
        Value::Float(f) => Value::Float(-f),
        _ => Value::Null,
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

/// Like `numeric`, but whole-number text outside `i64` becomes `Null` rather than a rounded float.
fn int_cast_operand(v: Value) -> Value {
    match &v {
        Value::Str(s) if is_integer_text(s.trim()) && s.trim().parse::<i64>().is_err() => {
            Value::Null
        }
        _ => numeric(v),
    }
}

fn is_integer_text(s: &str) -> bool {
    let d = s.strip_prefix(['+', '-']).unwrap_or(s);
    !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
}

fn arith_op(
    lv: Value,
    rv: Value,
    int_f: impl Fn(i64, i64) -> i64,
    flt_f: impl Fn(f64, f64) -> f64,
) -> Value {
    let (lv, rv) = (numeric(lv), numeric(rv));
    match (&lv, &rv) {
        (Value::Int(a), Value::Int(b)) => Value::Int(int_f(*a, *b)),
        _ => match (lv.as_f64(), rv.as_f64()) {
            (Some(a), Some(b)) => Value::Float(flt_f(a, b)),
            _ => Value::Null,
        },
    }
}

/// Qualifier of the first argument, e.g. `o` in `match(o.content, …)`; `None`
/// if absent or mixed.
pub(super) fn first_arg_alias(f: &Function) -> Option<String> {
    let FunctionArguments::List(al) = &f.args else {
        return None;
    };
    let expr = match al.args.first() {
        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(e))) => e,
        _ => return None,
    };
    let mut names = Vec::new();
    collect_column_names(expr, &mut names);
    let mut aliases = names
        .iter()
        .map(|n| n.split_once('.').map(|(alias, _)| alias.to_lowercase()));
    let first = aliases.next()??;
    aliases
        .all(|alias| alias.as_deref() == Some(first.as_str()))
        .then_some(first)
}

fn eval_function_call(f: &Function, row: &Row) -> Value {
    if is_aggregate_name(&function_name(f).to_lowercase()) {
        return Value::Int(1);
    }
    let args: Vec<Value> = function_arg_exprs(f).map(|e| eval_expr(e, row)).collect();
    call_function(f, &args)
}

pub(super) fn function_name(f: &Function) -> &str {
    f.name.0.last().map(ident_value).unwrap_or("")
}

/// The positional expression arguments of `f`; other argument kinds are skipped.
pub(super) fn function_arg_exprs(f: &Function) -> impl Iterator<Item = &Expr> {
    let args = match &f.args {
        FunctionArguments::List(al) => al.args.as_slice(),
        _ => &[],
    };
    args.iter().filter_map(|a| match a {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    })
}

/// Applies the non-aggregate function `f` to already-evaluated arguments.
pub(super) fn call_function(f: &Function, args: &[Value]) -> Value {
    let name = function_name(f);
    let alias = ["match", "score", "bm25"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
        .then(|| first_arg_alias(f))
        .flatten();
    call_function_aliased(f, alias.as_deref(), args)
}

/// [`call_function`] with `first_arg_alias(f)` already computed (it is only
/// read for `match`, `score` and `bm25`).
pub(super) fn call_function_aliased(f: &Function, alias: Option<&str>, args: &[Value]) -> Value {
    let name = function_name(f);
    if name.eq_ignore_ascii_case("match") || name.eq_ignore_ascii_case("score") {
        let _scope = alias
            .and_then(|alias| QUERY_TABLE_TOKENIZERS.with(|m| m.borrow().get(alias).copied()))
            .map(TokenizerScope::set);
        eval_scalar_function(name, args)
    } else if name.eq_ignore_ascii_case("bm25") {
        let _scope = alias
            .and_then(|alias| QUERY_TABLE_BM25.with(|m| m.borrow().get(alias).cloned()))
            .map(|corpus| Bm25CorpusScope::set(Some(corpus)));
        eval_scalar_function(name, args)
    } else {
        eval_scalar_function(name, args)
    }
}
