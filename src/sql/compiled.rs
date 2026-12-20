//! Expressions compiled against a row schema, so column names are resolved
//! to indexes once instead of being looked up by name for every row.

use super::aggregate::is_aggregate_name;
use super::datetime::extract_value;
use super::expr::{
    and_values, between_values, binary_values, call_function_aliased, ceil_floor_value,
    escape_char, eval_cast, first_arg_alias, function_arg_exprs, function_name, in_values,
    like_values, lowercase, negate, not_value, null_safe_eq, or_values, position_value,
    rlike_values, substring_value, trim_value, truth,
};
use super::rows::eval_sql_value;
use super::value::{Row, Value, canonical_int, resolve_column};
use rustc_hash::FxHashSet;
use sqlparser::ast::{
    BinaryOperator, CeilFloorKind, DataType, DateTimeField, Expr, Function, InTarget,
    TrimWhereField, UnaryOperator,
};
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

#[derive(PartialEq, Eq, Hash)]
enum SetKey {
    Str(Arc<str>),
    Int(i64),
    Float(u64),
    Bool(bool),
    Null,
}

fn set_key(v: &Value) -> Option<SetKey> {
    Some(match v {
        Value::Str(s) => match canonical_int(s) {
            Some(i) => SetKey::Int(i),
            None => SetKey::Str(Arc::clone(s)),
        },
        Value::Int(i) => SetKey::Int(*i),
        Value::Float(f) if f.is_nan() => return None,
        Value::Float(f) => SetKey::Float(if *f == 0.0 { 0 } else { f.to_bits() }),
        Value::Bool(b) => SetKey::Bool(*b),
        Value::Null => SetKey::Null,
    })
}

enum Node<'e> {
    Col(usize),
    Lit(Value),
    Not(Box<Node<'e>>),
    Neg(Box<Node<'e>>),
    And(Box<Node<'e>>, Box<Node<'e>>),
    Or(Box<Node<'e>>, Box<Node<'e>>),
    Binary(&'e BinaryOperator, Box<Node<'e>>, Box<Node<'e>>),
    IsNull(Box<Node<'e>>, bool),
    InList(Box<Node<'e>>, Vec<Node<'e>>, bool),
    InSet(Box<Node<'e>>, FxHashSet<SetKey>, bool),
    Between(Box<Node<'e>>, Box<Node<'e>>, Box<Node<'e>>, bool),
    Like(Box<Node<'e>>, Box<Node<'e>>, bool, Option<char>),
    RLike(Box<Node<'e>>, Box<Node<'e>>, bool),
    Func(&'e Function, Option<String>, Vec<Node<'e>>),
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

const MIN_SET_SIZE: usize = 32;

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
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => Node::And(sub(left), sub(right)),
            BinaryOperator::Or => Node::Or(sub(left), sub(right)),
            _ => Node::Binary(op, sub(left), sub(right)),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Node::Not(sub(expr)),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => Node::Neg(sub(expr)),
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
            let alias = matches!(name.as_str(), "match" | "score" | "bm25")
                .then(|| first_arg_alias(f))
                .flatten();
            let args = function_arg_exprs(f).map(|e| compile(e, columns)).collect();
            Node::Func(f, alias, args)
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
    fn eval(&self, row: &Row) -> Value {
        match self {
            Node::Col(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
            Node::Lit(v) => v.clone(),
            Node::Not(e) => not_value(&e.eval(row)),
            Node::Neg(e) => negate(e.eval(row)),
            Node::And(l, r) => and_values(&l.eval(row), || r.eval(row)),
            Node::Or(l, r) => or_values(&l.eval(row), || r.eval(row)),
            Node::Binary(op, l, r) => binary_values(op, l.eval(row), r.eval(row)),
            Node::IsNull(e, negated) => Value::Bool(matches!(e.eval(row), Value::Null) != *negated),
            Node::InList(e, list, negated) => {
                let val = e.eval(row);
                in_values(&val, list.iter().map(|item| item.eval(row)), *negated)
            }
            Node::InSet(e, set, negated) => {
                let val = e.eval(row);
                let found = !val.is_null() && set_key(&val).is_some_and(|k| set.contains(&k));
                if found {
                    Value::Bool(!*negated)
                } else if val.is_null() || set.contains(&SetKey::Null) {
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
            Node::Func(f, alias, args) => {
                let args: Vec<Value> = args.iter().map(|a| a.eval(row)).collect();
                call_function_aliased(f, alias.as_deref(), &args)
            }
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
            } => trim_value(
                &expr.eval(row),
                trim_where,
                what.as_ref().map(|w| w.eval(row)),
                characters
                    .as_ref()
                    .map(|cs| cs.iter().map(|c| c.eval(row)).collect()),
            ),
            Node::Substring(e, from, take) => substring_value(
                &e.eval(row),
                from.as_ref().map(|f| f.eval(row)),
                take.as_ref().map(|t| t.eval(row)),
            ),
            Node::Position(needle, haystack) => {
                position_value(&needle.eval(row), &haystack.eval(row))
            }
            Node::CeilFloor(e, field, is_ceil) => ceil_floor_value(&e.eval(row), field, *is_ceil),
            Node::Extract(field, e) => extract_value(field, &e.eval(row)),
        }
    }
}
