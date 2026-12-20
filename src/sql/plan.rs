//! Index-hint selection, zone-map skipping and join planning.

use super::analysis::ident_value;
use super::engine::SqlEngine;
use super::fts::query_tokenizer;
use super::limits;
use super::output::QueryOutput;
use crate::MqdbError;
use crate::block::BlockType;
use crate::document::ZoneMaps;
use crate::indexes::{IndexHint, tokenize};
use rustc_hash::FxHashMap;
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, InTarget, TableFactor,
    TableWithJoins, Value as SqlValue,
};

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

/// Whether `schema` has a column named `short` (lowercased, unqualified).
fn schema_has_short_col(schema: &[String], short: &str) -> bool {
    schema.iter().any(|c| {
        let cl = c.to_lowercase();
        cl == short || cl.split('.').next_back().unwrap_or(&cl) == short
    })
}

/// First `column = column` conjunct of `on` spanning both sides, as
/// `(left_key, right_key)`. `None` falls back to a cross join.
pub(super) fn find_equi_join_exprs<'a>(
    on: &'a Expr,
    left_cols: &[String],
    right_cols: &[String],
) -> Option<(&'a Expr, &'a Expr)> {
    for conjunct in flatten_and_conjuncts(on) {
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = conjunct
        else {
            continue;
        };
        let (Some(lname), Some(rname)) = (expr_col_name(left), expr_col_name(right)) else {
            continue;
        };
        if schema_has_short_col(left_cols, &lname) && schema_has_short_col(right_cols, &rname) {
            return Some((left, right));
        }

        if schema_has_short_col(right_cols, &lname) && schema_has_short_col(left_cols, &rname) {
            return Some((right, left));
        }
    }

    None
}

/// Whether a document can be skipped without reading its blocks. Skips are
/// never rechecked, so `true` only when no block can match.
pub(super) fn zone_map_skip(zone_maps: &ZoneMaps, where_expr: &Expr) -> bool {
    let mut eq_block_type: Option<BlockType> = None;
    let mut eq_content: Option<String> = None;
    let mut eq_lang: Option<String> = None;
    let mut eq_depth: Option<u8> = None;

    for conjunct in flatten_and_conjuncts(where_expr) {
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
            Some("content") => eq_content = val,
            // lang = '' matches non-code blocks, which code_languages doesn't cover.
            Some("lang") => {
                if let Some(s) = val
                    && !s.is_empty()
                {
                    eq_lang = Some(s);
                }
            }
            // depth = 0 matches non-headings, which max_heading_depth doesn't cover.
            Some("depth") => {
                if let Some(n) = int_val
                    && let Ok(n) = u8::try_from(n)
                    && n > 0
                {
                    eq_depth = Some(n);
                }
            }
            _ => {}
        }
    }

    if let Some(lang) = &eq_lang
        && !zone_maps.code_languages.contains(lang)
    {
        return true;
    }
    if let Some(depth) = eq_depth
        && depth > zone_maps.max_heading_depth
    {
        return true;
    }
    // `content` alone could match a non-heading block.
    if let Some(content) = &eq_content
        && eq_block_type == Some(BlockType::Heading)
        && !zone_maps
            .heading_contents
            .iter()
            .any(|h| h.eq_ignore_ascii_case(content))
    {
        return true;
    }

    false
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
    let terms = tokenize(&query_str, query_tokenizer());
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
        // Documents outside, hints inside: a lazy store reads each one once.
        for (i, doc) in self.store.documents().iter().enumerate() {
            if let Some(we) = zone_filter
                && zone_map_skip(&doc.zone_maps, we)
            {
                continue;
            }
            limits::check()?;
            let view = self.doc_view(i);

            for (total, hint) in totals.iter_mut().zip(hints) {
                *total += match &view {
                    Ok(view) => hint
                        .resolve(view.index())
                        .map(|v| v.len() as u64)
                        .unwrap_or(view.blocks().len() as u64),
                    // The scan itself reports a document that cannot be read.
                    Err(_) => self.store.doc_block_len(i) as u64,
                };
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
        // A sole candidate needs no pricing, and pricing would load documents.
        if candidates.len() <= 1 {
            return Ok(candidates.into_iter().next().unwrap_or(IndexHint::FullScan));
        }

        let costs = self.estimate_hint_costs(&candidates, zone_filter)?;
        Ok(costs
            .into_iter()
            .zip(candidates)
            .min_by_key(|(cost, _)| *cost)
            .map_or(IndexHint::FullScan, |(_, h)| h))
    }
}
