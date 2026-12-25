//! Static analysis of expressions (column validation, subquery detection).

use super::aggregate::excluded_columns;
use super::aggregate::projection_col_name;
use super::expand::is_expansion;
use super::parsed::ParsedStatement;
use super::value::Value;
use super::window::visit_own_expressions;
use crate::MqdbError;
use sqlparser::ast::{
    Distinct, Expr, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments,
    InTarget, ObjectNamePart, OrderByKind, Query, Select, SelectItem, SetExpr, TableFactor,
    Value as SqlValue, Visit, Visitor, visit_expressions,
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
        Expr::Like { expr, pattern, .. }
        | Expr::RLike { expr, pattern, .. }
        | Expr::SimilarTo { expr, pattern, .. } => {
            collect_column_names(expr, out);
            collect_column_names(pattern, out);
        }
        Expr::Overlay {
            expr,
            overlay_what,
            overlay_from,
            overlay_for,
        } => {
            let parts = [expr, overlay_what, overlay_from];

            for e in parts.into_iter().chain(overlay_for) {
                collect_column_names(e, out);
            }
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

            for order in &f.within_group {
                collect_column_names(&order.expr, out);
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
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {
                for name in excluded_columns(item) {
                    if !column_known(known, name) {
                        return Err(MqdbError::SqlExec(format!("unknown column: {name}")));
                    }
                }
            }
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
        Expr::ILike {
            expr,
            pattern,
            escape_char,
            ..
        } => [expr, pattern]
            .into_iter()
            .chain(escape_char)
            .map(|e| &**e)
            .collect(),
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
                escape_char: escape_char.as_ref().map(|e| b(e)).transpose()?,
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

/// The column names a `FROM` item provides, or `None` when unknown.
pub(super) type ColumnLookup<'l> = dyn Fn(&TableFactor) -> Option<Vec<String>> + 'l;

/// What one subquery binds itself.
struct Scope {
    aliases: Vec<String>,
    /// `None` when some `FROM` item's columns are unknown.
    columns: Option<Vec<String>>,
    ctes: Vec<String>,
    /// Addresses of the names that refer to the subquery's own output.
    output_refs: Vec<usize>,
    expansions: Vec<Preceding>,
}

/// What the argument of an `UNNEST` or `json_each` sees: the items before it.
struct Preceding {
    /// Address of the factor.
    factor: usize,
    aliases: Vec<String>,
    columns: Option<Vec<String>>,
}

/// The scopes of the subqueries around an expression.
pub(super) struct Scopes<'l> {
    lookup: &'l ColumnLookup<'l>,
    stack: Vec<Scope>,
}

impl<'l> Scopes<'l> {
    pub(super) fn new(lookup: &'l ColumnLookup<'l>) -> Self {
        Self {
            lookup,
            stack: Vec::new(),
        }
    }

    pub(super) fn enter(&mut self, query: &Query) {
        let ctes = query
            .with
            .iter()
            .flat_map(|w| &w.cte_tables)
            .map(|c| c.alias.name.value.to_lowercase())
            .collect();
        let mut scope = Scope {
            aliases: Vec::new(),
            columns: Some(Vec::new()),
            ctes,
            output_refs: output_refs(query),
            expansions: Vec::new(),
        };
        // Columns only resolve bare names, and looking them up may read a pipe.
        if !has_bare_name(query) {
            scope.columns = None;
        }
        self.collect(&query.body, &mut scope);
        self.stack.push(scope);
    }

    fn collect(&self, body: &SetExpr, scope: &mut Scope) {
        match body {
            SetExpr::Select(select) => {
                let mut aliases = Vec::new();
                let mut columns = Some(Vec::new());

                for twj in &select.from {
                    for factor in
                        std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation))
                    {
                        if is_expansion(factor) {
                            scope.expansions.push(Preceding {
                                factor: std::ptr::from_ref(factor).addr(),
                                aliases: aliases.clone(),
                                columns: columns.clone(),
                            });
                        }
                        aliases.extend(factor_alias(factor));
                        let found = (columns.is_some()
                            && scope.columns.is_some()
                            && !self.names_cte(factor, scope))
                        .then(|| (self.lookup)(factor))
                        .flatten();
                        extend_known(&mut columns, found);
                    }
                }

                scope.aliases.extend(aliases);
                extend_known(&mut scope.columns, columns);
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.collect(left, scope);
                self.collect(right, scope);
            }
            _ => {}
        }
    }

    /// Whether `factor` reads a CTE defined inside the subqueries themselves.
    fn names_cte(&self, factor: &TableFactor, scope: &Scope) -> bool {
        let TableFactor::Table { name, .. } = factor else {
            return false;
        };
        let name = name.0.last().map(ident_value).unwrap_or("").to_lowercase();

        self.stack
            .iter()
            .chain([scope])
            .any(|s| s.ctes.contains(&name))
    }

    pub(super) fn leave(&mut self) {
        self.stack.pop();
    }

    /// Call on entering and on leaving each table factor: inside the argument of
    /// an expansion, its own names and later ones are not visible.
    pub(super) fn toggle_factor(&mut self, factor: &TableFactor) {
        let address = std::ptr::from_ref(factor).addr();
        let Some(scope) = self.stack.last_mut() else {
            return;
        };

        if let Some(seen) = scope.expansions.iter_mut().find(|e| e.factor == address) {
            std::mem::swap(&mut scope.aliases, &mut seen.aliases);
            std::mem::swap(&mut scope.columns, &mut seen.columns);
        }
    }

    /// The qualifier of `expr` if it names a column that no enclosing subquery
    /// provides, or an empty one for such a bare name.
    pub(super) fn outer_ref(&self, expr: &Expr) -> Option<String> {
        if self.stack.is_empty() {
            return None;
        }
        match expr {
            Expr::Identifier(ident) => {
                let address = std::ptr::from_ref(expr).addr();
                let local = self.stack.iter().any(|s| {
                    s.output_refs.contains(&address)
                        || s.columns
                            .as_ref()
                            .is_none_or(|c| column_known(c, &ident.value))
                });
                (!local).then(String::new)
            }
            Expr::CompoundIdentifier(parts) => {
                let qualifier = parts[parts.len().saturating_sub(2)].value.to_lowercase();
                let inner = self.stack.iter().any(|s| s.aliases.contains(&qualifier));
                (!inner).then_some(qualifier)
            }
            _ => None,
        }
    }
}

/// Whether `query` uses a column name without a qualifier.
fn has_bare_name(query: &Query) -> bool {
    visit_expressions(query, |e| match e {
        Expr::Identifier(_) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// Adds `found` to `columns`; unknown columns make the whole list unknown.
fn extend_known(columns: &mut Option<Vec<String>>, found: Option<Vec<String>>) {
    match (columns, found) {
        (Some(columns), Some(found)) => columns.extend(found),
        (columns, _) => *columns = None,
    }
}

fn explicit_alias(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
        _ => None,
    }
}

/// The names `query`'s output columns can be referred to by, or `None` when they
/// are not known from the text: a wildcard.
pub(super) fn output_names(query: &Query) -> Option<Vec<String>> {
    fn leftmost(body: &SetExpr) -> Option<&Select> {
        match body {
            SetExpr::Select(select) => Some(select),
            SetExpr::SetOperation { left, .. } => leftmost(left),
            SetExpr::Query(query) => leftmost(&query.body),
            _ => None,
        }
    }

    let mut names = Vec::new();

    for (i, item) in leftmost(&query.body)?.projection.iter().enumerate() {
        match item {
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => return None,
            // Execution names it by its text.
            SelectItem::UnnamedExpr(e) if expr_has_subquery(e) => names.push(e.to_string()),
            item => names.push(projection_col_name(item, i)),
        }
    }

    Some(names)
}

/// Whether `name` is one of the SELECT `aliases`, which match only in full.
fn is_alias(aliases: &[String], name: &str) -> bool {
    aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
}

/// Adds the addresses of the names in `body`'s own clauses that are aliases of
/// its `SELECT`. Nested queries follow their own scopes.
fn alias_refs(body: &SetExpr, refs: &mut Vec<usize>) {
    match body {
        SetExpr::Select(select) => {
            let aliases: Vec<String> = select
                .projection
                .iter()
                .filter_map(explicit_alias)
                .collect();

            if let Some(Distinct::On(keys)) = &select.distinct {
                for key in keys {
                    if let Expr::Identifier(i) = key
                        && is_alias(&aliases, &i.value)
                    {
                        refs.push(std::ptr::from_ref(key).addr());
                    }
                }
            }

            if !select.from.is_empty() {
                let mut add = |e: &Expr| {
                    if let Expr::Identifier(i) = e
                        && is_alias(&aliases, &i.value)
                    {
                        refs.push(std::ptr::from_ref(e).addr());
                    }
                    ControlFlow::<()>::Continue(())
                };
                let _ = visit_own_expressions(&select.group_by, &mut add);
                let _ = visit_own_expressions(&select.having, &mut add);
            }

            // Windows are computed before aliases are substituted.
            let mut in_window = Vec::new();
            let _ = visit_own_expressions(&select.qualify, |e: &Expr| {
                let address = std::ptr::from_ref(e).addr();

                match e {
                    Expr::Function(f) if f.over.is_some() => {
                        let _ = visit_own_expressions(f, |inner: &Expr| {
                            in_window.push(std::ptr::from_ref(inner).addr());
                            ControlFlow::Continue(())
                        });
                    }
                    Expr::Identifier(i)
                        if !in_window.contains(&address) && is_alias(&aliases, &i.value) =>
                    {
                        refs.push(address);
                    }
                    _ => {}
                }
                ControlFlow::<()>::Continue(())
            });
        }
        SetExpr::SetOperation { left, right, .. } => {
            alias_refs(left, refs);
            alias_refs(right, refs);
        }
        _ => {}
    }
}

/// Addresses of the names in `query`'s own clauses that mean an output column: a
/// bare alias, or in an `ORDER BY` after a set operation any output name.
fn output_refs(query: &Query) -> Vec<usize> {
    let mut refs = Vec::new();
    alias_refs(&query.body, &mut refs);

    let Some(OrderByKind::Expressions(keys)) = query.order_by.as_ref().map(|o| &o.kind) else {
        return refs;
    };

    match query.body.as_ref() {
        SetExpr::Select(select) => {
            let aliases: Vec<String> = select
                .projection
                .iter()
                .filter_map(explicit_alias)
                .collect();

            for key in keys {
                let mut expr = &key.expr;
                while let Expr::Nested(inner) = expr {
                    expr = inner;
                }

                if let Expr::Identifier(i) = expr
                    && is_alias(&aliases, &i.value)
                {
                    refs.push(std::ptr::from_ref(expr).addr());
                }
            }
        }
        _ => {
            let names = output_names(query).unwrap_or_default();

            for key in keys {
                let _ = visit_expressions(&key.expr, |e: &Expr| {
                    if let Expr::Identifier(i) = e
                        && column_known(&names, &i.value)
                    {
                        refs.push(std::ptr::from_ref(e).addr());
                    }
                    ControlFlow::<()>::Continue(())
                });
            }
        }
    }

    refs
}

/// Whether a subquery in `expr` reads a column of the surrounding row, whose
/// `FROM` aliases are `outer`.
pub(super) fn has_correlated_subquery(
    expr: &Expr,
    outer: &[String],
    lookup: &ColumnLookup<'_>,
) -> bool {
    struct Correlated<'o> {
        outer: &'o [String],
        scopes: Scopes<'o>,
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

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            self.scopes.toggle_factor(factor);
            ControlFlow::Continue(())
        }

        fn post_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            self.scopes.toggle_factor(factor);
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
        scopes: Scopes::new(lookup),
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
        Expr::Like {
            expr,
            pattern,
            escape_char,
            ..
        } => {
            collect_subqueries(expr, out);
            collect_subqueries(pattern, out);
            escape_char.iter().for_each(|e| collect_subqueries(e, out));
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

/// The name `factor`'s columns can be qualified with.
fn factor_alias(factor: &TableFactor) -> Option<String> {
    match factor {
        TableFactor::Table { name, alias, .. } => Some(match alias {
            Some(a) => a.name.value.to_lowercase(),
            None => name.0.last().map(ident_value).unwrap_or("").to_lowercase(),
        }),
        TableFactor::Derived { alias: Some(a), .. }
        | TableFactor::UNNEST { alias: Some(a), .. } => Some(a.name.value.to_lowercase()),
        // The qualifier `Expansion` gives an unaliased one.
        TableFactor::UNNEST { alias: None, .. } => Some("unnest".to_string()),
        _ => None,
    }
}

/// Table names/aliases `select` binds itself, as opposed to outer references.
pub(super) fn select_own_aliases(select: &Select) -> Vec<String> {
    from_aliases(&select.from)
}

/// Table names/aliases that `from` binds.
pub(super) fn from_aliases(from: &[sqlparser::ast::TableWithJoins]) -> Vec<String> {
    from.iter()
        .flat_map(|twj| std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)))
        .filter_map(factor_alias)
        .collect()
}

/// Whether running `sql` needs block data loaded. `false` only for a query
/// that reads nothing but `documents`; unparsable SQL gives `true`.
pub fn statement_needs_blocks(sql: &str) -> bool {
    ParsedStatement::parse(sql).map_or(true, |p| p.needs_blocks())
}
