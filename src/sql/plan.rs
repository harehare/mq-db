//! Index-hint selection, zone-map skipping and join planning.

use super::analysis::expr_has_subquery;
use super::analysis::ident_value;
use super::column::{Column, Columns};
use super::compiled::column_index;
use super::context;
use super::engine::SqlEngine;
use super::function::function_name;
use super::join::combined_columns;
use super::limits;
use super::output::QueryOutput;
use crate::MqdbError;
use crate::block::BlockType;
use crate::document::Document;
use crate::indexes::{IndexHint, tokenize};
use crate::store::{BlockSlot, DocumentVersion};
use rustc_hash::{FxHashMap, FxHashSet};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, InTarget, TableFactor,
    TableWithJoins, Value as SqlValue, visit_expressions,
};
use std::ops::ControlFlow;

/// Conjuncts of a top-level AND chain; `OR` stays a single leaf.
pub(super) fn flatten_and_conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = flatten_and_conjuncts(left);
            out.extend(flatten_and_conjuncts(right));
            out
        }
        Expr::Nested(inner) => flatten_and_conjuncts(inner),
        other => vec![other],
    }
}

#[derive(Clone, Copy, PartialEq)]
enum JoinSide {
    Left,
    Right,
}

/// The `(left_key, right_key)` pairs of the conjuncts of `on` that set an
/// expression over one side equal to one over the other. None means a nested loop.
pub(super) fn equi_join_keys<'a>(
    on: &'a Expr,
    left_cols: &Columns,
    right_cols: &Columns,
) -> Vec<(&'a Expr, &'a Expr)> {
    let columns = combined_columns(left_cols, right_cols);
    let side = |expr: &Expr| join_side(expr, &columns, left_cols, right_cols);

    flatten_and_conjuncts(on)
        .into_iter()
        .filter_map(|conjunct| {
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = conjunct
            else {
                return None;
            };

            match (side(left)?, side(right)?) {
                (JoinSide::Left, JoinSide::Right) => Some((&**left, &**right)),
                (JoinSide::Right, JoinSide::Left) => Some((&**right, &**left)),
                _ => None,
            }
        })
        .collect()
}

fn join_side(
    expr: &Expr,
    columns: &[Column],
    left_cols: &[Column],
    right_cols: &[Column],
) -> Option<JoinSide> {
    // The key must read the column that the predicate reads from the joined row.
    let column_side = |expr: &Expr| {
        let at = column_index(expr, columns)?;
        match at.checked_sub(left_cols.len()) {
            None => (column_index(expr, left_cols) == Some(at)).then_some(JoinSide::Left),
            Some(at) => (column_index(expr, right_cols) == Some(at)).then_some(JoinSide::Right),
        }
    };
    let mut side = None;
    let mixed = visit_expressions(expr, |e| {
        let fits = match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let found = column_side(e);
                found.is_some() && *side.get_or_insert(found) == found
            }
            Expr::Function(f) => !function_name(f).eq_ignore_ascii_case("random"),
            _ => true,
        };

        if fits {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    });

    side.flatten()
        .filter(|_| mixed.is_continue() && !expr_has_subquery(expr))
}

/// The conjuncts of a `WHERE` that can rule out a document without reading its
/// blocks, parsed once per scan.
#[derive(Default)]
pub(super) struct ZoneFilter {
    block_type: Option<BlockType>,
    content: Option<String>,
    lang: Option<String>,
    depth: Option<u8>,
    ids: Option<FxHashSet<i64>>,
    /// Values of `blocks.id`.
    block_ids: Option<FxHashSet<i64>>,
}

impl ZoneFilter {
    /// `id_column` is the column holding the document id in the scanned table.
    pub(super) fn new(where_expr: Option<&Expr>, id_column: &str) -> Self {
        let mut filter = Self::default();

        for conjunct in where_expr.map(flatten_and_conjuncts).unwrap_or_default() {
            if let Some(ids) = document_ids(conjunct, id_column) {
                filter.ids = Some(match filter.ids.take() {
                    Some(held) => held.intersection(&ids).copied().collect(),
                    None => ids,
                });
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
                    if let Some(bt) = val.as_deref().and_then(BlockType::from_str) {
                        filter.block_type = Some(bt);
                    }
                }
                Some("content") => filter.content = val,
                // lang = '' matches non-code blocks, which code_languages doesn't cover.
                Some("lang") => {
                    if let Some(s) = val.filter(|s| !s.is_empty()) {
                        filter.lang = Some(s);
                    }
                }
                // depth = 0 matches non-headings, which max_heading_depth doesn't cover.
                Some("depth") => {
                    if let Some(n) = int_val.and_then(|n| u8::try_from(n).ok())
                        && n > 0
                    {
                        filter.depth = Some(n);
                    }
                }
                _ => {}
            }
        }

        filter
    }

    /// [`new`](Self::new) for a scan of `blocks`, whose `id` also places a document.
    pub(super) fn for_blocks(where_expr: Option<&Expr>) -> Self {
        let mut filter = Self::new(where_expr, "document_id");

        for conjunct in where_expr.map(flatten_and_conjuncts).unwrap_or_default() {
            if let Some(ids) = document_ids(conjunct, "id") {
                filter.block_ids = Some(match filter.block_ids.take() {
                    Some(held) => held.intersection(&ids).copied().collect(),
                    None => ids,
                });
            }
        }

        filter
    }

    /// The documents of `docs` that the ids leave to be checked, in scan order.
    pub(super) fn slots<'d>(
        &self,
        docs: &'d DocumentVersion,
    ) -> Box<dyn Iterator<Item = BlockSlot> + 'd> {
        match (&self.ids, &self.block_ids) {
            (ids, Some(block_ids)) => {
                let mut slots = docs.slots_holding(block_ids);
                slots.retain(|s| {
                    ids.as_ref().is_none_or(|ids| {
                        ids.contains(&i64::from(docs.documents[s.position].id.get()))
                    })
                });
                Box::new(slots.into_iter())
            }
            (Some(ids), None) => Box::new(docs.slots_of(ids).into_iter()),
            (None, None) => Box::new(docs.slots()),
        }
    }

    /// Whether the document id alone rules `doc` out.
    pub(super) fn skips_id(&self, doc: &Document) -> bool {
        self.ids
            .as_ref()
            .is_some_and(|ids| !ids.contains(&i64::from(doc.id.get())))
    }

    /// Whether `doc` can be skipped without reading its blocks. Skips are never
    /// rechecked, so `true` only when no block can match.
    pub(super) fn skips(&self, doc: &Document) -> bool {
        let zone_maps = &doc.zone_maps;

        if self.skips_id(doc) {
            return true;
        }
        if let Some(lang) = &self.lang
            && !zone_maps.code_languages.contains(lang)
        {
            return true;
        }
        if let Some(depth) = self.depth
            && depth > zone_maps.max_heading_depth
        {
            return true;
        }

        // `content` alone could match a non-heading block.
        self.block_type == Some(BlockType::Heading)
            && self.content.as_ref().is_some_and(|content| {
                !zone_maps
                    .heading_contents
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(content))
            })
    }
}

/// The ids `id_column = n` or `id_column IN (n, ...)` allows; `None` for any
/// other shape, including text that would compare equal to a number.
pub(super) fn document_ids(conjunct: &Expr, id_column: &str) -> Option<FxHashSet<i64>> {
    let is_id = |e: &Expr| expr_col_name(e).as_deref() == Some(id_column);

    match conjunct {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let value = if is_id(left) {
                right
            } else if is_id(right) {
                left
            } else {
                return None;
            };
            Some(std::iter::once(expr_int_val(value)?).collect())
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated: false,
            ..
        } if is_id(expr) => list.iter().map(expr_int_val).collect(),
        _ => None,
    }
}

/// Whether `twj` is the real `blocks` table rather than a CTE shadowing it,
/// i.e. whether index hints apply and the WHERE recheck may be skipped.
pub(super) fn from_names_unshadowed_blocks(
    twj: &TableWithJoins,
    cte_scopes: &[FxHashMap<String, std::rc::Rc<QueryOutput>>],
) -> bool {
    let TableFactor::Table { name, .. } = &twj.relation else {
        return false;
    };
    if name.0.last().map(ident_value).unwrap_or("").to_lowercase() != "blocks" {
        return false;
    }

    !cte_scopes.iter().any(|scope| scope.contains_key("blocks"))
}

/// Index hint for a single conjunct (no `AND` handling).
fn hint_for_conjunct(expr: &Expr) -> IndexHint {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let col = expr_col_name(left).or_else(|| expr_col_name(right));
            let val = expr_str_val(right).or_else(|| expr_str_val(left));
            let int_val = expr_int_val(right).or_else(|| expr_int_val(left));

            match col.as_deref() {
                Some("block_type") => {
                    if let Some(s) = val
                        && let Some(bt) = BlockType::from_str(&s)
                    {
                        return IndexHint::BlockType(vec![bt]);
                    }
                    IndexHint::FullScan
                }
                Some("pre") => {
                    if let Some(n) = int_val.and_then(|n| u32::try_from(n).ok()) {
                        return IndexHint::PreExact(n);
                    }

                    IndexHint::FullScan
                }
                Some("content") => {
                    if let Some(s) = val {
                        return IndexHint::ContentExact(s);
                    }

                    IndexHint::FullScan
                }
                Some("lang") => {
                    if let Some(s) = val
                        && !s.is_empty()
                    {
                        return IndexHint::LangExact(s);
                    }
                    IndexHint::FullScan
                }
                Some("depth") => {
                    // depth 0 isn't indexed
                    if let Some(n) = int_val.and_then(|n| u8::try_from(n).ok())
                        && n > 0
                    {
                        return IndexHint::DepthExact(n);
                    }
                    IndexHint::FullScan
                }
                _ => IndexHint::FullScan,
            }
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated: false,
            ..
        } => {
            if expr_col_name(expr).as_deref() == Some("block_type") {
                // Every entry must be a known type, or the index would miss rows.
                let types: Option<Vec<BlockType>> = list
                    .iter()
                    .map(|e| expr_str_val(e).and_then(|s| BlockType::from_str(&s)))
                    .collect();
                if let Some(types) = types
                    && !types.is_empty()
                {
                    return IndexHint::BlockType(types);
                }
            }

            IndexHint::FullScan
        }
        Expr::Between {
            expr,
            negated: false,
            low,
            high,
        } => {
            if expr_col_name(expr).as_deref() == Some("pre")
                && let (Some(lo), Some(hi)) = (expr_int_val(low), expr_int_val(high))
                && let (Some(lo), Some(hi)) = (
                    u32::try_from(lo.max(0)).ok(),
                    u32::try_from(hi.min(i64::from(u32::MAX))).ok(),
                )
                && lo <= hi
            {
                return IndexHint::PreRange(lo, hi);
            }
            IndexHint::FullScan
        }
        Expr::Function(_) => match match_terms_from_expr(expr) {
            Some(terms) => IndexHint::TermMatch(terms),
            None => IndexHint::FullScan,
        },
        Expr::Nested(inner) => hint_for_conjunct(inner),
        _ => IndexHint::FullScan,
    }
}

/// Index hint candidates from all conjuncts; see [`SqlEngine::choose_best_hint`].
pub(super) fn candidate_hints_for_where(expr: &Expr) -> Vec<IndexHint> {
    flatten_and_conjuncts(expr)
        .into_iter()
        .map(hint_for_conjunct)
        .filter(|h| !matches!(h, IndexHint::FullScan))
        .collect()
}

/// Tokenized query terms of `match(content, 'terms')`, `None` for any other shape.
fn match_terms_from_expr(expr: &Expr) -> Option<Vec<String>> {
    let Expr::Function(f) = expr else {
        return None;
    };
    let name = f
        .name
        .0
        .last()
        .map(ident_value)
        .unwrap_or("")
        .to_lowercase();
    if name != "match" {
        return None;
    }

    let FunctionArguments::List(al) = &f.args else {
        return None;
    };
    let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(col)),
        FunctionArg::Unnamed(FunctionArgExpr::Expr(q)),
    ] = al.args.as_slice()
    else {
        return None;
    };
    if expr_col_name(col).as_deref() != Some("content") {
        return None;
    }

    let query_str = expr_str_val(q)?;
    let terms = tokenize(&query_str, context::tokenizer());
    if terms.is_empty() { None } else { Some(terms) }
}

/// Column name of a bare identifier or `alias.col`.
pub(super) fn expr_col_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(i) => Some(i.value.to_lowercase()),
        Expr::CompoundIdentifier(parts) => parts.last().map(|i| i.value.to_lowercase()),
        _ => None,
    }
}

pub(super) fn expr_str_val(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(v) => match &v.value {
            SqlValue::SingleQuotedString(s) | SqlValue::DoubleQuotedString(s) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn expr_int_val(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Value(v) => match &v.value {
            SqlValue::Number(n, _) => n.parse::<i64>().ok(),
            _ => None,
        },
        _ => None,
    }
}

impl BlockType {
    pub(super) fn from_str(s: &str) -> Option<Self> {
        match s {
            "heading" => Some(BlockType::Heading),
            "paragraph" => Some(BlockType::Paragraph),
            "code" => Some(BlockType::Code),
            "list" => Some(BlockType::List),
            "table_cell" => Some(BlockType::TableCell),
            "table_row" => Some(BlockType::TableRow),
            "table_align" => Some(BlockType::TableAlign),
            "blockquote" => Some(BlockType::Blockquote),
            "horizontal_rule" => Some(BlockType::HorizontalRule),
            "html" => Some(BlockType::Html),
            "yaml" => Some(BlockType::Yaml),
            "toml" => Some(BlockType::Toml),
            "math" => Some(BlockType::Math),
            "definition" => Some(BlockType::Definition),
            "footnote" => Some(BlockType::Footnote),
            _ => None,
        }
    }
}

impl<'a> SqlEngine<'a> {
    /// Matching-block count per hint across documents, read from the indexes.
    /// Documents `zone_filter` rules out are never loaded.
    /// Errors only on cancellation or deadline.
    pub(super) fn estimate_hint_costs(
        &self,
        hints: &[IndexHint],
        zone_filter: Option<&Expr>,
    ) -> Result<Vec<u64>, MqdbError> {
        let mut totals = vec![0; hints.len()];
        let docs = self.docs();
        let zone = ZoneFilter::for_blocks(zone_filter);
        // Documents outside, hints inside: a lazy store reads each one once.
        for slot in zone.slots(&docs) {
            let i = slot.position;
            if zone.skips(&docs.documents[i]) {
                continue;
            }
            limits::check()?;
            let view = self.doc_view(&docs, i)?;

            for (total, hint) in totals.iter_mut().zip(hints) {
                // The scan itself reports a document that cannot be read.
                let picked = view.index().ok().and_then(|index| hint.resolve(index));
                *total += picked.map_or(docs.block_len(i), |v| v.len()) as u64;
            }
        }

        Ok(totals)
    }

    /// Cheapest candidate (ties keep the first), or `FullScan` if none.
    pub(super) fn choose_best_hint(
        &self,
        candidates: Vec<IndexHint>,
        zone_filter: Option<&Expr>,
    ) -> Result<IndexHint, MqdbError> {
        // Pricing would load every index of a lazy store, where a first scan needs only that of `match()`.
        if candidates.len() <= 1 || self.docs().lazy.is_some() {
            let best = candidates
                .into_iter()
                .min_by_key(|hint| !matches!(hint, IndexHint::TermMatch(_)));
            return Ok(best.unwrap_or(IndexHint::FullScan));
        }

        let costs = self.estimate_hint_costs(&candidates, zone_filter)?;
        Ok(costs
            .into_iter()
            .zip(candidates)
            .min_by_key(|(cost, _)| *cost)
            .map_or(IndexHint::FullScan, |(_, h)| h))
    }
}
