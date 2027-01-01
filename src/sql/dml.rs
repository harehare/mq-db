//! `UPDATE` and `DELETE` on custom tables.

use super::analysis::{from_aliases, ident_value, validate_expr_columns};
use super::column::{Columns, qualified_columns};
use super::compiled::{CompiledExpr, eval_once};
use super::ddl::require_unqualified;
use super::engine::SqlEngine;
use super::join::{EMPTY_SCHEMA, HashProbe, combined_columns};
use super::key_lookup::KeyLookup;
use super::limits;
use super::output::QueryOutput;
use super::plan::equi_join_keys;
use super::rows::{Cell, cell_is_missing, row_values, typed_cell};
use super::upsert::{self, Fate};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::indexes::IndexHint;
use crate::storage::RowSegment;
use crate::storage::rows::Rows;
use crate::store::{Catalog, CustomTableState};
use sqlparser::ast::{
    Assignment, AssignmentTarget, Delete, Expr, FromTable, TableFactor, TableWithJoins, Update,
    UpdateTableFromKind,
};
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::sync::Arc;

pub(super) const BUILT_IN: [&str; 3] = ["blocks", "documents", "links"];

/// The rows of `UPDATE ... FROM` or `DELETE ... USING`.
struct Source {
    rows: Vec<Row>,
    columns: Columns,
}

impl Source {
    /// The columns a condition on a pair of rows may name.
    fn beside(source: Option<&Self>, target: &Columns) -> Columns {
        source.map_or_else(
            || Arc::clone(target),
            |s| combined_columns(target, &s.columns),
        )
    }
}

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
        if !update.order_by.is_empty() || update.limit.is_some() {
            return Err(MqdbError::SqlExec(
                "UPDATE supports only SET, FROM and WHERE".into(),
            ));
        }
        let (table, prefix) = target(&update.table)?;
        let (_guard, next) = self.start_change()?;
        let state = Arc::clone(next.table(&table)?);
        let (columns, types) = (&state.columns, &state.types);
        let assignments = resolve_assignments(&table, columns, &update.assignments)?;
        let from = update.from.as_ref().map(|from| match from {
            UpdateTableFromKind::BeforeSet(t) | UpdateTableFromKind::AfterSet(t) => t.as_slice(),
        });
        let source = from.map(|f| self.source(f, &prefix)).transpose()?;
        let row_columns = Source::beside(source.as_ref(), &qualified_columns(&prefix, columns));

        for expr in assignments.iter().map(|(_, e)| e).chain(&update.selection) {
            validate_expr_columns(expr, &row_columns)?;
        }

        let assignments: Vec<(usize, CompiledExpr)> = assignments
            .iter()
            .map(|(idx, expr)| (*idx, CompiledExpr::new(expr, &row_columns)))
            .collect();
        if let Some(items) = &update.returning {
            upsert::returning(items, &prefix, columns, types, &[])?;
        }

        let hits = self.rewrite_rows(
            next,
            &table,
            &prefix,
            update.selection.as_ref(),
            source,
            |row, cells| {
                for (idx, expr) in &assignments {
                    let ty = types.get(*idx).copied().unwrap_or_default();
                    cells[*idx] = typed_cell(&expr.eval(row), ty);
                }

                true
            },
        )?;
        match &update.returning {
            Some(items) => upsert::returning(items, &prefix, columns, types, &hits),
            None => Ok(count_result("updated", hits.len())),
        }
    }

    pub(super) fn exec_delete(&self, delete: &Delete) -> Result<QueryOutput, MqdbError> {
        if !delete.tables.is_empty() || !delete.order_by.is_empty() || delete.limit.is_some() {
            return Err(MqdbError::SqlExec(
                "DELETE supports only FROM, USING and WHERE".into(),
            ));
        }
        let (FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables)) = &delete.from;
        let [twj] = tables.as_slice() else {
            return Err(MqdbError::SqlExec(
                "DELETE supports exactly one target table".into(),
            ));
        };
        let (table, prefix) = target(twj)?;
        let (_guard, next) = self.start_change()?;
        let state = Arc::clone(next.table(&table)?);
        let (columns, types) = (&state.columns, &state.types);

        let source = delete
            .using
            .as_ref()
            .map(|using| self.source(using, &prefix))
            .transpose()?;

        if let Some(expr) = &delete.selection {
            let row_columns = Source::beside(source.as_ref(), &qualified_columns(&prefix, columns));
            validate_expr_columns(expr, &row_columns)?;
        }

        if let Some(items) = &delete.returning {
            upsert::returning(items, &prefix, columns, types, &[])?;
        }

        let selection = delete.selection.as_ref();
        let hits = self.rewrite_rows(next, &table, &prefix, selection, source, |_, _| false)?;
        match &delete.returning {
            Some(items) => upsert::returning(items, &prefix, columns, types, &hits),
            None => Ok(count_result("deleted", hits.len())),
        }
    }

    /// Reads the other tables of a statement that changes the table read as `target`.
    fn source(&self, from: &[TableWithJoins], target: &str) -> Result<Source, MqdbError> {
        if from_aliases(from).contains(&target.to_lowercase()) {
            return Err(MqdbError::SqlExec(format!(
                "'{target}' names both the target and a source; give the source an alias"
            )));
        }

        EMPTY_SCHEMA.with(|s| s.borrow_mut().take());
        let rows = self.materialise_from_with_hint(from, &IndexHint::FullScan, None, None)?;
        limits::check()?;
        let columns = match rows.first() {
            Some(row) => Arc::clone(&row.columns),
            None => EMPTY_SCHEMA
                .with(|s| s.borrow_mut().take())
                .unwrap_or_else(|| Vec::new().into()),
        };

        Ok(Source { rows, columns })
    }

    /// Applies `edit` to matching rows (returns whether to keep) and stores `next`,
    /// which must come from the caller's [`start_change`](Self::start_change).
    /// Predicates and values see the pre-statement table. With a `source`, a row
    /// matches once, with the first source row that satisfies `selection`, and
    /// `edit` sees both. Returns the matches, as updated, or as they were if deleted.
    fn rewrite_rows(
        &self,
        next: Catalog,
        table: &str,
        prefix: &str,
        selection: Option<&Expr>,
        source: Option<Source>,
        edit: impl Fn(&Row, &mut Vec<Cell>) -> bool,
    ) -> Result<Vec<Vec<Cell>>, MqdbError> {
        let state = Arc::clone(next.table(table)?);
        let types = &state.types;
        let old_rows = &state.rows;

        let mut hits = Vec::new();
        let mut change = TableChange::of(&state);

        let columns = qualified_columns(prefix, &state.columns);
        // Only a correlated subquery has to run again for each row.
        let (resolved, correlated) = match selection {
            Some(expr) if self.is_correlated_with(expr, prefix) => {
                if source.is_some() {
                    return Err(MqdbError::SqlExec(
                        "unsupported: a correlated subquery with FROM or USING".into(),
                    ));
                }

                (None, Some(expr))
            }
            Some(expr) => (Some(self.resolve_subqueries(expr, None)?), None),
            None => (None, None),
        };
        let always = Expr::value(sqlparser::ast::Value::Boolean(true));
        let mut probe = source.map(|source| {
            let on = resolved.as_ref().unwrap_or(&always);
            let keys = equi_join_keys(on, &columns, &source.columns);
            HashProbe::new(&columns, source.rows, &source.columns, &keys, on, false)
        });
        // The probe tests the condition itself.
        let predicate = resolved
            .as_ref()
            .filter(|_| probe.is_none())
            .map(|e| CompiledExpr::new(e, &columns));
        let _memo = self.memoize_subqueries(correlated);
        // Key lookup reads the condition as one on the target alone.
        let filter = resolved.as_ref().or(correlated).filter(|_| probe.is_none());
        let found = KeyLookup::plan(&state, &columns, filter).map(|l| l.positions(&state));
        let positions: Box<dyn Iterator<Item = usize>> = match found {
            Some(found) => Box::new(found.into_iter()),
            None => Box::new(0..old_rows.len()),
        };

        for i in positions {
            if limits::stop() {
                limits::check()?;
            }

            let cells = &old_rows[i];
            let row = Row {
                columns: Arc::clone(&columns),
                values: row_values(cells, types),
            };
            let matched = match &mut probe {
                Some(probe) => {
                    let mut first = None;
                    let _ = probe.probe(&row, &mut |pair| {
                        first = Some(pair.clone());
                        ControlFlow::Break(())
                    });
                    first
                }
                None => {
                    let hit = match (&predicate, correlated) {
                        (Some(predicate), _) => predicate.is_truthy(&row),
                        (None, Some(expr)) => {
                            let resolved = self.resolve_subqueries(expr, Some(&row))?;
                            eval_once(&resolved, &row).is_truthy()
                        }
                        (None, None) => true,
                    };
                    hit.then_some(row)
                }
            };
            let Some(row) = matched else {
                continue;
            };

            let mut updated = Vec::clone(cells);

            if edit(&row, &mut updated) {
                let built = updated
                    .iter()
                    .flatten()
                    .filter(|s| Arc::strong_count(s) == 1);
                limits::hold(built.map(|s| s.len()).sum());
                change.set(i, updated.clone());
            } else {
                change.delete(i);
            }

            hits.push(updated);
        }

        limits::check()?;
        self.apply(next, table, change)?;
        Ok(hits)
    }

    /// Stores `next` with `change` made to `table`, if it changes anything.
    pub(super) fn apply(
        &self,
        mut next: Catalog,
        table: &str,
        change: TableChange,
    ) -> Result<(), MqdbError> {
        if change.is_empty() {
            return Ok(());
        }

        let state = next.table_mut(table)?;
        let old_len = state.rows.len();
        let done = change.finish();
        check_rows(table, state, &done.rows, &done.touched)?;
        limits::commit_point()?;
        state.segments = surviving_segments(&state.segments, &done.fates);
        state.rows = done.rows;

        match done.changed_columns {
            Some(columns) => {
                next.drop_vector_indexes_on(table, &columns);
                self.store.extend_vector_indexes(&mut next, table, old_len);
            }
            None => next.drop_vector_indexes_of(table),
        }

        self.store_change(next)
    }
}

/// Changes to the rows of a table, kept apart from the version it starts from.
/// Rows keep their positions until [`finish`](Self::finish).
pub(super) struct TableChange {
    pub(super) rows: Rows,
    /// What became of each earlier row.
    fates: Vec<Fate>,
    /// Changed and new rows.
    touched: BTreeSet<usize>,
    deleted: BTreeSet<usize>,
    changed_columns: BTreeSet<usize>,
}

struct FinishedChange {
    rows: Rows,
    fates: Vec<Fate>,
    /// Final positions of the changed and new rows.
    touched: Vec<usize>,
    /// Columns that changed in an earlier row; `None` if rows have moved.
    changed_columns: Option<Vec<usize>>,
}

impl TableChange {
    pub(super) fn of(state: &CustomTableState) -> Self {
        Self {
            rows: state.rows.clone(),
            fates: vec![Fate::Same; state.rows.len()],
            touched: BTreeSet::new(),
            deleted: BTreeSet::new(),
            changed_columns: BTreeSet::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.touched.is_empty() && self.deleted.is_empty()
    }

    pub(super) fn push(&mut self, row: Vec<Cell>) {
        self.touched.insert(self.rows.len());
        self.rows.push(row);
    }

    pub(super) fn set(&mut self, at: usize, row: Vec<Cell>) {
        let old = &self.rows[at];

        if **old == row {
            return;
        }

        if let Some(fate) = self.fates.get_mut(at) {
            let differs = |&c: &usize| old[c] != row[c];
            self.changed_columns.extend((0..row.len()).filter(differs));
            *fate = Fate::Changed;
        }

        self.touched.insert(at);
        self.rows.set(at, row);
    }

    pub(super) fn delete(&mut self, at: usize) {
        self.touched.remove(&at);
        self.deleted.insert(at);

        if let Some(fate) = self.fates.get_mut(at) {
            *fate = Fate::Deleted;
        }
    }

    pub(super) fn is_deleted(&self, at: usize) -> bool {
        self.deleted.contains(&at)
    }

    fn finish(mut self) -> FinishedChange {
        let deleted: Vec<usize> = self.deleted.into_iter().collect();
        self.rows.remove(&deleted);

        FinishedChange {
            rows: self.rows,
            fates: self.fates,
            touched: self
                .touched
                .into_iter()
                .map(|at| at - deleted.partition_point(|d| *d < at))
                .collect(),
            changed_columns: deleted
                .is_empty()
                .then(|| self.changed_columns.into_iter().collect()),
        }
    }
}

/// Segment layout after a statement: untouched segments stay clean. `old` may
/// stop short of the rows, those a transaction appended; empty (rewrite all) if
/// it runs past them.
fn surviving_segments(old: &[RowSegment], fates: &[Fate]) -> Vec<RowSegment> {
    if old.iter().map(|s| s.len as usize).sum::<usize>() > fates.len() {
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

/// Mirrors the checks `INSERT` applies, over the rows at `touched`. The others
/// were valid before, so a clash always involves one of these.
fn check_rows(
    table: &str,
    state: &CustomTableState,
    rows: &Rows,
    touched: &[usize],
) -> Result<(), MqdbError> {
    for &at in touched {
        if limits::stop() {
            limits::check()?;
        }

        for &idx in &state.not_null {
            if cell_is_missing(rows[at].get(idx)) {
                return Err(MqdbError::Constraint(format!(
                    "NOT NULL constraint failed: {}.{}",
                    table, state.columns[idx]
                )));
            }
        }
    }

    for group in 0..state.unique.len() {
        for &at in touched {
            if limits::stop() {
                limits::check()?;
            }

            if rows
                .holders(&state.unique, group, &rows[at])
                .any(|holder| holder != at)
            {
                return Err(unique_failed(table, &state.columns, &state.unique[group]));
            }
        }
    }

    Ok(())
}

pub(super) fn unique_failed(table: &str, columns: &[String], group: &[usize]) -> MqdbError {
    let names: Vec<&str> = group.iter().map(|&i| columns[i].as_str()).collect();
    MqdbError::Constraint(format!(
        "UNIQUE constraint failed: {table}.{}",
        names.join(", ")
    ))
}

fn count_result(label: &str, n: usize) -> QueryOutput {
    QueryOutput {
        columns: vec![label.to_string()],
        rows: vec![vec![Value::Int(n as i64)]],
    }
}
