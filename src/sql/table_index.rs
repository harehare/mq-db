//! `CREATE INDEX` on the columns of a custom table, to find rows by their values.

use super::ddl::require_unqualified;
use super::dml::{BUILT_IN, unique_failed};
use super::engine::SqlEngine;
use super::limits;
use super::output::{QueryOutput, ok_result};
use super::value::Value;
use crate::MqdbError;
use crate::storage::catalog::TableIndex;
use crate::store::{Catalog, CustomTableState};
use sqlparser::ast::{CreateIndex, Expr, IndexType, OrderByOptions};
use std::sync::Arc;

fn err(msg: impl Into<String>) -> MqdbError {
    MqdbError::SqlExec(msg.into())
}

/// Refuses what would otherwise be ignored.
fn check_supported(ci: &CreateIndex) -> Result<(), MqdbError> {
    if !matches!(ci.using, None | Some(IndexType::Hash)) {
        return Err(err(
            "an index is `CREATE INDEX ... ON table (column, ...)`, or `USING hnsw (column)` for vectors",
        ));
    }

    let has_options = ci.concurrently
        || ci.r#async
        || ci.nulls_distinct.is_some()
        || ci.predicate.is_some()
        || !(ci.include.is_empty()
            && ci.with.is_empty()
            && ci.index_options.is_empty()
            && ci.alter_options.is_empty());

    if has_options {
        return Err(err("CREATE INDEX takes only a table and its columns"));
    }

    Ok(())
}

/// Positions of the columns that `ci` names.
fn index_columns(
    ci: &CreateIndex,
    table: &str,
    state: &CustomTableState,
) -> Result<Vec<usize>, MqdbError> {
    let mut columns = Vec::with_capacity(ci.columns.len());

    for column in &ci.columns {
        let ordered = column.column.with_fill.is_some()
            || !matches!(
                column.column.options,
                OrderByOptions {
                    sort: None,
                    nulls_first: None
                }
            );
        let Expr::Identifier(name) = &column.column.expr else {
            return Err(err("an index column must be a plain column name"));
        };

        if ordered || column.operator_class.is_some() {
            return Err(err("an index has no order; give only column names"));
        }

        let at = state
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&name.value))
            .ok_or_else(|| err(format!("table '{table}' has no column '{}'", name.value)))?;

        if columns.contains(&at) {
            return Err(err(format!("column '{}' is given twice", name.value)));
        }

        columns.push(at);
    }

    if columns.is_empty() {
        return Err(err("an index needs a column"));
    }

    Ok(columns)
}

impl CustomTableState {
    /// The names of the columns at `positions`, for people.
    pub(super) fn column_names(&self, positions: &[usize]) -> String {
        let names: Vec<&str> = positions
            .iter()
            .map(|&c| self.columns[c].as_str())
            .collect();
        names.join(", ")
    }
}

impl Catalog {
    /// Whether an index of any kind is called `name`.
    pub(super) fn has_index(&self, name: &str) -> bool {
        self.vector_indexes.contains_key(name)
            || self
                .tables
                .values()
                .any(|t| t.indexes.iter().any(|i| i.name == name))
    }

    /// Whether there was one to drop.
    pub(super) fn drop_table_index(&mut self, name: &str) -> bool {
        for state in self.tables.values_mut() {
            if let Some(at) = state.indexes.iter().position(|i| i.name == name) {
                let state = Arc::make_mut(state);
                let index = state.indexes.remove(at);

                // The last such group: a constraint of the table comes first.
                if index.unique
                    && let Some(group) = state.unique.iter().rposition(|g| *g == index.columns)
                {
                    state.unique.remove(group);
                }

                state.rows.forget_indexes();
                return true;
            }
        }

        false
    }

    /// Name, table, columns, type and status of the indexes on table columns.
    pub(super) fn table_index_list(&self) -> impl Iterator<Item = [String; 5]> + '_ {
        self.tables.iter().flat_map(|(table, state)| {
            state.indexes.iter().map(move |index| {
                [
                    index.name.clone(),
                    table.clone(),
                    state.column_names(&index.columns),
                    if index.unique { "unique" } else { "hash" }.into(),
                    "ready".into(),
                ]
            })
        })
    }
}

impl SqlEngine<'_> {
    pub(super) fn exec_create_table_index(
        &self,
        ci: &CreateIndex,
    ) -> Result<QueryOutput, MqdbError> {
        check_supported(ci)?;
        let table = require_unqualified(&ci.table_name)?;

        if BUILT_IN.contains(&table.as_str()) {
            return Err(err(format!(
                "cannot index built-in table '{table}'; it has indexes of its own"
            )));
        }

        let (_guard, mut next) = self.start_change()?;
        let columns = index_columns(ci, &table, next.table(&table)?)?;
        let name = match &ci.name {
            Some(name) => require_unqualified(name)?,
            None => {
                let names = next.table(&table)?.column_names(&columns);
                format!("{table}_{}_idx", names.replace(", ", "_").to_lowercase())
            }
        };

        if next.has_index(&name) {
            if ci.if_not_exists {
                return Ok(QueryOutput {
                    columns: vec!["result".to_string()],
                    rows: vec![vec![Value::str("already exists")]],
                });
            }

            return Err(err(format!("index '{name}' already exists")));
        }

        let state = next.table_mut(&table)?;
        state.rows.forget_indexes();

        if ci.unique {
            state.unique.push(columns.clone());
            let group = state.unique.len() - 1;

            for (at, row) in state.rows.iter().enumerate() {
                if limits::stop() {
                    limits::check()?;
                }

                if state
                    .rows
                    .holders(&state.unique, group, row)
                    .any(|other| other != at)
                {
                    return Err(unique_failed(&table, &state.columns, &columns));
                }
            }
        }

        state.indexes.push(TableIndex {
            name,
            columns,
            unique: ci.unique,
        });
        limits::commit_point()?;
        self.store_change(next)?;

        Ok(ok_result())
    }
}
