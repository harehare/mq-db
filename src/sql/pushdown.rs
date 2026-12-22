//! Pre-filtering joined tables by the `WHERE` conjuncts that name only them.
//! The whole `WHERE` still runs after the join, so this only drops rows.

use super::analysis::ident_value;
use super::compiled::CompiledExpr;
use super::engine::SqlEngine;
use super::limits;
use super::plan::{candidate_hints_for_where, flatten_and_conjuncts};
use super::rewrite::fold_constants;
use super::rows::{DOCUMENT_COLUMNS, LINK_COLUMNS, qualified_block_columns};
use super::value::{Row, resolve_column};
use crate::MqdbError;
use crate::indexes::IndexHint;
use sqlparser::ast::{
    BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, InTarget,
    JoinConstraint, JoinOperator, TableFactor, TableWithJoins,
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
    pub(super) columns: Vec<String>,
}

pub(super) struct PushedTable {
    pub(super) name: String,
    pub(super) alias: String,
    pub(super) columns: Arc<[String]>,
    pub(super) filter: Option<Expr>,
}

/// Table name of a plain `name [AS alias]` factor.
fn plain_table(factor: &TableFactor) -> Option<(String, String)> {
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
fn pushable_columns(expr: &Expr, out: &mut Vec<String>) -> bool {
    match expr {
        Expr::Identifier(i) => out.push(i.value.clone()),
        Expr::CompoundIdentifier(parts) => out.push(
            parts
                .iter()
                .map(|i| i.value.as_str())
                .collect::<Vec<_>>()
                .join("."),
        ),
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
        Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
            return pushable_columns(expr, out) && pushable_columns(pattern, out);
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

fn pushable_function(f: &Function, out: &mut Vec<String>) -> bool {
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

impl SqlEngine<'_> {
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

        // (factor, whether a LEFT JOIN may NULL-extend it)
        let mut factors = vec![(&first.relation, false)];
        // (table index of the join, its `ON`, whether it is an inner join)
        let mut ons: Vec<(usize, &Expr, bool)> = Vec::new();

        for join in &first.joins {
            let index = factors.len();
            let nullable = match &join.join_operator {
                JoinOperator::Inner(JoinConstraint::On(on))
                | JoinOperator::Join(JoinConstraint::On(on)) => {
                    ons.push((index, on, true));
                    false
                }
                JoinOperator::CrossJoin(JoinConstraint::None) => false,
                JoinOperator::Left(JoinConstraint::On(on))
                | JoinOperator::LeftOuter(JoinConstraint::On(on)) => {
                    ons.push((index, on, false));
                    true
                }
                _ => return None,
            };
            factors.push((&join.relation, nullable));
        }

        for twj in rest {
            if !twj.joins.is_empty() {
                return None;
            }

            factors.push((&twj.relation, false));
        }

        let mut tables: Vec<PushedTable> = Vec::with_capacity(factors.len());

        for (factor, _) in &factors {
            let (name, alias) = plain_table(factor)?;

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

        let columns: Vec<String> = tables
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
            filters[owner] = Some(match filters[owner].take() {
                Some(prev) => Expr::BinaryOp {
                    left: Box::new(prev),
                    op: BinaryOperator::And,
                    right: Box::new(conjunct.clone()),
                },
                None => conjunct.clone(),
            });
        };
        // The single table a pushable conjunct reads, if any.
        let sole_owner = |conjunct: &Expr| {
            let mut names = Vec::new();

            if !pushable_columns(conjunct, &mut names) {
                return None;
            }

            // Resolved as on the joined row, so both runs read the same column.
            let mut owners = names
                .iter()
                .map(|n| resolve_column(&columns, n).and_then(owner_of));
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
                && !factors[owner].1
            {
                push(owner, conjunct);
            }
        }

        // An `ON` conjunct only decides which rows pair up, so it may drop rows
        // of its own table; for an inner join, of any earlier table that is
        // not NULL-extended too.
        let mut on_conjuncts: Vec<(usize, bool, Expr)> = Vec::new();

        for &(index, on, inner) in &ons {
            for conjunct in flatten_and_conjuncts(on) {
                let conjunct = fold_constants(conjunct);
                if let Some(owner) = sole_owner(&conjunct)
                    && (owner == index || (inner && owner < index && !factors[owner].1))
                {
                    push(owner, &conjunct);
                }
                on_conjuncts.push((index, inner, conjunct));
            }
        }

        // `x = 1` with `x = y` gives `y = 1`, for integer columns only, where
        // equality is transitive.
        let int_column = |expr: &Expr| -> Option<(usize, Expr)> {
            let mut names = Vec::new();
            if !matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                || !pushable_columns(expr, &mut names)
            {
                return None;
            }
            let at = resolve_column(&columns, &names[0])?;
            let owner = owner_of(at)?;
            let short = columns[at].rsplit('.').next()?;
            INT_COLUMNS
                .iter()
                .any(|(t, c)| *t == tables[owner].name && *c == short)
                .then(|| (at, expr.clone()))
        };
        let int_literal = |expr: &Expr| match expr {
            Expr::Value(v) if matches!(&v.value, sqlparser::ast::Value::Number(n, _) if n.parse::<i64>().is_ok()) => {
                Some(expr.clone())
            }
            _ => None,
        };
        let mut known: Vec<(usize, Expr)> = Vec::new();
        // Equalities that hold on every result row, usable both ways.
        let mut equalities: Vec<((usize, Expr), (usize, Expr))> = Vec::new();
        // `LEFT JOIN` equalities, kept side by side: (preserved, optional).
        let mut outer_edges: Vec<((usize, Expr), (usize, Expr))> = Vec::new();

        for conjunct in &where_conjuncts {
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = conjunct
            else {
                continue;
            };
            match (int_column(left), int_column(right)) {
                (Some(l), Some(r)) => equalities.push((l, r)),
                (Some(c), None) => known.extend(int_literal(right).map(|v| (c.0, v))),
                (None, Some(c)) => known.extend(int_literal(left).map(|v| (c.0, v))),
                (None, None) => {}
            }
        }

        for (index, inner, conjunct) in &on_conjuncts {
            if let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = conjunct
                && let (Some(l), Some(r)) = (int_column(left), int_column(right))
            {
                if *inner {
                    equalities.push((l, r));
                    continue;
                }

                // Only matched pairs satisfy a `LEFT JOIN` equality.
                match (owner_of(l.0), owner_of(r.0)) {
                    (Some(lo), Some(ro)) if ro == *index && lo < *index => outer_edges.push((l, r)),
                    (Some(lo), Some(ro)) if lo == *index && ro < *index => outer_edges.push((r, l)),
                    _ => {}
                }
            }
        }

        // Constants only come from the `WHERE`, which every result row satisfies.
        // Directed edges `from -> to`. A value known for an optional column holds
        // for its partner too: the row matched, or the `WHERE` would drop it.
        let mut edges: Vec<((usize, Expr), (usize, Expr))> = Vec::new();

        for (a, b) in &equalities {
            edges.push((a.clone(), b.clone()));
            edges.push((b.clone(), a.clone()));
        }

        for (p, o) in &outer_edges {
            edges.push((o.clone(), p.clone()));
        }

        let eq = |to_expr: &Expr, value: Expr| Expr::BinaryOp {
            left: Box::new(to_expr.clone()),
            op: BinaryOperator::Eq,
            right: Box::new(value),
        };
        let mut derived = Vec::new();

        for _ in 0..=edges.len() {
            let mut changed = false;

            for ((from, _), (to, to_expr)) in &edges {
                let Some((_, value)) = known.iter().find(|(c, _)| c == from).cloned() else {
                    continue;
                };
                if known.iter().any(|(c, _)| c == to) {
                    continue;
                }

                known.push((*to, value.clone()));
                derived.push((*to, eq(to_expr, value)));
                changed = true;
            }

            if !changed {
                break;
            }
        }

        // The other way only filters the optional table: its rows can match
        // just the preserved rows that survive, but the value is not a fact
        // about the output rows.
        for ((from, _), (to, to_expr)) in &outer_edges {
            if let Some((_, value)) = known.iter().find(|(c, _)| c == from)
                && !known.iter().any(|(c, _)| c == to)
            {
                derived.push((*to, eq(to_expr, value.clone())));
            }
        }

        for (at, filter) in derived {
            if let Some(owner) = owner_of(at) {
                push(owner, &filter);
            }
        }

        if filters.iter().all(Option::is_none) {
            return None;
        }

        for (table, filter) in tables.iter_mut().zip(filters) {
            table.filter = filter;
        }

        Some(Pushdown { tables, columns })
    }

    /// Qualified columns of a real table; `None` for CTEs, views and unknown names.
    pub(super) fn static_columns(&self, name: &str, alias: &str) -> Option<Arc<[String]>> {
        if self
            .cte_scopes
            .borrow()
            .iter()
            .any(|scope| scope.contains_key(name))
        {
            return None;
        }
        let qualify = |columns: &[&str]| -> Arc<[String]> {
            columns.iter().map(|c| format!("{alias}.{c}")).collect()
        };
        match name {
            "blocks" => Some(qualified_block_columns(alias)),
            "documents" => Some(qualify(&DOCUMENT_COLUMNS)),
            "links" => Some(qualify(&LINK_COLUMNS)),
            _ if self.store.views.read().unwrap().contains_key(name) => None,
            _ => {
                let guard = self.store.custom_tables.read().unwrap();
                let columns = &guard.get(name)?.columns;
                Some(columns.iter().map(|c| format!("{alias}.{c}")).collect())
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
        let hint = self.pushed_hint(table)?;
        let predicate = CompiledExpr::new(filter, &table.columns);
        let mut rows = Vec::new();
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
