//! Expressions compiled against a row schema, so column names are resolved
//! to indexes once instead of being looked up by name for every row.

use super::aggregate::is_aggregate_name;
use super::analysis::expr_has_subquery;
use super::column::{Column, ColumnRef, Columns};
use super::context::{self, ContextScope};
use super::datetime::IntervalSpan;
use super::datetime::{cast_datetime, eval_date, extract_value};
use super::function::{function_arg_exprs, function_name};
use super::limits;
use super::limits::join_within_limit;
use super::pattern::{CharSet, LikePattern, compile_regex, similar_to_regex};
use super::scalar::{ScalarFn, json_arrow, round_to_scale, scalar_function};
use super::user_function::Body;
use super::value::{JoinKey, Row, Value, numeric, value_join_key};
use super::value::{cast_decimal, eval_sql_value, float_to_i64};
use super::window::visit_own_expressions;
use regex::Regex;
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    BinaryOperator, CeilFloorKind, DataType, DateTimeField, ExactNumberInfo, Expr, Function,
    FunctionArg, FunctionArgExpr, FunctionArguments, InTarget, TrimWhereField, UnaryOperator,
    Value as SqlValue, visit_expressions,
};
use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};

/// An [`Expr`] bound to one schema; rows of another schema are compiled on the fly.
pub(super) struct CompiledExpr<'e> {
    columns: Columns,
    /// Another allocation of the same schema, held so that its address stays its own.
    same: OnceLock<Columns>,
    root: Node<'e>,
    ast: &'e Expr,
}

impl<'e> CompiledExpr<'e> {
    pub(super) fn new(ast: &'e Expr, columns: &Columns) -> Self {
        Self {
            columns: Arc::clone(columns),
            same: OnceLock::new(),
            root: compile(ast, columns),
            ast,
        }
    }

    /// [`eval`](Self::eval) without cloning a column or literal.
    pub(super) fn eval_ref<'a>(&'a self, row: &'a Row) -> Cow<'a, Value> {
        if self.fits(&row.columns) {
            self.root.eval_ref(row)
        } else {
            Cow::Owned(self.eval(row))
        }
    }

    pub(super) fn eval(&self, row: &Row) -> Value {
        if self.fits(&row.columns) {
            self.root.eval(row)
        } else {
            compile(self.ast, &row.columns).eval(row)
        }
    }

    fn fits(&self, columns: &Columns) -> bool {
        if Arc::ptr_eq(columns, &self.columns)
            || self.same.get().is_some_and(|s| Arc::ptr_eq(columns, s))
        {
            return true;
        }

        let equal = **columns == *self.columns;

        if equal {
            // Comparing the names again for every row costs more than the expression.
            let _ = self.same.set(Arc::clone(columns));
        }

        equal
    }

    pub(super) fn is_truthy(&self, row: &Row) -> bool {
        self.eval(row).is_truthy()
    }

    /// Whether it does enough per row for threads to pay off. A simple comparison
    /// or regex costs less than building the row, which threads do not speed up.
    pub(super) fn is_costly(&self) -> bool {
        const COSTLY: [&str; 10] = [
            "match",
            "score",
            "word_count",
            "levenshtein",
            "json_extract",
            "sha256",
            "md5",
            "cosine_similarity",
            "dot_product",
            "l2_distance",
        ];

        visit_expressions(self.ast, |e| match e {
            Expr::Like { .. } | Expr::ILike { .. } => ControlFlow::Break(()),
            Expr::Function(f)
                if COSTLY
                    .iter()
                    .any(|n| function_name(f).eq_ignore_ascii_case(n)) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        })
        .is_break()
    }

    /// Whether other threads may evaluate it: `bm25()` and `mq()` keep state on the
    /// thread of the statement, and a subquery needs the engine.
    pub(super) fn is_parallel_safe(&self) -> bool {
        let subquery = expr_has_subquery(self.ast);
        let stateful = visit_expressions(self.ast, |e| match e {
            Expr::Function(f)
                if ["bm25", "mq"]
                    .iter()
                    .any(|n| function_name(f).eq_ignore_ascii_case(n)) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        });

        !subquery && stateful.is_continue()
    }
}

/// Evaluates an expression that reads no columns.
pub(super) fn eval_const(expr: &Expr) -> Value {
    let columns: Columns = Vec::new().into();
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

#[derive(Default)]
struct InItems {
    buckets: FxHashMap<JoinKey, Vec<Value>>,
    has_null: bool,
}

impl InItems {
    fn insert(&mut self, item: Value) {
        if item.is_null() {
            self.has_null = true;
        } else if let Some(key) = value_join_key(&item) {
            let bucket = self.buckets.entry(key).or_default();

            if !bucket.contains(&item) {
                bucket.push(item);
            }
        }
    }

    fn contains(&self, val: &Value) -> bool {
        value_join_key(val)
            .and_then(|key| self.buckets.get(&key))
            .is_some_and(|bucket| bucket.iter().any(|item| item.sql_eq(val)))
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
    Arith(Arith, Box<Node<'e>>, Box<Node<'e>>),
    IsNull(Box<Node<'e>>, bool),
    InList(Box<Node<'e>>, Vec<Node<'e>>, bool),
    InSet(Box<Node<'e>>, InItems, bool),
    Between(Box<Node<'e>>, Box<Node<'e>>, Box<Node<'e>>, bool),
    /// The last operand is the `ESCAPE` clause, if there is one.
    Like(Box<Node<'e>>, Box<Node<'e>>, bool, Option<Box<Node<'e>>>),
    /// `LIKE` a constant pattern.
    LikeConst(Box<Node<'e>>, LikePattern, bool),
    RLike(Box<Node<'e>>, Box<Node<'e>>, bool),
    /// `RLIKE` or `~` with a constant pattern.
    RLikeConst(Box<Node<'e>>, Regex, bool),
    Similar(Box<Node<'e>>, Box<Node<'e>>, bool, Option<Box<Node<'e>>>),
    BitNot(Box<Node<'e>>),
    /// The text, what replaces part of it, from where and for how long.
    Overlay(
        Box<Node<'e>>,
        Box<Node<'e>>,
        Box<Node<'e>>,
        Option<Box<Node<'e>>>,
    ),
    Func(ScalarFn, FuncScope, Vec<Node<'e>>),
    UserFunc(Body, Vec<Node<'e>>),
    Shift(Box<Node<'e>>, IntervalSpan),
    Cast(Box<Node<'e>>, &'e DataType),
    Case(
        Option<Box<Node<'e>>>,
        Vec<(Node<'e>, Node<'e>)>,
        Option<Box<Node<'e>>>,
    ),
    IsTruth(Box<Node<'e>>, Option<bool>, bool),
    NullSafeEq(Box<Node<'e>>, Box<Node<'e>>, bool),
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

/// The operators whose integer result becomes a float if it does not fit.
#[derive(Clone, Copy)]
enum Arith {
    Add,
    Subtract,
    Multiply,
}

impl Arith {
    fn of(op: &BinaryOperator) -> Option<Self> {
        Some(match op {
            BinaryOperator::Plus => Self::Add,
            BinaryOperator::Minus => Self::Subtract,
            BinaryOperator::Multiply => Self::Multiply,
            _ => return None,
        })
    }

    fn apply(self, l: &Value, r: &Value) -> Value {
        if let (Value::Int(a), Value::Int(b)) = (l, r) {
            return self.integers(*a, *b);
        }

        match (numeric(l.clone()), numeric(r.clone())) {
            (Value::Int(a), Value::Int(b)) => self.integers(a, b),
            (l, r) => match (l.as_f64(), r.as_f64()) {
                (Some(a), Some(b)) => Value::Float(self.floats(a, b)),
                _ => Value::Null,
            },
        }
    }

    /// As in SQLite, a result too big for an integer becomes a float.
    fn integers(self, a: i64, b: i64) -> Value {
        let exact = match self {
            Self::Add => a.checked_add(b),
            Self::Subtract => a.checked_sub(b),
            Self::Multiply => a.checked_mul(b),
        };

        exact.map_or_else(|| Value::Float(self.floats(a as f64, b as f64)), Value::Int)
    }

    fn floats(self, a: f64, b: f64) -> f64 {
        match self {
            Self::Add => a + b,
            Self::Subtract => a - b,
            Self::Multiply => a * b,
        }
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

/// The places in `columns` that `expr` reads; all of them if it has a subquery,
/// which may read any.
pub(super) fn columns_read(expr: &Expr, columns: &[Column]) -> Vec<usize> {
    if expr_has_subquery(expr) {
        return (0..columns.len()).collect();
    }

    let mut found = Vec::new();
    let _ = visit_expressions(expr, |e| {
        found.extend(column_index(e, columns));
        ControlFlow::<()>::Continue(())
    });
    found.sort_unstable();
    found.dedup();
    found
}

/// The place in `columns` of the column that `expr` names, if it is one.
pub(super) fn column_index(expr: &Expr, columns: &[Column]) -> Option<usize> {
    ColumnRef::of(expr)?.find(columns)
}

/// What one of `~`, `!~`, `~*` and `!~*` means.
struct RegexOperator {
    ignore_case: bool,
    negated: bool,
}

impl RegexOperator {
    fn of(op: &BinaryOperator) -> Option<Self> {
        let (ignore_case, negated) = match op {
            BinaryOperator::PGRegexMatch => (false, false),
            BinaryOperator::PGRegexNotMatch => (false, true),
            BinaryOperator::PGRegexIMatch => (true, false),
            BinaryOperator::PGRegexNotIMatch => (true, true),
            _ => return None,
        };

        Some(Self {
            ignore_case,
            negated,
        })
    }
}

/// The regex of a constant `pattern`, if it is a valid one.
fn constant_regex(pattern: &Node, ignore_case: bool) -> Option<Regex> {
    let Node::Lit(pattern) = pattern else {
        return None;
    };
    let pattern = pattern.as_text()?;
    let flags = if ignore_case { "(?i)" } else { "" };

    compile_regex(&format!("{flags}{pattern}")).map(|regex| Regex::clone(&regex))
}

fn compile<'e>(expr: &'e Expr, columns: &[Column]) -> Node<'e> {
    let sub = |e: &'e Expr| Box::new(compile(e, columns));
    let col = |found: Option<usize>| found.map_or(Node::Lit(Value::Null), Node::Col);

    match expr {
        Expr::Value(v) => Node::Lit(eval_sql_value(&v.value)),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => col(column_index(expr, columns)),
        Expr::Nested(inner) => compile(inner, columns),
        Expr::BinaryOp { left, op, right } if interval_shift(left, op, right).is_some() => {
            match interval_shift(left, op, right) {
                Some((date, Some(span))) => Node::Shift(sub(date), span),
                _ => Node::Lit(Value::Null),
            }
        }
        Expr::BinaryOp { left, op, right } => compile_binary(left, op, right, columns),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Node::Not(sub(expr)),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match &**expr {
            // The smallest integer does not fit before its sign is applied.
            Expr::Value(v) if matches!(&v.value, SqlValue::Number(n, _) if n == "9223372036854775808") => {
                Node::Lit(Value::Int(i64::MIN))
            }
            _ => Node::Neg(sub(expr)),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => compile(expr, columns),
        Expr::UnaryOp {
            op: UnaryOperator::BitwiseNot,
            expr,
        } => Node::BitNot(sub(expr)),
        Expr::UnaryOp { .. } => Node::Lit(Value::Null),
        Expr::SimilarTo {
            expr,
            negated,
            pattern,
            escape_char: esc,
        } => Node::Similar(sub(expr), sub(pattern), *negated, esc.as_deref().map(sub)),
        Expr::Overlay {
            expr,
            overlay_what,
            overlay_from,
            overlay_for,
        } => Node::Overlay(
            sub(expr),
            sub(overlay_what),
            sub(overlay_from),
            overlay_for.as_deref().map(sub),
        ),
        Expr::IsTrue(e) => Node::IsTruth(sub(e), Some(true), false),
        Expr::IsNotTrue(e) => Node::IsTruth(sub(e), Some(true), true),
        Expr::IsFalse(e) => Node::IsTruth(sub(e), Some(false), false),
        Expr::IsNotFalse(e) => Node::IsTruth(sub(e), Some(false), true),
        Expr::IsUnknown(e) => Node::IsTruth(sub(e), None, false),
        Expr::IsNotUnknown(e) => Node::IsTruth(sub(e), None, true),
        Expr::IsDistinctFrom(a, b) => Node::NullSafeEq(sub(a), sub(b), true),
        Expr::IsNotDistinctFrom(a, b) => Node::NullSafeEq(sub(a), sub(b), false),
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
        } => compile_in(expr, list, *negated, columns),
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => Node::Between(sub(expr), sub(low), sub(high), *negated),
        // `LIKE` ignores case too.
        Expr::Like {
            expr,
            negated,
            pattern,
            escape_char: esc,
            ..
        }
        | Expr::ILike {
            expr,
            negated,
            pattern,
            escape_char: esc,
            ..
        } => compile_like(expr, pattern, esc.as_deref(), *negated, columns),
        Expr::RLike {
            expr,
            negated,
            pattern,
            ..
        } => {
            let pattern = sub(pattern);

            match constant_regex(&pattern, false) {
                Some(regex) => Node::RLikeConst(sub(expr), regex, *negated),
                None => Node::RLike(sub(expr), pattern, *negated),
            }
        }
        Expr::Function(f) => compile_call(f, columns),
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

fn compile_binary<'e>(
    left: &'e Expr,
    op: &'e BinaryOperator,
    right: &'e Expr,
    columns: &[Column],
) -> Node<'e> {
    let sub = |e: &'e Expr| Box::new(compile(e, columns));

    match op {
        BinaryOperator::And => Node::And(sub(left), sub(right)),
        BinaryOperator::Or => Node::Or(sub(left), sub(right)),
        _ => {
            if let Some(cmp) = Cmp::of(op) {
                return Node::Compare(cmp, sub(left), sub(right));
            }

            if let Some(arith) = Arith::of(op) {
                return Node::Arith(arith, sub(left), sub(right));
            }

            let right = sub(right);

            if let Some(regex_op) = RegexOperator::of(op)
                && let Some(regex) = constant_regex(&right, regex_op.ignore_case)
            {
                return Node::RLikeConst(sub(left), regex, regex_op.negated);
            }

            Node::Binary(op, sub(left), right)
        }
    }
}

fn compile_in<'e>(expr: &'e Expr, list: &'e [Expr], negated: bool, columns: &[Column]) -> Node<'e> {
    let expr = Box::new(compile(expr, columns));

    if list.len() >= MIN_SET_SIZE && list.iter().all(|e| matches!(e, Expr::Value(_))) {
        let mut items = InItems::default();

        for e in list {
            if let Expr::Value(v) = e {
                items.insert(eval_sql_value(&v.value));
            }
        }

        return Node::InSet(expr, items, negated);
    }

    let list = list.iter().map(|e| compile(e, columns)).collect();
    Node::InList(expr, list, negated)
}

fn compile_like<'e>(
    expr: &'e Expr,
    pattern: &'e Expr,
    escape: Option<&'e Expr>,
    negated: bool,
    columns: &[Column],
) -> Node<'e> {
    let sub = |e: &'e Expr| Box::new(compile(e, columns));
    let escape = escape.map(sub);
    let pattern = sub(pattern);
    let constant_escape = match escape.as_deref() {
        None => Some(None),
        Some(Node::Lit(v)) if !v.is_null() => Some(escape_char(v)),
        Some(_) => None,
    };
    let constant = match (&*pattern, constant_escape) {
        (Node::Lit(v), Some(escape)) => v.as_text().map(|p| LikePattern::new(&p, escape)),
        _ => None,
    };

    match constant {
        Some(constant) => Node::LikeConst(sub(expr), constant, negated),
        None => Node::Like(sub(expr), pattern, negated, escape),
    }
}

fn compile_call<'e>(f: &'e Function, columns: &[Column]) -> Node<'e> {
    let name = function_name(f).to_ascii_lowercase();

    if is_aggregate_name(&name) {
        return Node::Lit(Value::Int(1));
    }

    let args = || function_arg_exprs(f).map(|e| compile(e, columns)).collect();
    let Some(function) = scalar_function(&name) else {
        // Else only a view saved by an older version names an unknown one.
        let user = context::with(|c| c.functions.get(&name).map(|f| f.body.clone()));

        return user.map_or(Node::Lit(Value::Null), |body| Node::UserFunc(body, args()));
    };
    let scope = match name.as_str() {
        "match" | "score" | "highlight" | "snippet" => {
            first_arg_alias(f).map_or(FuncScope::None, FuncScope::Tokenizer)
        }
        "bm25" => first_arg_alias(f).map_or(FuncScope::None, FuncScope::Bm25),
        _ => FuncScope::None,
    };

    Node::Func(function, scope, args())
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
            Node::Arith(op, l, r) => op.apply(&l.eval_ref(row), &r.eval_ref(row)),
            Node::Binary(op, l, r) => binary_values(op, l.eval(row), r.eval(row)),
            Node::IsNull(e, negated) => Value::Bool(e.eval_ref(row).is_null() != *negated),
            Node::InList(e, list, negated) => {
                let val = e.eval_ref(row);
                in_values(&val, list.iter().map(|item| item.eval(row)), *negated)
            }
            Node::InSet(e, set, negated) => {
                let val = e.eval_ref(row);

                if set.contains(&val) {
                    Value::Bool(!*negated)
                } else if val.is_null() || set.has_null {
                    Value::Null
                } else {
                    Value::Bool(*negated)
                }
            }
            Node::Between(e, lo, hi, negated) => between_values(
                &e.eval_ref(row),
                &lo.eval_ref(row),
                &hi.eval_ref(row),
                *negated,
            ),
            Node::Like(e, p, negated, esc) => {
                let escape = match esc.as_ref().map(|e| e.eval(row)) {
                    Some(v) if v.is_null() => return Value::Null,
                    Some(v) => escape_char(&v),
                    None => None,
                };
                like_values(&e.eval_ref(row), &p.eval_ref(row), *negated, escape)
            }
            Node::LikeConst(e, pattern, negated) => {
                let value = e.eval_ref(row);

                match value.as_text() {
                    Some(s) => Value::Bool(pattern.matches(&s) != *negated),
                    None if value.is_null() => Value::Null,
                    None => Value::Bool(false),
                }
            }
            Node::RLikeConst(e, regex, negated) => {
                let value = e.eval_ref(row);

                match value.as_text() {
                    Some(s) => Value::Bool(regex.is_match(&s) != *negated),
                    None if value.is_null() => Value::Null,
                    None => Value::Bool(false),
                }
            }
            Node::RLike(e, p, negated) => rlike_values(&e.eval(row), &p.eval(row), *negated),
            Node::Similar(e, p, negated, esc) => {
                let escape = match esc.as_ref().map(|e| e.eval(row)) {
                    Some(v) if v.is_null() => return Value::Null,
                    Some(v) => escape_char(&v),
                    None => Some('\\'),
                };
                match (e.eval_ref(row).as_text(), p.eval_ref(row).as_text()) {
                    (Some(s), Some(p)) => match compile_regex(&similar_to_regex(&p, escape)) {
                        Some(re) => Value::Bool(re.is_match(&s) != *negated),
                        None => Value::Null,
                    },
                    _ => Value::Null,
                }
            }
            Node::BitNot(e) => match numeric(e.eval(row)) {
                Value::Int(n) => Value::Int(!n),
                _ => Value::Null,
            },
            Node::Overlay(e, what, from, take) => overlay_value(
                &e.eval_ref(row),
                &what.eval_ref(row),
                &from.eval_ref(row),
                take.as_ref().map(|t| t.eval(row)),
            ),
            Node::Func(function, scope, args) => {
                let call = |args: &[Value]| call_scoped(*function, scope, args);

                // Arrays spare the common arities an allocation per row.
                match args.as_slice() {
                    [a] => call(&[a.eval(row)]),
                    [a, b] => call(&[a.eval(row), b.eval(row)]),
                    [a, b, c] => call(&[a.eval(row), b.eval(row), c.eval(row)]),
                    _ => call(&args.iter().map(|a| a.eval(row)).collect::<Vec<_>>()),
                }
            }
            Node::UserFunc(body, args) => {
                let args: Vec<Value> = args.iter().map(|a| a.eval(row)).collect();
                body(&args)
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
        (Some(s), Some(p)) => Value::Bool(LikePattern::new(&p, escape).matches(&s) != negated),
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
    let chars = CharSet::new(chars);
    let is_trim_char = |c: char| chars.contains(c);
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
    // 1-based; a start before 1 consumes from the length.
    let start = from
        .map_or(1, |v| v.as_i64().unwrap_or(1))
        .saturating_sub(1);
    let end = take
        .and_then(|v| v.as_i64())
        .map_or(i64::MAX, |n| start.saturating_add(n.max(0)));
    let (start, end) = (start.max(0) as usize, end.max(0) as usize);
    let tail = &s[char_offset(&s, start)..];

    Value::str(&tail[..char_offset(tail, end.saturating_sub(start))])
}

/// The byte offset of the `n`th character, or the length of `s` if shorter.
fn char_offset(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map_or(s.len(), |(at, _)| at)
}

/// `s` with `take` characters from `from` (1-based) replaced by `what`; as many
/// as `what` has by default.
fn overlay_value(s: &Value, what: &Value, from: &Value, take: Option<Value>) -> Value {
    let (Some(text), Some(what), Some(from)) = (s.as_text(), what.as_text(), from.as_i64()) else {
        return Value::Null;
    };
    let take = match take {
        Some(take) => take.as_i64(),
        None => Some(what.chars().count() as i64),
    };
    let Some(take) = take else {
        return Value::Null;
    };
    let start = from.saturating_sub(1);
    let end = start.saturating_add(take.max(0));
    let offset = |n: i64| char_offset(&text, n.max(0) as usize);
    let parts = [&text[..offset(start)], &what, &text[offset(end)..]];

    join_within_limit(parts.map(str::to_string), "").map_or(Value::Null, Value::str)
}

/// `n` shifted left by `by` bits, or right if negative, as in SQLite.
fn shift_left(n: i64, by: i64) -> i64 {
    match by {
        0..=63 => n << by,
        64.. => 0,
        -63..=-1 => n >> -by,
        _ => n >> 63,
    }
}

fn position_value(needle: &Value, haystack: &Value) -> Value {
    match (needle.as_text(), haystack.as_text()) {
        (Some(needle), Some(haystack)) if !needle.is_empty() => Value::Int(
            haystack
                .find(&*needle)
                .map_or(0, |at| haystack[..at].chars().count() as i64 + 1),
        ),
        (Some(_), Some(_)) => Value::Int(0),
        _ => Value::Null,
    }
}

fn ceil_floor_value(v: &Value, field: &CeilFloorKind, is_ceil: bool) -> Value {
    let scale = match field {
        CeilFloorKind::Scale(v) => match &v.value {
            SqlValue::Number(s, _) => s.parse::<i32>().unwrap_or(0),
            _ => 0,
        },
        CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) => 0,
        // Date-truncation forms (`CEIL(x TO DAY)`) need calendar data we don't track.
        _ => return Value::Null,
    };
    round_to_scale(
        v,
        i64::from(scale),
        if is_ceil { f64::ceil } else { f64::floor },
    )
}

/// A non-short-circuiting binary operator applied to evaluated operands.
fn binary_values(op: &BinaryOperator, l: Value, r: Value) -> Value {
    match op {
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
                    .map_or(Value::Float(*a as f64 / *b as f64), Value::Int),
                _ => match (l.as_f64(), r.as_f64()) {
                    (Some(a), Some(b)) if b != 0.0 => Value::Float(a / b),
                    _ => Value::Null,
                },
            }
        }
        BinaryOperator::PGRegexMatch => rlike_values(&l, &r, false),
        BinaryOperator::PGRegexNotMatch => rlike_values(&l, &r, true),
        BinaryOperator::PGRegexIMatch | BinaryOperator::PGRegexNotIMatch => {
            let pattern = r
                .as_text()
                .map_or(Value::Null, |p| Value::str(format!("(?i){p}")));
            rlike_values(&l, &pattern, matches!(op, BinaryOperator::PGRegexNotIMatch))
        }
        BinaryOperator::BitwiseAnd
        | BinaryOperator::BitwiseOr
        | BinaryOperator::PGBitwiseShiftLeft
        | BinaryOperator::PGBitwiseShiftRight => match (numeric(l), numeric(r)) {
            (Value::Int(a), Value::Int(b)) => Value::Int(match op {
                BinaryOperator::BitwiseAnd => a & b,
                BinaryOperator::BitwiseOr => a | b,
                BinaryOperator::PGBitwiseShiftLeft => shift_left(a, b),
                _ => shift_left(a, b.saturating_neg()),
            }),
            _ => Value::Null,
        },
        BinaryOperator::Arrow | BinaryOperator::LongArrow => {
            json_arrow(&l, &r, matches!(op, BinaryOperator::LongArrow))
        }
        BinaryOperator::StringConcat if l.is_null() || r.is_null() => Value::Null,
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
        | DataType::TinyInt(_)
        | DataType::MediumInt(_)
        | DataType::Int2(_)
        | DataType::Int4(_)
        | DataType::Int8(_)
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Signed
        | DataType::SignedInteger => match int_cast_operand(v) {
            Value::Int(i) => Value::Int(i),
            Value::Float(f) => match float_to_i64(f) {
                Some(i) => Value::Int(i),
                None => Value::Null,
            },
            Value::Bool(b) => Value::Int(i64::from(b)),
            _ => Value::Null,
        },
        DataType::Float(_)
        | DataType::Float4
        | DataType::Float8
        | DataType::Float32
        | DataType::Float64
        | DataType::Real
        | DataType::Double(_)
        | DataType::DoublePrecision => match numeric(v) {
            Value::Int(i) => Value::Float(i as f64),
            f @ Value::Float(_) => f,
            _ => Value::Null,
        },
        DataType::Numeric(info) | DataType::Decimal(info) | DataType::Dec(info) => {
            let (precision, scale) = match info {
                ExactNumberInfo::None => {
                    return match numeric(v) {
                        n @ (Value::Int(_) | Value::Float(_)) => n,
                        _ => Value::Null,
                    };
                }
                ExactNumberInfo::Precision(precision) => (*precision, 0),
                ExactNumberInfo::PrecisionAndScale(precision, scale) => (*precision, *scale),
            };

            cast_decimal(&v, precision, scale)
        }
        DataType::Date => v.as_str().map_or(Value::Null, eval_date),
        DataType::Timestamp(precision, _) | DataType::Datetime(precision) => v
            .as_str()
            .map_or(Value::Null, |s| cast_datetime(s, *precision)),
        DataType::Text
        | DataType::String(_)
        | DataType::Varchar(_)
        | DataType::Char(_)
        | DataType::Character(_)
        | DataType::CharacterVarying(_)
        | DataType::Nvarchar(_)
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

/// `-v`; `-i64::MIN` has no integer form, so it becomes a float.
fn negate(v: Value) -> Value {
    match numeric(v) {
        Value::Int(n) => n
            .checked_neg()
            .map_or(Value::Float(-(n as f64)), Value::Int),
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
    let mut aliases = Vec::new();
    let _ = visit_own_expressions(expr, |e| {
        aliases.extend(ColumnRef::of(e).map(|c| c.qualifier.map(str::to_lowercase)));
        ControlFlow::Continue(())
    });
    let first = aliases.first()?.clone()?;
    aliases
        .iter()
        .all(|alias| alias.as_deref() == Some(first.as_str()))
        .then_some(first)
}

/// Calls `function` with the tokenizer or BM25 corpus of the table `scope` names.
fn call_scoped(function: ScalarFn, scope: &FuncScope, args: &[Value]) -> Value {
    match scope {
        FuncScope::None => function(args),
        FuncScope::Tokenizer(alias) => {
            let _scope = context::with(|c| c.table_tokenizers.get(alias).copied())
                .map(|kind| ContextScope::enter(|c| c.tokenizer = kind));
            function(args)
        }
        FuncScope::Bm25(alias) => {
            let _scope = context::with(|c| c.table_bm25.get(alias).cloned())
                .map(|corpus| ContextScope::enter(|c| c.bm25 = Some(corpus)));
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

/// The character a non-null `ESCAPE` value names; an empty string names none.
fn escape_char(escape: &Value) -> Option<char> {
    escape.as_str()?.chars().next()
}
