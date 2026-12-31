//! `EXPLAIN [ANALYZE]` plan description.

use super::analysis::ident_value;
use super::column::Columns;
use super::engine::SqlEngine;
use super::expand::{expansion_columns, is_expansion};
use super::external::table_factor_ident;
use super::join::{combined_columns, merge_using, natural_keys, using_predicate};
use super::key_lookup::KeyLookup;
use super::limits;
use super::output::QueryOutput;
use super::plan::{
    candidate_hints_for_where, document_ids, equi_join_keys, expr_col_name, expr_int_val,
    expr_str_val, flatten_and_conjuncts,
};
use super::profile;
use super::pushdown::plain_table;
use super::result_ops::{limit_expr_of, offset_expr_of, unwrap_nested};
use super::value::Value;
use crate::MqdbError;
use crate::block::BlockType;
use crate::indexes::IndexHint;
use sqlparser::ast::{
    BinaryOperator, Expr, GroupByExpr, Join, JoinConstraint, JoinOperator, OrderByKind,
    OrderBySort, Query, Select, SetExpr, Statement,
};

pub(super) fn describe_hint(hint: &IndexHint) -> String {
    match hint {
        IndexHint::BlockType(types) => format!(
            "BitmapIndex(block_type IN ({}))",
            types
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        IndexHint::PreExact(n) => format!("BTreeIndex(pre = {n})"),
        IndexHint::PreRange(lo, hi) => format!("BTreeIndex(pre BETWEEN {lo} AND {hi})"),
        IndexHint::ContentExact(s) => format!("HashIndex(content = '{s}')"),
        IndexHint::LangExact(s) => format!("HashIndex(lang = '{s}')"),
        IndexHint::DepthExact(d) => format!("HashIndex(depth = {d})"),
        IndexHint::TermMatch(terms) => format!("TermIndex(match: {})", terms.join(", ")),
        IndexHint::FullScan => "full scan".to_string(),
    }
}

fn fmt_ms(d: std::time::Duration) -> String {
    format!("{:.3}ms", d.as_secs_f64() * 1000.0)
}

fn zone_map_candidate_fields(where_expr: &Expr) -> Vec<&'static str> {
    let mut eq_block_type: Option<BlockType> = None;
    let mut has_content = false;
    let mut fields = Vec::new();

    for conjunct in flatten_and_conjuncts(where_expr) {
        if document_ids(conjunct, "document_id").is_some() {
            fields.push("document_id");
            continue;
        }

        if document_ids(conjunct, "id").is_some() {
            fields.push("id");
            continue;
        }

        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = conjunct
        else {
            continue;
        };
        let col = expr_col_name(left).or_else(|| expr_col_name(right));
        let val = expr_str_val(right).or_else(|| expr_str_val(left));
        let int_val = expr_int_val(right).or_else(|| expr_int_val(left));

        match col.as_deref() {
            Some("block_type") => {
                if let Some(s) = val.as_deref()
                    && let Some(bt) = BlockType::from_str(s)
                {
                    eq_block_type = Some(bt);
                }
            }
            Some("lang") => {
                if let Some(s) = val
                    && !s.is_empty()
                {
                    fields.push("lang");
                }
            }
            Some("depth") => {
                if let Some(n) = int_val
                    && n > 0
                {
                    fields.push("depth");
                }
            }
            Some("content") => has_content = true,
            _ => {}
        }
    }

    if has_content && eq_block_type == Some(BlockType::Heading) {
        fields.push("heading content");
    }

    fields
}

fn describe_join_strategy(on: &Expr, left: &Columns, right: &Columns) -> String {
    if left.is_empty() || right.is_empty() {
        return "hash join if ON has an equality between the two sides, else nested loop".into();
    }

    let keys: Vec<String> = equi_join_keys(on, left, right)
        .iter()
        .map(|(left, right)| format!("{left} = {right}"))
        .collect();

    if keys.is_empty() {
        "nested loop (cross join + filter)".to_string()
    } else {
        format!("hash join on {}", keys.join(" AND "))
    }
}

/// How `join` runs, and the columns after it; none if either side's are unknown.
fn describe_join(
    join: &Join,
    left: &Columns,
    right: &Columns,
) -> Result<(String, Columns), MqdbError> {
    let unknown = left.is_empty() || right.is_empty();
    let combined = || {
        if unknown {
            Vec::new().into()
        } else {
            combined_columns(left, right)
        }
    };

    if is_expansion(&join.relation) {
        return Ok(("expanded for each left row".into(), combined()));
    }

    let constraint = match &join.join_operator {
        JoinOperator::Inner(c)
        | JoinOperator::Join(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::CrossJoin(c) => c,
        _ => return Ok(("unsupported join type".into(), combined())),
    };
    let keys: Vec<String> = match constraint {
        JoinConstraint::On(on) => return Ok((describe_join_strategy(on, left, right), combined())),
        JoinConstraint::None => return Ok(("cross join".into(), combined())),
        JoinConstraint::UsingAlias(..) => {
            return Ok(("unsupported join type".into(), combined()));
        }
        JoinConstraint::Using(_) | JoinConstraint::Natural if unknown => {
            return Ok((
                "hash join if the sides share a column, else nested loop".into(),
                combined(),
            ));
        }
        JoinConstraint::Using(names) => names
            .iter()
            .filter_map(|n| n.0.last().map(ident_value).map(String::from))
            .collect(),
        JoinConstraint::Natural => natural_keys(left, right),
    };
    let (predicate, pairs) = using_predicate(&keys, left, right)?;
    let (_, columns, _) = merge_using(Vec::new(), &keys, &pairs, left, right, 0);

    Ok((describe_join_strategy(&predicate, left, right), columns))
}

impl<'a> SqlEngine<'a> {
    pub(super) fn exec_explain(
        &self,
        analyze: bool,
        inner: &Statement,
    ) -> Result<QueryOutput, MqdbError> {
        let Statement::Query(query) = inner else {
            return Err(MqdbError::SqlExec(
                "EXPLAIN only supports SELECT queries".into(),
            ));
        };

        let mut rows: Vec<(String, String)> = Vec::new();
        self.describe_query(query, "query", &mut Vec::new(), &mut rows)?;

        if analyze {
            let session = profile::Session::start();
            let start = crate::platform::Instant::now();
            let out = self.exec_query(query)?;
            let elapsed = start.elapsed();
            let stats = session.take();
            rows.push(("actual:elapsed".to_string(), fmt_ms(elapsed)));
            rows.push((
                "actual:rows".to_string(),
                format!("{} row(s) returned", out.rows.len()),
            ));
            for (i, st) in stats.iter().enumerate() {
                rows.push((
                    format!("actual:{}[{i}]", st.op),
                    format!(
                        "rows={} time={}{}",
                        st.rows,
                        fmt_ms(st.elapsed),
                        if st.detail.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", st.detail)
                        }
                    ),
                ));
            }
        }

        limits::check()?;

        Ok(QueryOutput {
            columns: vec!["step".to_string(), "detail".to_string()],
            rows: rows
                .into_iter()
                .map(|(s, d)| vec![Value::str(s), Value::str(d)])
                .collect(),
        })
    }

    fn describe_query(
        &self,
        query: &Query,
        label: &str,
        cte_names: &mut Vec<String>,
        out: &mut Vec<(String, String)>,
    ) -> Result<(), MqdbError> {
        let mut local_ctes = 0;

        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let name = cte.alias.name.value.to_lowercase();
                self.describe_query(&cte.query, &format!("cte:{name}"), cte_names, out)?;
                cte_names.push(name);
                local_ctes += 1;
            }
        }

        match query.body.as_ref() {
            SetExpr::Select(select) => {
                let limit = limit_expr_of(query);
                let offset = offset_expr_of(query);
                self.describe_select(
                    select,
                    &query.order_by,
                    (limit.as_ref(), offset.as_ref()),
                    label,
                    cte_names,
                    out,
                )?;
            }
            _ => {
                out.push((
                    label.to_string(),
                    "non-SELECT set expression (VALUES/UNION/...) — no index plan".to_string(),
                ));
            }
        }

        cte_names.truncate(cte_names.len() - local_ctes);
        Ok(())
    }

    /// How a custom table is read by a `UNIQUE` key or an index, if `filter` allows it.
    fn describe_key_lookup(&self, table: &str, columns: &Columns, filter: &Expr) -> Option<String> {
        let catalog = self.catalog();
        let state = catalog.tables.get(table)?;
        KeyLookup::plan(state, columns, Some(filter)).map(|l| l.describe(state))
    }

    fn describe_select(
        &self,
        select: &Select,
        order_by: &Option<sqlparser::ast::OrderBy>,
        limit_offset: (Option<&Expr>, Option<&Expr>),
        label: &str,
        cte_names: &[String],
        out: &mut Vec<(String, String)>,
    ) -> Result<(), MqdbError> {
        let (limit, offset) = limit_offset;

        if select.from.is_empty() {
            out.push((
                format!("{label}:from"),
                "no FROM clause (constant SELECT)".to_string(),
            ));
        } else {
            let twj = &select.from[0];
            let pushdown = self.plan_pushdown(&select.from, select.selection.as_ref());
            // How each pre-filtered table is read, in `FROM` then `JOIN` order.
            let mut pushed_hints: Vec<Option<IndexHint>> = Vec::new();

            for table in pushdown.iter().flat_map(|p| &p.tables) {
                pushed_hints.push(match table.filter {
                    Some(_) => Some(self.pushed_hint(table)?),
                    None => None,
                });
            }

            match table_factor_ident(&twj.relation) {
                Some(table_name) => {
                    let is_cte = cte_names.contains(&table_name);
                    let kind = if is_cte {
                        "cte"
                    } else {
                        match table_name.as_str() {
                            "blocks" => "blocks",
                            "documents" => "documents",
                            "links" => "links",
                            other if self.catalog().tables.contains_key(other) => "custom table",
                            _ => "unknown",
                        }
                    };
                    out.push((format!("{label}:from"), format!("{table_name} ({kind})")));

                    let single_unjoined_from = select.from.len() == 1 && twj.joins.is_empty();
                    let is_plain_blocks = kind == "blocks";

                    for (table, hint) in pushdown.iter().flat_map(|p| &p.tables).zip(&pushed_hints)
                    {
                        if let (Some(filter), Some(hint)) = (&table.filter, hint) {
                            let access = self
                                .describe_key_lookup(&table.name, &table.columns, filter)
                                .unwrap_or_else(|| describe_hint(hint));
                            out.push((
                                format!("{label}:pushdown"),
                                format!("{}: {filter} ({access})", table.alias),
                            ));
                        }
                    }

                    match select.selection.as_ref() {
                        Some(we) if is_plain_blocks && single_unjoined_from => {
                            let candidates = candidate_hints_for_where(we);
                            let zone = Some(we);
                            let hint = if candidates.len() <= 1 {
                                let hint = self.choose_best_hint(candidates, zone)?;
                                out.push((
                                    format!("{label}:where"),
                                    format!("{} used", describe_hint(&hint)),
                                ));
                                hint
                            } else {
                                let costs = self.estimate_hint_costs(&candidates, zone)?;
                                let mut costed: Vec<(u64, &IndexHint)> =
                                    costs.into_iter().zip(&candidates).collect();
                                // Stable, so the head is what `choose_best_hint` picks.
                                costed.sort_by_key(|(cost, _)| *cost);
                                let (cost, hint) = costed[0];
                                let others: Vec<String> = costed
                                    .iter()
                                    .filter(|(_, h)| **h != *hint)
                                    .map(|(cost, h)| format!("{} [est. {cost}]", describe_hint(h)))
                                    .collect();
                                out.push((
                                    format!("{label}:where"),
                                    format!(
                                        "{} used (est. {cost} row(s); also considered: {})",
                                        describe_hint(hint),
                                        others.join(", ")
                                    ),
                                ));
                                hint.clone()
                            };

                            let fields = zone_map_candidate_fields(we);

                            if fields.is_empty() {
                                out.push((
                                    format!("{label}:zone-map"),
                                    "not eligible (no id=/document_id=/lang=/depth=/heading-content= conjunct)"
                                        .to_string(),
                                ));
                            } else {
                                out.push((
                                    format!("{label}:zone-map"),
                                    format!("eligible via {}", fields.join(", ")),
                                ));
                            }
                            let where_fully_indexed = matches!(hint, IndexHint::TermMatch(_))
                                && matches!(unwrap_nested(we), Expr::Function(_));
                            out.push((
                                format!("{label}:where-recheck"),
                                if where_fully_indexed {
                                    "skipped (fully covered by TermIndex match())".to_string()
                                } else {
                                    "row-by-row (full predicate re-evaluated after scan)"
                                        .to_string()
                                },
                            ));
                        }
                        Some(we) => {
                            let lookup = plain_table(&twj.relation)
                                .filter(|_| single_unjoined_from && !is_cte)
                                .and_then(|(name, alias)| {
                                    let columns = self.static_columns(&name, &alias)?;
                                    self.describe_key_lookup(&name, &columns, we)
                                });
                            out.push((
                                format!("{label}:where"),
                                match lookup {
                                    Some(lookup) => lookup,
                                    None if single_unjoined_from => {
                                        "row-by-row (no secondary index for this table)".into()
                                    }
                                    None => {
                                        "row-by-row (full predicate re-evaluated after join)".into()
                                    }
                                },
                            ));
                        }
                        None => {
                            out.push((format!("{label}:where"), "none — full scan".to_string()));
                        }
                    }
                }
                None => {
                    out.push((
                        format!("{label}:from"),
                        "unsupported FROM clause (subquery/derived table)".to_string(),
                    ));
                }
            }

            let mut columns = self.schema(&twj.relation);

            for (i, join) in twj.joins.iter().enumerate() {
                let right = if is_expansion(&join.relation) {
                    expansion_columns(&join.relation)?
                } else {
                    self.schema(&join.relation)
                };
                let jname = table_factor_ident(&join.relation).unwrap_or_else(|| "?".to_string());
                let (strategy, joined) = describe_join(join, &columns, &right)?;
                let input = match pushed_hints.get(i + 1) {
                    _ if is_expansion(&join.relation) => String::new(),
                    Some(Some(hint)) => {
                        format!(" — {}, filtered before the join", describe_hint(hint))
                    }
                    _ => " — full scan".to_string(),
                };
                out.push((
                    format!("{label}:join[{i}]"),
                    format!("{jname}: {strategy}{input}"),
                ));
                columns = joined;
            }

            for twj_extra in select.from.iter().skip(1) {
                let n = table_factor_ident(&twj_extra.relation).unwrap_or_else(|| "?".to_string());
                out.push((
                    format!("{label}:from+"),
                    format!("{n}: cross join (comma-separated FROM)"),
                ));
            }
        }

        let group_by_exprs: Vec<Expr> = match &select.group_by {
            GroupByExpr::Expressions(exprs, _) => exprs.clone(),
            _ => vec![],
        };
        if !group_by_exprs.is_empty() {
            out.push((
                format!("{label}:group-by"),
                format!("{} key(s)", group_by_exprs.len()),
            ));
        }

        if let Some(ob) = order_by
            && let OrderByKind::Expressions(exprs) = &ob.kind
        {
            let desc = exprs
                .iter()
                .map(|e| {
                    format!(
                        "{} {}",
                        e.expr,
                        if e.options.sort == Some(OrderBySort::Desc) {
                            "DESC"
                        } else {
                            "ASC"
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.push((format!("{label}:order-by"), desc));
        }

        if let Some(lim) = limit {
            out.push((format!("{label}:limit"), format!("{lim}")));
        }

        if let Some(off) = offset {
            out.push((format!("{label}:offset"), format!("{off}")));
        }

        Ok(())
    }
}
