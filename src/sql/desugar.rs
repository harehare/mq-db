//! Rewrites syntax into forms the rest of the engine already runs.

use crate::MqdbError;
use sqlparser::ast::{
    BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList,
    FunctionArguments, Ident, InTarget, Statement, UnaryOperator, Value, VisitMut, VisitorMut,
};
use std::ops::ControlFlow;

const JSON_ARRAY: &str = "json_array";

/// Rewrites `ARRAY[..]`, `= ANY`, `<> ALL` and comparisons of rows in `stmt`.
pub(super) fn desugar(stmt: &mut Statement) -> Result<(), MqdbError> {
    match stmt.visit(&mut Desugar) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

struct Desugar;

impl VisitorMut for Desugar {
    type Break = MqdbError;

    // `ANY` and `ALL` go first: only here is `ARRAY[..]` still told apart from `json_array(..)`.
    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<MqdbError> {
        flow(rewrite_quantified(expr))
    }

    // Inner expressions come first.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<MqdbError> {
        flow(rewrite(expr))
    }
}

fn flow(result: Result<(), MqdbError>) -> ControlFlow<MqdbError> {
    match result {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => ControlFlow::Break(e),
    }
}

fn rewrite_quantified(expr: &mut Expr) -> Result<(), MqdbError> {
    match expr {
        // An inner array would nest as text.
        Expr::Array(array) if array.elem.iter().any(|e| array_elements(e).is_some()) => {
            return Err(nested_array());
        }
        Expr::AnyOp {
            left,
            compare_op: BinaryOperator::Eq,
            right,
            ..
        } => *expr = membership(left, right, false)?,
        Expr::AllOp {
            left,
            compare_op: BinaryOperator::NotEq,
            right,
        } => *expr = membership(left, right, true)?,
        _ => {}
    }

    Ok(())
}

fn nested_array() -> MqdbError {
    MqdbError::SqlExec("unsupported: nested ARRAY".into())
}

fn rewrite(expr: &mut Expr) -> Result<(), MqdbError> {
    match expr {
        // An array is a JSON array here.
        Expr::Array(array) => *expr = call(JSON_ARRAY, std::mem::take(&mut array.elem)),
        Expr::BinaryOp { left, op, right }
            if matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq) =>
        {
            if let (Expr::Tuple(a), Expr::Tuple(b)) = (left.as_ref(), right.as_ref()) {
                let equal = rows_equal(a, b)?;
                *expr = if *op == BinaryOperator::Eq {
                    equal
                } else {
                    not(equal)
                };
            }
        }
        Expr::In {
            expr: left,
            target: InTarget::List(list),
            negated,
            ..
        } => {
            if let Expr::Tuple(row) = left.as_ref() {
                let matches = list
                    .iter()
                    .map(|item| match item {
                        Expr::Tuple(other) => rows_equal(row, other),
                        _ => Err(MqdbError::SqlExec(format!("{item} is not a row"))),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let any = combine(matches, BinaryOperator::Or)?;
                *expr = if *negated { not(any) } else { any };
            }
        }
        _ => {}
    }

    Ok(())
}

/// `left = ANY(right)`, or with `negated`, `left <> ALL(right)`.
fn membership(left: &Expr, right: &Expr, negated: bool) -> Result<Expr, MqdbError> {
    let target = match right {
        Expr::Subquery(query) => InTarget::Subquery(query.clone()),
        other => match array_elements(other) {
            Some([]) => return empty_membership(left, negated),
            // An array among the elements has not been visited yet.
            Some(elements) if elements.iter().any(|e| array_elements(e).is_some()) => {
                return Err(nested_array());
            }
            Some(elements) => InTarget::List(elements.to_vec()),
            // A stored array. `NOT array_contains` would be true of a `NULL` one.
            None if !negated => {
                return Ok(call("array_contains", vec![other.clone(), left.clone()]));
            }
            None => {
                return Err(MqdbError::SqlExec(
                    "unsupported: <> ALL of anything but ARRAY[..] or a subquery".into(),
                ));
            }
        },
    };

    Ok(Expr::In {
        expr: Box::new(left.clone()),
        target,
        negated,
        global: false,
    })
}

/// `false` for `ANY` of no elements and `true` for `ALL`, still reading `left`.
/// A view is saved as text, and `IN ()` does not parse.
fn empty_membership(left: &Expr, negated: bool) -> Result<Expr, MqdbError> {
    // A row is not a value, so each of its fields is read on its own.
    let fields = match unnested(left) {
        Expr::Tuple(fields) => fields.as_slice(),
        _ => std::slice::from_ref(left),
    };
    let is_null = combine(
        fields
            .iter()
            .map(|e| Expr::IsNull(Box::new(Expr::Nested(Box::new(e.clone())))))
            .collect(),
        BinaryOperator::And,
    )?;
    let (op, constant) = if negated {
        (BinaryOperator::Or, true)
    } else {
        (BinaryOperator::And, false)
    };

    Ok(Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(is_null),
        op,
        right: Box::new(Expr::value(Value::Boolean(constant))),
    })))
}

/// `expr` without the parentheses around it.
fn unnested(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => unnested(inner),
        _ => expr,
    }
}

/// The elements of an `ARRAY[..]`.
fn array_elements(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Nested(inner) => array_elements(inner),
        Expr::Array(array) => Some(&array.elem),
        _ => None,
    }
}

fn rows_equal(a: &[Expr], b: &[Expr]) -> Result<Expr, MqdbError> {
    if a.len() != b.len() {
        return Err(MqdbError::SqlExec(
            "the rows compared have different numbers of values".into(),
        ));
    }

    let pairs = a.iter().zip(b).map(|(a, b)| Expr::BinaryOp {
        left: Box::new(a.clone()),
        op: BinaryOperator::Eq,
        right: Box::new(b.clone()),
    });
    combine(pairs.collect(), BinaryOperator::And)
}

/// Joins `parts` with `op` into a balanced tree, so a long list stays shallow.
fn combine(mut parts: Vec<Expr>, op: BinaryOperator) -> Result<Expr, MqdbError> {
    while parts.len() > 1 {
        let mut pairs = Vec::with_capacity(parts.len().div_ceil(2));
        let mut rest = parts.into_iter();

        while let Some(left) = rest.next() {
            pairs.push(match rest.next() {
                Some(right) => Expr::BinaryOp {
                    left: Box::new(left),
                    op: op.clone(),
                    right: Box::new(right),
                },
                None => left,
            });
        }

        parts = pairs;
    }

    parts
        .pop()
        .map(|e| Expr::Nested(Box::new(e)))
        .ok_or_else(|| MqdbError::SqlExec("a row needs at least one value".into()))
}

fn not(expr: Expr) -> Expr {
    Expr::UnaryOp {
        op: UnaryOperator::Not,
        expr: Box::new(expr),
    }
}

fn call(name: &str, args: Vec<Expr>) -> Expr {
    let args = args
        .into_iter()
        .map(|e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e)))
        .collect();

    Expr::Function(Function {
        name: vec![Ident::new(name)].into(),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args,
            clauses: Vec::new(),
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: Vec::new(),
    })
}
