//! The `chunks()` table function: documents cut into pieces to embed or search.

use super::engine::SqlEngine;
use super::join::into_rows;
use super::limits;
use super::output::QueryOutput;
use super::plan::expr_int_val;
use super::rows::{block_anchors, section_paths};
use super::value::{Row, Value};
use crate::MqdbError;
use crate::block::{Block, BlockType};
use crate::export::{blocks_to_markdown, starts_table};
use sqlparser::ast::{FunctionArg, FunctionArgExpr, TableFunctionArgs};
use std::ops::Range;

const DEFAULT_MAX_CHARS: usize = 2000;

/// How many blocks from the start of `blocks` must stay together: a whole list
/// or table, else one.
fn unit_len(blocks: &[Block]) -> usize {
    let kind = |b: &Block| match b.block_type {
        BlockType::List => 1,
        BlockType::TableCell | BlockType::TableRow | BlockType::TableAlign => 2,
        _ => 0,
    };

    let first = kind(&blocks[0]);

    if first == 0 {
        return 1;
    }

    let mut in_table = false;
    blocks
        .iter()
        .take_while(|b| {
            let next_table = in_table && starts_table(b);
            in_table |= b.block_type == BlockType::TableCell;

            kind(b) == first && !next_table
        })
        .count()
}

/// The blocks of each chunk and its Markdown. A chunk stays within one section
/// and `max_chars`, unless a single unit is longer.
fn split(blocks: &[Block], max_chars: usize) -> Vec<(Range<usize>, String)> {
    let mut chunks: Vec<(Range<usize>, String)> = Vec::new();
    let mut size = 0;
    // Whether the next unit may join the last chunk.
    let mut open = false;
    let mut at = 0;

    while at < blocks.len() {
        let end = at + unit_len(&blocks[at..]);
        let text = blocks_to_markdown(&blocks[at..end]);
        let text = text.trim_end();
        let chars = text.chars().count();
        let heading = blocks[at].heading_depth().is_some();

        match chunks.last_mut() {
            Some((range, body)) if open && !heading && size + 2 + chars <= max_chars => {
                range.end = end;
                body.push_str("\n\n");
                body.push_str(text);
                size += 2 + chars;
            }
            _ => {
                chunks.push((at..end, text.to_string()));
                size = chars;
            }
        }

        open = true;
        at = end;
    }

    // A heading over nothing but subsections says no more than their `section_path`.
    chunks.retain(|(range, _)| {
        let first = &blocks[range.start];
        let bare = range.len() == 1 && first.heading_depth().is_some();
        let parent = blocks
            .get(range.end)
            .is_some_and(|next| next.heading_depth().is_some() && first.contains(next));

        !(bare && parent)
    });
    chunks
}

impl SqlEngine<'_> {
    pub(super) fn chunk_rows(
        &self,
        args: &TableFunctionArgs,
        prefix: &str,
    ) -> Result<Vec<Row>, MqdbError> {
        let usage = || {
            MqdbError::SqlExec(
                "chunks([max_chars [, doc_id]]) takes integers, with max_chars above 0".into(),
            )
        };
        let args = args
            .args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => expr_int_val(e).ok_or_else(usage),
                _ => Err(usage()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (max_chars, only) = match args.as_slice() {
            [] => (DEFAULT_MAX_CHARS, None),
            [max] => (usize::try_from(*max).map_err(|_| usage())?, None),
            [max, doc] => (usize::try_from(*max).map_err(|_| usage())?, Some(*doc)),
            _ => return Err(usage()),
        };

        if max_chars == 0 {
            return Err(usage());
        }

        let mut rows = Vec::new();
        let docs = self.docs();

        for (i, d) in docs.documents.iter().enumerate() {
            if only.is_some_and(|id| i64::from(d.id.get()) != id) {
                continue;
            }

            limits::check()?;
            let view = self.doc_view(&docs, i)?;
            let blocks = view.blocks()?;
            let path = d
                .path
                .as_ref()
                .map_or(Value::Null, |p| Value::str(p.to_string_lossy().as_ref()));
            let anchors = block_anchors(blocks);
            let sections = section_paths(blocks);

            for (n, (range, content)) in split(blocks, max_chars).into_iter().enumerate() {
                rows.push(vec![
                    Value::Int(i64::from(d.id.get())),
                    path.clone(),
                    Value::Int(n as i64),
                    Value::str(sections[range.start].as_ref()),
                    Value::str(anchors[range.start].as_str()),
                    Value::str(content),
                ]);
            }
        }

        let columns = [
            "doc_id",
            "path",
            "chunk",
            "section_path",
            "anchor",
            "content",
        ]
        .map(String::from)
        .to_vec();
        Ok(into_rows(QueryOutput { columns, rows }, prefix))
    }
}
