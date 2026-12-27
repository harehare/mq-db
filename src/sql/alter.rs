//! `ALTER TABLE ... ADD COLUMN`.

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

impl SqlEngine<'_> {
    /// Earlier rows get the default of each new column.
    pub(super) fn exec_alter_table(&self, alter: &AlterTable) -> Result<QueryOutput, MqdbError> {
        let table = require_unqualified(&alter.name)?;

        if BUILT_IN.contains(&table.as_str()) {
            return Err(MqdbError::SqlExec(format!(
                "cannot alter built-in table '{table}'"
            )));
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
