//! DDL, custom-table `INSERT` and metadata statements.

use super::analysis::ident_value;
use super::column::qualified_columns;
use super::dml::{check_constraints, surviving_segments};
use super::engine::SqlEngine;
use super::limits;
use super::output::ok_result;
use super::output::{QueryOutput, text_cells};
use super::rows::{Cell, cell_is_missing, typed_cell};
use super::upsert::{self, Fate, Merged, OnClash};
use super::value::Value;
use super::wildcard::Wildcard;
use crate::MqdbError;
use crate::storage::RowSegment;
use crate::storage::catalog::ColumnType;
use crate::store::CustomTableState;
use sqlparser::ast::{
    ColumnDef, ColumnOption, CreateTable, CreateView, Expr, IndexColumn, Insert, ObjectName, Query,
    SelectItem, SetExpr, SqliteOnConflict, TableConstraint, TableFactor, TableObject,
};

/// Table name for DDL/DML targets, which must be unqualified; writes
/// through an ATTACHed database's `<alias>.<table>` are not supported.
pub(super) fn require_unqualified(name: &ObjectName) -> Result<String, MqdbError> {
    if name.0.len() > 1 {
        return Err(MqdbError::SqlExec(format!(
            "'{}': writes to an attached database are not supported — only SELECT/JOIN may use <alias>.<table>",
            name.0.iter().map(ident_value).collect::<Vec<_>>().join(".")
        )));
    }

    Ok(name.0.last().map(ident_value).unwrap_or("").to_lowercase())
}

fn resolve_index_columns(table_columns: &[String], idx_cols: &[IndexColumn]) -> Vec<usize> {
    idx_cols
        .iter()
        .filter_map(|ic| match &ic.column.expr {
            Expr::Identifier(id) => table_columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(&id.value)),
            _ => None,
        })
        .collect()
}

fn table_constraints(
    table_columns: &[String],
    column_defs: &[ColumnDef],
    constraints: &[TableConstraint],
) -> (Vec<usize>, Vec<Vec<usize>>) {
    let mut not_null = Vec::new();
    let mut unique = Vec::new();

    for (i, col) in column_defs.iter().enumerate() {
        for opt in &col.options {
            match &opt.option {
                ColumnOption::NotNull => not_null.push(i),
                ColumnOption::Unique(_) => unique.push(vec![i]),
                ColumnOption::PrimaryKey(_) => {
                    not_null.push(i);
                    unique.push(vec![i]);
                }
                _ => {}
            }
        }
    }

    for c in constraints {
        match c {
            TableConstraint::Unique(u) => {
                let cols = resolve_index_columns(table_columns, &u.columns);

                if !cols.is_empty() {
                    unique.push(cols);
                }
            }
            TableConstraint::PrimaryKey(pk) => {
                let cols = resolve_index_columns(table_columns, &pk.columns);
                not_null.extend(cols.iter().copied());

                if !cols.is_empty() {
                    unique.push(cols);
                }
            }
            _ => {}
        }
    }

    not_null.sort_unstable();
    not_null.dedup();
    (not_null, unique)
}

/// The column types `CREATE TABLE` declares; empty when all are text.
fn declared_types(columns: &[ColumnDef]) -> Vec<ColumnType> {
    let types = columns.iter().map(|column| {
        let name = column.data_type.to_string().to_ascii_uppercase();

        match name.split([' ', '(']).next().unwrap_or("") {
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT" | "INT2"
            | "INT4" | "INT8" => ColumnType::Integer,
            "REAL" | "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DECIMAL" | "DEC" | "NUMERIC" => {
                ColumnType::Real
            }
            _ => ColumnType::Text,
        }
    });

    typed_or_empty(types.collect())
}

/// The types of `CREATE TABLE AS`: those `copied` from the source, else numeric
/// for a column holding only numbers.
fn result_types(copied: &[Option<ColumnType>], rows: &[Vec<Value>]) -> Vec<ColumnType> {
    let types = copied.iter().enumerate().map(|(i, copied)| {
        if let Some(ty) = copied {
            return *ty;
        }

        let values = || {
            rows.iter()
                .filter_map(|row| row.get(i))
                .filter(|v| !v.is_null())
        };

        if values().next().is_none() {
            ColumnType::Text
        } else if values().all(|v| matches!(v, Value::Int(_))) {
            ColumnType::Integer
        } else if values().all(|v| matches!(v, Value::Int(_) | Value::Float(_))) {
            ColumnType::Real
        } else {
            ColumnType::Text
        }
    });

    typed_or_empty(types.collect())
}

fn typed_or_empty(types: Vec<ColumnType>) -> Vec<ColumnType> {
    if types.iter().all(|t| *t == ColumnType::Text) {
        Vec::new()
    } else {
        types
    }
}

impl<'a> SqlEngine<'a> {
    /// For each of the `width` columns of `query`, the type of the custom table
    /// column it copies; `None` for anything computed.
    fn copied_types(&self, query: &Query, width: usize) -> Vec<Option<ColumnType>> {
        let unknown = vec![None; width];
        let SetExpr::Select(select) = query.body.as_ref() else {
            return unknown;
        };
        let [from] = select.from.as_slice() else {
            return unknown;
        };
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &from.relation
        else {
            return unknown;
        };

        if query.with.is_some() || !from.joins.is_empty() || name.0.len() != 1 {
            return unknown;
        }

        let table = ident_value(&name.0[0]).to_lowercase();
        let tables = self.store.custom_tables.read().unwrap();
        let Some(state) = tables.get(&table) else {
            return unknown;
        };
        let type_at = |i: usize| state.types.get(i).copied().unwrap_or_default();
        let prefix = alias.as_ref().map_or(table.as_str(), |a| &a.name.value);
        let qualified = qualified_columns(prefix, &state.columns);
        let mut types = Vec::with_capacity(width);

        for item in &select.projection {
            match item {
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                    let shown = Wildcard::of(item).positions(&qualified);
                    types.extend(shown.into_iter().map(|i| Some(type_at(i))));
                }
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    let column = match expr {
                        Expr::Identifier(i) => Some(&i.value),
                        Expr::CompoundIdentifier(parts) => parts.last().map(|p| &p.value),
                        _ => None,
                    };
                    let at = column.and_then(|column| {
                        state
                            .columns
                            .iter()
                            .position(|c| c.eq_ignore_ascii_case(column))
                    });
                    types.push(at.map(type_at));
                }
                _ => return unknown,
            }
        }

        if types.len() == width { types } else { unknown }
    }

    /// `DETACH [DATABASE] <alias>`: not parsed generically by `sqlparser`
    /// under `GenericDialect`, so handled here like `DESC`/`SHOW TABLES`.
    pub(super) fn exec_detach(&self, trimmed: &str) -> Result<QueryOutput, MqdbError> {
        let mut tokens = trimmed.split_whitespace().skip(1); // skip "DETACH"
        let mut tok = tokens.next();
        if let Some(t) = tok
            && t.eq_ignore_ascii_case("DATABASE")
        {
            tok = tokens.next();
        }
        let alias = tok.ok_or_else(|| {
            MqdbError::SqlParse("malformed DETACH statement: expected a database alias".into())
        })?;
        if tokens.next().is_some() {
            return Err(MqdbError::SqlParse(
                "malformed DETACH statement: unexpected trailing tokens".into(),
            ));
        }

        limits::commit_point()?;

        if !self.store.detach(alias) {
            return Err(MqdbError::SqlExec(format!(
                "database alias '{alias}' is not attached"
            )));
        }

        Ok(ok_result())
    }

    pub(super) fn exec_desc(&self, table_name: &str) -> Result<QueryOutput, MqdbError> {
        let schema: Option<Vec<(&str, &str)>> = match table_name {
            "blocks" => Some(vec![
                ("id", "integer"),
                ("document_id", "integer"),
                ("block_type", "text"),
                ("content", "text"),
                ("pre", "integer"),
                ("post", "integer"),
                ("depth", "integer"),
                ("lang", "text"),
                ("properties", "text"),
                ("content_hash", "text"),
                ("anchor", "text"),
            ]),
            "links" => Some(vec![
                ("document_id", "integer"),
                ("block_id", "integer"),
                ("kind", "text"),
                ("url", "text"),
                ("text", "text"),
                ("title", "text"),
                ("target_document_id", "integer"),
                ("target_anchor", "text"),
            ]),
            "documents" => Some(vec![
                ("id", "integer"),
                ("path", "text"),
                ("title", "text"),
                ("tags", "text"),
                ("block_count", "integer"),
                ("max_heading_depth", "integer"),
                ("code_languages", "text"),
                ("frontmatter_keys", "text"),
                ("properties", "text"),
            ]),
            _ => None,
        };
        if let Some(rows) = schema {
            return Ok(QueryOutput {
                columns: vec!["column".to_string(), "type".to_string()],
                rows: rows
                    .iter()
                    .map(|(c, t)| vec![Value::str(*c), Value::str(*t)])
                    .collect(),
            });
        }

        let guard = self.store.custom_tables.read().unwrap();

        if let Some(state) = guard.get(table_name) {
            let rows = state
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let ty = match state.types.get(i).copied().unwrap_or_default() {
                        ColumnType::Text => "text",
                        ColumnType::Integer => "integer",
                        ColumnType::Real => "real",
                    };
                    vec![Value::str(c.as_str()), Value::str(ty)]
                })
                .collect();
            return Ok(QueryOutput {
                columns: vec!["column".to_string(), "type".to_string()],
                rows,
            });
        }

        drop(guard);

        if let Some(sql_text) = self.store.views.read().unwrap().get(table_name).cloned() {
            let out = self.exec_view_query(table_name, &sql_text)?;
            let rows = out
                .columns
                .iter()
                .map(|c| vec![Value::str(c.as_str()), Value::str("text")])
                .collect();
            return Ok(QueryOutput {
                columns: vec!["column".to_string(), "type".to_string()],
                rows,
            });
        }

        Err(MqdbError::SqlExec(format!("unknown table: {table_name}")))
    }

    pub(super) fn exec_show_tables(&self) -> Result<QueryOutput, MqdbError> {
        let mut rows = vec![
            vec!["blocks".to_string(), "built-in".to_string()],
            vec!["documents".to_string(), "built-in".to_string()],
            vec!["links".to_string(), "built-in".to_string()],
        ];
        let guard = self.store.custom_tables.read().unwrap();
        let mut custom: Vec<String> = guard.keys().cloned().collect();
        drop(guard);
        custom.sort();
        rows.extend(custom.into_iter().map(|n| vec![n, "custom".to_string()]));

        let guard = self.store.views.read().unwrap();
        let mut views: Vec<String> = guard.keys().cloned().collect();
        drop(guard);
        views.sort();
        rows.extend(views.into_iter().map(|n| vec![n, "view".to_string()]));

        Ok(QueryOutput {
            columns: vec!["table".to_string(), "kind".to_string()],
            rows: text_cells(rows),
        })
    }

    pub(super) fn exec_create_table(&self, ct: &CreateTable) -> Result<QueryOutput, MqdbError> {
        let table_name = require_unqualified(&ct.name)?;

        if matches!(table_name.as_str(), "blocks" | "documents" | "links") {
            return Err(MqdbError::SqlExec(format!(
                "cannot override built-in table '{table_name}'"
            )));
        }

        // Guard the cross-kind check too, or a concurrent CREATE VIEW can slip in.
        let _catalog_guard = self.store.catalog_commit.lock().unwrap();

        if self.store.views.read().unwrap().contains_key(&table_name) {
            return Err(MqdbError::SqlExec(format!(
                "'{table_name}' is already defined as a view"
            )));
        }

        if let Some(query) = &ct.query {
            let already_exists = self
                .store
                .custom_tables
                .read()
                .unwrap()
                .contains_key(&table_name);
            if already_exists && !ct.or_replace {
                if ct.if_not_exists {
                    return Ok(QueryOutput {
                        columns: vec!["result".to_string()],
                        rows: vec![vec![Value::str("already exists".to_string())]],
                    });
                }

                return Err(MqdbError::SqlExec(format!(
                    "table '{table_name}' already exists"
                )));
            }

            let result = self.exec_query(query)?;
            let n = result.rows.len();
            let copied = self.copied_types(query, result.columns.len());
            let types = result_types(&copied, &result.rows);
            let rows: Vec<Vec<Cell>> = result
                .rows
                .iter()
                .map(|r| {
                    r.iter()
                        .enumerate()
                        .map(|(i, v)| typed_cell(v, types.get(i).copied().unwrap_or_default()))
                        .collect()
                })
                .collect();
            limits::commit_point()?;
            let indexes = self.store.take_vector_indexes_for_table(&table_name);
            let previous = self.store.custom_tables.write().unwrap().insert(
                table_name.clone(),
                CustomTableState {
                    rows,
                    columns: result.columns,
                    first_row_page: None,
                    last_row_page: None,
                    segments: vec![],
                    not_null: vec![],
                    unique: vec![],
                    types,
                },
            );
            if let Err(err) = self.store.flush_catalog_for(self.session_id) {
                let mut tables = self.store.custom_tables.write().unwrap();

                match previous {
                    Some(previous_state) => {
                        tables.insert(table_name, previous_state);
                    }
                    None => {
                        tables.remove(&table_name);
                    }
                }
                self.store.restore_vector_indexes(indexes);

                return Err(err);
            }

            self.store.note_catalog_mutation(self.session_id);
            return Ok(QueryOutput {
                columns: vec!["rows".to_string()],
                rows: vec![vec![Value::Int(n as i64)]],
            });
        }

        let columns: Vec<String> = ct.columns.iter().map(|c| c.name.value.clone()).collect();

        if columns.is_empty() {
            return Err(MqdbError::SqlExec(
                "CREATE TABLE requires at least one column or AS SELECT".into(),
            ));
        }

        let already_exists = self
            .store
            .custom_tables
            .read()
            .unwrap()
            .contains_key(&table_name);
        if already_exists {
            if ct.if_not_exists {
                return Ok(QueryOutput {
                    columns: vec!["result".to_string()],
                    rows: vec![vec![Value::str("already exists".to_string())]],
                });
            }

            return Err(MqdbError::SqlExec(format!(
                "table '{table_name}' already exists"
            )));
        }

        let types = declared_types(&ct.columns);
        let (not_null, unique) = table_constraints(&columns, &ct.columns, &ct.constraints);
        limits::commit_point()?;
        self.store.custom_tables.write().unwrap().insert(
            table_name.clone(),
            CustomTableState {
                columns,
                rows: vec![],
                first_row_page: None,
                last_row_page: None,
                segments: vec![],
                not_null,
                unique,
                types,
            },
        );
        if let Err(err) = self.store.flush_catalog_for(self.session_id) {
            self.store
                .custom_tables
                .write()
                .unwrap()
                .remove(&table_name);
            return Err(err);
        }

        self.store.note_catalog_mutation(self.session_id);
        Ok(QueryOutput {
            columns: vec!["result".to_string()],
            rows: vec![vec![Value::str("ok".to_string())]],
        })
    }

    pub(super) fn exec_create_view(&self, cv: &CreateView) -> Result<QueryOutput, MqdbError> {
        let view_name = require_unqualified(&cv.name)?;

        if matches!(view_name.as_str(), "blocks" | "documents" | "links") {
            return Err(MqdbError::SqlExec(format!(
                "cannot override built-in table '{view_name}'"
            )));
        }

        // Guard the cross-kind check too, or a concurrent CREATE TABLE can slip in.
        let _catalog_guard = self.store.catalog_commit.lock().unwrap();
        if self
            .store
            .custom_tables
            .read()
            .unwrap()
            .contains_key(&view_name)
        {
            return Err(MqdbError::SqlExec(format!(
                "'{view_name}' is already defined as a table"
            )));
        }

        let already_exists = self.store.views.read().unwrap().contains_key(&view_name);

        if already_exists && !cv.or_replace {
            if cv.if_not_exists {
                return Ok(QueryOutput {
                    columns: vec!["result".to_string()],
                    rows: vec![vec![Value::str("already exists".to_string())]],
                });
            }

            return Err(MqdbError::SqlExec(format!(
                "view '{view_name}' already exists"
            )));
        }

        // Fail at CREATE VIEW rather than first use.
        let probe = self.exec_query(&cv.query)?;

        if !cv.columns.is_empty() && cv.columns.len() != probe.columns.len() {
            return Err(MqdbError::SqlExec(format!(
                "view '{view_name}' has {} column names but its query returns {} columns",
                cv.columns.len(),
                probe.columns.len()
            )));
        }

        // Stored as text, so a column list is persisted as a wrapping CTE.
        let sql_text = if cv.columns.is_empty() {
            cv.query.to_string()
        } else {
            let cols: Vec<String> = cv
                .columns
                .iter()
                .map(|c| format!("\"{}\"", c.name.value.replace('"', "\"\"")))
                .collect();
            format!(
                "WITH __view({}) AS ({}) SELECT * FROM __view",
                cols.join(", "),
                cv.query
            )
        };
        if sql_text.len() > u16::MAX as usize {
            return Err(MqdbError::SqlExec(
                "view query is too long to persist (max 65535 bytes)".into(),
            ));
        }

        limits::commit_point()?;
        let previous = self
            .store
            .views
            .write()
            .unwrap()
            .insert(view_name.clone(), sql_text);
        if let Err(err) = self.store.flush_catalog_for(self.session_id) {
            let mut views = self.store.views.write().unwrap();

            match previous {
                Some(previous_sql) => {
                    views.insert(view_name, previous_sql);
                }
                None => {
                    views.remove(&view_name);
                }
            }

            return Err(err);
        }

        self.store.note_catalog_mutation(self.session_id);
        Ok(QueryOutput {
            columns: vec!["result".to_string()],
            rows: vec![vec![Value::str("ok".to_string())]],
        })
    }

    pub(super) fn exec_drop_views(
        &self,
        names: &[ObjectName],
        if_exists: bool,
    ) -> Result<QueryOutput, MqdbError> {
        let mut view_names = Vec::with_capacity(names.len());

        for name in names {
            let view_name = require_unqualified(name)?;

            if matches!(view_name.as_str(), "blocks" | "documents" | "links") {
                return Err(MqdbError::SqlExec(format!(
                    "cannot drop built-in table '{view_name}'"
                )));
            }

            view_names.push(view_name);
        }

        // Serialize mutate+flush+rollback against other catalog writers.
        let _catalog_guard = self.store.catalog_commit.lock().unwrap();

        limits::commit_point()?;
        let mut removed = Vec::new();
        let dropped = {
            let mut guard = self.store.views.write().unwrap();
            // Validate all targets first to avoid partial drops.
            if !if_exists {
                for view_name in &view_names {
                    if !guard.contains_key(view_name) {
                        return Err(MqdbError::SqlExec(format!(
                            "view '{view_name}' does not exist"
                        )));
                    }
                }
            }

            let mut dropped = 0usize;

            for view_name in view_names {
                if let Some(sql) = guard.remove(&view_name) {
                    removed.push((view_name, sql));
                    dropped += 1;
                }
            }

            dropped
        };
        if let Err(err) = self.store.flush_catalog_for(self.session_id) {
            let mut guard = self.store.views.write().unwrap();

            for (name, sql) in removed {
                guard.insert(name, sql);
            }

            return Err(err);
        }

        if dropped > 0 {
            self.store.note_catalog_mutation(self.session_id);
        }

        Ok(QueryOutput {
            columns: vec!["result".to_string()],
            rows: vec![vec![Value::str(format!("{dropped} view(s) dropped"))]],
        })
    }

    pub(super) fn exec_insert(&self, ins: &Insert) -> Result<QueryOutput, MqdbError> {
        let table_name = match &ins.table {
            TableObject::TableName(name) => require_unqualified(name)?,
            _ => return Err(MqdbError::SqlExec("unsupported INSERT target".into())),
        };

        let source = ins
            .source
            .as_ref()
            .ok_or_else(|| MqdbError::SqlExec("INSERT requires VALUES or SELECT".into()))?;
        let values_out = self.exec_query(source)?;

        // Serialize mutate+flush+rollback against other catalog writers.
        let _catalog_guard = self.store.catalog_commit.lock().unwrap();

        let col_indices: Option<Vec<usize>> = if ins.columns.is_empty() {
            None // positional
        } else {
            let guard = self.store.custom_tables.read().unwrap();
            let table_cols = guard
                .get(&table_name)
                .map(|state| state.columns.clone())
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table_name}")))?;
            drop(guard);
            let indices: Result<Vec<usize>, _> = ins
                .columns
                .iter()
                .map(|col_name| {
                    let name = col_name.0.last().map(ident_value).unwrap_or("");
                    table_cols
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name))
                        .ok_or_else(|| MqdbError::SqlExec(format!("unknown column '{name}'")))
                })
                .collect();
            Some(indices?)
        };

        let (clash, columns, unique, types) = {
            let guard = self.store.custom_tables.read().unwrap();
            let state = guard
                .get(&table_name)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table_name}")))?;
            let clash = OnClash::of(ins, &table_name, &state.columns, &state.unique)?;
            (
                clash,
                state.columns.clone(),
                state.unique.clone(),
                state.types.clone(),
            )
        };
        // Checked before anything is written.
        if let Some(items) = &ins.returning {
            upsert::returning(items, &table_name, &columns, &types, &[])?;
        }

        let (new_rows, first_new_row) = {
            let mut guard = self.store.custom_tables.write().unwrap();
            let state = guard
                .get_mut(&table_name)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table_name}")))?;
            let ncols = state.columns.len();

            let mut new_rows = Vec::with_capacity(values_out.rows.len());

            for src_row in &values_out.rows {
                if limits::stop() {
                    limits::check()?;
                }

                let mut row: Vec<Cell> = vec![None; ncols];

                match &col_indices {
                    None => {
                        if src_row.len() != ncols {
                            return Err(MqdbError::SqlExec(format!(
                                "expected {ncols} columns, got {}",
                                src_row.len()
                            )));
                        }

                        row = src_row
                            .iter()
                            .enumerate()
                            .map(|(i, v)| typed_cell(v, types.get(i).copied().unwrap_or_default()))
                            .collect();
                    }
                    Some(idx_map) => {
                        for (dst_idx, &src_idx) in idx_map.iter().enumerate() {
                            if let Some(v) = src_row.get(dst_idx) {
                                let ty = types.get(src_idx).copied().unwrap_or_default();
                                row[src_idx] = typed_cell(v, ty);
                            }
                        }
                    }
                }

                new_rows.push(row);
            }

            // SQLite's OR IGNORE also skips these; ON CONFLICT DO NOTHING does not.
            if matches!(ins.or, Some(SqliteOnConflict::Ignore)) || ins.ignore {
                new_rows.retain(|row| {
                    !state
                        .not_null
                        .iter()
                        .any(|&idx| cell_is_missing(row.get(idx)))
                });
            }

            for row in &new_rows {
                if limits::stop() {
                    limits::check()?;
                }

                for &idx in &state.not_null {
                    if cell_is_missing(row.get(idx)) {
                        return Err(MqdbError::SqlExec(format!(
                            "NOT NULL constraint failed: {}.{}",
                            table_name, state.columns[idx]
                        )));
                    }
                }
            }

            if !matches!(clash, OnClash::Fail) {
                let old_rows = state.rows.clone();
                let segments = state.segments.clone();
                drop(guard);
                let merged = upsert::merge(
                    &table_name,
                    &columns,
                    &types,
                    &unique,
                    &old_rows,
                    new_rows,
                    &clash,
                )?;
                let output = match &ins.returning {
                    Some(items) => {
                        upsert::returning(items, &table_name, &columns, &types, &merged.written)?
                    }
                    None => upsert::affected(merged.written.len()),
                };
                self.store_merged(&table_name, merged, old_rows.len(), &segments)?;
                return Ok(output);
            }

            for group in &state.unique {
                // NULLs are distinct from each other, so a key holding one never clashes.
                let key = |row: &[Cell]| -> Option<Vec<Cell>> {
                    let key: Vec<Cell> = group.iter().map(|&i| row[i].clone()).collect();
                    (!key.iter().any(|c| c.is_none())).then_some(key)
                };
                let mut seen = std::collections::HashSet::with_capacity(state.rows.len());

                for row in &state.rows {
                    if limits::stop() {
                        limits::check()?;
                    }

                    if let Some(k) = key(row) {
                        seen.insert(k);
                    }
                }

                for row in &new_rows {
                    if limits::stop() {
                        limits::check()?;
                    }

                    if let Some(k) = key(row)
                        && !seen.insert(k)
                    {
                        let cols: Vec<&str> =
                            group.iter().map(|&i| state.columns[i].as_str()).collect();
                        return Err(MqdbError::SqlExec(format!(
                            "UNIQUE constraint failed: {}.{}",
                            table_name,
                            cols.join(", ")
                        )));
                    }
                }
            }

            limits::commit_point()?;
            let first_new_row = state.rows.len();
            state.rows.extend(new_rows.iter().cloned());
            (new_rows, first_new_row)
        }; // write lock released before flush
        let output = match &ins.returning {
            Some(items) => upsert::returning(items, &table_name, &columns, &types, &new_rows)?,
            None => upsert::affected(new_rows.len()),
        };
        self.persist_appended(&table_name, first_new_row, &new_rows)?;

        Ok(output)
    }

    /// Persists rows just appended to `table_name`, undoing them on failure.
    fn persist_appended(
        &self,
        table_name: &str,
        first_new_row: usize,
        new_rows: &[Vec<Cell>],
    ) -> Result<(), MqdbError> {
        if new_rows.is_empty() {
            return Ok(());
        }

        let indexes = self.store.stored_vector_indexes_for_table(table_name);
        // Appended rows only add to what an index describes.
        self.store
            .extend_vector_indexes(table_name, first_new_row, new_rows);

        if let Err(err) =
            self.store
                .append_table_rows_to_storage(table_name, new_rows, self.session_id)
        {
            self.store
                .rollback_appended_rows(table_name, new_rows.len());
            // The indexes already include the rows that were just rolled back.
            self.store.drop_vector_indexes_for_table(table_name);
            self.store.restore_vector_indexes(indexes);
            return Err(err);
        }

        self.store.note_catalog_mutation(self.session_id);
        Ok(())
    }

    /// Writes the outcome of a conflict clause; the caller holds `catalog_commit`.
    fn store_merged(
        &self,
        table_name: &str,
        merged: Merged,
        old_len: usize,
        segments: &[RowSegment],
    ) -> Result<(), MqdbError> {
        if merged.fates.iter().any(|f| *f != Fate::Same) {
            let segments = surviving_segments(segments, &merged.fates);
            return self.replace_rows(table_name, merged.rows, segments);
        }

        let new_rows = &merged.rows[old_len..];
        {
            let mut guard = self.store.custom_tables.write().unwrap();
            let state = guard
                .get_mut(table_name)
                .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {table_name}")))?;
            check_constraints(table_name, state, &merged.rows)?;
            limits::commit_point()?;
            state.rows.extend_from_slice(new_rows);
        }
        self.persist_appended(table_name, old_len, new_rows)
    }

    pub(super) fn exec_drop_tables(
        &self,
        names: &[ObjectName],
        if_exists: bool,
    ) -> Result<QueryOutput, MqdbError> {
        let mut table_names = Vec::with_capacity(names.len());

        for name in names {
            let table_name = require_unqualified(name)?;

            if matches!(table_name.as_str(), "blocks" | "documents" | "links") {
                return Err(MqdbError::SqlExec(format!(
                    "cannot drop built-in table '{table_name}'"
                )));
            }

            table_names.push(table_name);
        }

        // Serialize mutate+flush+rollback against other catalog writers.
        let _catalog_guard = self.store.catalog_commit.lock().unwrap();

        limits::commit_point()?;
        let mut removed = Vec::new();
        let dropped = {
            let mut guard = self.store.custom_tables.write().unwrap();
            // Validate all targets first to avoid partial drops.
            if !if_exists {
                for table_name in &table_names {
                    if !guard.contains_key(table_name) {
                        return Err(MqdbError::SqlExec(format!(
                            "table '{table_name}' does not exist"
                        )));
                    }
                }
            }

            let mut dropped = 0usize;

            for table_name in table_names {
                if let Some(state) = guard.remove(&table_name) {
                    removed.push((table_name, state));
                    dropped += 1;
                }
            }

            dropped
        }; // write lock released before flush
        let indexes: Vec<_> = removed
            .iter()
            .flat_map(|(name, _)| self.store.take_vector_indexes_for_table(name))
            .collect();

        if let Err(err) = self.store.flush_catalog_for(self.session_id) {
            let mut guard = self.store.custom_tables.write().unwrap();

            for (name, state) in removed {
                guard.insert(name, state);
            }
            self.store.restore_vector_indexes(indexes);

            return Err(err);
        }

        if dropped > 0 {
            self.store.note_catalog_mutation(self.session_id);
        }

        Ok(QueryOutput {
            columns: vec!["result".to_string()],
            rows: vec![vec![Value::str(format!("{dropped} table(s) dropped"))]],
        })
    }
}
