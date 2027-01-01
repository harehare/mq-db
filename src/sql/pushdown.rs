//! Pre-filtering joined tables by the `WHERE` conjuncts that name only them.
//! The whole `WHERE` still runs after the join, so this only drops rows.

use super::aggregate::{group_by_of, has_aggregate, projection_col_name};
use super::analysis::ident_value;
use super::column::{Column, ColumnRef, Columns, qualified_columns};
use super::compiled::{CompiledExpr, columns_read};
use super::engine::SqlEngine;
use super::equality::{Equalities, OnConjunct, Operand};
use super::limits;
use super::plan::{ZoneFilter, candidate_hints_for_where, flatten_and_conjuncts};
use super::query::int_expr;
use super::rewrite::fold_constants;
use super::rows::{DocumentColumn, LINK_COLUMNS, ReadColumns, block_columns};
use super::scan::referenced_mask;
use super::value::{Row, Value};
use super::window::has_window_or_qualify;
use crate::MqdbError;
use crate::document::Document;
use crate::indexes::IndexHint;
use sqlparser::ast::{
    BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident,
    InTarget, JoinConstraint, JoinOperator, Query, Select, SelectItem, SetExpr, TableFactor,
    TableWithJoins, WildcardAdditionalOptions, visit_expressions_mut,
};
use std::ops::ControlFlow;
use std::sync::Arc;

/// Integer columns of the built-in tables, which compare without coercion.
const INT_COLUMNS: [(&str, &str); 11] = [
    ("blocks", "id"),
    ("blocks", "document_id"),
    ("blocks", "pre"),
    ("blocks", "post"),
    ("blocks", "depth"),
    ("documents", "id"),
    ("documents", "block_count"),
    ("documents", "max_heading_depth"),
    ("links", "document_id"),
    ("links", "block_id"),
    ("links", "target_document_id"),
];

/// Per table, in `FROM` then `JOIN` order.
pub(super) struct Pushdown {
    pub(super) tables: Vec<PushedTable>,
    /// Columns of the joined row, for when pre-filtering leaves none.
    pub(super) columns: Vec<Column>,
}

pub(super) struct PushedTable {
    pub(super) name: String,
    pub(super) alias: String,
    pub(super) columns: Columns,
    pub(super) filter: Option<Expr>,
}

const MAX_DOCUMENT_IDS: usize = 100;

fn add_conjunct(filter: &mut Option<Expr>, conjunct: Expr) {
    *filter = Some(match filter.take() {
        Some(prev) => Expr::BinaryOp {
            left: Box::new(prev),
            op: BinaryOperator::And,
            right: Box::new(conjunct),
        },
        None => conjunct,
    });
}

/// Table name of a plain `name [AS alias]` factor.
pub(super) fn plain_table(factor: &TableFactor) -> Option<(String, String)> {
    let TableFactor::Table {
        name,
        alias,
        args: None,
        ..
    } = factor
    else {
        return None;
    };
    let [ident] = name.0.as_slice() else {
        return None;
    };
    let table = ident_value(ident).to_lowercase();
    let alias = alias
        .as_ref()
        .map_or_else(|| table.clone(), |a| a.name.value.clone());
    Some((table, alias))
}

/// Column names `expr` reads, or `false` if it may not be run early: only
/// pure, subquery-free forms qualify.
fn pushable_columns<'e>(expr: &'e Expr, out: &mut Vec<ColumnRef<'e>>) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => out.extend(ColumnRef::of(expr)),
        Expr::Value(_) => {}
        Expr::Nested(e) | Expr::IsNull(e) | Expr::IsNotNull(e) | Expr::UnaryOp { expr: e, .. } => {
            return pushable_columns(e, out);
        }
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
                | BinaryOperator::And
                | BinaryOperator::Or
                | BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::StringConcat,
            right,
        } => return pushable_columns(left, out) && pushable_columns(right, out),
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } => {
            return pushable_columns(expr, out) && list.iter().all(|e| pushable_columns(e, out));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            return [expr, low, high]
                .into_iter()
                .all(|e| pushable_columns(e, out));
        }
        Expr::Like {
            expr,
            pattern,
            escape_char,
            ..
        }
        | Expr::ILike {
            expr,
            pattern,
            escape_char,
            ..
        } => {
            return [expr, pattern]
                .into_iter()
                .chain(escape_char)
                .all(|e| pushable_columns(e, out));
        }
        Expr::Function(f) => return pushable_function(f, out),
        Expr::Trim {
            expr,
            trim_where: None,
            trim_what: None,
            trim_characters: None,
        } => return pushable_columns(expr, out),
        _ => return false,
    }

    true
}

/// Row-local scalar functions: no state, no clock, no randomness.
const PURE_FUNCTIONS: [&str; 5] = ["lower", "upper", "length", "abs", "trim"];

fn pushable_function<'e>(f: &'e Function, out: &mut Vec<ColumnRef<'e>>) -> bool {
    let [name] = f.name.0.as_slice() else {
        return false;
    };
    let name = ident_value(name).to_lowercase();
    if !PURE_FUNCTIONS.contains(&name.as_str())
        || f.over.is_some()
        || f.filter.is_some()
        || !f.within_group.is_empty()
        || !matches!(f.parameters, FunctionArguments::None)
    {
        return false;
    }
    let FunctionArguments::List(list) = &f.args else {
        return false;
    };
    list.duplicate_treatment.is_none()
        && list.clauses.is_empty()
        && list.args.iter().all(|a| match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => pushable_columns(e, out),
            _ => false,
        })
}

/// Each output column of `select`, with the column of `base` it copies, if it
/// only copies one.
fn view_outputs(select: &Select, base: &[Column]) -> Option<Vec<(String, Option<Expr>)>> {
    if let [SelectItem::Wildcard(options)] = select.projection.as_slice() {
        let plain = *options == WildcardAdditionalOptions::default();

        return plain.then(|| {
            base.iter()
                .map(|c| {
                    let name = c.name().to_string();
                    (name.clone(), Some(Expr::Identifier(Ident::new(name))))
                })
                .collect()
        });
    }

    let copied = |e: &Expr| {
        ColumnRef::of(e)
            .and_then(|c| c.find(base))
            .map(|_| e.clone())
    };

    select
        .projection
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item
            else {
                return None;
            };

            // Named as the executor does, or a repeated name goes unseen.
            Some((projection_col_name(item, i), copied(expr)))
        })
        .collect()
}

struct Factor<'q> {
    relation: &'q TableFactor,
    /// Whether a `LEFT JOIN` may NULL-extend it.
    nullable: bool,
}

struct JoinOn<'q> {
    /// The index of the factor the join adds.
    table: usize,
    on: &'q Expr,
    inner: bool,
}

/// The tables of a `FROM` and the conditions that join them.
struct Factors<'q> {
    factors: Vec<Factor<'q>>,
    ons: Vec<JoinOn<'q>>,
}

impl<'q> Factors<'q> {
    /// `None` for a join no filter can be moved through.
    fn of(first: &'q TableWithJoins, rest: &'q [TableWithJoins]) -> Option<Self> {
        let plain = |relation| Factor {
            relation,
            nullable: false,
        };
        let mut factors = vec![plain(&first.relation)];
        let mut ons = Vec::new();

        for join in &first.joins {
            let table = factors.len();
            let nullable = match &join.join_operator {
                JoinOperator::Inner(JoinConstraint::On(on))
                | JoinOperator::Join(JoinConstraint::On(on)) => {
                    ons.push(JoinOn {
                        table,
                        on,
                        inner: true,
                    });
                    false
                }
                JoinOperator::CrossJoin(JoinConstraint::None) => false,
                JoinOperator::Left(JoinConstraint::On(on))
                | JoinOperator::LeftOuter(JoinConstraint::On(on)) => {
                    ons.push(JoinOn {
                        table,
                        on,
                        inner: false,
                    });
                    true
                }
                _ => return None,
            };
            factors.push(Factor {
                relation: &join.relation,
                nullable,
            });
        }

        for twj in rest {
            if !twj.joins.is_empty() {
                return None;
            }

            factors.push(plain(&twj.relation));
        }

        Some(Self { factors, ons })
    }
}

impl SqlEngine<'_> {
    /// A view's `query` with the conjuncts of `filter` it can apply itself, so that
    /// indexes and zone maps serve them; the caller still applies all of `filter`.
    /// `None` unless filtering first gives the same rows.
    pub(super) fn narrowed_view(
        &self,
        query: &Query,
        prefix: &str,
        filter: &Expr,
    ) -> Option<Query> {
        let (select, base) = self.row_by_row_select(query)?;
        let outputs = view_outputs(select, &base)?;
        let columns = qualified_columns(prefix, outputs.iter().map(|(name, _)| name.as_str()));
        let source_of = |column: &ColumnRef| {
            let at = column.find(&columns)?;
            let named_once = columns.iter().filter(|c| c.is_named(column.name)).count() == 1;
            outputs[at].1.as_ref().filter(|_| named_once)
        };
        let mut narrowed = query.clone();
        let SetExpr::Select(body) = narrowed.body.as_mut() else {
            return None;
        };
        let mut added = false;

        for conjunct in flatten_and_conjuncts(filter) {
            let mut conjunct = fold_constants(conjunct);
            let mut names = Vec::new();

            if !pushable_columns(&conjunct, &mut names)
                || names.is_empty()
                || !names.iter().all(|n| source_of(n).is_some())
            {
                continue;
            }

            let _ = visit_expressions_mut(&mut conjunct, |e| {
                if let Some(source) = ColumnRef::of(e).and_then(|c| source_of(&c)) {
                    *e = source.clone();
                }

                ControlFlow::<()>::Continue(())
            });
            add_conjunct(&mut body.selection, conjunct);
            added = true;
        }

        added.then_some(narrowed)
    }

    /// The `SELECT` of `query` and its table's columns, if each row of the table
    /// gives at most one row of the result, whatever the other rows are.
    fn row_by_row_select<'q>(&self, query: &'q Query) -> Option<(&'q Select, Columns)> {
        let SetExpr::Select(select) = query.body.as_ref() else {
            return None;
        };
        let [from] = select.from.as_slice() else {
            return None;
        };
        let row_by_row = query.with.is_none()
            && query.limit_clause.is_none()
            && query.fetch.is_none()
            && select.distinct.is_none()
            && select.top.is_none()
            && select.having.is_none()
            && from.joins.is_empty()
            && group_by_of(select).is_empty()
            && !has_aggregate(&select.projection)
            && !has_window_or_qualify(select, &query.order_by);

        if !row_by_row {
            return None;
        }

        let (name, alias) = plain_table(&from.relation)?;

        Some((select, self.static_columns(&name, &alias)?))
    }

    /// `None` unless every table has a schema known before scanning and
    /// something can be pushed.
    pub(super) fn plan_pushdown(
        &self,
        from: &[TableWithJoins],
        selection: Option<&Expr>,
    ) -> Option<Pushdown> {
        let (first, rest) = from.split_first()?;

        if first.joins.is_empty() && rest.is_empty() {
            return None;
        }

        let Factors { factors, ons } = Factors::of(first, rest)?;

        let mut tables: Vec<PushedTable> = Vec::with_capacity(factors.len());

        for Factor { relation, .. } in &factors {
            let (name, alias) = plain_table(relation)?;

            if tables.iter().any(|t| t.alias.eq_ignore_ascii_case(&alias)) {
                return None;
            }

            let columns = self.static_columns(&name, &alias)?;
            tables.push(PushedTable {
                name,
                alias,
                columns,
                filter: None,
            });
        }

        let columns: Vec<Column> = tables
            .iter()
            .flat_map(|t| t.columns.iter().cloned())
            .collect();
        let owner_of = |column: usize| {
            let mut end = 0;
            tables.iter().position(|t| {
                end += t.columns.len();
                column < end
            })
        };
        let mut filters: Vec<Option<Expr>> = vec![None; tables.len()];
        let mut push = |owner: usize, conjunct: &Expr| {
            add_conjunct(&mut filters[owner], conjunct.clone());
        };
        // The single table a pushable conjunct reads, if any.
        let sole_owner = |conjunct: &Expr| {
            let mut names = Vec::new();

            if !pushable_columns(conjunct, &mut names) {
                return None;
            }

            // Resolved as on the joined row, so both runs read the same column.
            let mut owners = names.iter().map(|n| n.find(&columns).and_then(owner_of));
            let owner = owners.next()??;
            owners.all(|o| o == Some(owner)).then_some(owner)
        };

        let where_conjuncts: Vec<Expr> = selection
            .map(|e| {
                flatten_and_conjuncts(e)
                    .into_iter()
                    .map(fold_constants)
                    .collect()
            })
            .unwrap_or_default();
        for conjunct in &where_conjuncts {
            if let Some(owner) = sole_owner(conjunct)
                && !factors[owner].nullable
            {
                push(owner, conjunct);
            }
        }

        // An `ON` conjunct only decides which rows pair up, so it may drop rows
        // of its own table; for an inner join, of any earlier table that is
        // not NULL-extended too.
        let mut on_conjuncts = Vec::new();

        for &JoinOn { table, on, inner } in &ons {
            for conjunct in flatten_and_conjuncts(on) {
                let conjunct = fold_constants(conjunct);
                if let Some(owner) = sole_owner(&conjunct)
                    && (owner == table || (inner && owner < table && !factors[owner].nullable))
                {
                    push(owner, &conjunct);
                }
                on_conjuncts.push(OnConjunct {
                    table,
                    inner,
                    expr: conjunct,
                });
            }
        }

        // `x = 1` with `x = y` gives `y = 1`, for integer columns only.
        let int_column = |expr: &Expr| {
            let at = ColumnRef::of(expr)?.find(&columns)?;
            let owner = owner_of(at)?;
            let name = columns[at].name();
            INT_COLUMNS
                .iter()
                .any(|(t, c)| *t == tables[owner].name && *c == name)
                .then(|| Operand {
                    at,
                    expr: expr.clone(),
                })
        };
        let mut equalities = Equalities::new(&where_conjuncts, &on_conjuncts, int_column, owner_of);

        for (at, filter) in equalities.propagate_constants() {
            if let Some(owner) = owner_of(at) {
                push(owner, &filter);
            }
        }

        if filters.iter().all(Option::is_none) {
            return None;
        }

        // Filtered documents, and the columns of other tables that must equal their id.
        let mut id_sources: Vec<(usize, Vec<(usize, Expr)>)> = Vec::new();

        for (owner, table) in tables.iter().enumerate() {
            let start: usize = tables[..owner].iter().map(|t| t.columns.len()).sum();
            let id = table.columns.iter().position(|c| c.is_named("id"));
            let Some(id) = id.map(|at| start + at) else {
                continue;
            };

            if table.name != "documents" || filters[owner].is_none() || equalities.is_known(id) {
                continue;
            }

            let targets: Vec<_> = equalities
                .equal_to(id)
                .into_iter()
                .filter_map(|to| Some((owner_of(to.at)?, to.expr.clone())))
                .filter(|(t, _)| matches!(tables[*t].name.as_str(), "blocks" | "links"))
                .collect();

            if !targets.is_empty() {
                id_sources.push((owner, targets));
            }
        }

        for (table, filter) in tables.iter_mut().zip(filters) {
            table.filter = filter;
        }

        for (source, targets) in id_sources {
            let Some(ids) = self.few_document_ids(&tables[source]) else {
                continue;
            };

            for (target, column) in targets {
                let one_of = Expr::In {
                    expr: Box::new(column),
                    target: InTarget::List(ids.clone()),
                    negated: false,
                    global: false,
                };
                add_conjunct(&mut tables[target].filter, one_of);
            }
        }

        Some(Pushdown { tables, columns })
    }

    /// Builds only the columns `filter` reads: the JSON ones are costly.
    fn matching_documents(
        &self,
        table: &PushedTable,
        filter: &Expr,
        sink: &mut dyn FnMut(&Document) -> ControlFlow<()>,
    ) {
        let predicate = CompiledExpr::new(filter, &table.columns);
        let read = columns_read(filter, &table.columns);
        let zone = ZoneFilter::new(Some(filter), "id");
        let mut row = Row {
            columns: Arc::clone(&table.columns),
            values: vec![Value::Null; table.columns.len()],
        };

        for doc in self.docs().documents.iter() {
            if limits::stop() {
                return;
            }

            if zone.skips_id(doc) {
                continue;
            }

            for &at in &read {
                row.values[at] = DocumentColumn::ALL[at].value(doc);
            }

            if predicate.is_truthy(&row) && sink(doc).is_break() {
                return;
            }
        }
    }

    /// The ids of the documents that pass `table`'s filter, unless there are many.
    fn few_document_ids(&self, table: &PushedTable) -> Option<Vec<Expr>> {
        let mut ids = Vec::new();
        self.matching_documents(table, table.filter.as_ref()?, &mut |doc| {
            ids.push(int_expr(i64::from(doc.id.get())));

            if ids.len() > MAX_DOCUMENT_IDS {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        (ids.len() <= MAX_DOCUMENT_IDS).then_some(ids)
    }

    /// Qualified columns of a real table; `None` for CTEs, views and unknown names.
    pub(super) fn static_columns(&self, name: &str, alias: &str) -> Option<Columns> {
        if self
            .cte_scopes
            .borrow()
            .iter()
            .any(|scope| scope.contains_key(name))
        {
            return None;
        }
        match name {
            "blocks" => Some(block_columns(alias)),
            "documents" => Some(qualified_columns(alias, DocumentColumn::names())),
            "links" => Some(qualified_columns(alias, LINK_COLUMNS)),
            _ if self.catalog().views.contains_key(name) => None,
            _ => {
                let catalog = self.catalog();
                let columns = &catalog.tables.get(name)?.columns;
                Some(qualified_columns(alias, columns))
            }
        }
    }

    /// Index hint for a pushed filter.
    pub(super) fn pushed_hint(&self, table: &PushedTable) -> Result<IndexHint, MqdbError> {
        self.pushed_hint_with(table, true)
    }

    /// As [`Self::pushed_hint`]; unpriced takes the first candidate without
    /// loading documents, for plans that stop early.
    pub(super) fn pushed_hint_with(
        &self,
        table: &PushedTable,
        priced: bool,
    ) -> Result<IndexHint, MqdbError> {
        match &table.filter {
            Some(filter) if table.name == "blocks" => {
                let mut candidates = candidate_hints_for_where(filter);

                if !priced {
                    candidates.truncate(1);
                }

                self.choose_best_hint(candidates, Some(filter))
            }
            _ => Ok(IndexHint::FullScan),
        }
    }

    /// The rows of `table` that pass its pushed filter.
    pub(super) fn pushed_rows(
        &self,
        table: &PushedTable,
        filter: &Expr,
    ) -> Result<Vec<Row>, MqdbError> {
        let mut rows = Vec::new();

        if table.name == "documents" {
            let read = ReadColumns::new(referenced_mask(&table.columns));
            self.matching_documents(table, filter, &mut |doc| {
                let mut values = Vec::with_capacity(table.columns.len());
                read.fill_document(&mut values, doc);
                rows.push(Row {
                    columns: Arc::clone(&table.columns),
                    values,
                });
                ControlFlow::Continue(())
            });
            limits::check()?;
            return Ok(rows);
        }

        let hint = self.pushed_hint(table)?;
        let predicate = CompiledExpr::new(filter, &table.columns);
        self.scan_table(
            &table.name,
            Some(&table.alias),
            &hint,
            Some(filter),
            &mut |row| {
                if predicate.is_truthy(row) {
                    rows.push(row.clone());
                }

                ControlFlow::Continue(())
            },
        )?;
        limits::check()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use crate::{DocumentStore, SqlEngine};
    use rstest::rstest;

    fn store() -> DocumentStore {
        let mut store = DocumentStore::new();
        store
            .add_str("# A\n\nalpha\n\n```rust\nfn a() {}\n```\n\n[x](u1)\n")
            .unwrap();
        store
            .add_str("# B\n\nbeta\n\n```go\nfunc b() {}\n```\n")
            .unwrap();
        let engine = SqlEngine::new(&store).unwrap();
        for sql in [
            "CREATE TABLE l (k TEXT, v TEXT)",
            "CREATE TABLE r (k TEXT, w TEXT)",
            "INSERT INTO l VALUES ('1','a'), ('2','b'), ('3','c')",
            "INSERT INTO r VALUES ('1','x'), ('2','y'), ('2','z')",
        ] {
            engine.execute(sql).unwrap();
        }
        store
    }

    /// The same query over CTE copies, which are never pre-filtered.
    fn unpushed(sql: &str) -> String {
        format!(
            "WITH cb AS (SELECT * FROM blocks), cd AS (SELECT * FROM documents), \
             ck AS (SELECT * FROM links), cl AS (SELECT * FROM l), cr AS (SELECT * FROM r) {}",
            sql.replace("{b}", "cb")
                .replace("{d}", "cd")
                .replace("{k}", "ck")
                .replace("{l}", "cl")
                .replace("{r}", "cr")
        )
    }

    #[rstest]
    #[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b'")]
    #[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'z' AND a.k > '1'")]
    #[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE k = '2' AND w <> 'y'")]
    #[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.w IS NULL")]
    #[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.k IN ('2','3')")]
    #[case("SELECT * FROM {l} a, {r} b WHERE a.k = b.k AND b.w LIKE 'x%'")]
    #[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' OR b.w = 'x'")]
    #[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'none'")]
    #[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' LIMIT 1")]
    #[case("SELECT a.v FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'z' LIMIT 5")]
    #[case(
        "SELECT d.id, b.content FROM {b} b JOIN {d} d ON d.id = b.document_id \
         WHERE b.block_type = 'code' AND b.lang = 'rust'"
    )]
    #[case(
        "SELECT b.content FROM {d} d JOIN {b} b ON b.document_id = d.id \
         WHERE d.id = 1 AND depth = 1"
    )]
    #[case(
        "SELECT k.url, b.content FROM {k} k JOIN {b} b ON b.pre = k.block_id \
         WHERE k.url = 'u1' AND match(b.content, 'x')"
    )]
    #[case(
        "SELECT a.id FROM {d} a LEFT JOIN {d} b ON a.id = b.id AND b.id = a.block_count \
         WHERE a.id = 0"
    )]
    #[case(
        "SELECT a.id, c.id FROM {d} a LEFT JOIN {d} b ON a.id = b.id AND b.id = a.block_count \
         LEFT JOIN {d} c ON b.id = c.id AND c.id = a.block_count WHERE a.id = 1"
    )]
    #[case(
        "SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id \
         WHERE b.block_type IN ('heading', lower('PARAGRAPH'))"
    )]
    #[case(
        "SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id \
         WHERE b.pre BETWEEN -1 AND 3"
    )]
    #[case(
        "SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE b.pre BETWEEN 3 AND 1"
    )]
    #[case("SELECT a.id, b.id FROM {d} a LEFT JOIN {d} b ON a.id = b.id AND b.id = 99 LIMIT 1")]
    #[case("SELECT b.content FROM {d} d JOIN {b} b ON b.document_id = d.id WHERE d.title = 'B'")]
    #[case("SELECT b.content FROM {b} b JOIN {d} d ON b.document_id = d.id AND d.title = 'B'")]
    #[case("SELECT b.content FROM {b} b JOIN {d} d ON b.document_id = d.id WHERE d.title = 'none'")]
    #[case(
        "SELECT d.id, b.id FROM {d} d LEFT JOIN {b} b ON b.document_id = d.id AND b.depth = 1 WHERE d.title = 'A'"
    )]
    #[case(
        "SELECT b.id, d.title FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id AND d.title = 'A'"
    )]
    #[case(
        "SELECT b.id, k.url FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id AND d.title = 'A' \
         JOIN {k} k ON k.document_id = b.document_id"
    )]
    #[case(
        "SELECT b.id, k.url FROM {b} b JOIN {k} k ON k.document_id = b.document_id \
         JOIN {d} d ON d.id = k.document_id WHERE d.title IN ('A', 'B')"
    )]
    #[case(
        "SELECT d.id, b.id, k.url FROM {d} d LEFT JOIN {b} b ON b.document_id = d.id AND b.depth = 1 \
         LEFT JOIN {k} k ON k.document_id = b.document_id WHERE d.title = 'B'"
    )]
    #[case("SELECT b.id FROM {b} b, {d} d WHERE d.id = b.document_id AND d.title = 'A' LIMIT 2")]
    #[case(
        "SELECT b.id, d.title, k.url FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id AND d.title = 'A' \
         LEFT JOIN {k} k ON k.document_id = d.id"
    )]
    #[case(
        "SELECT b.id, d.title, c.id FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id AND d.title = 'B' \
         JOIN {b} c ON c.document_id = d.id"
    )]
    fn pushdown_matches_unpushed(#[case] sql: &str) {
        let store = store();
        let engine = SqlEngine::new(&store).unwrap();
        let direct = sql
            .replace("{b}", "blocks")
            .replace("{d}", "documents")
            .replace("{k}", "links")
            .replace("{l}", "l")
            .replace("{r}", "r");
        let got = engine.execute(&direct).unwrap();
        let want = engine.execute(&unpushed(sql)).unwrap();
        assert_eq!(got.columns, want.columns);
        assert_eq!(got.rows, want.rows);
    }

    #[rstest]
    #[case("SELECT nope FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'none'")]
    #[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'none' AND b.nope = 1")]
    fn unknown_column_still_fails_when_nothing_survives(#[case] sql: &str) {
        let store = store();
        let error = SqlEngine::new(&store).unwrap().execute(sql).unwrap_err();
        assert!(error.to_string().contains("unknown column"), "{error}");
    }

    #[test]
    fn explain_shows_what_is_pushed_before_a_join() {
        let store = store();
        let out = SqlEngine::new(&store)
            .unwrap()
            .execute(
                "EXPLAIN SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
                 WHERE b.block_type = 'code' AND d.id = 0",
            )
            .unwrap();
        let text = format!("{:?}", out.rows);
        assert!(
            text.contains("b: b.block_type = 'code' AND b.document_id = 0 (BitmapIndex"),
            "{text}"
        );
        assert!(text.contains("d: d.id = 0"), "{text}");
    }

    #[rstest]
    #[case::documents_first("documents d JOIN blocks b", true)]
    #[case::blocks_first("blocks b JOIN documents d", true)]
    #[case::optional_documents("blocks b LEFT JOIN documents d", false)]
    fn filtered_documents_narrow_the_blocks_read(#[case] from: &str, #[case] narrowed: bool) {
        let store = store();
        let out = SqlEngine::new(&store)
            .unwrap()
            .execute(&format!(
                "EXPLAIN SELECT b.content FROM {from} ON d.id = b.document_id AND d.title = 'B'"
            ))
            .unwrap();
        let text = format!("{:?}", out.rows);
        assert_eq!(text.contains("b.document_id IN (1)"), narrowed, "{text}");
    }

    #[rstest]
    #[case::like("LIKE")]
    #[case::ilike("ILIKE")]
    fn escape_from_the_other_table_keeps_the_match(#[case] like: &str) {
        let mut store = DocumentStore::new();
        store.add_str("# A\n\n!\n").unwrap();
        let out = SqlEngine::new(&store)
            .unwrap()
            .execute(&format!(
                "SELECT d.id FROM documents d JOIN blocks b ON b.document_id = d.id \
                 WHERE d.title {like} 'A' ESCAPE b.content AND b.content = '!' LIMIT 1"
            ))
            .unwrap();
        assert_eq!(out.text_rows(), [["0"]]);
    }

    #[test]
    fn many_filtered_documents_are_not_listed() {
        let mut store = DocumentStore::new();
        for _ in 0..=super::MAX_DOCUMENT_IDS {
            store.add_str("# A\n").unwrap();
        }
        let engine = SqlEngine::new(&store).unwrap();
        let sql = "SELECT count(*) FROM blocks b JOIN documents d ON d.id = b.document_id \
                   WHERE d.title = 'A'";
        let plan = format!(
            "{:?}",
            engine.execute(&format!("EXPLAIN {sql}")).unwrap().rows
        );
        assert!(!plan.contains(" IN ("), "{plan}");
        assert_eq!(engine.execute(sql).unwrap().text_rows(), [["101"]]);
    }

    #[test]
    fn empty_right_side_still_honours_the_row_cap() {
        let store = store();
        let engine = SqlEngine::new(&store)
            .unwrap()
            .with_limits(crate::QueryLimits {
                max_intermediate_rows: Some(1),
                ..Default::default()
            });
        let error = engine
            .execute("SELECT * FROM documents a LEFT JOIN documents b ON a.id = b.id AND b.id = 99")
            .unwrap_err();
        assert!(error.to_string().contains("row"), "{error}");
    }

    #[test]
    fn left_join_emptied_by_on_filter_hits_the_row_cap() {
        let store = store();
        let setup = SqlEngine::new(&store).unwrap();
        setup.execute("CREATE TABLE big (id INTEGER)").unwrap();
        setup.execute("CREATE TABLE other (id INTEGER)").unwrap();
        let rows = (1..=150)
            .map(|n| format!("({n})"))
            .collect::<Vec<_>>()
            .join(",");
        setup
            .execute(&format!("INSERT INTO big VALUES {rows}"))
            .unwrap();
        setup.execute("INSERT INTO other VALUES (1), (2)").unwrap();
        let sql = "SELECT count(*) FROM big a LEFT JOIN other b ON a.id = b.id AND b.id > 100";
        let capped = SqlEngine::new(&store)
            .unwrap()
            .with_limits(crate::QueryLimits {
                max_intermediate_rows: Some(100),
                ..Default::default()
            });
        let error = capped.execute(sql).unwrap_err();
        assert!(error.to_string().contains("row"), "{error}");
        let roomy = SqlEngine::new(&store)
            .unwrap()
            .with_limits(crate::QueryLimits {
                max_intermediate_rows: Some(1000),
                ..Default::default()
            });
        roomy.execute(sql).unwrap();
    }
}
