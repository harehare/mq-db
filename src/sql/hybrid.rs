//! `hybrid_search()`: BM25 and vector rankings of blocks merged by reciprocal rank fusion.

use super::engine::SqlEngine;
use super::fts::Bm25Corpus;
use super::limits;
use super::plan::{expr_int_val, expr_str_val};
use super::rows::{BlockRowBuilder, block_anchors, content_hash, qualified_block_columns};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::vector::parse_vector_text;
use rustc_hash::FxHashMap;
use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, TableFunctionArgs};

const USAGE: &str = "hybrid_search(table, 'query text', '[query vector]', k)";
/// The constant of the original RRF paper; it damps the lead of the top ranks.
const RRF_K: f64 = 60.0;
const MIN_POOL: usize = 100;
const MAX_K: usize = 100_000;

/// `(document position, block position)`.
type BlockRef = (usize, usize);

impl SqlEngine<'_> {
    /// The `k` best blocks, as `blocks` rows plus `score`. `table` holds
    /// `content_hash` and `embedding`, as `mq-db embed` writes them.
    pub(super) fn hybrid_search_rows(
        &self,
        args: &TableFunctionArgs,
        prefix: &str,
    ) -> Result<Vec<Row>, MqdbError> {
        let usage = || MqdbError::SqlExec(format!("usage: {USAGE}"));
        let exprs: Vec<&Expr> = args
            .args
            .iter()
            .map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(e),
                _ => Err(usage()),
            })
            .collect::<Result<_, _>>()?;
        let [table, query, vector, k] = exprs[..] else {
            return Err(usage());
        };
        let table = match table {
            Expr::Identifier(id) => id.value.clone(),
            e => expr_str_val(e).ok_or_else(usage)?,
        };
        let query = expr_str_val(query).ok_or_else(usage)?;
        let vector = expr_str_val(vector)
            .and_then(|v| parse_vector_text(&v))
            .ok_or_else(|| {
                MqdbError::SqlExec(
                    "hybrid_search: the query vector must be a JSON array of numbers".into(),
                )
            })?;
        let k = expr_int_val(k)
            .and_then(|k| usize::try_from(k).ok())
            .filter(|k| (1..=MAX_K).contains(k))
            .ok_or_else(|| {
                MqdbError::SqlExec(format!(
                    "hybrid_search: k must be an integer from 1 to {MAX_K}"
                ))
            })?;
        let pool = k.saturating_mul(4).clamp(MIN_POOL, MAX_K);
        let similarities = self.similarities_by_hash(&table, &vector, pool)?;

        let corpus = Bm25Corpus::from_engine(self)?;
        let mut lexical: Vec<(BlockRef, f64)> = Vec::new();
        let mut semantic: Vec<(BlockRef, f64)> = Vec::new();

        for di in 0..self.store.documents().len() {
            limits::check()?;
            let view = self.doc_view(di)?;

            for (bi, block) in view.blocks()?.iter().enumerate() {
                let score = corpus.score(&block.content, &query);

                if score > 0.0 {
                    lexical.push(((di, bi), score));
                }

                if !similarities.is_empty()
                    && let Some(&similarity) = similarities.get(&content_hash(block))
                {
                    semantic.push(((di, bi), similarity));
                }
            }
        }

        let mut fused: FxHashMap<BlockRef, f64> = FxHashMap::default();

        for ranking in [lexical, semantic] {
            add_reciprocal_ranks(&mut fused, ranking, pool);
        }

        let mut best: Vec<(BlockRef, f64)> = fused.into_iter().collect();
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        best.truncate(k);
        self.block_rows(&best, prefix)
    }

    /// Cosine similarity of the `pool` embeddings nearest to `vector`, keyed by `content_hash`.
    fn similarities_by_hash(
        &self,
        table: &str,
        vector: &[f32],
        pool: usize,
    ) -> Result<FxHashMap<String, f64>, MqdbError> {
        let rows =
            self.nearest_rows(&table.to_lowercase(), "embedding", vector, pool, None, "v")?;
        let mut out = FxHashMap::default();

        // Vectors of another length are skipped, which would leave BM25 alone.
        if rows.is_empty() && self.has_rows(table) {
            return Err(MqdbError::SqlExec(format!(
                "hybrid_search: no embedding in '{table}' has {} dimensions",
                vector.len()
            )));
        }

        for row in &rows {
            let column = |name: &str| {
                let found = row.columns.iter().position(|c| {
                    c.strip_prefix("v.")
                        .is_some_and(|c| c.eq_ignore_ascii_case(name))
                });
                found.map(|i| &row.values[i])
            };
            let (Some(hash), Some(score)) = (column("content_hash"), column("score")) else {
                return Err(MqdbError::SqlExec(format!(
                    "hybrid_search: table '{table}' has no column 'content_hash'"
                )));
            };

            if let (Some(hash), Value::Float(score)) = (hash.as_str(), score) {
                out.entry(hash.to_string()).or_insert(*score);
            }
        }

        Ok(out)
    }

    fn has_rows(&self, table: &str) -> bool {
        let tables = self.store.custom_tables.read().unwrap();
        tables
            .get(&table.to_lowercase())
            .is_some_and(|t| !t.rows.is_empty())
    }

    fn block_rows(&self, hits: &[(BlockRef, f64)], prefix: &str) -> Result<Vec<Row>, MqdbError> {
        let columns: std::sync::Arc<[String]> = qualified_block_columns(prefix)
            .iter()
            .cloned()
            .chain([format!("{prefix}.score")])
            .collect();
        let mut builder = BlockRowBuilder::new(columns);
        // Block ids number the blocks across all documents.
        let mut first_ids = Vec::with_capacity(self.store.documents().len());
        let mut next_id: u32 = 0;

        for doc in self.store.documents() {
            first_ids.push(next_id);
            next_id += doc.block_count;
        }

        let mut anchors: FxHashMap<usize, Vec<String>> = FxHashMap::default();
        let mut rows = Vec::with_capacity(hits.len());

        for &((di, bi), score) in hits {
            let view = self.doc_view(di)?;
            let blocks = view.blocks()?;
            let anchor = if builder.needs_anchor() {
                anchors.entry(di).or_insert_with(|| block_anchors(blocks))[bi].as_str()
            } else {
                ""
            };
            let mut row = builder.scratch();
            builder.fill(
                &mut row,
                view.doc().id,
                &blocks[bi],
                first_ids[di] + bi as u32,
                anchor,
            );
            row.values.push(Value::Float(score));
            rows.push(row);
        }

        Ok(rows)
    }
}

/// Adds `1 / (RRF_K + rank)` for the best `pool` of `ranking`; equal scores share a rank.
fn add_reciprocal_ranks(
    fused: &mut FxHashMap<BlockRef, f64>,
    mut ranking: Vec<(BlockRef, f64)>,
    pool: usize,
) {
    ranking.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranking.truncate(pool);
    let mut rank = 0;
    let mut previous = None;

    for (i, (block, score)) in ranking.into_iter().enumerate() {
        if previous != Some(score) {
            rank = i + 1;
            previous = Some(score);
        }

        *fused.entry(block).or_insert(0.0) += 1.0 / (RRF_K + rank as f64);
    }
}
