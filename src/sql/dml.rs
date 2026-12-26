//! `UPDATE` and `DELETE` on custom tables.

use super::analysis::{ident_value, validate_expr_columns};
use super::column::qualified_columns;
use super::compiled::{CompiledExpr, eval_once};
use super::ddl::require_unqualified;
use super::engine::SqlEngine;
use super::limits;
use super::output::QueryOutput;
use super::rows::{Cell, cell_is_missing, row_values, typed_cell};
use super::upsert::{self, Fate};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::storage::RowSegment;
use crate::storage::catalog::ColumnType;
use crate::store::CustomTableState;
use sqlparser::ast::{
    Assignment, AssignmentTarget, Delete, Expr, FromTable, TableFactor, TableWithJoins, Update,
};
use std::sync::Arc;

const BUILT_IN: [&str; 3] = ["blocks", "documents", "links"];

/// Target table name and the column prefix (alias if any).
fn target(twj: &TableWithJoins) -> Result<(String, String), MqdbError> {
    if !twj.joins.is_empty() {
        return Err(MqdbError::SqlExec(
            "UPDATE/DELETE does not support JOIN".into(),
        ));
    }

    let TableFactor::Table { name, alias, .. } = &twj.relation else {
        return Err(MqdbError::SqlExec(
            "unsupported UPDATE/DELETE target".into(),
        ));
    };
    let table = require_unqualified(name)?;

    if BUILT_IN.contains(&table.as_str()) {
        return Err(MqdbError::SqlExec(format!(
            "cannot modify built-in table '{table}' with plain SQL; \
             UPDATE/DELETE on blocks needs write-back mode"
        )));
    }

    let prefix = alias
        .as_ref()
        .map_or_else(|| table.clone(), |a| a.name.value.clone());
    Ok((table, prefix))
}

impl SqlEngine<'_> {
    pub(super) fn exec_update(&self, update: &Update) -> Result<QueryOutput, MqdbError> {
        if update.from.is_some() || !update.order_by.is_empty() || update.limit.is_some() {
            return Err(MqdbError::SqlExec(
                "UPDATE supports only SET and WHERE".into(),
            ));
        }
        let (table, prefix) = target(&update.table)?;
        let (columns, types) = self.table_schema(&table)?;
        let assignments = resolve_assignments(&table, &columns, &update.assignments)?;
        let row_columns = qualified_columns(&prefix, &columns);

        for expr in assignments.iter().map(|(_, e)| e).chain(&update.selection) {
            validate_expr_columns(expr, &row_columns)?;
        }

        let assignments: Vec<(usize, CompiledExpr)> = assignments
            .iter()
            .map(|(idx, expr)| (*idx, CompiledExpr::new(expr, &row_columns)))
            .collect();
        if let Some(items) = &update.returning {
            upsert::returning(items, &prefix, &columns, &types, &[])?;
        }

        let hits =
            self.rewrite_rows(&table, &prefix, update.selection.as_ref(), |row, cells| {
                for (idx, expr) in &assignments {
                    let ty = types.get(*idx).copied().unwrap_or_default();
                    cells[*idx] = typed_cell(&expr.eval(row), ty);
                }

                true
            })?;
        match &update.returning {
            Some(items) => upsert::returning(items, &prefix, &columns, &types, &hits),
            None => Ok(count_result("updated", hits.len())),
        }
    }

    pub(super) fn exec_delete(&self, delete: &Delete) -> Result<QueryOutput, MqdbError> {
        if !delete.tables.is_empty()
            || delete.using.is_some()
            || !delete.order_by.is_empty()
            || delete.limit.is_some()
        {
            return Err(MqdbError::SqlExec(
                "DELETE supports only FROM and WHERE".into(),
            ));
        }
        let (FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables)) = &delete.from;
        let [twj] = tables.as_slice() else {
            return Err(MqdbError::SqlExec(
                "DELETE supports exactly one target table".into(),
            ));
        };
        let (table, prefix) = target(twj)?;
        let (columns, types) = self.table_schema(&table)?;

        if let Some(expr) = &delete.selection {
            validate_expr_columns(expr, &qualified_columns(&prefix, &columns))?;
        }

        if let Some(items) = &delete.returning {
            upsert::returning(items, &prefix, &columns, &types, &[])?;
        }

        let hits = self.rewrite_rows(&table, &prefix, delete.selection.as_ref(), |_, _| false)?;
        match &delete.returning {
            Some(items) => upsert::returning(items, &prefix, &columns, &types, &hits),
            None => Ok(count_result("deleted", hits.len())),
        }
    }

    fn table_schema(&self, table: &str) -> Result<(Vec<String>, Vec<ColumnType>), MqdbError> {
        self.store
            .custom_tables
            .read()
            .unwrap()
            .get(table)
            .map(|s| (s.columns.clone(), s.types.clone()))
            .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table}")))
    }

    /// Applies `edit` to matching rows (returns whether to keep) and persists.
    /// Predicates and values see the pre-statement table. Returns the matches,
    /// as updated, or as they were if deleted.
    fn rewrite_rows(
        &self,
        table: &str,
        prefix: &str,
        selection: Option<&Expr>,
        edit: impl Fn(&Row, &mut Vec<Cell>) -> bool,
    ) -> Result<Vec<Vec<Cell>>, MqdbError> {
        // Serialize mutate+flush+rollback against other catalog writers.
        let _catalog_guard = self.store.catalog_commit.lock().unwrap();

        let (columns, types, old_rows, old_segments) = {
            let guard = self.store.custom_tables.read().unwrap();
            let state = guard
                .get(table)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table}")))?;
            (
                state.columns.clone(),
                state.types.clone(),
                state.rows.clone(),
                state.segments.clone(),
            )
        };

        let mut hits = Vec::new();
        let mut new_rows = Vec::with_capacity(old_rows.len());
        let mut fates = vec![Fate::Same; old_rows.len()];

        let columns = qualified_columns(prefix, &columns);
        // Only a correlated subquery has to run again for each row.
        let (resolved, correlated) = match selection {
            Some(expr) if self.is_correlated_with(expr, prefix) => (None, Some(expr)),
            Some(expr) => (Some(self.resolve_subqueries(expr, None)?), None),
            None => (None, None),
        };
        let predicate = resolved.as_ref().map(|e| CompiledExpr::new(e, &columns));
        let _memo = self.memoize_subqueries(correlated);

        for (i, cells) in old_rows.iter().enumerate() {
            if limits::stop() {
                limits::check()?;
            }

            let row = Row {
                columns: Arc::clone(&columns),
                values: row_values(cells, &types),
            };
            let hit = match (&predicate, correlated) {
                (Some(predicate), _) => predicate.is_truthy(&row),
                (None, Some(expr)) => {
                    let resolved = self.resolve_subqueries(expr, Some(&row))?;
                    eval_once(&resolved, &row).is_truthy()
                }
                (None, None) => true,
            };
            if !hit {
                new_rows.push(cells.clone());
                continue;
            }

            let mut updated = cells.clone();

            if !edit(&row, &mut updated) {
                fates[i] = Fate::Deleted;
                hits.push(updated);
            } else {
                if updated != *cells {
                    fates[i] = Fate::Changed;
                }

                hits.push(updated.clone());
                new_rows.push(updated);
            }
        }

        limits::check()?;

        if hits.is_empty() {
            return Ok(hits);
        }

        let new_segments = surviving_segments(&old_segments, &fates);
        self.replace_rows(table, new_rows, new_segments)?;
        Ok(hits)
    }

    /// Swaps in `new_rows` and persists them; the caller holds `catalog_commit`.
    pub(super) fn replace_rows(
        &self,
        table: &str,
        new_rows: Vec<Vec<Cell>>,
        new_segments: Vec<RowSegment>,
    ) -> Result<(), MqdbError> {
        let (previous, indexes) = {
            let mut guard = self.store.custom_tables.write().unwrap();
            let state = guard
                .get_mut(table)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table}")))?;
            check_constraints(table, state, &new_rows)?;
            limits::commit_point()?;
            let previous = (
                std::mem::replace(&mut state.rows, new_rows),
                state.first_row_page,
                state.last_row_page,
                std::mem::replace(&mut state.segments, new_segments),
            );
            // Dropped under the write lock so a search never pairs a
            // surviving index with the changed rows.
            let indexes = self.store.take_vector_indexes_for_table(table);
            (previous, indexes)
        }; // write lock released before flush
        if let Err(err) = self
            .store
            .append_table_rows_to_storage(table, &[], self.session_id)
        {
            let mut guard = self.store.custom_tables.write().unwrap();

            if let Some(state) = guard.get_mut(table) {
                (
                    state.rows,
                    state.first_row_page,
                    state.last_row_page,
                    state.segments,
                ) = previous;
                self.store.restore_vector_indexes(indexes);
            }

            return Err(err);
        }
        self.store.note_catalog_mutation(self.session_id);
        Ok(())
    }
}

/// Segment layout after a statement: untouched segments stay clean. Empty
/// (rewrite all) if `old` doesn't match the previous rows.
pub(super) fn surviving_segments(old: &[RowSegment], fates: &[Fate]) -> Vec<RowSegment> {
    if old.iter().map(|s| s.len as usize).sum::<usize>() != fates.len() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(old.len());
    let mut pos = 0usize;

    for seg in old {
        let rows = &fates[pos..pos + seg.len as usize];
        pos += seg.len as usize;

        if rows.iter().all(|f| *f == Fate::Same) {
            out.push(*seg);
            continue;
        }

        let survivors = rows.iter().filter(|f| **f != Fate::Deleted).count();

        if survivors > 0 {
            out.push(RowSegment {
                first_page: None,
                len: survivors as u32,
            });
        }
    }

    out
}

pub(super) fn resolve_assignments(
    table: &str,
    columns: &[String],
    assignments: &[Assignment],
) -> Result<Vec<(usize, Expr)>, MqdbError> {
    assignments
        .iter()
        .map(|a| {
            let AssignmentTarget::ColumnName(name) = &a.target else {
                return Err(MqdbError::SqlExec(
                    "UPDATE does not support tuple assignment targets".into(),
                ));
            };
            let col = name.0.last().map(ident_value).unwrap_or("");
            let idx = columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(col))
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown column '{col}' in {table}")))?;
            Ok((idx, a.value.clone()))
        })
        .collect()
}

/// Mirrors the checks `INSERT` applies, over the whole resulting table.
pub(super) fn check_constraints(
    table: &str,
    state: &CustomTableState,
    rows: &[Vec<Cell>],
) -> Result<(), MqdbError> {
    for row in rows {
        if limits::stop() {
            limits::check()?;
        }

        for &idx in &state.not_null {
            if cell_is_missing(row.get(idx)) {
                return Err(MqdbError::SqlExec(format!(
                    "NOT NULL constraint failed: {}.{}",
                    table, state.columns[idx]
                )));
            }
        }
    }

    for group in &state.unique {
        let mut seen = std::collections::HashSet::new();

        for row in rows {
            if limits::stop() {
                limits::check()?;
            }

            let key: Vec<&Cell> = group.iter().map(|&i| &row[i]).collect();
            // NULLs are distinct from each other, so a key holding one never clashes.
            if key.iter().any(|c| c.is_none()) {
                continue;
            }

            if !seen.insert(key) {
                let cols: Vec<&str> = group.iter().map(|&i| state.columns[i].as_str()).collect();
                return Err(MqdbError::SqlExec(format!(
                    "UNIQUE constraint failed: {}.{}",
                    table,
                    cols.join(", ")
                )));
            }
        }
    }

    Ok(())
}

fn count_result(label: &str, n: usize) -> QueryOutput {
    QueryOutput {
        columns: vec![label.to_string()],
        rows: vec![vec![Value::Int(n as i64)]],
    }
}
