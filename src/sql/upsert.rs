//! `ON CONFLICT`, `INSERT OR IGNORE / REPLACE` and `RETURNING` for custom tables.

use super::aggregate::Projector;
use super::compiled::CompiledExpr;
use super::limits;
use super::output::QueryOutput;
use super::rows::{Cell, qualify_row, row_values, typed_cell};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::storage::catalog::ColumnType;
use sqlparser::ast::{
    ConflictTarget, Expr, Insert, OnConflictAction, OnInsert, SelectItem, SqliteOnConflict,
};
use std::collections::HashMap;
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

/// The table after an `INSERT` with a conflict clause.
pub(super) struct Merged {
    pub(super) rows: Vec<Vec<Cell>>,
    /// Whether each earlier row is unchanged, rewritten or gone.
    pub(super) fates: Vec<Fate>,
    /// The rows inserted or updated, in statement order.
    pub(super) written: Vec<Vec<Cell>>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fate {
    Same,
    Changed,
    Deleted,
}

fn key(row: &[Cell], group: &[usize]) -> Option<Vec<Cell>> {
    // NULLs are distinct from each other, so a key holding one never clashes.
    let key: Vec<Cell> = group.iter().map(|&i| row[i].clone()).collect();
    (!key.iter().any(Option::is_none)).then_some(key)
}

struct Keys<'a> {
    unique: &'a [Vec<usize>],
    maps: Vec<HashMap<Vec<Cell>, usize>>,
}

impl Keys<'_> {
    fn add(&mut self, row: &[Cell], at: usize) {
        for (group, map) in self.unique.iter().zip(&mut self.maps) {
            if let Some(k) = key(row, group) {
                map.insert(k, at);
            }
        }
    }

    fn remove(&mut self, row: &[Cell]) {
        for (group, map) in self.unique.iter().zip(&mut self.maps) {
            if let Some(k) = key(row, group) {
                map.remove(&k);
            }
        }
    }

    /// Fails if a row other than the one at `at` holds a key of `row`. A later
    /// row could free that key and hide the clash from the final check.
    fn check(
        &self,
        table: &str,
        columns: &[String],
        row: &[Cell],
        at: usize,
    ) -> Result<(), MqdbError> {
        for (g, group) in self.unique.iter().enumerate() {
            if self.holder(row, g).is_some_and(|h| h != at) {
                let cols: Vec<&str> = group.iter().map(|&i| columns[i].as_str()).collect();
                return Err(MqdbError::SqlExec(format!(
                    "UNIQUE constraint failed: {table}.{}",
                    cols.join(", ")
                )));
            }
        }
        Ok(())
    }

    fn holder(&self, row: &[Cell], group: usize) -> Option<usize> {
        key(row, &self.unique[group]).and_then(|k| self.maps[group].get(&k).copied())
    }
}

/// Applies `clash` to each of `new_rows` in turn. The caller still checks the
/// constraints of the result.
pub(super) fn merge(
    table: &str,
    columns: &[String],
    types: &[ColumnType],
    unique: &[Vec<usize>],
    old_rows: &[Vec<Cell>],
    new_rows: Vec<Vec<Cell>>,
    clash: &OnClash,
) -> Result<Merged, MqdbError> {
    let mut slots: Vec<Option<Vec<Cell>>> = old_rows.iter().cloned().map(Some).collect();
    let mut fates = vec![Fate::Same; old_rows.len()];
    let mut written = Vec::new();
    let mut keys = Keys {
        unique,
        maps: vec![HashMap::new(); unique.len()],
    };

    for (at, row) in old_rows.iter().enumerate() {
        keys.add(row, at);
    }

    let scope: Arc<[String]> = [table, "excluded"]
        .iter()
        .flat_map(|prefix| columns.iter().map(move |c| format!("{prefix}.{c}")))
        .collect();
    let update = match clash {
        OnClash::Update {
            assignments,
            selection,
            ..
        } => {
            for (_, e) in assignments {
                super::analysis::validate_expr_columns(e, &scope)?;
            }

            if let Some(e) = selection {
                super::analysis::validate_expr_columns(e, &scope)?;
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
                    Some(group) => keys.holder(&new, *group).is_some(),
                    None => (0..unique.len()).any(|g| keys.holder(&new, g).is_some()),
                };

                if clashes {
                    continue;
                }
            }
            OnClash::Replace => {
                for group in 0..unique.len() {
                    if let Some(at) = keys.holder(&new, group)
                        && let Some(old) = slots[at].take()
                    {
                        keys.remove(&old);

                        if let Some(fate) = fates.get_mut(at) {
                            *fate = Fate::Deleted;
                        }
                    }
                }
            }
            OnClash::Update { target, .. } => {
                if let Some(at) = keys.holder(&new, *target)
                    && let Some((assignments, selection)) = &update
                    && let Some(existing) = slots[at].clone()
                {
                    let row = Row {
                        columns: Arc::clone(&scope),
                        values: [&existing, &new]
                            .into_iter()
                            .flat_map(|cells| row_values(cells, types))
                            .collect(),
                    };

                    if selection.as_ref().is_some_and(|s| !s.is_truthy(&row)) {
                        continue;
                    }

                    let mut updated = existing.clone();

                    for (index, expr) in assignments {
                        let ty = types.get(*index).copied().unwrap_or_default();
                        updated[*index] = typed_cell(&expr.eval(&row), ty);
                    }

                    keys.check(table, columns, &updated, at)?;
                    keys.remove(&existing);
                    keys.add(&updated, at);

                    if updated != existing
                        && let Some(fate) = fates.get_mut(at)
                    {
                        *fate = Fate::Changed;
                    }

                    written.push(updated.clone());
                    slots[at] = Some(updated);
                    continue;
                }
            }
        }

        keys.check(table, columns, &new, slots.len())?;
        keys.add(&new, slots.len());
        written.push(new.clone());
        slots.push(Some(new));
    }

    Ok(Merged {
        rows: slots.into_iter().flatten().collect(),
        fates,
        written,
    })
}

/// The `RETURNING` list evaluated over `rows` of `table`.
pub(super) fn returning(
    items: &[SelectItem],
    prefix: &str,
    columns: &[String],
    types: &[ColumnType],
    rows: &[Vec<Cell>],
) -> Result<QueryOutput, MqdbError> {
    let names: Arc<[String]> = columns.into();
    let row = |cells: &[Cell]| {
        qualify_row(
            Row {
                columns: Arc::clone(&names),
                values: row_values(cells, types),
            },
            prefix,
        )
    };
    let shape = row(&vec![None; columns.len()]);
    let qualifiers = [prefix.to_lowercase()];
    super::analysis::validate_projection_columns(items, &shape.columns, &qualifiers)?;
    let projector = Projector::new(items, &shape.columns, &qualifiers);

    Ok(QueryOutput {
        columns: super::aggregate::projection_columns(items, &qualifiers, Some(&shape), &[]),
        rows: rows
            .iter()
            .map(|cells| projector.project(&row(cells)))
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
