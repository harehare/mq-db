//! Table and view row materialisation with index hints.

use super::analysis::{ident_value, validate_expr_columns};
use super::column::{Columns, qualified_columns};
use super::context::{self, ContextScope};
use super::engine::SqlEngine;
use super::expand::{expand_lateral, expansion_columns, is_expansion};
use super::external::{resolve_file_function, unknown_table_function};
use super::join::{
    EMPTY_SCHEMA, Keep, combined_columns, cross_join, into_rows, merge_using, natural_keys,
    output_to_rows, predicate_join, using_predicate,
};
use super::key_lookup::KeyLookup;
use super::limits;
use super::links::{LinkResolver, definitions};
use super::output::QueryOutput;
use super::parsed::StatementFacts;
use super::plan::ZoneFilter;
use super::profile;
use super::pushdown::Pushdown;
use super::rows::{
    BlockRowBuilder, Cell, DOCUMENT_COLUMNS, LINK_COLUMNS, block_columns, block_links,
    document_values, row_values, row_values_where,
};
use super::table_function::TableFunction;
use super::value::{Row, Value};
use crate::MqdbError;
use crate::indexes::IndexHint;
use crate::stats;
use sqlparser::ast::{Expr, JoinConstraint, JoinOperator, Statement, TableFactor};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

impl<'a> SqlEngine<'a> {
    pub(super) fn materialise_from_with_hint(
        &self,
        from: &[sqlparser::ast::TableWithJoins],
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        pushdown: Option<&Pushdown>,
    ) -> Result<Vec<Row>, MqdbError> {
        if from.is_empty() {
            return Ok(vec![Row {
                columns: vec![].into(),
                values: vec![],
            }]);
        }

        // Factors are numbered as in `Pushdown::tables`.
        let joined = from.len() > 1 || !from[0].joins.is_empty();
        let table_rows = |index: usize, factor: &TableFactor, hint, zone_filter| {
            let pushed = pushdown.and_then(|p| p.tables.get(index));
            let mut rows = match pushed.and_then(|t| Some((t, t.filter.as_ref()?))) {
                Some((table, filter)) => self.pushed_rows(table, filter),
                None => self.table_rows_with_hint(factor, hint, zone_filter),
            }?;
            if joined {
                prune_to_referenced(&mut rows);
            }

            Ok::<_, MqdbError>(rows)
        };
        let mut factor_index = 0;
        EMPTY_SCHEMA.with(|s| s.borrow_mut().take());
        let mut rows = if is_expansion(&from[0].relation) {
            let no_columns: Columns = Vec::new().into();
            let unit = Row {
                columns: Arc::clone(&no_columns),
                values: vec![],
            };
            expand_lateral(
                self,
                from,
                vec![unit],
                &no_columns,
                &from[0].relation,
                false,
                None,
            )?
        } else {
            table_rows(0, &from[0].relation, hint, zone_filter)?
        };
        let mut columns = match schema_of(&rows) {
            Some(columns) => columns,
            None if is_expansion(&from[0].relation) => expansion_columns(&from[0].relation)?,
            None => self.schema(&from[0].relation),
        };
        // Cleared when a side with no rows has no declared columns either.
        let mut schema_known = !columns.is_empty();

        // As in SQLite, a comma is a cross join in one left-to-right chain.
        let comma = JoinOperator::CrossJoin(JoinConstraint::None);
        let steps = from.iter().enumerate().flat_map(|(i, twj)| {
            (i > 0)
                .then_some((&twj.relation, &comma, true))
                .into_iter()
                .chain(
                    twj.joins
                        .iter()
                        .map(|j| (&j.relation, &j.join_operator, false)),
                )
        });
        // Where the current comma item's columns begin.
        let mut item_start = 0;

        for (relation, join_operator, new_item) in steps {
            factor_index += 1;
            if new_item {
                item_start = columns.len();
            }

            if is_expansion(relation) {
                let (outer, constraint) = match join_operator {
                    JoinOperator::Join(c) | JoinOperator::Inner(c) | JoinOperator::CrossJoin(c) => {
                        (false, c)
                    }
                    JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => (true, c),
                    JoinOperator::CrossApply => (false, &JoinConstraint::None),
                    JoinOperator::OuterApply => (true, &JoinConstraint::None),
                    other => {
                        return Err(MqdbError::SqlExec(format!(
                            "unsupported join type with UNNEST or json_each: {other:?}"
                        )));
                    }
                };
                let on = match constraint {
                    JoinConstraint::On(on) => Some(self.resolve_on(on, from)?),
                    JoinConstraint::None => None,
                    _ => {
                        return Err(MqdbError::SqlExec(
                            "a join with UNNEST or json_each supports only ON".into(),
                        ));
                    }
                };
                rows = expand_lateral(self, from, rows, &columns, relation, outer, on.as_ref())?;
                columns = combined_columns(&columns, &expansion_columns(relation)?);
                continue;
            }

            EMPTY_SCHEMA.with(|s| s.borrow_mut().take());
            let right = table_rows(factor_index, relation, &IndexHint::FullScan, None)?;
            // A pre-filtered table may be empty but still has columns to NULL-extend.
            let right_cols = schema_of(&right)
                .or_else(|| {
                    pushdown
                        .and_then(|p| p.tables.get(factor_index))
                        .map(|t| Arc::clone(&t.columns))
                })
                .unwrap_or_else(|| self.schema(relation));
            schema_known &= !right_cols.is_empty();
            let (keep, constraint) = match join_operator {
                JoinOperator::Inner(c) | JoinOperator::Join(c) => ((false, false), c),
                JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => ((true, false), c),
                JoinOperator::Right(c) | JoinOperator::RightOuter(c) => ((false, true), c),
                JoinOperator::FullOuter(c) => ((true, true), c),
                JoinOperator::CrossJoin(c) => ((false, false), c),
                _ => return Err(MqdbError::SqlExec("unsupported join type".into())),
            };
            let keep = Keep {
                left: keep.0,
                right: keep.1,
            };
            let using = match constraint {
                JoinConstraint::Using(names) => Some(
                    names
                        .iter()
                        .map(|n| n.0.last().map(ident_value).unwrap_or("").to_string())
                        .collect(),
                ),
                JoinConstraint::Natural => Some(natural_keys(&columns, &right_cols)),
                JoinConstraint::On(_) | JoinConstraint::None => None,
                JoinConstraint::UsingAlias(..) => {
                    return Err(MqdbError::SqlExec("unsupported: USING ... AS".into()));
                }
            };

            // An empty side with unknown columns has no key to check, and an
            // inner join with it has no rows.
            if using.is_some() && !schema_known && right.is_empty() && !keep.left {
                rows = Vec::new();
                continue;
            }

            if let Some(keys) = using {
                let keys: Vec<String> = keys;
                let (predicate, pairs) = using_predicate(&keys, &columns, &right_cols)?;
                let joined = predicate_join(rows, &columns, right, &right_cols, &predicate, keep)?;
                (rows, columns, item_start) =
                    merge_using(joined, &keys, &pairs, &columns, &right_cols, item_start);
            } else if let JoinConstraint::On(on) = constraint {
                let on = self.resolve_on(on, from)?;
                rows = predicate_join(rows, &columns, right, &right_cols, &on, keep)?;
                columns = combined_columns(&columns, &right_cols);

                if schema_known {
                    validate_expr_columns(&on, &columns)?;
                }
            } else if keep.left || keep.right {
                return Err(MqdbError::SqlExec("an outer join needs ON or USING".into()));
            } else {
                rows = cross_join(rows, right)?;
                columns = combined_columns(&columns, &right_cols);
            }
        }

        // Publishes this FROM's schema, replacing any left by one of its factors.
        let publish = rows.is_empty() && schema_known;
        EMPTY_SCHEMA.with(|s| *s.borrow_mut() = publish.then_some(columns));

        Ok(rows)
    }

    pub(super) fn schema(&self, factor: &TableFactor) -> Columns {
        if let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = factor
            && let Some(ident) = name.0.last()
        {
            let table = ident_value(ident).to_lowercase();
            let prefix = alias.as_ref().map_or(table.as_str(), |a| &a.name.value);
            let columns = match name.0.iter().rev().nth(1) {
                None => self.static_columns(&table, prefix),
                Some(schema) => {
                    let attached = self.store.attached.read().unwrap();
                    attached
                        .get(ident_value(schema).to_lowercase().as_str())
                        .and_then(|other| SqlEngine::new(other).ok())
                        .and_then(|other| other.static_columns(&table, prefix))
                }
            };

            if let Some(columns) = columns {
                return columns;
            }
        }

        EMPTY_SCHEMA
            .with(|s| s.borrow_mut().take())
            .unwrap_or_else(|| Vec::new().into())
    }

    fn table_rows_with_hint(
        &self,
        factor: &TableFactor,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
    ) -> Result<Vec<Row>, MqdbError> {
        let (schema, table_name, alias, func_args) = match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                let parts: Vec<&str> = name.0.iter().map(ident_value).collect();
                let (schema, n) = if parts.len() >= 2 {
                    (
                        Some(parts[parts.len() - 2].to_lowercase()),
                        parts[parts.len() - 1].to_lowercase(),
                    )
                } else {
                    (None, parts.last().unwrap_or(&"").to_lowercase())
                };
                let a = alias.as_ref().map(|a| a.name.value.clone());
                (schema, n, a, args.clone())
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let prefix = alias.as_ref().map_or("subquery", |a| a.name.value.as_str());
                let mut out = self.exec_query(subquery)?;
                if let Some(a) = alias
                    && !a.columns.is_empty()
                {
                    if a.columns.len() != out.columns.len() {
                        return Err(MqdbError::SqlExec(format!(
                            "subquery '{prefix}' has {} column aliases but returns {} columns",
                            a.columns.len(),
                            out.columns.len()
                        )));
                    }

                    out.columns = a.columns.iter().map(|c| c.name.value.clone()).collect();
                }
                return Ok(into_rows(out, prefix));
            }
            _ => return Err(MqdbError::SqlExec("unsupported FROM clause".into())),
        };

        if let Some(func_args) = &func_args {
            let prefix = alias.as_deref().unwrap_or(&table_name).to_string();

            let Some(function) = TableFunction::from_name(&table_name) else {
                return Err(unknown_table_function(&table_name));
            };

            if function.reads_files() {
                self.check_files_allowed(&table_name)?;
            }

            return match function {
                TableFunction::VectorSearch => self.vector_search_rows(func_args, &prefix),
                TableFunction::HybridSearch => self.hybrid_search_rows(func_args, &prefix),
                TableFunction::ExportMarkdown => self.export_markdown_rows(func_args, &prefix),
                TableFunction::Chunks => self.chunk_rows(func_args, &prefix),
                TableFunction::ReadCsv | TableFunction::ReadJson | TableFunction::ReadMarkdown => {
                    resolve_file_function(function, &table_name, func_args, &prefix)
                }
                // Expanded per row before getting here unless schema-qualified.
                TableFunction::JsonEach | TableFunction::GenerateSeries => {
                    Err(unknown_table_function(&table_name))
                }
            };
        }

        // `<alias>.<table>` reads an ATTACHed store, without CTE shadowing.
        if let Some(schema) = schema {
            let guard = self.store.attached.read().unwrap();
            let other = guard.get(schema.as_str()).ok_or_else(|| {
                MqdbError::SqlExec(format!(
                    "unknown database '{schema}' (attach it first with ATTACH DATABASE '<path>' AS {schema})"
                ))
            })?;
            let engine = SqlEngine::new(other)?;
            return engine.table_rows_unqualified(&table_name, alias.as_deref(), hint, zone_filter);
        }

        // CTEs shadow real tables, innermost first.
        if let Some(rows) = self.cte_rows(&table_name, alias.as_deref().unwrap_or(&table_name)) {
            return rows;
        }

        self.table_rows_unqualified(&table_name, alias.as_deref(), hint, zone_filter)
    }

    /// Rows of the CTE `name` if one is in scope. A CTE its query reads only
    /// once gives up its rows instead of copying them.
    fn cte_rows(&self, name: &str, prefix: &str) -> Option<Result<Vec<Row>, MqdbError>> {
        let mut scopes = self.cte_scopes.borrow_mut();
        let rc = scopes.iter_mut().rev().find_map(|s| s.get_mut(name))?;
        let key = std::rc::Rc::as_ptr(rc) as usize;
        let state = self.cte_single_use.borrow().get(&key).copied();

        match state {
            Some(true) => {
                return Some(Err(MqdbError::SqlExec(format!(
                    "internal error: single-use CTE '{name}' was read twice"
                ))));
            }
            Some(false) => {
                if let Some(out) = std::rc::Rc::get_mut(rc) {
                    self.cte_single_use.borrow_mut().insert(key, true);
                    let taken = QueryOutput {
                        columns: out.columns.clone(),
                        rows: std::mem::take(&mut out.rows),
                    };
                    return Some(Ok(into_rows(taken, prefix)));
                }
            }
            None => {}
        }

        Some(Ok(output_to_rows(rc, prefix)))
    }

    /// Streams the `blocks` rows of a scan through `sink` one at a time, in
    /// one reused row; `sink` breaking stops the scan.
    pub(super) fn scan_blocks(
        &self,
        columns: &Columns,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> Result<(), MqdbError> {
        self.scan_blocks_counted(columns, hint, zone_filter, true, sink)
    }

    /// [`scan_blocks`](Self::scan_blocks); `count` is false for a probe that
    /// the real scan repeats, so zone map statistics see each scan once.
    pub(super) fn scan_blocks_counted(
        &self,
        columns: &Columns,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        count: bool,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> Result<(), MqdbError> {
        // A probe the real scan repeats isn't reported.
        let timer = if count {
            profile::Timer::start()
        } else {
            profile::Timer::disabled()
        };
        let (mut docs, mut pruned, mut emitted) = (0u64, 0u64, 0u64);
        let result = self.scan_blocks_inner(
            columns,
            hint,
            zone_filter,
            count,
            sink,
            (&mut docs, &mut pruned, &mut emitted),
        );
        timer.finish("scan", emitted, || {
            let mut d = super::explain::describe_hint(hint);

            if zone_filter.is_some() {
                d.push_str(&format!(
                    "; {pruned}/{docs} document(s) skipped by zone map"
                ));
            }

            d
        });
        result
    }

    fn scan_blocks_inner(
        &self,
        columns: &Columns,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        count: bool,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
        counts: (&mut u64, &mut u64, &mut u64),
    ) -> Result<(), MqdbError> {
        let (visited, pruned, emitted) = counts;
        let docs = self.docs();
        let mut builder = BlockRowBuilder::new(Arc::clone(columns));
        let mut row = builder.scratch();
        let mut global_idx: u32 = 0;
        let zone = ZoneFilter::new(zone_filter, "document_id");

        for i in 0..docs.documents.len() {
            *visited += 1;
            let doc_len = docs.block_len(i) as u32;
            // Checked before `doc_view`, so a skipped document is never read.
            if zone_filter.is_some() {
                let skip = zone.skips(&docs.documents[i]);

                if count {
                    stats::ZONE_MAP_CHECKED.fetch_add(1, Relaxed);
                    stats::ZONE_MAP_PRUNED.fetch_add(u64::from(skip), Relaxed);
                }

                if skip {
                    *pruned += 1;
                    global_idx += doc_len;
                    continue;
                }
            }

            let view = self.doc_view(&docs, i)?;
            let picked = view.candidates(hint)?;

            if picked.as_ref().is_some_and(Vec::is_empty) {
                global_idx += doc_len;
                continue;
            }

            let (doc, blocks) = (view.doc(), view.blocks()?);
            let paths = builder.paths(blocks);
            let mut emit = |local_i: u32| {
                let Some(block) = blocks.get(local_i as usize) else {
                    return ControlFlow::Continue(());
                };
                if limits::stop() {
                    return ControlFlow::Break(());
                }

                builder.fill(
                    &mut row,
                    doc.id,
                    block,
                    global_idx + local_i,
                    &paths,
                    local_i as usize,
                );
                *emitted += 1;
                sink(&row)
            };
            let flow = match picked {
                Some(local_indices) => local_indices.into_iter().try_for_each(&mut emit),
                None => (0..doc_len).try_for_each(&mut emit),
            };
            if flow.is_break() {
                return Ok(());
            }

            global_idx += doc_len;
        }

        Ok(())
    }

    /// Resolves a table or view name, with no schema qualifier or CTE shadowing.
    fn table_rows_unqualified(
        &self,
        table_name: &str,
        alias: Option<&str>,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
    ) -> Result<Vec<Row>, MqdbError> {
        let mut rows = Vec::new();
        let found = self.scan_table(table_name, alias, hint, zone_filter, &mut |row| {
            rows.push(row.clone());
            ControlFlow::Continue(())
        })?;
        if found {
            return Ok(rows);
        }

        if let Some(sql_text) = self.catalog().views.get(table_name).cloned() {
            let prefix = alias.unwrap_or(table_name).to_string();
            return self.resolve_view(table_name, &sql_text, &prefix);
        }

        Err(MqdbError::SqlExec(format!("unknown table: {table_name}")))
    }

    /// Streams a built-in or custom table's rows through `sink`, which breaking
    /// stops the scan. `false` if there is no such table (views included).
    pub(super) fn scan_table(
        &self,
        table_name: &str,
        alias: Option<&str>,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> Result<bool, MqdbError> {
        self.scan_table_counted(table_name, alias, hint, zone_filter, true, sink)
    }

    /// [`scan_table`](Self::scan_table); `count` is false for a schema probe
    /// that isn't profiled as a scan.
    pub(super) fn scan_table_counted(
        &self,
        table_name: &str,
        alias: Option<&str>,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        count: bool,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> Result<bool, MqdbError> {
        let prefix = alias.unwrap_or(table_name);

        match table_name {
            "blocks" => {
                let columns = block_columns(prefix);
                self.scan_blocks_counted(&columns, hint, zone_filter, count, sink)?;
            }
            "links" => {
                let docs = self.docs();
                let columns = qualified_columns(prefix, LINK_COLUMNS);
                let mut resolver = LinkResolver::new(self);
                let mut global_idx: u32 = 0;
                let zone = ZoneFilter::new(zone_filter, "document_id");

                for (di, doc) in docs.documents.iter().enumerate() {
                    if zone.skips_id(doc) {
                        global_idx += docs.block_len(di) as u32;
                        continue;
                    }

                    let view = self.doc_view(&docs, di)?;
                    let blocks = view.blocks()?;
                    let definitions = definitions(blocks);

                    for (i, block) in blocks.iter().enumerate() {
                        if limits::stop() {
                            return Ok(true);
                        }

                        for [kind, url, text, title] in block_links(block) {
                            // A reference link names a definition instead of a URL.
                            let target = if kind.ends_with("ref") {
                                definitions.get(&url.to_lowercase()).map_or("", |u| u)
                            } else {
                                url
                            };
                            let (target_id, target_anchor) = resolver.resolve(self, di, target)?;
                            let row = Row {
                                columns: Arc::clone(&columns),
                                values: vec![
                                    Value::Int(i64::from(view.doc().id.get())),
                                    Value::Int(i64::from(global_idx) + i as i64),
                                    Value::str(kind),
                                    Value::str(url),
                                    Value::str(text),
                                    Value::str(title),
                                    target_id,
                                    target_anchor,
                                ],
                            };

                            if sink(&row).is_break() {
                                return Ok(true);
                            }
                        }
                    }

                    global_idx += blocks.len() as u32;
                }
            }
            "documents" => {
                let columns = qualified_columns(prefix, DOCUMENT_COLUMNS);
                let zone = ZoneFilter::new(zone_filter, "id");

                for doc in self.docs().documents.iter() {
                    if zone.skips_id(doc) {
                        continue;
                    }

                    let row = Row {
                        columns: Arc::clone(&columns),
                        values: document_values(doc),
                    };

                    if limits::stop() || sink(&row).is_break() {
                        break;
                    }
                }
            }
            other => {
                // A view of the same name wins over a custom table.
                if self.catalog().views.contains_key(other) {
                    return Ok(false);
                }

                let catalog = self.catalog();
                let Some(state) = catalog.tables.get(other) else {
                    return Ok(false);
                };
                let columns = qualified_columns(prefix, &state.columns);
                let keep = referenced_mask(&columns);

                let mut emit = |cells: &Arc<Vec<Cell>>| {
                    let row = Row {
                        columns: Arc::clone(&columns),
                        values: match &keep {
                            Some(keep) => row_values_where(cells, &state.types, keep),
                            None => row_values(cells, &state.types),
                        },
                    };

                    if limits::stop() {
                        return ControlFlow::Break(());
                    }

                    sink(&row)
                };
                let _ = match KeyLookup::plan(state, &columns, zone_filter) {
                    Some(lookup) => lookup
                        .positions(state)
                        .into_iter()
                        .try_for_each(|at| emit(&state.rows[at])),
                    None => state.rows.iter().try_for_each(emit),
                };
            }
        }

        Ok(true)
    }

    pub(super) fn exec_view_query(
        &self,
        name: &str,
        sql_text: &str,
    ) -> Result<QueryOutput, MqdbError> {
        if self.view_stack.borrow().iter().any(|n| n == name) {
            let mut cycle = self.view_stack.borrow().clone();
            cycle.push(name.to_string());
            return Err(MqdbError::SqlExec(format!(
                "circular view reference: {}",
                cycle.join(" -> ")
            )));
        }

        self.view_stack.borrow_mut().push(name.to_string());
        // The view body names columns the outer statement does not.
        // Nor may it call the functions of the application, however it was saved.
        let _columns_scope = ContextScope::enter(|c| {
            c.columns = None;
            c.functions = Default::default();
        });
        let result = (|| {
            let stmt = Parser::parse_sql(&GenericDialect {}, sql_text)
                .map_err(|e| MqdbError::SqlParse(e.to_string()))?
                .into_iter()
                .next()
                .ok_or_else(|| MqdbError::SqlParse("empty view query".into()))?;
            let Statement::Query(query) = &stmt else {
                return Err(MqdbError::SqlExec("view query is not a SELECT".into()));
            };
            let facts = StatementFacts::of(&stmt);
            let _facts_scope = ContextScope::enter(|c| {
                c.needs = c.needs.merge(facts.needs);
                c.has_bm25 |= facts.uses_bm25;
            });
            self.exec_query(query)
        })();
        self.view_stack.borrow_mut().pop();
        result
    }

    fn resolve_view(
        &self,
        name: &str,
        sql_text: &str,
        prefix: &str,
    ) -> Result<Vec<Row>, MqdbError> {
        Ok(into_rows(self.exec_view_query(name, sql_text)?, prefix))
    }
}

/// Which of `columns` the statement mentions; `None` if it may read any.
fn referenced_mask(columns: &Columns) -> Option<Vec<bool>> {
    #[cfg(test)]
    if super::rows::PRUNING_OFF.with(std::cell::Cell::get) {
        return None;
    }

    let referenced = context::with(|c| c.columns.clone())?;

    Some(
        columns
            .iter()
            .map(|c| referenced.contains(c.name().to_ascii_lowercase().as_str()))
            .collect(),
    )
}

/// Drops the columns the statement never mentions, so a join copies fewer values.
pub(super) fn prune_to_referenced(rows: &mut [Row]) {
    let Some(first) = rows.first() else {
        return;
    };
    let Some(mut keep) = referenced_mask(&first.columns) else {
        return;
    };

    if keep.iter().all(|&k| k) || !rows.iter().all(|r| Arc::ptr_eq(&r.columns, &first.columns)) {
        return;
    }

    // A row with no columns would look like a missing schema.
    if !keep.contains(&true) {
        keep[0] = true;
    }

    let columns: Columns = first
        .columns
        .iter()
        .zip(&keep)
        .filter(|&(_, &k)| k)
        .map(|(c, _)| c.clone())
        .collect();
    for row in rows {
        let mut i = 0;
        row.values.retain(|_| {
            i += 1;
            keep[i - 1]
        });
        row.columns = Arc::clone(&columns);
    }
}

fn schema_of(rows: &[Row]) -> Option<Columns> {
    rows.first().map(|r| Arc::clone(&r.columns))
}
