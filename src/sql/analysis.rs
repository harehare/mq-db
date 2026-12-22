//! Static analysis of expressions (column validation, subquery detection).

use super::parsed::ParsedStatement;
use super::value::Value;
use crate::MqdbError;
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments, InTarget,
    ObjectNamePart, Query, Select, SelectItem, SetExpr, TableFactor, Value as SqlValue, Visit,
    Visitor,
};
use std::ops::ControlFlow;

pub(super) fn ident_value(part: &ObjectNamePart) -> &str {
    match part {
        ObjectNamePart::Identifier(i) => &i.value,
        ObjectNamePart::Function(_) => "",
    }
}

pub(super) fn value_to_expr(v: &Value) -> Expr {
    match v {
        Value::Int(n) => Expr::Value(SqlValue::Number(n.to_string(), false).with_empty_span()),
        Value::Float(n) => Expr::Value(SqlValue::Number(format!("{n:e}"), false).with_empty_span()),
        Value::Bool(b) => Expr::Value(SqlValue::Boolean(*b).with_empty_span()),
        Value::Str(s) => Expr::Value(SqlValue::SingleQuotedString(s.to_string()).with_empty_span()),
        Value::Null => Expr::Value(SqlValue::Null.with_empty_span()),
    }
}

/// Whether `name` is in `columns`, matched like [`Row::get`].
fn column_known(columns: &[String], name: &str) -> bool {
    if columns.iter().any(|c| c.eq_ignore_ascii_case(name)) {
        return true;
    }

    let short = name.rsplit('.').next().unwrap_or(name);
    columns.iter().any(|c| {
        c.rsplit('.')
            .next()
            .unwrap_or(c)
            .eq_ignore_ascii_case(short)
    })
}

/// Collects column references. Unhandled variants are just not checked.
pub(super) fn collect_column_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Identifier(i) => out.push(i.value.clone()),
        Expr::CompoundIdentifier(parts) => out.push(
            parts
                .iter()
                .map(|i| i.value.as_str())
                .collect::<Vec<_>>()
                .join("."),
        ),
        Expr::BinaryOp { left, right, .. } => {
            collect_column_names(left, out);
            collect_column_names(right, out);
        }
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Nested(expr)
        | Expr::Cast { expr, .. }
        | Expr::Ceil { expr, .. }
        | Expr::Floor { expr, .. }
        | Expr::Extract { expr, .. } => collect_column_names(expr, out),
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } => {
            collect_column_names(expr, out);

            for e in list {
                collect_column_names(e, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_column_names(expr, out);
            collect_column_names(low, out);
            collect_column_names(high, out);
        }
        Expr::Like { expr, pattern, .. } | Expr::RLike { expr, pattern, .. } => {
            collect_column_names(expr, out);
            collect_column_names(pattern, out);
        }
        Expr::Position { expr, r#in } => {
            collect_column_names(expr, out);
            collect_column_names(r#in, out);
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(o) = operand {
                collect_column_names(o, out);
            }

            for w in conditions {
                collect_column_names(&w.condition, out);
                collect_column_names(&w.result, out);
            }

            if let Some(e) = else_result {
                collect_column_names(e, out);
            }
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters,
            ..
        } => {
            collect_column_names(expr, out);

            if let Some(w) = trim_what {
                collect_column_names(w, out);
            }

            if let Some(cs) = trim_characters {
                for c in cs {
                    collect_column_names(c, out);
                }
            }
        }
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            collect_column_names(expr, out);

            if let Some(f) = substring_from {
                collect_column_names(f, out);
            }

            if let Some(f) = substring_for {
                collect_column_names(f, out);
            }
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(al) = &f.args {
                for a in &al.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a {
                        collect_column_names(e, out);
                    }
                }
            }
            if let Some(filter) = &f.filter {
                collect_column_names(filter, out);
            }

            if let FunctionArguments::List(al) = &f.args {
                for clause in &al.clauses {
                    if let FunctionArgumentClause::OrderBy(exprs) = clause {
                        for order in exprs {
                            collect_column_names(&order.expr, out);
                        }
                    }
                }
            }
        }
        // Subqueries carry their own, independently-checked scope.
        _ => {}
    }
}

pub(super) fn validate_expr_columns(expr: &Expr, known: &[String]) -> Result<(), MqdbError> {
    let mut names = Vec::new();
    collect_column_names(expr, &mut names);

    for name in names {
        if !column_known(known, &name) {
            return Err(MqdbError::SqlExec(format!("unknown column: {name}")));
        }
    }

    Ok(())
}

pub(super) fn validate_projection_columns(
    projection: &[SelectItem],
    known: &[String],
) -> Result<(), MqdbError> {
    for item in projection {
        match item {
            SelectItem::UnnamedExpr(e)
            | SelectItem::ExprWithAlias { expr: e, .. }
            | SelectItem::ExprWithAliases { expr: e, .. } => validate_expr_columns(e, known)?,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {}
        }
    }

    Ok(())
}

/// Operands of the truth tests, `IS [NOT] DISTINCT FROM` and `ILIKE`.
pub(super) fn null_safe_operands(expr: &Expr) -> Option<Vec<&Expr>> {
    Some(match expr {
        Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e)
        | Expr::IsUnknown(e)
        | Expr::IsNotUnknown(e) => vec![e],
        Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => vec![a, b],
        Expr::ILike { expr, pattern, .. } => vec![expr, pattern],
        _ => return None,
    })
}

/// Rebuilds one of the forms of [`null_safe_operands`] with `f` applied to
/// each operand, or `None` for any other expression.
pub(super) fn map_null_safe_operands<E>(
    expr: &Expr,
    f: &mut dyn FnMut(&Expr) -> Result<Expr, E>,
) -> Option<Result<Expr, E>> {
    let mut b = |e: &Expr| f(e).map(Box::new);
    Some(match expr {
        Expr::IsTrue(e) => b(e).map(Expr::IsTrue),
        Expr::IsNotTrue(e) => b(e).map(Expr::IsNotTrue),
        Expr::IsFalse(e) => b(e).map(Expr::IsFalse),
        Expr::IsNotFalse(e) => b(e).map(Expr::IsNotFalse),
        Expr::IsUnknown(e) => b(e).map(Expr::IsUnknown),
        Expr::IsNotUnknown(e) => b(e).map(Expr::IsNotUnknown),
        Expr::IsDistinctFrom(l, r) => b(l).and_then(|l| Ok(Expr::IsDistinctFrom(l, b(r)?))),
        Expr::IsNotDistinctFrom(l, r) => b(l).and_then(|l| Ok(Expr::IsNotDistinctFrom(l, b(r)?))),
        Expr::ILike {
            negated,
            any,
            expr,
            pattern,
            escape_char,
        } => b(expr).and_then(|expr| {
            Ok(Expr::ILike {
                negated: *negated,
                any: *any,
                expr,
                pattern: b(pattern)?,
                escape_char: escape_char.clone(),
            })
        }),
        _ => return None,
    })
}

/// Whether a subquery appears anywhere in `expr`.
pub(super) fn expr_has_subquery(expr: &Expr) -> bool {
    struct FindQuery;

    impl Visitor for FindQuery {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }

    expr.visit(&mut FindQuery).is_break()
}

/// The `FROM` clauses of the subqueries around an expression.
#[derive(Default)]
pub(super) struct Scopes(Vec<(bool, Vec<String>)>);

impl Scopes {
    pub(super) fn enter(&mut self, query: &Query) {
        fn collect(body: &SetExpr, has_from: &mut bool, aliases: &mut Vec<String>) {
            match body {
                SetExpr::Select(select) => {
                    *has_from |= !select.from.is_empty();
                    aliases.extend(select_own_aliases(select));
                }
                SetExpr::SetOperation { left, right, .. } => {
                    collect(left, has_from, aliases);
                    collect(right, has_from, aliases);
                }
                _ => {}
            }
        }

        let (mut has_from, mut aliases) = (false, Vec::new());
        collect(&query.body, &mut has_from, &mut aliases);
        self.0.push((has_from, aliases));
    }

    pub(super) fn leave(&mut self) {
        self.0.pop();
    }

    /// The qualifier of `expr` if it names a column that no enclosing subquery
    /// provides, or an empty one for a bare name with no `FROM` around it.
    pub(super) fn outer_ref(&self, expr: &Expr) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let no_from = !self.0.iter().any(|(has_from, _)| *has_from);
        match expr {
            Expr::Identifier(_) if no_from => Some(String::new()),
            Expr::CompoundIdentifier(parts) => {
                let qualifier = parts[parts.len().saturating_sub(2)].value.to_lowercase();
                let inner = self.0.iter().any(|(_, a)| a.contains(&qualifier));
                (!inner).then_some(qualifier)
            }
            _ => None,
        }
    }
}

/// Whether a subquery in `expr` reads a column of the surrounding row, whose
/// `FROM` aliases are `outer`.
pub(super) fn has_correlated_subquery(expr: &Expr, outer: &[String]) -> bool {
    struct Correlated<'o> {
        outer: &'o [String],
        scopes: Scopes,
    }

    impl Visitor for Correlated<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            self.scopes.enter(query);
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.scopes.leave();
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match self.scopes.outer_ref(expr) {
                Some(q) if q.is_empty() || self.outer.contains(&q) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
    }

    expr.visit(&mut Correlated {
        outer,
        scopes: Scopes::default(),
    })
    .is_break()
}

/// Pushes every subquery in `expr` onto `out`.
pub(super) fn collect_subqueries<'e>(expr: &'e Expr, out: &mut Vec<&'e Query>) {
    if let Some(ops) = null_safe_operands(expr) {
        ops.into_iter().for_each(|e| collect_subqueries(e, out));
        return;
    }

    match expr {
        Expr::Subquery(q) => out.push(q),
        Expr::In {
            expr,
            target: InTarget::Subquery(subquery),
            ..
        } => {
            collect_subqueries(expr, out);
            out.push(subquery);
        }
        Expr::Exists { subquery, .. } => out.push(subquery),
        Expr::BinaryOp { left, right, .. } => {
            collect_subqueries(left, out);
            collect_subqueries(right, out);
        }
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Nested(expr)
        | Expr::Cast { expr, .. } => collect_subqueries(expr, out),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            operand.iter().for_each(|e| collect_subqueries(e, out));
            for w in conditions {
                collect_subqueries(&w.condition, out);
                collect_subqueries(&w.result, out);
            }
            else_result.iter().for_each(|e| collect_subqueries(e, out));
        }
        Expr::Like { expr, pattern, .. } => {
            collect_subqueries(expr, out);
            collect_subqueries(pattern, out);
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } => {
            collect_subqueries(expr, out);
            list.iter().for_each(|e| collect_subqueries(e, out));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_subqueries(expr, out);
            collect_subqueries(low, out);
            collect_subqueries(high, out);
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(al) = &f.args {
                for a in &al.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a {
                        collect_subqueries(e, out);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Table names/aliases `select` binds itself, as opposed to outer references.
pub(super) fn select_own_aliases(select: &Select) -> Vec<String> {
    fn factor_alias(factor: &TableFactor, out: &mut Vec<String>) {
        match factor {
            TableFactor::Table { name, alias, .. } => out.push(match alias {
                Some(a) => a.name.value.to_lowercase(),
                None => name.0.last().map(ident_value).unwrap_or("").to_lowercase(),
            }),
            TableFactor::Derived { alias: Some(a), .. }
            | TableFactor::UNNEST { alias: Some(a), .. } => {
                out.push(a.name.value.to_lowercase());
            }
            _ => {}
        }
    }
    let mut names = Vec::new();

    for twj in &select.from {
        factor_alias(&twj.relation, &mut names);

        for j in &twj.joins {
            factor_alias(&j.relation, &mut names);
        }
    }

    names
}

/// Whether running `sql` needs block data loaded. `false` only for a query
/// that reads nothing but `documents`; unparsable SQL gives `true`.
pub fn statement_needs_blocks(sql: &str) -> bool {
    ParsedStatement::parse(sql).map_or(true, |p| p.needs_blocks())
}
