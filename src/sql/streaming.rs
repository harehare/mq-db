//! Equi-joins and limited scans run without holding the joined rows.

use super::aggregate::{
    AggPlan, Aggregator, Projector, group_by_of, group_keys, has_aggregate, projection_columns,
    resolve_order_expr_alias,
};
use super::analysis::value_to_expr;
use super::analysis::{
    expr_has_subquery, ident_value, validate_expr_columns, validate_projection_columns,
};
use super::column::ColumnRef;
use super::column::Columns;
use super::compiled::CompiledExpr;
use super::engine::SqlEngine;
use super::expand::is_expansion;
use super::external::table_factor_ident;
use super::join::HashProbe;
use super::limits;
use super::output::QueryOutput;
use super::plan::{equi_join_keys, flatten_and_conjuncts};
use super::profile;
use super::pushdown::{Pushdown, plain_table};
use super::query::project_ranked;
use super::result_ops::{TopK, limit_offset_counts};
use super::rewrite::fold_constants;
use super::scan::prune_to_referenced;
use super::value::{Row, Value, ValueKey, row_key};
use super::volatile::sorts_by_volatile_output;
use crate::MqdbError;
use crate::indexes::IndexHint;
use sqlparser::ast::{
    BinaryOperator, Expr, Ident, JoinConstraint, JoinOperator, OrderBy, OrderByExpr, OrderByKind,
    Select, TableFactor, TableWithJoins,
};
use std::ops::ControlFlow;
use std::sync::Arc;

/// The columns [`prune_to_referenced`] leaves of `columns`.
fn pruned(columns: Columns) -> Columns {
    let mut sample = [Row {
        values: vec![Value::Null; columns.len()],
        columns,
    }];
    prune_to_referenced(&mut sample);
    let [row] = sample;

    row.columns
}

struct StreamedJoin<'q> {
    relation: &'q TableFactor,
    on: Expr,
    outer: bool,
}

/// What can be told from the statement before any row is read.
struct Shape<'q> {
    table: String,
    alias: Option<&'q str>,
    joins: Vec<StreamedJoin<'q>>,
    grouped: bool,
    /// An `ORDER BY` whose `LIMIT` lets only the best rows be held.
    best_only: bool,
}

/// Reads the right side of a join with `blocks` a document at a time, so that a
/// `LIMIT` leaves the other documents unread.
struct BlockLookup {
    alias: String,
    /// Where the left row holds the document id.
    at: usize,
    loaded: rustc_hash::FxHashSet<i64>,
}

impl BlockLookup {
    /// The blocks of the document `row` joins to, unless already given.
    fn fetch(&mut self, engine: &SqlEngine, row: &Row) -> Result<Vec<Row>, MqdbError> {
        let Some(&Value::Int(id)) = row.values.get(self.at) else {
            return Ok(Vec::new());
        };

        if !self.loaded.insert(id) {
            return Ok(Vec::new());
        }

        let one_document = Expr::BinaryOp {
            left: Box::new(Expr::Identifier(Ident::new("document_id"))),
            op: BinaryOperator::Eq,
            right: Box::new(value_to_expr(&Value::Int(id))),
        };
        let mut rows = Vec::new();
        engine.scan_table_counted(
            "blocks",
            Some(&self.alias),
            &IndexHint::FullScan,
            Some(&one_document),
            false,
            &mut |row| {
                rows.push(row.clone());
                ControlFlow::Continue(())
            },
        )?;
        prune_to_referenced(&mut rows);

        Ok(rows)
    }
}

struct Stage<'e> {
    probe: HashProbe<'e>,
    lookup: Option<BlockLookup>,
    /// Rows it has made.
    produced: usize,
}

/// Feeds `row` through each join in turn, ending at `emit`. If `limited`, stops
/// once a join has made more rows than allowed, which its `produced` then tells.
fn probe_chain(
    engine: &SqlEngine,
    stages: &mut [Stage],
    row: &Row,
    limited: bool,
    failed: &mut Option<MqdbError>,
    emit: &mut dyn FnMut(&Row) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let Some((stage, rest)) = stages.split_first_mut() else {
        return emit(row);
    };
    let Stage {
        probe,
        lookup,
        produced,
    } = stage;

    if let Some(lookup) = lookup {
        match lookup.fetch(engine, row) {
            Ok(rows) => probe.extend(rows),
            Err(e) => {
                *failed = Some(e);
                return ControlFlow::Break(());
            }
        }
    }

    probe.probe(row, &mut |joined| {
        *produced += 1;

        if limited && limits::check_rows(*produced).is_err() {
            return ControlFlow::Break(());
        }

        probe_chain(engine, rest, joined, limited, failed, emit)
    })
}

/// Where the rows that pass `WHERE` go.
enum Sink<'p> {
    Groups(Aggregator<'p>),
    Best(TopK<'p>),
    Rows {
        seen: Option<rustc_hash::FxHashSet<Vec<ValueKey>>>,
        out: Vec<Vec<Value>>,
        passed: usize,
    },
}

/// The `OFFSET` and `LIMIT` of a query, as row counts.
#[derive(Clone, Copy)]
struct RowRange {
    skip: usize,
    /// Rows to make before stopping: the skipped and the taken ones.
    keep: Option<usize>,
}

impl Sink<'_> {
    /// Takes `row`; `Break` once no further row is wanted. `cap` bounds the rows
    /// held, which joins can multiply past the limit.
    fn offer(
        &mut self,
        row: &Row,
        projector: &Projector,
        range: RowRange,
        cap: bool,
    ) -> Result<ControlFlow<()>, MqdbError> {
        match self {
            Sink::Groups(agg) => agg.push(row),
            Sink::Best(top) => top.offer(row),
            Sink::Rows { seen, out, passed } => {
                let cells = match seen {
                    Some(seen) => {
                        let cells = projector.project(row);

                        if !seen.insert(row_key(&cells)) {
                            return Ok(ControlFlow::Continue(()));
                        }

                        Some(cells)
                    }
                    None => None,
                };
                *passed += 1;

                if *passed > range.skip {
                    out.push(cells.unwrap_or_else(|| projector.project(row)));

                    if cap {
                        limits::check_rows(out.len())?;
                    }
                }

                if range.keep.is_some_and(|n| *passed >= n) {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }

        Ok(ControlFlow::Continue(()))
    }
}

impl SqlEngine<'_> {
    /// Runs equi-joins without holding the joined rows: each goes on to the
    /// aggregate, the best rows or the output as it is made. Also runs a query of
    /// one custom table, and a `LIMIT` of any. `None` falls back to materialising.
    pub(super) fn select_streaming(
        &self,
        select: &Select,
        pushdown: Option<&Pushdown>,
        order_by: &Option<OrderBy>,
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<Option<QueryOutput>, MqdbError> {
        let (skip, take) = limit_offset_counts(limit, offset);
        let range = RowRange {
            skip,
            keep: take.map(|t| t.saturating_add(skip)),
        };
        let Some(shape) = self.streaming_shape(select, order_by, range)? else {
            return Ok(None);
        };
        let Some(base_columns) = self.first_row_columns(&shape.table, shape.alias)? else {
            return Ok(None);
        };
        // Only narrows the base scan: `emit` applies the whole WHERE.
        let base = pushdown.and_then(|p| p.tables.first());
        let base_hint = match base {
            Some(t) => self.pushed_hint_with(t, false)?,
            None => IndexHint::FullScan,
        };
        let base_filter = match base {
            Some(t) => t.filter.as_ref(),
            None => select.selection.as_ref().filter(|_| shape.joins.is_empty()),
        };
        let reads_all = shape.grouped || shape.best_only || range.keep.is_none();
        let lookup_base = (!reads_all).then_some(shape.table.as_str());
        let Some((mut stages, columns)) =
            self.join_stages(&shape.joins, base_columns, pushdown, lookup_base)?
        else {
            return Ok(None);
        };

        let filter = match &select.selection {
            Some(we) => Some(fold_constants(&self.resolve_subqueries(we, None)?)),
            None => None,
        };
        let predicate = filter.as_ref().map(|e| CompiledExpr::new(e, &columns));
        let validate = || {
            select
                .selection
                .as_ref()
                .map_or(Ok(()), |we| validate_expr_columns(we, &columns))
                .and_then(|()| validate_projection_columns(&select.projection, &columns))
        };
        let group_by_exprs = group_keys(select, &columns);
        let plan = match shape.grouped {
            true => {
                validate()?;

                for e in &group_by_exprs {
                    validate_expr_columns(e, &columns)?;
                }

                Some(AggPlan::new(select, &group_by_exprs, order_by, &columns)?)
            }
            false => None,
        };

        // Without WHERE a table's length answers `count(*)` unread.
        if let Some(plan) = &plan
            && select.selection.is_none()
            && shape.joins.is_empty()
            && let Some(state) = self.catalog().tables.get(&shape.table)
        {
            let mut agg = plan.aggregator();
            let timer = profile::Timer::start();
            let rows = state.rows.len();

            if agg.count_rows(rows) {
                timer.finish("scan", rows as u64, || "row count only".to_string());
                return agg.finish(limit, offset).map(Some);
            }
        }

        let resolved_order: Vec<OrderByExpr> = match order_by.as_ref().map(|o| &o.kind) {
            Some(OrderByKind::Expressions(exprs)) if shape.best_only => exprs
                .iter()
                .map(|oe| OrderByExpr {
                    expr: resolve_order_expr_alias(&oe.expr, &select.projection),
                    ..oe.clone()
                })
                .collect(),
            _ => Vec::new(),
        };
        let projector = Projector::new(&select.projection, &columns);
        let mut sink = match (&plan, range.keep) {
            (Some(plan), _) => Sink::Groups(plan.aggregator()),
            (None, Some(keep)) if shape.best_only => {
                for oe in &resolved_order {
                    validate_expr_columns(&oe.expr, &columns)?;
                }

                Sink::Best(TopK::new(&resolved_order, &columns, keep))
            }
            (None, _) => Sink::Rows {
                seen: select.distinct.is_some().then(Default::default),
                out: Vec::new(),
                passed: 0,
            },
        };
        let joined = !stages.is_empty();
        let mut joined_any = false;
        let mut invalid = None;
        let mut capped = Ok(());
        let (mut produced, mut matched) = (0usize, 0u64);
        let filter_timer = profile::Timer::start();
        let mut emit = |row: &Row| {
            if !joined_any {
                joined_any = true;

                if let Err(e) = validate() {
                    invalid = Some(e);
                    return ControlFlow::Break(());
                }
            }

            produced += 1;

            if predicate.as_ref().is_some_and(|p| !p.is_truthy(row)) {
                return ControlFlow::Continue(());
            }

            matched += 1;

            sink.offer(row, &projector, range, joined)
                .unwrap_or_else(|e| {
                    capped = Err(e);
                    ControlFlow::Break(())
                })
        };
        let mut lookup_failed = None;
        // Joined rows count against the limit, held or not. A `LIMIT` alone holds
        // only what it returns.
        let mut drive = |row: &Row| {
            if limits::stop() {
                return ControlFlow::Break(());
            }

            probe_chain(
                self,
                &mut stages,
                row,
                reads_all,
                &mut lookup_failed,
                &mut emit,
            )
        };
        // Reading every row anyway, so read only those the pushed filter keeps.
        match base.and_then(|t| Some((t, t.filter.as_ref()?))) {
            Some((table, filter)) if reads_all => {
                let _ = self
                    .pushed_rows(table, filter)?
                    .iter()
                    .try_for_each(&mut drive);
            }
            _ => {
                self.scan_table(
                    &shape.table,
                    shape.alias,
                    &base_hint,
                    base_filter,
                    &mut drive,
                )?;
            }
        }
        if let Some(e) = invalid.or(lookup_failed) {
            return Err(e);
        }

        if reads_all {
            for stage in &stages {
                limits::check_rows(stage.produced)?;
            }
        }
        capped?;
        limits::check()?;

        if !joined_any {
            // Under a `LIMIT` alone the fallback names the columns.
            if !reads_all {
                return Ok(None);
            }

            validate()?;
        }

        if predicate.is_some() {
            filter_timer.finish("filter", matched, || format!("{produced} in, streamed"));
        }

        let timer = profile::Timer::start();
        let out = match sink {
            Sink::Groups(agg) => agg.finish(limit, offset),
            Sink::Best(top) => Ok(project_ranked(select, top, limit, offset, &columns)),
            Sink::Rows { out, .. } => Ok(QueryOutput {
                columns: projection_columns(&select.projection, &columns),
                rows: out,
            }),
        }?;
        timer.finish("project", out.rows.len() as u64, String::new);
        Ok(Some(out))
    }

    /// `None` if streaming cannot run `select`, or would gain nothing.
    fn streaming_shape<'q>(
        &self,
        select: &'q Select,
        order_by: &Option<OrderBy>,
        range: RowRange,
    ) -> Result<Option<Shape<'q>>, MqdbError> {
        if range.keep == Some(0) {
            return Ok(None);
        }
        let [twj] = select.from.as_slice() else {
            return Ok(None);
        };
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &twj.relation
        else {
            return Ok(None);
        };
        let [ident] = name.0.as_slice() else {
            return Ok(None);
        };
        let table = ident_value(ident).to_lowercase();
        let grouped = !group_by_of(select).is_empty() || has_aggregate(&select.projection);
        // Sorting every row needs them all.
        let sorts_all = order_by.is_some() && !grouped;
        let best_only = sorts_all
            && range.keep.is_some()
            && select.distinct.is_none()
            && !sorts_by_volatile_output(select, order_by);
        // Alone, only a custom table gains from streaming more than a `LIMIT`.
        if twj.joins.is_empty()
            && (order_by.is_some() || grouped || range.keep.is_none())
            && !self.catalog().tables.contains_key(&table)
        {
            return Ok(None);
        }
        if self.names_cte(&table)
            || (sorts_all && !best_only)
            || (!grouped && select.having.is_some())
            || select.selection.as_ref().is_some_and(expr_has_subquery)
        {
            return Ok(None);
        }
        let Some(joins) = self.equi_joins(twj, &select.from)? else {
            return Ok(None);
        };

        Ok(Some(Shape {
            table,
            alias: alias.as_ref().map(|a| a.name.value.as_str()),
            joins,
            grouped,
            best_only,
        }))
    }

    /// The joins of `twj`, if each is an inner or left join of a table on an equality.
    fn equi_joins<'q>(
        &self,
        twj: &'q TableWithJoins,
        from: &[TableWithJoins],
    ) -> Result<Option<Vec<StreamedJoin<'q>>>, MqdbError> {
        let mut joins = Vec::with_capacity(twj.joins.len());

        for join in &twj.joins {
            let (on, outer) = match &join.join_operator {
                JoinOperator::Inner(JoinConstraint::On(on))
                | JoinOperator::Join(JoinConstraint::On(on)) => (on, false),
                JoinOperator::Left(JoinConstraint::On(on))
                | JoinOperator::LeftOuter(JoinConstraint::On(on)) => (on, true),
                _ => return Ok(None),
            };
            // An expansion needs its left row, which a hashed side never sees.
            if !matches!(join.relation, TableFactor::Table { .. }) || is_expansion(&join.relation) {
                return Ok(None);
            }

            let on = self.resolve_on(on, from)?;
            let equates = flatten_and_conjuncts(&on).iter().any(|c| {
                matches!(
                    c,
                    Expr::BinaryOp {
                        op: BinaryOperator::Eq,
                        ..
                    }
                )
            });
            if !equates {
                return Ok(None);
            }

            joins.push(StreamedJoin {
                relation: &join.relation,
                on,
                outer,
            });
        }

        Ok(Some(joins))
    }

    /// The columns of `table`, or `None` if it has no row to take them from.
    fn first_row_columns(
        &self,
        table: &str,
        alias: Option<&str>,
    ) -> Result<Option<Columns>, MqdbError> {
        let mut columns = None;
        self.scan_table_counted(
            table,
            alias,
            &IndexHint::FullScan,
            None,
            false,
            &mut |row| {
                columns = Some(Arc::clone(&row.columns));
                ControlFlow::Break(())
            },
        )?;

        Ok(columns)
    }

    /// Hashes the right side of each join, with the columns of the joined row.
    fn join_stages<'e>(
        &self,
        joins: &'e [StreamedJoin],
        mut columns: Columns,
        pushdown: Option<&Pushdown>,
        lookup_base: Option<&str>,
    ) -> Result<Option<(Vec<Stage<'e>>, Columns)>, MqdbError> {
        let mut stages = Vec::with_capacity(joins.len());

        for (
            i,
            StreamedJoin {
                relation,
                on,
                outer,
            },
        ) in joins.iter().enumerate()
        {
            // A CTE's rows can only be taken once, so leave them to the fallback.
            if table_factor_ident(relation).is_some_and(|n| self.names_cte(&n)) {
                return Ok(None);
            }
            let pushed = pushdown.and_then(|p| p.tables.get(i + 1));
            let filtered = pushed.and_then(|t| Some((t, t.filter.as_ref()?)));
            let lookup = match lookup_base {
                Some(base) if joins.len() == 1 && filtered.is_none() => {
                    self.block_lookup(base, relation, on, &columns)
                }
                _ => None,
            };
            let mut right = match filtered {
                Some((table, filter)) => self.pushed_rows(table, filter)?,
                None if lookup.is_some() => Vec::new(),
                None => self.materialise_from_with_hint(
                    &[TableWithJoins {
                        relation: (*relation).clone(),
                        joins: Vec::new(),
                    }],
                    &IndexHint::FullScan,
                    None,
                    None,
                )?,
            };
            // A pushed filter may empty the right side; its planned schema remains.
            let Some(right_cols) = right
                .first()
                .map(|r| Arc::clone(&r.columns))
                .or_else(|| pushed.map(|t| t.columns.clone()))
                .or_else(|| {
                    let lookup = lookup.as_ref()?;
                    self.static_columns("blocks", &lookup.alias)
                })
            else {
                return Ok(None);
            };
            prune_to_referenced(&mut right);
            let right_cols = match &lookup {
                Some(_) => pruned(right_cols),
                None => right.first().map_or(right_cols, |r| Arc::clone(&r.columns)),
            };
            let keys = equi_join_keys(on, &columns, &right_cols);

            if keys.is_empty() {
                return Ok(None);
            }

            let probe = HashProbe::new(&columns, right, &right_cols, &keys, on, *outer);
            columns = Arc::clone(probe.columns());
            validate_expr_columns(on, &columns)?;
            stages.push(Stage {
                probe,
                lookup,
                produced: 0,
            });
        }

        Ok(Some((stages, columns)))
    }

    /// `Some` if `on` joins `blocks` to the document id of the `base` table.
    fn block_lookup(
        &self,
        base: &str,
        relation: &TableFactor,
        on: &Expr,
        left: &Columns,
    ) -> Option<BlockLookup> {
        let (table, alias) = plain_table(relation)?;
        let id = match base {
            "documents" => "id",
            "blocks" | "links" => "document_id",
            _ => return None,
        };

        if table != "blocks" {
            return None;
        }

        let right = self.static_columns(&table, &alias)?;
        let at = equi_join_keys(on, left, &right)
            .into_iter()
            .find_map(|(l, r)| {
                let at = ColumnRef::of(l)?.find(left)?;
                let joins_document = ColumnRef::of(r)?
                    .find(&right)
                    .is_some_and(|i| right[i].is_named("document_id"));

                (joins_document && left[at].is_named(id)).then_some(at)
            })?;

        Some(BlockLookup {
            alias,
            at,
            loaded: Default::default(),
        })
    }

    fn names_cte(&self, name: &str) -> bool {
        self.cte_scopes
            .borrow()
            .iter()
            .any(|scope| scope.contains_key(name))
    }
}
