//! `ALTER TABLE ... ADD COLUMN`, `DROP COLUMN` and `RENAME COLUMN`.

use super::ddl::{declared_type, require_unqualified, typed_or_empty};
use super::defaults;
use super::dml::BUILT_IN;
use super::engine::SqlEngine;
use super::limits;
use super::output::{QueryOutput, ok_result};
use super::rows::{Cell, cell_is_missing};
use crate::MqdbError;
use crate::storage::rows::Rows;
use crate::store::CustomTableState;
use sqlparser::ast::{AlterTable, AlterTableOperation, ColumnDef, ColumnOption};

/// Adds the column to the definition of `state`, not to its rows.
fn define(state: &mut CustomTableState, column: &ColumnDef) -> Result<(), MqdbError> {
    let at = state.columns.len();
    let default = defaults::declared(column)?;

    state.types.resize(at, Default::default());
    state.types.push(declared_type(column));
    state.types = typed_or_empty(std::mem::take(&mut state.types));
    state.columns.push(column.name.value.clone());
    state.defaults.extend(default.map(|e| (at, e.to_string())));

    if column
        .options
        .iter()
        .any(|o| matches!(o.option, ColumnOption::NotNull))
    {
        state.not_null.push(at);
    }

    Ok(())
}

fn err(msg: String) -> MqdbError {
    MqdbError::SqlExec(msg)
}

fn position(state: &CustomTableState, name: &str) -> Option<usize> {
    state
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name))
}

/// Takes the column at `at` out of `state`, rows included.
fn remove_column(state: &mut CustomTableState, at: usize) -> Result<(), MqdbError> {
    let name = state.columns[at].clone();
    let used = state.unique.iter().any(|g| g.contains(&at))
        || state.indexes.iter().any(|i| i.columns.contains(&at));

    if used {
        return Err(err(format!(
            "column '{name}' is part of a key or an index, which would have to go first"
        )));
    }

    if state.columns.len() == 1 {
        return Err(err(format!("cannot drop '{name}', the only column")));
    }

    // Positions after the dropped column move up by one.
    let shift = |c: &mut usize| {
        if *c > at {
            *c -= 1;
        }
    };
    state.columns.remove(at);

    if at < state.types.len() {
        state.types.remove(at);
        state.types = typed_or_empty(std::mem::take(&mut state.types));
    }

    state.not_null.retain(|&c| c != at);
    state.not_null.iter_mut().for_each(shift);
    state.defaults.retain(|(c, _)| *c != at);
    state.defaults.iter_mut().for_each(|(c, _)| shift(c));
    state.unique.iter_mut().flatten().for_each(shift);
    state
        .indexes
        .iter_mut()
        .flat_map(|i| &mut i.columns)
        .for_each(shift);

    let mut rows = Rows::default();

    for row in state.rows.iter() {
        if limits::stop() {
            limits::check()?;
        }

        let mut cells = row.to_vec();

        if at < cells.len() {
            cells.remove(at);
        }

        rows.push(cells);
    }

    state.rows = rows;
    state.segments = Vec::new();
    Ok(())
}

impl SqlEngine<'_> {
    /// Drops or renames a column, unless a view would stop working.
    fn exec_change_column(
        &self,
        table: &str,
        operation: &AlterTableOperation,
        if_exists: bool,
    ) -> Result<QueryOutput, MqdbError> {
        let (_guard, mut next) = self.start_change()?;

        if if_exists && !next.tables.contains_key(table) {
            return Ok(ok_result());
        }

        let vectors: Vec<String> = next
            .vector_indexes
            .values()
            .filter(|v| v.table == table)
            .map(|v| v.column.to_ascii_lowercase())
            .collect();
        let state = next.table_mut(table)?;
        let unknown = |name: &str| err(format!("table '{table}' has no column '{name}'"));

        match operation {
            AlterTableOperation::DropColumn {
                column_names,
                if_exists,
                ..
            } => {
                // Vector indexes know rows by position, which a rewrite would keep,
                // but not all of them are loaded to carry over.
                if !vectors.is_empty() {
                    return Err(err(format!(
                        "drop the vector index on '{table}' before dropping a column"
                    )));
                }

                let width = state.columns.len();

                for name in column_names {
                    match position(state, &name.value) {
                        Some(at) => remove_column(state, at)?,
                        None if *if_exists => {}
                        None => return Err(unknown(&name.value)),
                    }
                }

                if state.columns.len() == width {
                    return Ok(ok_result());
                }
            }
            AlterTableOperation::RenameColumn {
                old_column_name,
                new_column_name,
            } => {
                let (old, new) = (&old_column_name.value, &new_column_name.value);
                let at = position(state, old).ok_or_else(|| unknown(old))?;

                if position(state, new).is_some_and(|other| other != at) {
                    return Err(err(format!("column '{new}' already exists in {table}")));
                }

                if vectors.contains(&old.to_ascii_lowercase()) {
                    return Err(err(format!(
                        "drop the vector index on '{old}' before renaming it"
                    )));
                }

                state.columns[at].clone_from(new);
            }
            other => return Err(err(format!("unsupported: {other}"))),
        }

        self.keep_working_views(&next)?;
        limits::commit_point()?;
        self.store_change(next)?;

        Ok(ok_result())
    }

    /// Earlier rows get the default of each new column.
    pub(super) fn exec_alter_table(&self, alter: &AlterTable) -> Result<QueryOutput, MqdbError> {
        let table = require_unqualified(&alter.name)?;

        if BUILT_IN.contains(&table.as_str()) {
            return Err(MqdbError::SqlExec(format!(
                "cannot alter built-in table '{table}'"
            )));
        }

        if let [
            operation @ (AlterTableOperation::DropColumn { .. }
            | AlterTableOperation::RenameColumn { .. }),
        ] = alter.operations.as_slice()
        {
            return self.exec_change_column(&table, operation, alter.if_exists);
        }

        let (_guard, mut next) = self.start_change()?;

        if alter.if_exists && !next.tables.contains_key(&table) {
            return Ok(ok_result());
        }

        let state = next.table_mut(&table)?;
        let width = state.columns.len();

        for operation in &alter.operations {
            let AlterTableOperation::AddColumn {
                if_not_exists,
                column_def,
                ..
            } = operation
            else {
                return Err(MqdbError::SqlExec(format!("unsupported: {operation}")));
            };
            let name = &column_def.name.value;

            if state.columns.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                if *if_not_exists {
                    continue;
                }

                return Err(MqdbError::SqlExec(format!(
                    "column '{name}' already exists in {table}"
                )));
            }

            define(state, column_def)?;
        }

        if state.columns.len() == width {
            return Ok(ok_result());
        }

        let added: Vec<Cell> = defaults::default_row(state)?.split_off(width);
        let missing = |at: &&usize| **at >= width && cell_is_missing(added.get(**at - width));

        if !state.rows.is_empty()
            && let Some(&at) = state.not_null.iter().find(missing)
        {
            return Err(MqdbError::SqlExec(format!(
                "NOT NULL column {table}.{} needs a DEFAULT, as the table has rows",
                state.columns[at]
            )));
        }

        let mut rows = Rows::default();

        for row in state.rows.iter() {
            if limits::stop() {
                limits::check()?;
            }

            let mut cells = Vec::with_capacity(width + added.len());
            cells.extend_from_slice(row);
            cells.extend_from_slice(&added);
            rows.push(cells);
        }

        // Rows keep their places, so vector indexes stay right.
        state.rows = rows;
        state.segments = Vec::new();
        let added = state.columns[width..].to_vec();
        self.keep_named_views(&mut next, &table, &added)?;
        limits::commit_point()?;
        self.store_change(next)?;

        Ok(ok_result())
    }
}
