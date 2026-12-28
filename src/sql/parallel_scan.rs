//! Filtering the blocks of documents in memory on several threads. Only `WHERE`
//! runs on them: the rows that pass reach the sink on the calling thread, in the
//! order of a serial scan.

use super::cancel::{self, CancelScope};
use super::column::Columns;
use super::compiled::CompiledExpr;
use super::context::{self, ContextScope};
use super::engine::SqlEngine;
use super::limits::{self, LimitScope};
use super::plan::ZoneFilter;
use super::profile;
use super::rows::{BlockPaths, BlockRowBuilder};
use super::value::Row;
use crate::block::{Block, DocumentId};
use crate::indexes::IndexHint;
use crate::{MqdbError, parallel, stats};
use sqlparser::ast::Expr;
use std::ops::ControlFlow;
use std::sync::atomic::Ordering::Relaxed;

/// Below this, starting threads costs more than they save.
pub(super) const MIN_PARALLEL_BLOCKS: usize = 16_384;
/// Blocks each thread filters before the passing rows are handed on, which
/// bounds the rows held and the work past a `LIMIT`.
const BLOCKS_PER_THREAD: usize = 8_192;

/// The blocks to read of one document.
struct Part<'d> {
    id: DocumentId,
    blocks: &'d [Block],
    /// Positions the index picked; `None` for all.
    picked: Option<Vec<u32>>,
    /// The `id` of the first block.
    first: u32,
}

struct Filtered {
    /// Positions, in their document, of the blocks that passed. Rows are built
    /// again for the sink, which is cheaper than handing them across threads.
    passed: Vec<u32>,
    scanned: u64,
    /// Cut short by the deadline or a cancel.
    stopped: bool,
}

impl<'a> SqlEngine<'a> {
    /// Feeds `sink` the blocks that pass `filter`, until it breaks.
    pub(super) fn scan_blocks_filtered(
        &self,
        columns: &Columns,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        filter: Option<&CompiledExpr<'_>>,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> Result<(), MqdbError> {
        if let Some(filter) = filter
            && let Some(threads) = self.scan_threads(filter)
        {
            return self.scan_blocks_parallel(columns, hint, zone_filter, filter, threads, sink);
        }

        self.scan_blocks(columns, hint, zone_filter, &mut |row| {
            if filter.is_none_or(|f| f.is_truthy(row)) {
                sink(row)
            } else {
                ControlFlow::Continue(())
            }
        })
    }

    /// How many threads to filter with; `None` to scan on this one.
    fn scan_threads(&self, filter: &CompiledExpr<'_>) -> Option<usize> {
        let threads = self.threads.unwrap_or_else(|| {
            std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
        });
        let docs = self.docs();
        let worth_it = || {
            let mut blocks = 0;
            (0..docs.documents.len()).any(|i| {
                blocks += docs.block_len(i);
                blocks >= self.parallel_min_blocks
            })
        };
        // Lazy documents are read through a cache that belongs to this thread.
        let resident = || (0..docs.documents.len()).all(|i| !docs.is_lazy_doc(i));

        (threads > 1
            && (filter.is_costly() || self.parallel_min_blocks == 1)
            && filter.is_parallel_safe()
            && worth_it()
            && resident())
        .then_some(threads)
    }

    fn scan_blocks_parallel(
        &self,
        columns: &Columns,
        hint: &IndexHint,
        zone_filter: Option<&Expr>,
        filter: &CompiledExpr<'_>,
        threads: usize,
        sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> Result<(), MqdbError> {
        let timer = profile::Timer::start();
        let docs = self.docs();
        let mut builder = BlockRowBuilder::new(columns.clone());
        let zone = ZoneFilter::new(zone_filter, "document_id");
        let (mut visited, mut pruned, mut scanned) = (0u64, 0u64, 0u64);
        let (mut parts, mut pending, mut first) = (Vec::new(), 0, 0u32);
        let batch = threads * BLOCKS_PER_THREAD.min(self.parallel_min_blocks);
        let mut flow = ControlFlow::Continue(());

        for i in 0..docs.documents.len() {
            visited += 1;
            let len = docs.block_len(i) as u32;
            let skip = zone_filter.is_some() && zone.skips(&docs.documents[i]);

            if zone_filter.is_some() {
                stats::ZONE_MAP_CHECKED.fetch_add(1, Relaxed);
                stats::ZONE_MAP_PRUNED.fetch_add(u64::from(skip), Relaxed);
                pruned += u64::from(skip);
            }

            if !skip {
                let picked = self.doc_view(&docs, i)?.candidates(hint)?;

                if picked.as_ref().is_none_or(|p| !p.is_empty()) {
                    pending += picked.as_ref().map_or(len as usize, Vec::len);
                    let doc = &docs.documents[i];
                    parts.push(Part {
                        id: doc.id,
                        blocks: &doc.blocks,
                        picked,
                        first,
                    });
                }
            }

            first += len;

            if pending >= batch {
                flow = filter_parts(&parts, &mut builder, filter, threads, &mut scanned, sink)?;
                parts.clear();
                pending = 0;

                if flow.is_break() {
                    break;
                }
            }
        }

        if flow.is_continue() {
            let _ = filter_parts(&parts, &mut builder, filter, threads, &mut scanned, sink)?;
        }

        timer.finish("scan", scanned, || {
            let mut detail = super::explain::describe_hint(hint);

            if zone_filter.is_some() {
                detail.push_str(&format!(
                    "; {pruned}/{visited} document(s) skipped by zone map"
                ));
            }

            detail.push_str(&format!("; filtered on up to {threads} threads"));
            detail
        });
        Ok(())
    }
}

fn filter_parts(
    parts: &[Part<'_>],
    builder: &mut BlockRowBuilder,
    filter: &CompiledExpr<'_>,
    threads: usize,
    scanned: &mut u64,
    sink: &mut dyn FnMut(&Row) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, MqdbError> {
    // What the filter and the rows read from the statement's thread.
    let (limits, cancel) = (limits::current(), cancel::current_flag());
    let (tokenizer, table_tokenizers) =
        context::with(|c| (c.tokenizer, c.table_tokenizers.clone()));

    let template = builder.clone();
    let results = parallel::map(parts, parts.len().div_ceil(threads), |part| {
        let _limits = LimitScope::enter(limits);
        let _cancel = cancel.clone().map(CancelScope::enter);
        let _context = ContextScope::enter(|c| {
            c.tokenizer = tokenizer;
            c.table_tokenizers = table_tokenizers.clone();
        });
        filter_part(part, template.clone(), filter)
    });

    if results.iter().any(|r| r.stopped) {
        limits::check()?;
        // The flag was lowered again after a thread had seen it.
        return Err(MqdbError::SqlExec("query cancelled".into()));
    }

    limits::check()?;

    let mut row = builder.scratch();

    for (part, result) in parts.iter().zip(results) {
        *scanned += result.scanned;

        if result.passed.is_empty() {
            continue;
        }

        let paths = builder.paths(part.blocks);

        for local in result.passed {
            part.fill(builder, &mut row, &paths, local);

            if sink(&row).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
    }

    Ok(ControlFlow::Continue(()))
}

impl Part<'_> {
    /// Makes `row` that of the block at `local`; `false` if there is none.
    fn fill(
        &self,
        builder: &mut BlockRowBuilder,
        row: &mut Row,
        paths: &BlockPaths,
        local: u32,
    ) -> bool {
        let Some(block) = self.blocks.get(local as usize) else {
            return false;
        };
        let at = local as usize;
        builder.fill(row, self.id, block, self.first + local, paths, at);
        true
    }
}

fn filter_part(
    part: &Part<'_>,
    mut builder: BlockRowBuilder,
    filter: &CompiledExpr<'_>,
) -> Filtered {
    let paths = builder.paths(part.blocks);
    let mut row = builder.scratch();
    let mut out = Filtered {
        passed: Vec::new(),
        scanned: 0,
        stopped: false,
    };
    let mut visit = |local: u32| {
        if limits::stop() {
            out.stopped = true;
            return ControlFlow::Break(());
        }

        if part.fill(&mut builder, &mut row, &paths, local) {
            out.scanned += 1;

            if filter.is_truthy(&row) {
                out.passed.push(local);
            }
        }

        ControlFlow::Continue(())
    };
    let _ = match &part.picked {
        Some(picked) => picked.iter().copied().try_for_each(&mut visit),
        None => (0..part.blocks.len() as u32).try_for_each(&mut visit),
    };

    out
}
