//! `ON CONFLICT`, `INSERT OR IGNORE / REPLACE` and `RETURNING` for custom tables.

use super::aggregate::Projector;
use super::column::qualified_columns;
use super::compiled::CompiledExpr;
use super::dml::{TableChange, unique_failed};
use super::join::combined_columns;
use super::limits;
use super::output::QueryOutput;
use super::rows::{Cell, row_values, typed_cell};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::storage::catalog::ColumnType;
use crate::store::CustomTableState;
use sqlparser::ast::{
    ConflictTarget, Expr, Insert, OnConflictAction, OnInsert, SelectItem, SqliteOnConflict,
};
use std::sync::Arc;

/// What an `INSERT` does with a row that repeats a unique key.
pub(super) enum OnClash<'a> {
    Fail,
    /// Skips the row; `target` limits this to clashes on that unique group.
    Ignore {
        target: Option<usize>,
    },
    Replace,
    Update {
        target: usize,
        assignments: Vec<(usize, &'a Expr)>,
        selection: Option<&'a Expr>,
    },
}

impl<'a> OnClash<'a> {
    pub(super) fn of(
        ins: &'a Insert,
        table: &str,
        columns: &[String],
        unique: &[Vec<usize>],
    ) -> Result<Self, MqdbError> {
        if ins.replace_into || ins.or == Some(SqliteOnConflict::Replace) {
            return Ok(Self::Replace);
        }

        if ins.ignore || ins.or == Some(SqliteOnConflict::Ignore) {
            return Ok(Self::Ignore { target: None });
        }

        let Some(OnInsert::OnConflict(on)) = &ins.on else {
            return Ok(Self::Fail);
        };
        let column = |name: &str| {
            columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown column '{name}' in {table}")))
        };
        let target = match &on.conflict_target {
            None => None,
            Some(ConflictTarget::Columns {
                columns: names,
                predicate: None,
            }) => {
                let mut wanted = names
                    .iter()
                    .map(|n| column(&n.value))
                    .collect::<Result<Vec<_>, _>>()?;
                wanted.sort_unstable();
                let found = unique.iter().position(|group| {
                    let mut group = group.clone();
                    group.sort_unstable();
                    group == wanted
                });
                Some(found.ok_or_else(|| {
                    MqdbError::SqlExec(format!(
                        "ON CONFLICT names no UNIQUE or PRIMARY KEY of {table}"
                    ))
                })?)
            }
            Some(_) => {
                return Err(MqdbError::SqlExec(
                    "unsupported: ON CONFLICT with a constraint name or WHERE".into(),
                ));
            }
        };

        match &on.action {
            OnConflictAction::DoNothing => Ok(Self::Ignore { target }),
            OnConflictAction::DoUpdate(update) => {
                let target = target.ok_or_else(|| {
                    MqdbError::SqlExec("ON CONFLICT DO UPDATE needs the key columns".into())
                })?;
                let assignments =
                    super::dml::resolve_assignments(table, columns, &update.assignments)?
                        .iter()
                        .zip(&update.assignments)
                        .map(|((index, _), a)| (*index, &a.value))
                        .collect();

                Ok(Self::Update {
                    target,
                    assignments,
                    selection: update.selection.as_ref(),
                })
            }
        }
    }
}

/// The outcome of an `INSERT` with a conflict clause.
pub(super) struct Merged {
    pub(super) change: TableChange,
    /// The rows inserted or updated, in statement order.
    pub(super) written: Vec<Vec<Cell>>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fate {
    Same,
    Changed,
    Deleted,
}

/// The row, not deleted yet, that holds the key of `row` in `group`.
fn holder(
    change: &TableChange,
    unique: &[Vec<usize>],
    group: usize,
    row: &[Cell],
) -> Option<usize> {
    change
        .rows
        .holders(unique, group, row)
        .find(|&at| !change.is_deleted(at))
}

/// Fails if a row other than the one at `at` holds a key of `row`. A later row
/// could free that key and hide the clash from the final check.
fn check(
    table: &str,
    state: &CustomTableState,
    change: &TableChange,
    row: &[Cell],
    at: Option<usize>,
) -> Result<(), MqdbError> {
    for (g, group) in state.unique.iter().enumerate() {
        let clashes = change
            .rows
            .holders(&state.unique, g, row)
            .any(|h| Some(h) != at && !change.is_deleted(h));

        if clashes {
            return Err(unique_failed(table, &state.columns, group));
        }
    }

    Ok(())
}

/// Applies `clash` to each of `new_rows` in turn. The caller still checks the
/// constraints of the result.
pub(super) fn merge(
    table: &str,
    state: &CustomTableState,
    new_rows: Vec<Vec<Cell>>,
    clash: &OnClash,
) -> Result<Merged, MqdbError> {
    let CustomTableState {
        columns,
        types,
        unique,
        ..
    } = state;
    let mut change = TableChange::of(state);
    let mut written = Vec::new();

    let scope = combined_columns(
        &qualified_columns(table, columns),
        &qualified_columns("excluded", columns),
    );
    let update = match clash {
        OnClash::Update {
            assignments,
            selection,
            ..
        } => {
            for (_, e) in assignments {
                super::analysis::validate_expr_columns(*e, &scope)?;
            }

            if let Some(e) = selection {
                super::analysis::validate_expr_columns(*e, &scope)?;
            }

            Some((
                assignments
                    .iter()
                    .map(|(i, e)| (*i, CompiledExpr::new(e, &scope)))
                    .collect::<Vec<_>>(),
                selection.map(|e| CompiledExpr::new(e, &scope)),
            ))
        }
        _ => None,
    };

    for new in new_rows {
        limits::check()?;

        match clash {
            OnClash::Fail => {}
            OnClash::Ignore { target } => {
                let clashes = match target {
                    Some(group) => holder(&change, unique, *group, &new).is_some(),
                    None => (0..unique.len()).any(|g| holder(&change, unique, g, &new).is_some()),
                };

                if clashes {
                    continue;
                }
            }
            OnClash::Replace => {
                for group in 0..unique.len() {
                    if let Some(at) = holder(&change, unique, group, &new) {
                        change.delete(at);
                    }
                }
            }
            OnClash::Update { target, .. } => {
                if let Some(at) = holder(&change, unique, *target, &new)
                    && let Some((assignments, selection)) = &update
                {
                    let existing = Arc::clone(&change.rows[at]);
                    let row = Row {
                        columns: Arc::clone(&scope),
                        values: [&existing, &new]
                            .into_iter()
                            .flat_map(|cells: &Vec<Cell>| row_values(cells, types))
                            .collect(),
                    };

                    if selection.as_ref().is_some_and(|s| !s.is_truthy(&row)) {
                        continue;
                    }

                    let mut updated = Vec::clone(&existing);

                    for (index, expr) in assignments {
                        let ty = types.get(*index).copied().unwrap_or_default();
                        updated[*index] = typed_cell(&expr.eval(&row), ty);
                    }

                    check(table, state, &change, &updated, Some(at))?;
                    written.push(updated.clone());
                    change.set(at, updated);
                    continue;
                }
            }
        }

        check(table, state, &change, &new, None)?;
        written.push(new.clone());
        change.push(new);
    }

    Ok(Merged { change, written })
}

/// The `RETURNING` list evaluated over `rows` of `table`.
pub(super) fn returning(
    items: &[SelectItem],
    prefix: &str,
    columns: &[String],
    types: &[ColumnType],
    rows: &[Vec<Cell>],
) -> Result<QueryOutput, MqdbError> {
    let columns = qualified_columns(prefix, columns);
    super::analysis::validate_projection_columns(items, &columns)?;
    let projector = Projector::new(items, &columns);

    Ok(QueryOutput {
        columns: super::aggregate::projection_columns(items, &columns),
        rows: rows
            .iter()
            .map(|cells| {
                projector.project(&Row {
                    columns: Arc::clone(&columns),
                    values: row_values(cells, types),
                })
            })
            .collect(),
    })
}

/// The count an `INSERT` without `RETURNING` reports.
pub(super) fn affected(n: usize) -> QueryOutput {
    QueryOutput {
        columns: vec!["rows_affected".to_string()],
        rows: vec![vec![Value::Int(n as i64)]],
    }
}
