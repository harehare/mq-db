//! DDL, custom-table `INSERT` and metadata statements.

use super::analysis::ident_value;
use super::column::qualified_columns;
use super::defaults;
use super::dml::unique_failed;
use super::engine::SqlEngine;
use super::limits;
use super::named_view;
use super::output::ok_result;
use super::output::{QueryOutput, text_cells};
use super::rows::{Cell, cell_is_missing, cell_text, typed_cell};
use super::upsert::{self, OnClash};
use super::value::{Value, canonical_float, canonical_int};
use super::wildcard::Wildcard;
use crate::MqdbError;
use crate::storage::catalog::ColumnType;
use crate::storage::rows::Rows;
use crate::store::{Catalog, CustomTableState};
use sqlparser::ast::{
    ColumnDef, ColumnOption, CreateTable, CreateView, Expr, IndexColumn, Insert, ObjectName, Query,
    SelectItem, SetExpr, SqliteOnConflict, TableConstraint, TableFactor, TableObject,
};
use std::sync::Arc;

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

pub(super) fn declared_type(column: &ColumnDef) -> ColumnType {
    let name = column.data_type.to_string().to_ascii_uppercase();

    match name.split([' ', '(']).next().unwrap_or("") {
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT" | "INT2" | "INT4"
        | "INT8" => ColumnType::Integer,
        "REAL" | "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DECIMAL" | "DEC" | "NUMERIC" => {
            ColumnType::Real
        }
        _ => ColumnType::Text,
    }
}

/// The types of `CREATE TABLE AS`: those `copied` from the source, else numeric
/// for a column of numbers and number-like text such as `002`.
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

        let numeric = |v: &Value| matches!(v, Value::Int(_) | Value::Float(_));

        if !values().any(numeric) || !values().all(|v| numeric(v) || is_kept_number(v)) {
            ColumnType::Text
        } else if values().any(|v| matches!(v, Value::Float(_))) {
            ColumnType::Real
        } else {
            ColumnType::Integer
        }
    });

    typed_or_empty(types.collect())
}

fn is_kept_number(value: &Value) -> bool {
    matches!(value, Value::Str(s) if s.parse::<f64>().is_ok()
        && canonical_int(s).is_none()
        && canonical_float(s).is_none())
}

pub(super) fn typed_or_empty(types: Vec<ColumnType>) -> Vec<ColumnType> {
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
        let catalog = self.catalog();
        let Some(state) = catalog.tables.get(&table) else {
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

        self.store
            .check_not_read_only(self.session_id, "detach a database")?;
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

        let catalog = self.catalog();

        if let Some(state) = catalog.tables.get(table_name) {
            let has_defaults = !state.defaults.is_empty();
            let mut columns = vec!["column".to_string(), "type".to_string()];

            if has_defaults {
                columns.push("default".to_string());
            }

            let rows = state
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let default = state.defaults.iter().find(|(at, _)| *at == i);
                    let ty = match state.types.get(i).copied().unwrap_or_default() {
                        ColumnType::Text => "text",
                        ColumnType::Integer => "integer",
                        ColumnType::Real => "real",
                    };
                    let mut row = vec![Value::str(c.as_str()), Value::str(ty)];

                    if has_defaults {
                        row.push(default.map_or(Value::Null, |(_, sql)| Value::str(sql.as_str())));
                    }

                    row
                })
                .collect();
            return Ok(QueryOutput { columns, rows });
        }

        if let Some(sql_text) = catalog.views.get(table_name) {
            let out = self.exec_view_query(table_name, sql_text)?;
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
        let catalog = self.catalog();
        let mut custom: Vec<String> = catalog.tables.keys().cloned().collect();
        custom.sort();
        rows.extend(custom.into_iter().map(|n| vec![n, "custom".to_string()]));

        let mut views: Vec<String> = catalog.views.keys().cloned().collect();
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
        let (_guard, mut next) = self.start_change()?;

        if next.views.contains_key(&table_name) {
            return Err(MqdbError::SqlExec(format!(
                "'{table_name}' is already defined as a view"
            )));
        }

        if let Some(query) = &ct.query {
            let already_exists = next.tables.contains_key(&table_name);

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
                        .map(|(i, v)| match v {
                            // Normalizing would turn `002` into `2`.
                            Value::Str(_) => cell_text(v),
                            _ => typed_cell(v, types.get(i).copied().unwrap_or_default()),
                        })
                        .collect()
                })
                .collect();
            limits::commit_point()?;
            next.drop_vector_indexes_of(&table_name);
            next.tables.insert(
                table_name,
                Arc::new(CustomTableState {
                    rows: rows.into(),
                    columns: result.columns,
                    first_row_page: None,
                    last_row_page: None,
                    segments: vec![],
                    not_null: vec![],
                    unique: vec![],
                    types,
                    defaults: vec![],
                    indexes: vec![],
                }),
            );
            self.store_change(next)?;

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

        if next.tables.contains_key(&table_name) {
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

        let types = typed_or_empty(ct.columns.iter().map(declared_type).collect());
        let mut defaults = Vec::new();

        for (at, column) in ct.columns.iter().enumerate() {
            defaults.extend(defaults::declared(column)?.map(|e| (at, e.to_string())));
        }

        let (not_null, unique) = table_constraints(&columns, &ct.columns, &ct.constraints);
        limits::commit_point()?;
        next.tables.insert(
            table_name,
            Arc::new(CustomTableState {
                columns,
                rows: Rows::default(),
                first_row_page: None,
                last_row_page: None,
                segments: vec![],
                not_null,
                unique,
                types,
                defaults,
                indexes: vec![],
            }),
        );
        self.store_change(next)?;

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
        let (_guard, mut next) = self.start_change()?;

        if next.tables.contains_key(&view_name) {
            return Err(MqdbError::SqlExec(format!(
                "'{view_name}' is already defined as a table"
            )));
        }

        let already_exists = next.views.contains_key(&view_name);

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
            named_view::definition(cv.columns.iter().map(|c| c.name.value.as_str()), &cv.query)
        };
        if sql_text.len() > u16::MAX as usize {
            return Err(MqdbError::SqlExec(
                "view query is too long to persist (max 65535 bytes)".into(),
            ));
        }

        limits::commit_point()?;
        next.views.insert(view_name, sql_text);
        self.store_change(next)?;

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

        let (_guard, mut next) = self.start_change()?;

        limits::commit_point()?;

        // All targets first, to avoid partial drops.
        if !if_exists
            && let Some(missing) = view_names.iter().find(|n| !next.views.contains_key(*n))
        {
            return Err(MqdbError::SqlExec(format!(
                "view '{missing}' does not exist"
            )));
        }

        let mut dropped = 0usize;

        for name in &view_names {
            if next.views.remove(name).is_some() {
                dropped += 1;
            }
        }

        self.store_change(next)?;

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
        let (_guard, next) = self.start_change()?;
        let state = Arc::clone(next.table(&table_name)?);
        let CustomTableState {
            columns,
            unique,
            types,
            ..
        } = state.as_ref();

        let col_indices: Option<Vec<usize>> = if ins.columns.is_empty() {
            None // positional
        } else {
            let indices: Result<Vec<usize>, _> = ins
                .columns
                .iter()
                .map(|col_name| {
                    let name = col_name.0.last().map(ident_value).unwrap_or("");
                    columns
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name))
                        .ok_or_else(|| MqdbError::SqlExec(format!("unknown column '{name}'")))
                })
                .collect();
            Some(indices?)
        };

        let column_at = |at: usize| match &col_indices {
            None => Some(at),
            Some(indices) => indices.get(at).copied(),
        };
        let filled = defaults::fill_values(source, &state, column_at)?;
        let values_out = self.exec_query(filled.as_ref().unwrap_or(source))?;
        let blank = defaults::default_row(&state)?;
        let clash = OnClash::of(ins, &table_name, columns, unique)?;
        // Checked before anything is written.
        if let Some(items) = &ins.returning {
            upsert::returning(items, &table_name, columns, types, &[])?;
        }

        let ncols = state.columns.len();

        let mut new_rows = Vec::with_capacity(values_out.rows.len());

        for src_row in &values_out.rows {
            if limits::stop() {
                limits::check()?;
            }

            let mut row = blank.clone();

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
                    return Err(MqdbError::Constraint(format!(
                        "NOT NULL constraint failed: {}.{}",
                        table_name, state.columns[idx]
                    )));
                }
            }
        }

        if !matches!(clash, OnClash::Fail) {
            let merged = upsert::merge(&table_name, &state, new_rows, &clash)?;
            let output = match &ins.returning {
                Some(items) => {
                    upsert::returning(items, &table_name, columns, types, &merged.written)?
                }
                None => upsert::affected(merged.written.len()),
            };
            self.apply(next, &table_name, merged.change)?;
            return Ok(output);
        }

        for (g, group) in state.unique.iter().enumerate() {
            let mut seen = std::collections::HashSet::with_capacity(new_rows.len());

            for row in &new_rows {
                if limits::stop() {
                    limits::check()?;
                }

                let key: Vec<&Cell> = group.iter().map(|&i| &row[i]).collect();
                // NULLs are distinct from each other, so a key holding one never clashes.
                if key.iter().any(|c| c.is_none()) {
                    continue;
                }

                let held = state.rows.holders(&state.unique, g, row).next().is_some();

                if held || !seen.insert(key) {
                    return Err(unique_failed(&table_name, columns, group));
                }
            }
        }

        limits::commit_point()?;
        let output = match &ins.returning {
            Some(items) => upsert::returning(items, &table_name, columns, types, &new_rows)?,
            None => upsert::affected(new_rows.len()),
        };
        self.append_rows(next, &table_name, new_rows)?;

        Ok(output)
    }

    /// Stores `next` with `new_rows` added to the table.
    fn append_rows(
        &self,
        mut next: Catalog,
        table_name: &str,
        new_rows: impl IntoIterator<Item = impl Into<Arc<Vec<Cell>>>>,
    ) -> Result<(), MqdbError> {
        let state = next.table_mut(table_name)?;
        let first_new_row = state.rows.len();
        state.rows.extend(new_rows);

        if state.rows.len() == first_new_row {
            return Ok(());
        }

        // Appended rows only add to what an index describes.
        self.store
            .extend_vector_indexes(&mut next, table_name, first_new_row);
        self.store_change(next)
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

        let (_guard, mut next) = self.start_change()?;

        limits::commit_point()?;

        // All targets first, to avoid partial drops.
        if !if_exists
            && let Some(missing) = table_names.iter().find(|n| !next.tables.contains_key(*n))
        {
            return Err(MqdbError::SqlExec(format!(
                "table '{missing}' does not exist"
            )));
        }

        let mut dropped = 0usize;

        for name in &table_names {
            if next.tables.remove(name).is_some() {
                next.drop_vector_indexes_of(name);
                dropped += 1;
            }
        }

        self.store_change(next)?;

        Ok(QueryOutput {
            columns: vec!["result".to_string()],
            rows: vec![vec![Value::str(format!("{dropped} table(s) dropped"))]],
        })
    }
}
