//! Table and view row materialisation with index hints.

use super::analysis::ident_value;
use super::compiled::CompiledExpr;
use super::engine::SqlEngine;
use super::external::resolve_table_function;
use super::join::{
    EMPTY_SCHEMA, Keep, combine_rows, combined_columns, cross_join, into_rows, merge_using,
    natural_keys, output_to_rows, predicate_join, using_predicate,
};
use super::limits;
use super::links::{LinkResolver, definitions};
use super::output::QueryOutput;
use super::parsed::StatementFacts;
use super::plan::zone_map_skip;
use super::profile;
use super::pushdown::Pushdown;
use super::rewrite::fold_constants;
use super::rows::{
    BlockRowBuilder, LINK_COLUMNS, QUERY_COLUMNS, QUERY_NEEDS, block_anchors, block_links,
    cell_value, doc_to_row, qualified_block_columns, qualify_row,
};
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
        let mut rows = if matches!(from[0].relation, TableFactor::UNNEST { .. }) {
            let unit = Row {
                columns: Vec::<String>::new().into(),
                values: vec![],
            };
            unnest_lateral(vec![unit], &from[0].relation, false, None)?
        } else {
            table_rows(0, &from[0].relation, hint, zone_filter)?
        };
        let mut columns = schema_of(&rows).unwrap_or_else(|| self.schema(&from[0].relation));
        for join in &from[0].joins {
            factor_index += 1;

            if matches!(join.relation, TableFactor::UNNEST { .. }) {
                let (outer, constraint) = match &join.join_operator {
                    JoinOperator::Join(c) | JoinOperator::Inner(c) | JoinOperator::CrossJoin(c) => {
                        (false, c)
                    }
                    JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => (true, c),
                    JoinOperator::CrossApply => (false, &JoinConstraint::None),
                    JoinOperator::OuterApply => (true, &JoinConstraint::None),
                    other => {
                        return Err(MqdbError::SqlExec(format!(
                            "unsupported join type with UNNEST: {other:?}"
                        )));
                    }
                };
                let on = match constraint {
                    JoinConstraint::On(on) => {
                        Some(fold_constants(&self.resolve_subqueries(on, None)?))
                    }
                    JoinConstraint::None => None,
                    _ => {
                        return Err(MqdbError::SqlExec(
                            "a join with UNNEST supports only ON".into(),
                        ));
                    }
                };
                rows = unnest_lateral(rows, &join.relation, outer, on.as_ref())?;
                columns = schema_of(&rows).unwrap_or(columns);
                continue;
            }

            EMPTY_SCHEMA.with(|s| s.borrow_mut().take());
            let right = table_rows(factor_index, &join.relation, &IndexHint::FullScan, None)?;
            // A pre-filtered table may be empty but still has columns to NULL-extend.
            let right_cols = schema_of(&right)
                .or_else(|| {
                    pushdown
                        .and_then(|p| p.tables.get(factor_index))
                        .map(|t| Arc::from(t.columns.to_vec()))
                })
                .unwrap_or_else(|| self.schema(&join.relation));
            let (keep, constraint) = match &join.join_operator {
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

            if let Some(keys) = using {
                let keys: Vec<String> = keys;
                let (predicate, pairs) = using_predicate(&keys, &columns, &right_cols)?;
                let joined = predicate_join(rows, &columns, right, &right_cols, &predicate, keep)?;
                (rows, columns) = merge_using(joined, &keys, &pairs, &columns, &right_cols);
            } else if let JoinConstraint::On(on) = constraint {
                let on = fold_constants(&self.resolve_subqueries(on, None)?);
                rows = predicate_join(rows, &columns, right, &right_cols, &on, keep)?;
                columns = combined_columns(&columns, &right_cols);
            } else if keep.left || keep.right {
                return Err(MqdbError::SqlExec("an outer join needs ON or USING".into()));
            } else {
                rows = cross_join(rows, right)?;
                columns = combined_columns(&columns, &right_cols);
            }
        }

        if rows.is_empty() && !from[0].joins.is_empty() {
            EMPTY_SCHEMA.with(|s| *s.borrow_mut() = Some(columns));
        }

        for twj in from.iter().skip(1) {
            for factor in
                std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation))
            {
                factor_index += 1;
                rows = if matches!(factor, TableFactor::UNNEST { .. }) {
                    unnest_lateral(rows, factor, false, None)?
                } else {
                    let right = table_rows(factor_index, factor, &IndexHint::FullScan, None)?;
                    cross_join(rows, right)?
                };
            }
        }

        Ok(rows)
    }

    fn schema(&self, factor: &TableFactor) -> Arc<[String]> {
        if let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = factor
            && let [ident] = name.0.as_slice()
        {
            let table = ident_value(ident).to_lowercase();
            let prefix = alias.as_ref().map_or(table.as_str(), |a| &a.name.value);

            if let Some(columns) = self.static_columns(&table, prefix) {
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

            if table_name == "vector_search" {
                return self.vector_search_rows(func_args, &prefix);
            }

            if table_name == "hybrid_search" {
                return self.hybrid_search_rows(func_args, &prefix);
            }

            if table_name == "export_markdown" {
                return self.export_markdown_rows(func_args, &prefix);
            }

            self.check_files_allowed(&table_name)?;
            return resolve_table_function(&table_name, func_args, &prefix);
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
        columns: &Arc<[String]>,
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
        columns: &Arc<[String]>,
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
        columns: &Arc<[String]>,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        count: bool,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
        counts: (&mut u64, &mut u64, &mut u64),
    ) -> Result<(), MqdbError> {
        let (docs, pruned, emitted) = counts;
        let mut builder = BlockRowBuilder::new(Arc::clone(columns));
        let mut row = builder.scratch();
        let mut global_idx: u32 = 0;

        for i in 0..self.store.documents().len() {
            *docs += 1;
            let doc_len = self.store.doc_block_len(i) as u32;
            // Checked before `doc_view`, so a skipped document is never read.
            if let Some(we) = zone_filter {
                let skip = zone_map_skip(&self.store.documents()[i].zone_maps, we);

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

            let view = self.doc_view(i)?;
            let (doc, blocks, doc_idx) = (view.doc(), view.blocks(), view.index());
            let anchors = if builder.needs_anchor() {
                block_anchors(blocks)
            } else {
                Vec::new()
            };
            let anchor_at = |i: usize| anchors.get(i).map_or("", String::as_str);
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
                    anchor_at(local_i as usize),
                );
                *emitted += 1;
                sink(&row)
            };
            let flow = match hint.resolve(doc_idx) {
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

        if let Some(sql_text) = self.store.views.read().unwrap().get(table_name).cloned() {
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
                let columns = qualified_block_columns(prefix);
                self.scan_blocks_counted(&columns, hint, zone_filter, count, sink)?;
            }
            "links" => {
                let columns: Arc<[String]> = LINK_COLUMNS
                    .iter()
                    .map(|c| format!("{prefix}.{c}"))
                    .collect();
                let mut resolver = LinkResolver::new(self);
                let mut global_idx: u32 = 0;

                for di in 0..self.store.documents().len() {
                    let view = self.doc_view(di)?;
                    let blocks = view.blocks();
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
                for doc in self.store.documents().iter() {
                    if limits::stop() || sink(&qualify_row(doc_to_row(doc), prefix)).is_break() {
                        break;
                    }
                }
            }
            other => {
                // A view of the same name wins over a custom table.
                if self.store.views.read().unwrap().contains_key(other) {
                    return Ok(false);
                }

                let guard = self.store.custom_tables.read().unwrap();
                let Some(state) = guard.get(other) else {
                    return Ok(false);
                };
                for row_vals in &state.rows {
                    let row = qualify_row(
                        Row {
                            columns: state.columns.clone().into(),
                            values: row_vals.iter().map(cell_value).collect(),
                        },
                        prefix,
                    );
                    if limits::stop() || sink(&row).is_break() {
                        break;
                    }
                }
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
        let outer_needs = QUERY_NEEDS.with(std::cell::Cell::get);
        // The view body names columns the outer statement does not.
        let outer_columns = QUERY_COLUMNS.with(|c| c.replace(None));
        let result = (|| {
            let stmt = Parser::parse_sql(&GenericDialect {}, sql_text)
                .map_err(|e| MqdbError::SqlParse(e.to_string()))?
                .into_iter()
                .next()
                .ok_or_else(|| MqdbError::SqlParse("empty view query".into()))?;
            let Statement::Query(query) = &stmt else {
                return Err(MqdbError::SqlExec("view query is not a SELECT".into()));
            };
            let view_needs = StatementFacts::of(&stmt).needs;
            QUERY_NEEDS.with(|c| c.set(outer_needs.merge(view_needs)));
            self.exec_query(query)
        })();
        QUERY_NEEDS.with(|c| c.set(outer_needs));
        QUERY_COLUMNS.with(|c| *c.borrow_mut() = outer_columns);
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

/// `UNNEST`: one row per array element, shorter arrays padded with NULL.
/// `outer` keeps a row whose arrays are all empty.
fn unnest_lateral(
    rows: Vec<Row>,
    factor: &TableFactor,
    outer: bool,
    on: Option<&Expr>,
) -> Result<Vec<Row>, MqdbError> {
    let TableFactor::UNNEST {
        alias,
        array_exprs,
        with_offset,
        with_ordinality,
        with_offset_alias,
    } = factor
    else {
        unreachable!("caller checked UNNEST");
    };
    let prefix = alias.as_ref().map_or("unnest", |a| a.name.value.as_str());
    let mut names: Vec<String> = match alias {
        Some(a) if !a.columns.is_empty() => {
            a.columns.iter().map(|c| c.name.value.clone()).collect()
        }
        _ if array_exprs.len() == 1 => vec!["unnest".to_string()],
        _ => (1..=array_exprs.len())
            .map(|i| format!("unnest{i}"))
            .collect(),
    };
    let numbered = *with_ordinality || *with_offset;

    if numbered && names.len() == array_exprs.len() {
        names.push(match with_offset_alias {
            Some(a) => a.value.clone(),
            None if *with_offset => "offset".to_string(),
            None => "ordinality".to_string(),
        });
    }

    let expected = array_exprs.len() + usize::from(numbered);

    if names.len() != expected {
        return Err(MqdbError::SqlExec(format!(
            "UNNEST alias names {} columns but produces {expected}",
            names.len()
        )));
    }

    let element_columns: Arc<[String]> = names.iter().map(|n| format!("{prefix}.{n}")).collect();
    let Some(first) = rows.first() else {
        return Ok(rows);
    };
    let left_columns = Arc::clone(&first.columns);
    let compiled: Vec<CompiledExpr> = array_exprs
        .iter()
        .map(|e| CompiledExpr::new(e, &left_columns))
        .collect();

    let predicate =
        on.map(|e| CompiledExpr::new(e, &combined_columns(&left_columns, &element_columns)));
    let mut out = Vec::new();

    for row in &rows {
        limits::check()?;
        let before = out.len();
        let arrays = compiled
            .iter()
            .map(|e| json_array_elements(&e.eval(row)))
            .collect::<Result<Vec<_>, _>>()?;
        let len = arrays.iter().map(Vec::len).max().unwrap_or(0);

        for i in 0..len {
            let mut values: Vec<Value> = arrays
                .iter()
                .map(|a| a.get(i).cloned().unwrap_or(Value::Null))
                .collect();
            if numbered {
                values.push(Value::Int(i as i64 + i64::from(!*with_offset)));
            }

            let combined = combine_rows(
                row,
                &Row {
                    columns: Arc::clone(&element_columns),
                    values,
                },
            );
            if predicate.as_ref().is_none_or(|p| p.is_truthy(&combined)) {
                out.push(combined);
                limits::check_rows(out.len())?;
            }
        }

        if outer && out.len() == before {
            out.push(combine_rows(
                row,
                &Row {
                    columns: Arc::clone(&element_columns),
                    values: vec![Value::Null; element_columns.len()],
                },
            ));
        }
    }

    Ok(out)
}

fn json_array_elements(v: &Value) -> Result<Vec<Value>, MqdbError> {
    let text = match v {
        Value::Null => return Ok(Vec::new()),
        Value::Str(s) => s,
        other => {
            return Err(MqdbError::SqlExec(format!(
                "UNNEST expects a JSON array, got {}",
                other.display()
            )));
        }
    };
    let parsed: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| MqdbError::SqlExec(format!("UNNEST expects a JSON array, got '{text}'")))?;
    let serde_json::Value::Array(items) = parsed else {
        return Err(MqdbError::SqlExec(format!(
            "UNNEST expects a JSON array, got '{text}'"
        )));
    };
    Ok(items
        .into_iter()
        .map(|item| match item {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(b),
            serde_json::Value::Number(n) => n
                .as_i64()
                .map(Value::Int)
                .unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN))),
            serde_json::Value::String(s) => Value::str(s),
            nested => Value::str(nested.to_string()),
        })
        .collect())
}

/// Drops the columns the statement never mentions, so a join copies fewer values.
pub(super) fn prune_to_referenced(rows: &mut [Row]) {
    #[cfg(test)]
    if super::rows::PRUNING_OFF.with(std::cell::Cell::get) {
        return;
    }

    let Some(referenced) = QUERY_COLUMNS.with(|c| c.borrow().clone()) else {
        return;
    };
    let Some(first) = rows.first() else {
        return;
    };
    let mut keep: Vec<bool> = first
        .columns
        .iter()
        .map(|c| {
            referenced.contains(
                c.rsplit('.')
                    .next()
                    .unwrap_or(c)
                    .to_ascii_lowercase()
                    .as_str(),
            )
        })
        .collect();
    if keep.iter().all(|&k| k) || !rows.iter().all(|r| Arc::ptr_eq(&r.columns, &first.columns)) {
        return;
    }

    // A row with no columns would look like a missing schema.
    if !keep.contains(&true) {
        keep[0] = true;
    }

    let columns: Arc<[String]> = first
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

fn schema_of(rows: &[Row]) -> Option<Arc<[String]>> {
    rows.first().map(|r| Arc::clone(&r.columns))
}
