//! `DEFAULT` values of custom table columns.

use super::compiled::eval_const;
use super::key_lookup::is_literal;
use super::rows::{Cell, typed_cell};
use crate::MqdbError;
use crate::store::CustomTableState;
use sqlparser::ast::{
    ColumnDef, ColumnOption, Expr, FunctionArguments, Query, SetExpr, Value as SqlValue,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

/// Functions a default may be, which give the time of the `INSERT`.
const CLOCK: [&str; 3] = ["CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME"];

fn is_clock(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) => is_clock(e),
        Expr::Function(f) => {
            matches!(f.args, FunctionArguments::None)
                && CLOCK.contains(&f.name.to_string().to_ascii_uppercase().as_str())
        }
        _ => false,
    }
}

/// The `DEFAULT` that `column` declares.
pub(super) fn declared(column: &ColumnDef) -> Result<Option<&Expr>, MqdbError> {
    let mut found = column.options.iter().filter_map(|o| match &o.option {
        ColumnOption::Default(expr) => Some(expr),
        _ => None,
    });
    let Some(expr) = found.next() else {
        return Ok(None);
    };
    let refuse = |why: &str| {
        Err(MqdbError::SqlExec(format!(
            "DEFAULT of column '{}' {why}",
            column.name.value
        )))
    };

    if found.next().is_some() {
        return refuse("is given twice");
    }

    let unbound = matches!(expr, Expr::Value(v) if matches!(v.value, SqlValue::Placeholder(_)));

    if unbound || !(is_literal(expr) || is_clock(expr)) {
        return refuse("must be a constant, CURRENT_TIMESTAMP, CURRENT_DATE or CURRENT_TIME");
    }

    Ok(Some(expr))
}

fn parse(sql: &str) -> Result<Expr, MqdbError> {
    Parser::new(&GenericDialect {})
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| MqdbError::SqlParse(e.to_string()))
}

/// The cell a new row of `state` has in each column it gives no value for.
pub(super) fn default_row(state: &CustomTableState) -> Result<Vec<Cell>, MqdbError> {
    let mut row = vec![None; state.columns.len()];

    for (column, sql) in &state.defaults {
        let ty = state.types.get(*column).copied().unwrap_or_default();
        row[*column] = typed_cell(&eval_const(&parse(sql)?), ty);
    }

    Ok(row)
}

fn is_default_keyword(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(i)
        if i.quote_style.is_none() && i.value.eq_ignore_ascii_case("DEFAULT"))
}

/// `source` with each `DEFAULT` in its `VALUES` replaced, or `None` if it has none
/// to replace. `column_at` gives the column that a place in the list is for.
pub(super) fn fill_values(
    source: &Query,
    state: &CustomTableState,
    column_at: impl Fn(usize) -> Option<usize>,
) -> Result<Option<Query>, MqdbError> {
    let SetExpr::Values(values) = source.body.as_ref() else {
        return Ok(None);
    };

    if state.defaults.is_empty()
        || !values
            .rows
            .iter()
            .flat_map(|r| r.iter())
            .any(is_default_keyword)
    {
        return Ok(None);
    }

    let mut filled = source.clone();

    if let SetExpr::Values(values) = filled.body.as_mut() {
        for row in &mut values.rows {
            for (at, expr) in row.iter_mut().enumerate() {
                if is_default_keyword(expr)
                    && let Some(column) = column_at(at)
                    && let Some((_, sql)) = state.defaults.iter().find(|(c, _)| *c == column)
                {
                    *expr = parse(sql)?;
                }
            }
        }
    }

    Ok(Some(filled))
}
