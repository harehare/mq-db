//! `UNNEST`, `json_each` and `generate_series`: table factors whose rows come from each row on their left.

use super::analysis::expr_has_subquery;
use super::compiled::CompiledExpr;
use super::engine::SqlEngine;
use super::join::{combine_rows, combined_columns};
use super::limits;
use super::series::generate_series;
use super::table_function::TableFunction;
use super::value::{Row, Value};
use crate::MqdbError;
use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, TableAlias, TableFactor, TableWithJoins};
use std::sync::Arc;

enum Source {
    /// One row per array position; `ordinal` is the number of the first one, if shown.
    Unnest {
        ordinal: Option<i64>,
    },
    JsonEach,
    Series,
}

/// An argument, ready to read from each row on the left.
enum Argument<'f> {
    Compiled(CompiledExpr<'f>),
    /// Holds a subquery already run, as it reads nothing from the left.
    Constant(Value),
    /// Holds a subquery to run for each row.
    Correlated(&'f Expr),
}

struct Expansion<'f> {
    source: Source,
    columns: Arc<[String]>,
    exprs: Vec<&'f Expr>,
}

/// Whether `factor` is expanded by [`expand_lateral`].
pub(super) fn is_expansion(factor: &TableFactor) -> bool {
    match factor {
        TableFactor::UNNEST { .. } => true,
        TableFactor::Table {
            name,
            args: Some(_),
            ..
        } => name.0.len() == 1 && TableFunction::of(name).is_some_and(TableFunction::is_lateral),
        _ => false,
    }
}

/// The columns `factor` adds, known even when it produces no row.
pub(super) fn expansion_columns(factor: &TableFactor) -> Result<Arc<[String]>, MqdbError> {
    Ok(Expansion::of(factor)?.columns)
}

/// Joins each of `rows` with what `factor` produces from it. `outer` keeps a row
/// that produces nothing.
pub(super) fn expand_lateral(
    engine: &SqlEngine,
    from: &[TableWithJoins],
    rows: Vec<Row>,
    factor: &TableFactor,
    outer: bool,
    on: Option<&Expr>,
) -> Result<Vec<Row>, MqdbError> {
    let expansion = Expansion::of(factor)?;
    let Some(first) = rows.first() else {
        return Ok(rows);
    };
    let left_columns = Arc::clone(&first.columns);
    let arguments = expansion
        .exprs
        .iter()
        .map(|&e| {
            Ok(if !expr_has_subquery(e) {
                Argument::Compiled(CompiledExpr::new(e, &left_columns))
            } else if engine.is_correlated(e, from) {
                Argument::Correlated(e)
            } else {
                let resolved = engine.resolve_subqueries(e, None)?;
                Argument::Constant(CompiledExpr::new(&resolved, &left_columns).eval(first))
            })
        })
        .collect::<Result<Vec<_>, MqdbError>>()?;
    let predicate =
        on.map(|e| CompiledExpr::new(e, &combined_columns(&left_columns, &expansion.columns)));
    let mut out = Vec::new();

    for row in &rows {
        limits::check()?;
        let before = out.len();
        let inputs = arguments
            .iter()
            .map(|argument| {
                Ok(match argument {
                    Argument::Compiled(e) => e.eval(row),
                    Argument::Constant(value) => value.clone(),
                    Argument::Correlated(e) => {
                        let resolved = engine.resolve_subqueries(e, Some(row))?;
                        CompiledExpr::new(&resolved, &left_columns).eval(row)
                    }
                })
            })
            .collect::<Result<Vec<_>, MqdbError>>()?;

        for values in expansion.rows(&inputs)? {
            let right = Row {
                columns: Arc::clone(&expansion.columns),
                values,
            };
            let combined = combine_rows(row, &right);

            if predicate.as_ref().is_none_or(|p| p.is_truthy(&combined)) {
                out.push(combined);
                limits::check_rows(out.len())?;
            }
        }

        if outer && out.len() == before {
            let nulls = Row {
                columns: Arc::clone(&expansion.columns),
                values: vec![Value::Null; expansion.columns.len()],
            };
            out.push(combine_rows(row, &nulls));
        }
    }

    Ok(out)
}

/// The column names an `UNNEST` or table function in `FROM` provides.
pub(super) fn expanded_columns(factor: &TableFactor) -> Option<Vec<String>> {
    if !is_expansion(factor) {
        return None;
    }

    Expansion::of(factor).ok().map(|e| e.columns.to_vec())
}

impl<'f> Expansion<'f> {
    fn of(factor: &'f TableFactor) -> Result<Self, MqdbError> {
        match factor {
            TableFactor::UNNEST {
                alias,
                array_exprs,
                with_offset,
                with_ordinality,
                with_offset_alias,
            } => {
                let defaults = match array_exprs.len() {
                    1 => vec!["unnest".to_string()],
                    n => (1..=n).map(|i| format!("unnest{i}")).collect(),
                };
                let mut names = column_names(alias.as_ref(), defaults);
                let numbered = *with_ordinality || *with_offset;

                if numbered && names.len() == array_exprs.len() {
                    names.push(match with_offset_alias {
                        Some(a) => a.value.clone(),
                        None if *with_offset => "offset".to_string(),
                        None => "ordinality".to_string(),
                    });
                }

                Ok(Self {
                    source: Source::Unnest {
                        ordinal: numbered.then_some(i64::from(!*with_offset)),
                    },
                    columns: qualified(
                        "UNNEST",
                        alias.as_ref(),
                        "unnest",
                        names,
                        array_exprs.len() + usize::from(numbered),
                    )?,
                    exprs: array_exprs.iter().collect(),
                })
            }
            TableFactor::Table {
                name,
                alias,
                args: Some(args),
                ..
            } if TableFunction::of(name) == Some(TableFunction::GenerateSeries) => {
                let names = column_names(alias.as_ref(), vec!["value".to_string()]);
                let exprs = args.args.iter().map(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(e),
                    _ => Err(MqdbError::SqlExec(
                        "generate_series takes only positional arguments".into(),
                    )),
                });

                Ok(Self {
                    source: Source::Series,
                    columns: qualified(
                        "generate_series",
                        alias.as_ref(),
                        "generate_series",
                        names,
                        1,
                    )?,
                    exprs: exprs.collect::<Result<_, _>>()?,
                })
            }
            TableFactor::Table {
                alias,
                args: Some(args),
                ..
            } => {
                let [FunctionArg::Unnamed(FunctionArgExpr::Expr(json))] = args.args.as_slice()
                else {
                    return Err(MqdbError::SqlExec("usage: json_each(json)".into()));
                };
                let names = column_names(
                    alias.as_ref(),
                    ["key", "value", "type"].map(String::from).to_vec(),
                );

                Ok(Self {
                    source: Source::JsonEach,
                    columns: qualified("json_each", alias.as_ref(), "json_each", names, 3)?,
                    exprs: vec![json],
                })
            }
            _ => Err(MqdbError::SqlExec("unsupported FROM clause".into())),
        }
    }

    fn rows(&self, inputs: &[Value]) -> Result<Vec<Vec<Value>>, MqdbError> {
        match self.source {
            Source::Unnest { ordinal } => {
                let arrays = inputs
                    .iter()
                    .map(array_elements)
                    .collect::<Result<Vec<_>, _>>()?;
                let len = arrays.iter().map(Vec::len).max().unwrap_or(0);

                Ok((0..len)
                    .map(|i| {
                        let mut values: Vec<Value> = arrays
                            .iter()
                            .map(|a| a.get(i).cloned().unwrap_or(Value::Null))
                            .collect();
                        values.extend(ordinal.map(|first| Value::Int(first + i as i64)));
                        values
                    })
                    .collect())
            }
            Source::Series => Ok(generate_series(inputs)?
                .into_iter()
                .map(|value| vec![value])
                .collect()),
            Source::JsonEach => inputs.first().map_or(Ok(Vec::new()), members),
        }
    }
}

/// The names of a column alias list, else `defaults`.
fn column_names(alias: Option<&TableAlias>, defaults: Vec<String>) -> Vec<String> {
    match alias {
        Some(a) if !a.columns.is_empty() => {
            a.columns.iter().map(|c| c.name.value.clone()).collect()
        }
        _ => defaults,
    }
}

fn qualified(
    what: &str,
    alias: Option<&TableAlias>,
    default_prefix: &str,
    names: Vec<String>,
    expected: usize,
) -> Result<Arc<[String]>, MqdbError> {
    if names.len() != expected {
        return Err(MqdbError::SqlExec(format!(
            "{what} alias names {} columns but produces {expected}",
            names.len()
        )));
    }

    let prefix = alias.map_or(default_prefix, |a| a.name.value.as_str());
    Ok(names.iter().map(|n| format!("{prefix}.{n}")).collect())
}

/// `NULL` is empty; anything but JSON text is an error.
fn parse_container(what: &str, v: &Value) -> Result<Option<serde_json::Value>, MqdbError> {
    let text = match v {
        Value::Null => return Ok(None),
        Value::Str(s) => s,
        other => {
            return Err(MqdbError::SqlExec(format!(
                "{what}, got {}",
                other.display()
            )));
        }
    };
    serde_json::from_str(text)
        .map(Some)
        .map_err(|_| MqdbError::SqlExec(format!("{what}, got '{text}'")))
}

fn array_elements(v: &Value) -> Result<Vec<Value>, MqdbError> {
    const WHAT: &str = "UNNEST expects a JSON array";

    match parse_container(WHAT, v)? {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => Ok(items.into_iter().map(to_value).collect()),
        Some(_) => Err(MqdbError::SqlExec(format!("{WHAT}, got '{}'", v.display()))),
    }
}

/// The `key, value, type` rows of an object or array.
fn members(v: &Value) -> Result<Vec<Vec<Value>>, MqdbError> {
    const WHAT: &str = "json_each expects a JSON object or array";
    let row = |key: Value, item: serde_json::Value| {
        let kind = match item {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        };
        vec![key, to_value(item), Value::str(kind)]
    };

    match parse_container(WHAT, v)? {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => Ok(items
            .into_iter()
            .enumerate()
            .map(|(i, item)| row(Value::Int(i as i64), item))
            .collect()),
        Some(serde_json::Value::Object(map)) => Ok(map
            .into_iter()
            .map(|(key, item)| row(Value::str(key), item))
            .collect()),
        Some(_) => Err(MqdbError::SqlExec(format!("{WHAT}, got '{}'", v.display()))),
    }
}

/// Arrays and objects stay JSON text.
fn to_value(item: serde_json::Value) -> Value {
    match item {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(Value::Int)
            .unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN))),
        serde_json::Value::String(s) => Value::str(s),
        nested => Value::str(nested.to_string()),
    }
}
