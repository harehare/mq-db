//! Expressions compiled against a row schema, so column names are resolved
//! to indexes once instead of being looked up by name for every row.

use super::aggregate::is_aggregate_name;
use super::analysis::collect_column_names;
use super::datetime::IntervalSpan;
use super::datetime::extract_value;
use super::fts::{Bm25CorpusScope, QUERY_TABLE_BM25, QUERY_TABLE_TOKENIZERS, TokenizerScope};
use super::function::{function_arg_exprs, function_name};
use super::limits;
use super::limits::join_within_limit;
use super::pattern::{compile_regex, like_match_str};
use super::scalar::{ScalarFn, json_arrow, scalar_function};
use super::value::eval_sql_value;
use super::value::{JoinKey, Row, Value, numeric, resolve_column, value_join_key};
use rustc_hash::FxHashSet;
use sqlparser::ast::{
    BinaryOperator, CeilFloorKind, DataType, DateTimeField, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, InTarget, TrimWhereField, UnaryOperator, Value as SqlValue,
};
use std::borrow::Cow;
use std::sync::Arc;

/// An [`Expr`] bound to one schema; rows of another schema are compiled on the fly.
pub(super) struct CompiledExpr<'e> {
    columns: Arc<[String]>,
    root: Node<'e>,
    ast: &'e Expr,
}

impl<'e> CompiledExpr<'e> {
    pub(super) fn new(ast: &'e Expr, columns: &Arc<[String]>) -> Self {
        Self {
            columns: Arc::clone(columns),
            root: compile(ast, columns),
            ast,
        }
    }

    pub(super) fn eval(&self, row: &Row) -> Value {
        if Arc::ptr_eq(&row.columns, &self.columns) || *row.columns == *self.columns {
            self.root.eval(row)
        } else {
            compile(self.ast, &row.columns).eval(row)
        }
    }

    pub(super) fn is_truthy(&self, row: &Row) -> bool {
        self.eval(row).is_truthy()
    }
}

/// Evaluates an expression that reads no columns.
pub(super) fn eval_const(expr: &Expr) -> Value {
    let columns: Arc<[String]> = Vec::new().into();
    let row = Row {
        columns: Arc::clone(&columns),
        values: vec![],
    };
    CompiledExpr::new(expr, &columns).eval(&row)
}

/// Evaluates an expression that is different for every row, so compiling it
/// ahead of time would not pay off.
pub(super) fn eval_once(expr: &Expr, row: &Row) -> Value {
    CompiledExpr::new(expr, &row.columns).eval(row)
}

/// The key of an item of a long `IN` list, matching [`Value::sql_eq`]; `NULL`
/// is kept as `None`, and `NaN`, which equals nothing, has no entry.
fn set_key(v: &Value) -> Option<Option<JoinKey>> {
    match value_join_key(v) {
        Some(key) => Some(Some(key)),
        None => v.is_null().then_some(None),
    }
}

enum FuncScope {
    None,
    Tokenizer(String),
    Bm25(String),
}

enum Node<'e> {
    Col(usize),
    Lit(Value),
    Not(Box<Node<'e>>),
    Neg(Box<Node<'e>>),
    And(Box<Node<'e>>, Box<Node<'e>>),
    Or(Box<Node<'e>>, Box<Node<'e>>),
    Binary(&'e BinaryOperator, Box<Node<'e>>, Box<Node<'e>>),
    Compare(Cmp, Box<Node<'e>>, Box<Node<'e>>),
    IsNull(Box<Node<'e>>, bool),
    InList(Box<Node<'e>>, Vec<Node<'e>>, bool),
    InSet(Box<Node<'e>>, FxHashSet<Option<JoinKey>>, bool),
    Between(Box<Node<'e>>, Box<Node<'e>>, Box<Node<'e>>, bool),
    Like(Box<Node<'e>>, Box<Node<'e>>, bool, Option<char>),
    RLike(Box<Node<'e>>, Box<Node<'e>>, bool),
    Func(ScalarFn, FuncScope, Vec<Node<'e>>),
    Shift(Box<Node<'e>>, IntervalSpan),
    Cast(Box<Node<'e>>, &'e DataType),
    Case(
        Option<Box<Node<'e>>>,
        Vec<(Node<'e>, Node<'e>)>,
        Option<Box<Node<'e>>>,
    ),
    IsTruth(Box<Node<'e>>, Option<bool>, bool),
    NullSafeEq(Box<Node<'e>>, Box<Node<'e>>, bool),
    ILike(Box<Node<'e>>, Box<Node<'e>>, bool, Option<char>),
    Trim {
        expr: Box<Node<'e>>,
        trim_where: &'e Option<TrimWhereField>,
        what: Option<Box<Node<'e>>>,
        characters: Option<Vec<Node<'e>>>,
    },
    Substring(Box<Node<'e>>, Option<Box<Node<'e>>>, Option<Box<Node<'e>>>),
    Position(Box<Node<'e>>, Box<Node<'e>>),
    CeilFloor(Box<Node<'e>>, &'e CeilFloorKind, bool),
    Extract(&'e DateTimeField, Box<Node<'e>>),
}

#[derive(Clone, Copy)]
enum Cmp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

impl Cmp {
    fn of(op: &BinaryOperator) -> Option<Cmp> {
        Some(match op {
            BinaryOperator::Eq => Cmp::Eq,
            BinaryOperator::NotEq => Cmp::NotEq,
            BinaryOperator::Lt => Cmp::Lt,
            BinaryOperator::LtEq => Cmp::LtEq,
            BinaryOperator::Gt => Cmp::Gt,
            BinaryOperator::GtEq => Cmp::GtEq,
            _ => return None,
        })
    }

    fn apply(self, l: &Value, r: &Value) -> Value {
        if l.is_null() || r.is_null() {
            return Value::Null;
        }

        let ordered = |f: fn(std::cmp::Ordering) -> bool| l.cmp_val(r).is_some_and(f);
        Value::Bool(match self {
            Cmp::Eq => l.sql_eq(r),
            Cmp::NotEq => !l.sql_eq(r),
            Cmp::Lt => ordered(std::cmp::Ordering::is_lt),
            Cmp::LtEq => ordered(std::cmp::Ordering::is_le),
            Cmp::Gt => ordered(std::cmp::Ordering::is_gt),
            Cmp::GtEq => ordered(std::cmp::Ordering::is_ge),
        })
    }
}

const MIN_SET_SIZE: usize = 32;

/// The date and signed span of `date ± INTERVAL` or `INTERVAL + date`.
fn interval_shift<'e>(
    left: &'e Expr,
    op: &BinaryOperator,
    right: &'e Expr,
) -> Option<(&'e Expr, Option<IntervalSpan>)> {
    let interval = |e: &'e Expr| match unnested(e) {
        Expr::Interval(i) => Some(IntervalSpan::parse(i)),
        _ => None,
    };

    match op {
        BinaryOperator::Plus => match interval(right) {
            Some(span) => Some((left, span)),
            None => interval(left).map(|span| (right, span)),
        },
        BinaryOperator::Minus => {
            interval(right).map(|span| (left, span.map(IntervalSpan::negated)))
        }
        _ => None,
    }
}

fn unnested(mut e: &Expr) -> &Expr {
    while let Expr::Nested(inner) = e {
        e = inner;
    }

    e
}

fn compile<'e>(expr: &'e Expr, columns: &[String]) -> Node<'e> {
    let sub = |e: &'e Expr| Box::new(compile(e, columns));
    let col = |found: Option<usize>| found.map_or(Node::Lit(Value::Null), Node::Col);

    match expr {
        Expr::Value(v) => Node::Lit(eval_sql_value(&v.value)),
        Expr::Identifier(i) => col(resolve_column(columns, &i.value)),
        Expr::CompoundIdentifier(parts) => {
            let full = parts
                .iter()
                .map(|i| i.value.as_str())
                .collect::<Vec<_>>()
                .join(".");
            let short = parts.last().map(|i| i.value.as_str()).unwrap_or("");
            col(resolve_column(columns, &full).or_else(|| resolve_column(columns, short)))
        }
        Expr::Nested(inner) => compile(inner, columns),
        Expr::BinaryOp { left, op, right } if interval_shift(left, op, right).is_some() => {
            match interval_shift(left, op, right) {
                Some((date, Some(span))) => Node::Shift(sub(date), span),
                _ => Node::Lit(Value::Null),
            }
        }
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => Node::And(sub(left), sub(right)),
            BinaryOperator::Or => Node::Or(sub(left), sub(right)),
            _ => match Cmp::of(op) {
                Some(cmp) => Node::Compare(cmp, sub(left), sub(right)),
                None => Node::Binary(op, sub(left), sub(right)),
            },
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Node::Not(sub(expr)),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => Node::Neg(sub(expr)),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => compile(expr, columns),
        Expr::UnaryOp { .. } => Node::Lit(Value::Null),
        Expr::IsTrue(e) => Node::IsTruth(sub(e), Some(true), false),
        Expr::IsNotTrue(e) => Node::IsTruth(sub(e), Some(true), true),
        Expr::IsFalse(e) => Node::IsTruth(sub(e), Some(false), false),
        Expr::IsNotFalse(e) => Node::IsTruth(sub(e), Some(false), true),
        Expr::IsUnknown(e) => Node::IsTruth(sub(e), None, false),
        Expr::IsNotUnknown(e) => Node::IsTruth(sub(e), None, true),
        Expr::IsDistinctFrom(a, b) => Node::NullSafeEq(sub(a), sub(b), true),
        Expr::IsNotDistinctFrom(a, b) => Node::NullSafeEq(sub(a), sub(b), false),
        Expr::ILike {
            expr,
            negated,
            pattern,
            escape_char: esc,
            ..
        } => Node::ILike(sub(expr), sub(pattern), *negated, escape_char(esc)),
        Expr::Trim {
            expr,
            trim_where,
            trim_what,
            trim_characters,
        } => Node::Trim {
            expr: sub(expr),
            trim_where,
            what: trim_what.as_deref().map(sub),
            characters: trim_characters
                .as_ref()
                .map(|cs| cs.iter().map(|e| compile(e, columns)).collect()),
        },
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => Node::Substring(
            sub(expr),
            substring_from.as_deref().map(sub),
            substring_for.as_deref().map(sub),
        ),
        Expr::Position { expr, r#in } => Node::Position(sub(expr), sub(r#in)),
        Expr::Ceil { expr, field } => Node::CeilFloor(sub(expr), field, true),
        Expr::Floor { expr, field } => Node::CeilFloor(sub(expr), field, false),
        Expr::Extract { field, expr, .. } => Node::Extract(field, sub(expr)),
        Expr::IsNull(inner) => Node::IsNull(sub(inner), false),
        Expr::IsNotNull(inner) => Node::IsNull(sub(inner), true),
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated,
            ..
        } => {
            if list.len() >= MIN_SET_SIZE
                && let Some(set) = list
                    .iter()
                    .map(|e| match e {
                        Expr::Value(v) => set_key(&eval_sql_value(&v.value)),
                        _ => None,
                    })
                    .collect::<Option<FxHashSet<_>>>()
            {
                return Node::InSet(sub(expr), set, *negated);
            }
            let list = list.iter().map(|e| compile(e, columns)).collect();
            Node::InList(sub(expr), list, *negated)
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => Node::Between(sub(expr), sub(low), sub(high), *negated),
        Expr::Like {
            expr,
            negated,
            pattern,
            escape_char: esc,
            ..
        } => Node::Like(sub(expr), sub(pattern), *negated, escape_char(esc)),
        Expr::RLike {
            expr,
            negated,
            pattern,
            ..
        } => Node::RLike(sub(expr), sub(pattern), *negated),
        Expr::Function(f) => {
            let name = function_name(f).to_ascii_lowercase();

            if is_aggregate_name(&name) {
                return Node::Lit(Value::Int(1));
            }

            // Only a view saved by an older version can name an unknown function.
            let Some(function) = scalar_function(&name) else {
                return Node::Lit(Value::Null);
            };
            let scope = match name.as_str() {
                "match" | "score" | "highlight" | "snippet" => {
                    first_arg_alias(f).map_or(FuncScope::None, FuncScope::Tokenizer)
                }
                "bm25" => first_arg_alias(f).map_or(FuncScope::None, FuncScope::Bm25),
                _ => FuncScope::None,
            };
            let args = function_arg_exprs(f).map(|e| compile(e, columns)).collect();
            Node::Func(function, scope, args)
        }
        Expr::Cast {
            expr, data_type, ..
        } => Node::Cast(sub(expr), data_type),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => Node::Case(
            operand.as_deref().map(sub),
            conditions
                .iter()
                .map(|w| (compile(&w.condition, columns), compile(&w.result, columns)))
                .collect(),
            else_result.as_deref().map(sub),
        ),
        // Subqueries are pre-resolved by resolve_subqueries before eval.
        _ => Node::Lit(Value::Null),
    }
}

impl Node<'_> {
    /// [`eval`](Self::eval) without cloning a column or literal.
    fn eval_ref<'a>(&'a self, row: &'a Row) -> Cow<'a, Value> {
        match self {
            Node::Col(i) => row
                .values
                .get(*i)
                .map_or(Cow::Owned(Value::Null), Cow::Borrowed),
            Node::Lit(v) => Cow::Borrowed(v),
            _ => Cow::Owned(self.eval(row)),
        }
    }

    fn eval(&self, row: &Row) -> Value {
        match self {
            Node::Col(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
            Node::Lit(v) => v.clone(),
            Node::Not(e) => not_value(&e.eval_ref(row)),
            Node::Neg(e) => negate(e.eval(row)),
            Node::And(l, r) => and_values(&l.eval_ref(row), || r.eval(row)),
            Node::Or(l, r) => or_values(&l.eval_ref(row), || r.eval(row)),
            Node::Compare(cmp, l, r) => cmp.apply(&l.eval_ref(row), &r.eval_ref(row)),
            Node::Binary(op, l, r) => binary_values(op, l.eval(row), r.eval(row)),
            Node::IsNull(e, negated) => Value::Bool(e.eval_ref(row).is_null() != *negated),
            Node::InList(e, list, negated) => {
                let val = e.eval(row);
                in_values(&val, list.iter().map(|item| item.eval(row)), *negated)
            }
            Node::InSet(e, set, negated) => {
                let val = e.eval(row);
                let found = value_join_key(&val).is_some_and(|k| set.contains(&Some(k)));

                if found {
                    Value::Bool(!*negated)
                } else if val.is_null() || set.contains(&None) {
                    Value::Null
                } else {
                    Value::Bool(*negated)
                }
            }
            Node::Between(e, lo, hi, negated) => {
                between_values(&e.eval(row), &lo.eval(row), &hi.eval(row), *negated)
            }
            Node::Like(e, p, negated, esc) => {
                like_values(&e.eval(row), &p.eval(row), *negated, *esc)
            }
            Node::RLike(e, p, negated) => rlike_values(&e.eval(row), &p.eval(row), *negated),
            Node::Func(function, scope, args) => {
                let args: Vec<Value> = args.iter().map(|a| a.eval(row)).collect();
                call_scoped(*function, scope, &args)
            }
            Node::Shift(date, span) => span.shift(&date.eval(row)),
            Node::Cast(e, ty) => eval_cast(e.eval(row), ty),
            Node::Case(operand, whens, else_result) => {
                let operand = operand.as_ref().map(|o| o.eval(row));

                for (cond, result) in whens {
                    let matched = match &operand {
                        Some(ov) => !ov.is_null() && ov.sql_eq(&cond.eval(row)),
                        None => cond.eval(row).is_truthy(),
                    };
                    if matched {
                        return result.eval(row);
                    }
                }
                else_result.as_ref().map_or(Value::Null, |e| e.eval(row))
            }
            Node::IsTruth(e, want, negated) => {
                Value::Bool((truth(&e.eval(row)) == *want) != *negated)
            }
            Node::NullSafeEq(a, b, negated) => {
                Value::Bool(null_safe_eq(&a.eval(row), &b.eval(row)) != *negated)
            }
            Node::ILike(e, p, negated, esc) => like_values(
                &lowercase(e.eval(row)),
                &lowercase(p.eval(row)),
                *negated,
                *esc,
            ),
            Node::Trim {
                expr,
                trim_where,
                what,
                characters,
            } => {
                let value = expr.eval(row);

                if value.as_text().is_none() {
                    return Value::Null;
                }

                let what = what.as_ref().map(|w| w.eval(row));
                let characters = if what.is_none() {
                    characters
                        .as_ref()
                        .map(|cs| cs.iter().map(|c| c.eval(row)).collect())
                } else {
                    None
                };
                trim_value(&value, trim_where, what, characters)
            }
            Node::Substring(e, from, take) => {
                let value = e.eval(row);

                if value.as_text().is_none() {
                    return Value::Null;
                }

                substring_value(
                    &value,
                    from.as_ref().map(|f| f.eval(row)),
                    take.as_ref().map(|t| t.eval(row)),
                )
            }
            Node::Position(needle, haystack) => {
                position_value(&needle.eval(row), &haystack.eval(row))
            }
            Node::CeilFloor(e, field, is_ceil) => ceil_floor_value(&e.eval(row), field, *is_ceil),
            Node::Extract(field, e) => extract_value(field, &e.eval(row)),
        }
    }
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
fn not_value(v: &Value) -> Value {
    from_truth(truth(v).map(|b| !b))
}

/// `AND`, skipping the right side when the left is false.
fn and_values(l: &Value, r: impl FnOnce() -> Value) -> Value {
    let l = truth(l);

    if l == Some(false) {
        return Value::Bool(false);
    }

    from_truth(and3(l, truth(&r())))
}

/// `OR`, skipping the right side when the left is true.
fn or_values(l: &Value, r: impl FnOnce() -> Value) -> Value {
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

/// `a IS NOT DISTINCT FROM b`: equal, counting two `NULL`s as equal.
fn null_safe_eq(a: &Value, b: &Value) -> bool {
    match (a.is_null(), b.is_null()) {
        (true, true) => true,
        (false, false) => a.sql_eq(b),
        _ => false,
    }
}

fn like_values(val: &Value, pat: &Value, negated: bool, escape: Option<char>) -> Value {
    if val.is_null() || pat.is_null() {
        return Value::Null;
    }

    match (val.as_text(), pat.as_text()) {
        (Some(s), Some(p)) => Value::Bool(like_match_str(&s, &p, escape) != negated),
        _ => Value::Bool(false),
    }
}

fn rlike_values(val: &Value, pat: &Value, negated: bool) -> Value {
    if val.is_null() || pat.is_null() {
        return Value::Null;
    }

    match (val.as_text(), pat.as_text()) {
        (Some(s), Some(p)) => {
            Value::Bool(compile_regex(&p).is_some_and(|re| re.is_match(&s)) != negated)
        }
        _ => Value::Bool(false),
    }
}

/// `lo <= val <= hi` under [`Value::cmp_val`], negated if asked; unknown if
/// a bound can not be told from `NULL`.
fn between_values(val: &Value, lo: &Value, hi: &Value, negated: bool) -> Value {
    let le = |a: &Value, b: &Value| {
        (!a.is_null() && !b.is_null()).then(|| a.cmp_val(b).is_some_and(|o| o.is_le()))
    };
    let in_range = and3(le(lo, val), le(val, hi));
    from_truth(in_range.map(|b| b != negated))
}

/// `TRIM`: `what` wins over `characters`; with neither, whitespace is trimmed.
fn trim_value(
    v: &Value,
    trim_where: &Option<TrimWhereField>,
    what: Option<Value>,
    characters: Option<Vec<Value>>,
) -> Value {
    let Some(s) = v.as_text() else {
        return Value::Null;
    };
    let chars: Vec<char> = if let Some(w) = what {
        w.as_text().map(|s| s.chars().collect()).unwrap_or_default()
    } else if let Some(cs) = characters {
        cs.iter()
            .filter_map(Value::as_text)
            .flat_map(|s| s.chars().collect::<Vec<_>>())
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

fn substring_value(v: &Value, from: Option<Value>, take: Option<Value>) -> Value {
    let Some(s) = v.as_text() else {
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

fn position_value(needle: &Value, haystack: &Value) -> Value {
    match (needle.as_text(), haystack.as_text()) {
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

fn ceil_floor_value(v: &Value, field: &CeilFloorKind, is_ceil: bool) -> Value {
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

/// A non-short-circuiting binary operator applied to evaluated operands.
fn binary_values(op: &BinaryOperator, l: Value, r: Value) -> Value {
    match op {
        BinaryOperator::Plus => arith_op(l, r, i64::checked_add, |a, b| a + b),
        BinaryOperator::Minus => arith_op(l, r, i64::checked_sub, |a, b| a - b),
        BinaryOperator::Multiply => arith_op(l, r, i64::checked_mul, |a, b| a * b),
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
                (Value::Int(a), Value::Int(b)) if *b != 0 => a
                    .checked_div(*b)
                    .map_or_else(|| Value::Float(*a as f64 / *b as f64), Value::Int),
                _ => match (l.as_f64(), r.as_f64()) {
                    (Some(a), Some(b)) if b != 0.0 => Value::Float(a / b),
                    _ => Value::Null,
                },
            }
        }
        BinaryOperator::Arrow | BinaryOperator::LongArrow => {
            json_arrow(&l, &r, matches!(op, BinaryOperator::LongArrow))
        }
        BinaryOperator::StringConcat => {
            join_within_limit([l.display(), r.display()], "").map_or(Value::Null, Value::str)
        }
        _ => Value::Null,
    }
}

/// `CAST(v AS ty)`; `NULL` when the value cannot convert. Other types pass through.
fn eval_cast(v: Value, ty: &DataType) -> Value {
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
            Value::Float(f) if !f.is_nan() => Value::Bool(*f != 0.0),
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

/// `-v`; `-i64::MIN` has no integer form, so it becomes a float.
fn negate(v: Value) -> Value {
    match numeric(v) {
        Value::Int(n) => n
            .checked_neg()
            .map_or_else(|| Value::Float(-(n as f64)), Value::Int),
        Value::Float(f) => Value::Float(-f),
        _ => Value::Null,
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
    int_f: impl Fn(i64, i64) -> Option<i64>,
    flt_f: impl Fn(f64, f64) -> f64,
) -> Value {
    let (lv, rv) = (numeric(lv), numeric(rv));

    match (&lv, &rv) {
        // A result too big for an integer becomes a float, as in SQLite.
        (Value::Int(a), Value::Int(b)) => {
            int_f(*a, *b).map_or_else(|| Value::Float(flt_f(*a as f64, *b as f64)), Value::Int)
        }
        _ => match (lv.as_f64(), rv.as_f64()) {
            (Some(a), Some(b)) => Value::Float(flt_f(a, b)),
            _ => Value::Null,
        },
    }
}

/// Qualifier of the first argument, e.g. `o` in `match(o.content, …)`; `None`
/// if absent or mixed.
fn first_arg_alias(f: &Function) -> Option<String> {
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

/// Calls `function` with the tokenizer or BM25 corpus of the table `scope` names.
fn call_scoped(function: ScalarFn, scope: &FuncScope, args: &[Value]) -> Value {
    match scope {
        FuncScope::None => function(args),
        FuncScope::Tokenizer(alias) => {
            let _scope = QUERY_TABLE_TOKENIZERS
                .with(|m| m.borrow().get(alias).copied())
                .map(TokenizerScope::set);
            function(args)
        }
        FuncScope::Bm25(alias) => {
            let _scope = QUERY_TABLE_BM25
                .with(|m| m.borrow().get(alias).cloned())
                .map(|corpus| Bm25CorpusScope::set(Some(corpus)));
            function(args)
        }
    }
}

/// Keeps the rows where `pred` is truthy.
pub(super) fn retain_matching(rows: &mut Vec<Row>, pred: &Expr) {
    let Some(first) = rows.first() else {
        return;
    };
    let pred = CompiledExpr::new(pred, &Arc::clone(&first.columns));
    rows.retain(|row| !limits::stop() && pred.is_truthy(row));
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

/// SQL truth value of `v`: `None` is unknown, i.e. `NULL`.
fn truth(v: &Value) -> Option<bool> {
    (!v.is_null()).then(|| v.is_truthy())
}

fn lowercase(v: Value) -> Value {
    match v {
        Value::Str(s) => Value::str(s.to_lowercase()),
        other => other,
    }
}

/// The `ESCAPE` character of a `LIKE`, if it names one.
fn escape_char(escape: &Option<Box<Expr>>) -> Option<char> {
    let e = escape.as_deref()?;
    eval_const(e).as_str()?.chars().next()
}
