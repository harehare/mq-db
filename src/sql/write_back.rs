//! `UPDATE`/`DELETE`/`INSERT` on `blocks` with write-back to Markdown files.

use super::analysis::{expr_has_subquery, ident_value, validate_expr_columns};
use super::cancel::{CancelScope, CommitScope};
use super::column::ColumnRef;
use super::compiled::retain_matching;
use super::compiled::{CompiledExpr, eval_const};
use super::ddl::require_unqualified;
use super::engine::SqlEngine;
use super::inline_edit;
use super::limits::{self, LimitScope, QueryLimits};
use super::output::QueryOutput;
use super::output::ok_result;
use super::parsed::{Kind, ParsedStatement};
use super::rewrite::fold_constants;
use super::source_file;
use super::text_edit;
use super::value::{Value, float_to_i64};
use crate::block::DocumentId;
use crate::block::{Block, BlockType};
use crate::indexes::IndexHint;
use crate::source_changes::SourceChanges;
use crate::{DocumentStore, MqdbError};
use rustc_hash::{FxHashMap, FxHashSet};
use sqlparser::ast::{
    AssignmentTarget, Expr, FromTable, Insert, SetExpr, Statement, TableFactor, TableObject,
    TableWithJoins, Values,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// A row targeted by `UPDATE`/`DELETE`, keyed by `(document_id, pre)` since the
/// SQL `id` column is not stored on [`Block`].
struct MatchedBlockEdit {
    document_id: DocumentId,
    pub(super) pre: u32,
    /// `Some(rendered content)` for `UPDATE`, `None` for `DELETE`.
    new_content: Option<String>,
}

fn single_table_name(twj: &TableWithJoins) -> Result<String, MqdbError> {
    if !twj.joins.is_empty() {
        return Err(MqdbError::SqlExec(
            "UPDATE/DELETE with write-back do not support joins".into(),
        ));
    }

    match &twj.relation {
        TableFactor::Table { name, .. } => require_unqualified(name),
        _ => Err(MqdbError::SqlExec(
            "unsupported UPDATE/DELETE target".into(),
        )),
    }
}

/// Whether `sql` would modify Markdown files. A non-plain table target counts
/// as yes; unparsable SQL as no.
pub fn statement_needs_write_back(sql: &str) -> bool {
    ParsedStatement::parse(sql).is_ok_and(|p| p.needs_write_back())
}

pub(super) fn statement_writes_markdown(stmt: &Statement) -> bool {
    let is_blocks = |twj: &TableWithJoins| single_table_name(twj).is_ok_and(|n| n == "blocks");

    match stmt {
        Statement::Update(update) => {
            single_table_name(&update.table).map_or(true, |n| n == "blocks")
        }
        Statement::Delete(delete) => {
            let (FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables)) =
                &delete.from;
            tables.len() != 1 || tables.iter().any(is_blocks) || !delete.tables.is_empty()
        }
        Statement::Insert(ins) => match &ins.table {
            TableObject::TableName(name) => {
                require_unqualified(name).map_or(true, |n| n == "blocks")
            }
            _ => true,
        },
        _ => false,
    }
}

fn has_row_clauses(stmt: &Statement) -> bool {
    match stmt {
        Statement::Insert(i) => {
            i.returning.is_some() || i.on.is_some() || i.or.is_some() || i.replace_into || i.ignore
        }
        Statement::Update(u) => u.returning.is_some(),
        Statement::Delete(d) => d.returning.is_some(),
        _ => false,
    }
}

/// Collects matched rows, evaluating `set_value` per row (`None` for `DELETE`).
fn collect_matched_edits(
    store: &DocumentStore,
    target: &TableWithJoins,
    selection: Option<&Expr>,
    set_value: Option<&Expr>,
) -> Result<Vec<MatchedBlockEdit>, MqdbError> {
    let table_name = single_table_name(target)?;

    if table_name != "blocks" {
        return Err(MqdbError::SqlExec(format!(
            "UPDATE/DELETE with write-back is only supported on 'blocks' (got '{table_name}')"
        )));
    }

    // Subqueries see what the transaction changed.
    let engine = SqlEngine::with_session(store, store.write_session)?;
    let columns = engine.schema(&target.relation);

    for expr in selection.into_iter().chain(set_value) {
        validate_expr_columns(expr, &columns)?;
    }

    let mut rows = engine.materialise_from_with_hint(
        std::slice::from_ref(target),
        &IndexHint::FullScan,
        None,
        None,
    )?;
    if let Some(sel) = selection {
        let resolved = fold_constants(&engine.resolve_subqueries(sel, None)?);
        retain_matching(&mut rows, &resolved);
    }

    limits::check()?;

    let set_value = set_value
        .zip(rows.first())
        .map(|(expr, first)| CompiledExpr::new(expr, &first.columns));
    rows.iter()
        .map(|row| {
            if limits::stop() {
                limits::check()?;
            }

            let document_id = DocumentId::new(
                row.get(ColumnRef::bare("document_id"))
                    .and_then(Value::as_i64)
                    .ok_or_else(|| MqdbError::SqlExec("matched row missing document_id".into()))?
                    as u32,
            );
            let pre = row
                .get(ColumnRef::bare("pre"))
                .and_then(Value::as_i64)
                .ok_or_else(|| MqdbError::SqlExec("matched row missing pre".into()))?
                as u32;
            let new_content = set_value.as_ref().map(|expr| expr.eval(row).display());
            Ok(MatchedBlockEdit {
                document_id,
                pre,
                new_content,
            })
        })
        .collect()
}

/// Extra rendering inputs for non-text blocks.
#[derive(Default, Clone)]
struct RenderOpts {
    depth: Option<u8>,
    lang: Option<String>,
    meta: Option<String>,
    /// `false` renders an indented (non-fenced) code block.
    indented_code: bool,
}

/// Whether `UPDATE ... SET content` can rewrite blocks of this type.
fn is_updatable_type(bt: &BlockType) -> bool {
    matches!(
        bt,
        BlockType::Heading
            | BlockType::Paragraph
            | BlockType::Code
            | BlockType::Blockquote
            | BlockType::Math
            | BlockType::Html
            | BlockType::List
            | BlockType::TableCell
    )
}

/// Whether `INSERT INTO blocks` can create blocks of this type. A table cell
/// cannot be inserted on its own.
fn is_insertable_type(bt: &BlockType) -> bool {
    is_updatable_type(bt) && *bt != BlockType::TableCell
}

const WRITABLE_TYPES: &str = "heading/paragraph/code/blockquote/math/html/list";

/// Markdown for a block replaced or inserted as whole lines (list items and
/// table cells are edited in place, see [`Action`]).
fn render_markdown_for(
    block_type: &BlockType,
    opts: &RenderOpts,
    content: &str,
) -> Result<String, MqdbError> {
    match block_type {
        BlockType::Heading => Ok(format!(
            "{} {}",
            "#".repeat(opts.depth.unwrap_or(1).max(1) as usize),
            content
        )),
        BlockType::Paragraph | BlockType::Html => Ok(content.to_string()),
        BlockType::Code if opts.indented_code => Ok(content
            .lines()
            .map(|l| format!("    {l}"))
            .collect::<Vec<_>>()
            .join("\n")),
        BlockType::Code => {
            let longest_run = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
            let fence = "`".repeat((longest_run + 1).max(3));
            let mut info = opts.lang.clone().unwrap_or_default();

            if let Some(meta) = opts.meta.as_deref().filter(|m| !m.is_empty()) {
                info.push(' ');
                info.push_str(meta);
            }

            Ok(format!("{fence}{info}\n{content}\n{fence}"))
        }
        BlockType::Math => Ok(format!("$$\n{content}\n$$")),
        BlockType::Blockquote => Ok(content
            .lines()
            .map(|l| {
                if l.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {l}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")),
        other => Err(MqdbError::SqlExec(format!(
            "write-back is only supported for {WRITABLE_TYPES} blocks (found {})",
            other.as_str()
        ))),
    }
}

/// Replacement text for `block`, keeping its depth / language / fence style.
fn render_replacement(block: &Block, new_content: &str) -> Result<String, MqdbError> {
    let prop_str = |k: &str| {
        block
            .properties
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let opts = RenderOpts {
        depth: block.heading_depth(),
        lang: prop_str("lang"),
        meta: prop_str("meta"),
        indented_code: block
            .properties
            .get("fence")
            .and_then(|v| v.as_bool())
            .is_some_and(|f| !f),
    };
    render_markdown_for(&block.block_type, &opts, new_content)
}

/// One planned change to a document's source text. Line numbers are
/// 1-based; columns count UTF-16 units, as the parser reports them.
enum Action {
    /// Replace lines `start_line..=end_line` with `text`.
    ReplaceLines {
        start_line: usize,
        end_line: usize,
        text: String,
    },
    /// Replace between two `(line, column)` points; used for list items, keeping
    /// indent, marker and checkbox.
    ReplaceRange {
        start: (usize, usize),
        end: (usize, usize),
        text: String,
    },
    /// Replace one cell of the table row on `line`.
    SetCell {
        line: usize,
        column: usize,
        text: String,
    },
    /// Remove lines `start_line..=end_line`.
    RemoveLines { start_line: usize, end_line: usize },
}

impl Action {
    /// Start position. Apply largest first so pending positions stay valid.
    fn position(&self) -> (usize, usize) {
        match self {
            Action::ReplaceLines { start_line, .. } | Action::RemoveLines { start_line, .. } => {
                (*start_line, 0)
            }
            Action::ReplaceRange { start, .. } => *start,
            Action::SetCell { line, column, .. } => (*line, *column),
        }
    }
}

fn single_line(what: &str, text: &str) -> Result<(), MqdbError> {
    if text.contains(['\n', '\r']) {
        return Err(MqdbError::SqlExec(format!(
            "{what} content must be a single line"
        )));
    }

    Ok(())
}

/// Decides how to apply `edit` to `block`. `matched` holds the `pre` of every
/// block the statement touches in this document.
fn plan_edit(
    blocks: &[Block],
    block: &Block,
    edit: &MatchedBlockEdit,
    matched: &FxHashSet<u32>,
    original: &str,
) -> Result<Action, MqdbError> {
    let span = block.span.as_ref().ok_or_else(|| {
        MqdbError::SqlExec("write-back requires source spans; reindex without --no-spans".into())
    })?;
    let Some(new_content) = edit.new_content.as_deref() else {
        match block.block_type {
            BlockType::TableCell | BlockType::TableAlign | BlockType::TableRow => {
                return Err(MqdbError::SqlExec(
                    "write-back cannot delete a table cell or row on its own; \
                     UPDATE the cell's content instead"
                        .into(),
                ));
            }
            BlockType::List => {
                let nested = list_descendants(blocks, block);

                if nested.iter().any(|b| !matched.contains(&b.pre)) {
                    return Err(MqdbError::SqlExec(format!(
                        "list item '{}' has nested items; delete those in the same \
                         statement, or the nested items would be left behind",
                        block.content.lines().next().unwrap_or("")
                    )));
                }
            }
            _ => {}
        }

        return Ok(Action::RemoveLines {
            start_line: span.start_line,
            end_line: span.end_line,
        });
    };
    match block.block_type {
        BlockType::List => {
            single_line("list item", new_content)?;
            Ok(Action::ReplaceRange {
                start: (span.start_line, span.start_col),
                end: (span.end_line, span.end_col),
                text: new_content.to_string(),
            })
        }
        BlockType::TableCell => {
            let column = block
                .properties
                .get("column")
                .and_then(|v| v.as_int())
                .and_then(|c| usize::try_from(c).ok())
                .ok_or_else(|| MqdbError::SqlExec("table cell has no column number".into()))?;
            text_edit::escape_cell(new_content)?;
            Ok(Action::SetCell {
                line: span.start_line,
                column,
                text: new_content.to_string(),
            })
        }
        BlockType::Paragraph => {
            let source = original
                .lines()
                .skip(span.start_line.saturating_sub(1))
                .take(span.end_line + 1 - span.start_line.max(1))
                .collect::<Vec<_>>()
                .join("\n");
            // `content` is the paragraph without its link/emphasis markup;
            // edit only the changed text so that markup survives.
            let text = if *source == *block.content {
                render_replacement(block, new_content)?
            } else {
                inline_edit::splice_paragraph(original, span, &block.content, new_content)
                    .ok_or_else(|| {
                        MqdbError::SqlExec(format!(
                            "paragraph '{}' contains links or formatting, and this change cannot be \
                             placed in its Markdown unambiguously; to replace the whole paragraph, \
                             DELETE it and INSERT a new one",
                            block.content.lines().next().unwrap_or("")
                        ))
                    })?
            };
            Ok(Action::ReplaceLines {
                start_line: span.start_line,
                end_line: span.end_line,
                text,
            })
        }
        _ => Ok(Action::ReplaceLines {
            start_line: span.start_line,
            end_line: span.end_line,
            text: render_replacement(block, new_content)?,
        }),
    }
}

/// List blocks nested under `item`.
fn list_descendants<'a>(blocks: &'a [Block], item: &Block) -> Vec<&'a Block> {
    let level = list_level(item);
    let Some(idx) = blocks.iter().position(|b| b.pre == item.pre) else {
        return Vec::new();
    };
    blocks[idx + 1..]
        .iter()
        .take_while(|b| b.block_type == BlockType::List && list_level(b) > level)
        .collect()
}

fn list_level(block: &Block) -> i64 {
    block
        .properties
        .get("level")
        .and_then(|v| v.as_int())
        .unwrap_or(0)
}

/// Applies one [`Action`] to `lines`.
fn apply_action(lines: &mut Vec<String>, action: &Action) -> Result<(), MqdbError> {
    let stale = |line: usize| {
        MqdbError::SqlExec(format!(
            "line {line} no longer matches the index; the file changed since it was indexed (re-run `mq-db index`)"
        ))
    };
    match action {
        Action::ReplaceLines {
            start_line,
            end_line,
            text,
        } => {
            let start = start_line.saturating_sub(1);
            let end = (*end_line).min(lines.len());

            if start < end && start < lines.len() {
                lines.splice(start..end, std::iter::once(text.clone()));
            }
        }
        Action::RemoveLines {
            start_line,
            end_line,
        } => {
            let start = start_line.saturating_sub(1);
            let end = (*end_line).min(lines.len());

            if start < end && start < lines.len() {
                text_edit::remove_lines(lines, start, end);
            }
        }
        Action::ReplaceRange { start, end, text } => {
            let (first, last) = (start.0.checked_sub(1), end.0.checked_sub(1));
            let (Some(first), Some(last)) = (first, last) else {
                return Err(stale(start.0));
            };
            if first > last || last >= lines.len() {
                return Err(stale(start.0));
            }

            let from =
                text_edit::byte_offset(&lines[first], start.1).ok_or_else(|| stale(start.0))?;
            let to = text_edit::byte_offset(&lines[last], end.1).ok_or_else(|| stale(end.0))?;
            let prefix = &lines[first][..from];

            if !text_edit::is_list_prefix(prefix) {
                return Err(stale(start.0));
            }

            let replaced = format!("{prefix}{text}{}", &lines[last][to..]);
            lines.splice(first..=last, std::iter::once(replaced));
        }
        Action::SetCell { line, column, text } => {
            let idx = line.checked_sub(1).filter(|i| *i < lines.len());
            let idx = idx.ok_or_else(|| stale(*line))?;
            lines[idx] = text_edit::set_table_cell(&lines[idx], *column, text)?;
        }
    }

    Ok(())
}

/// One document's new source text, computed and checked but not yet written.
struct Patch {
    doc_id: DocumentId,
    path: PathBuf,
    target: PathBuf,
    original: String,
    patched: String,
}

fn commit_patches(store: &mut DocumentStore, patches: Vec<Patch>) -> Result<(), MqdbError> {
    let mut changes = SourceChanges::default();

    for p in &patches {
        store.writable_path(&p.target, false)?;

        if !changes.add(p.path.clone(), p.target.clone(), &p.original, &p.patched) {
            return Err(MqdbError::SqlExec(format!(
                "several documents in this statement share the source file {}; edit them in separate statements",
                p.target.display()
            )));
        }
    }

    store.check_not_busy(store.write_session)?;
    let items: Vec<_> = patches
        .into_iter()
        .map(|p| (p.doc_id, p.patched, Some(p.path)))
        .collect();

    if store.in_transaction_of(store.write_session) {
        limits::commit_point()?;
    } else {
        changes.prepare(store)?;
    }

    store.replace_documents_and_files(&items, changes)
}

fn read_source(store: &DocumentStore, path: &Path) -> Result<(PathBuf, String), MqdbError> {
    let target = std::fs::canonicalize(path)?;
    let text = match store.deferred_source(&target) {
        Some(text) => text,
        None => std::fs::read_to_string(&target)?,
    };
    Ok((target, text))
}

/// How many blocks of `patched`, the new text of `doc_id`, are not among the old ones
/// left alone, which are all but those whose `pre` is in `edited`. Fails if one of
/// those left alone would change or disappear.
fn count_new_blocks(
    store: &DocumentStore,
    doc_id: DocumentId,
    edited: &FxHashSet<u32>,
    patched: &str,
) -> Result<usize, MqdbError> {
    let doc = store
        .get_document(doc_id)
        .ok_or_else(|| MqdbError::SqlExec(format!("no such document: {doc_id}")))?;
    let new_blocks = source_file::parse_blocks(doc, patched)?;
    let mut kept = doc
        .blocks
        .iter()
        .filter(|b| !edited.contains(&b.pre))
        .peekable();
    let mut added = 0;

    for new in &new_blocks {
        let is_kept = kept.next_if(|old| {
            old.block_type == new.block_type
                && old.content == new.content
                && old.properties == new.properties
        });

        if is_kept.is_none() {
            added += 1;
        }
    }

    if kept.next().is_some() {
        return Err(MqdbError::SqlExec(
            "the number of changed rows cannot be checked: the new Markdown would also change \
             other blocks"
                .into(),
        ));
    }

    Ok(added)
}

/// Patches each affected source file from its current content and re-parses it.
/// Returns the number of blocks matched or, if `count_parsed`, of those that change
/// once the new text is parsed.
fn apply_matched_edits(
    store: &mut DocumentStore,
    edits: Vec<MatchedBlockEdit>,
    count_parsed: bool,
) -> Result<usize, MqdbError> {
    let mut by_doc: FxHashMap<DocumentId, Vec<MatchedBlockEdit>> = FxHashMap::default();

    for edit in edits {
        by_doc.entry(edit.document_id).or_default().push(edit);
    }

    let mut affected = 0usize;
    let mut patches = Vec::with_capacity(by_doc.len());

    for (doc_id, doc_edits) in by_doc {
        limits::check()?;
        let (path, target, original, mut actions) = {
            let doc = store
                .get_document(doc_id)
                .ok_or_else(|| MqdbError::SqlExec(format!("no such document: {doc_id}")))?;
            let path = doc.path.clone().ok_or_else(|| {
                MqdbError::SqlExec(
                    "cannot write back: document has no source file (added via add_str)".into(),
                )
            })?;

            let (target, original) = read_source(store, &path)?;
            source_file::ensure_fresh(doc, &original)?;

            let matched: FxHashSet<u32> = doc_edits.iter().map(|e| e.pre).collect();
            let mut actions = Vec::with_capacity(doc_edits.len());

            for edit in &doc_edits {
                let block = doc
                    .blocks
                    .iter()
                    .find(|b| b.pre == edit.pre)
                    .ok_or_else(|| MqdbError::SqlExec("matched block no longer exists".into()))?;
                actions.push(plan_edit(&doc.blocks, block, edit, &matched, &original)?);
            }

            (path, target, original, actions)
        };

        let mut source = source_file::SourceLines::parse(&original)?;
        // Bottom-up so positions don't shift.
        actions.sort_by_key(|a| std::cmp::Reverse(a.position()));

        for action in &actions {
            apply_action(&mut source.lines, action)?;
        }

        let patched = source.join();
        affected += if count_parsed {
            let edited = doc_edits.iter().map(|e| e.pre).collect();
            let added = count_new_blocks(store, doc_id, &edited, &patched)?;

            // The first new blocks of an `UPDATE` are the matched ones, rewritten.
            if doc_edits.iter().any(|e| e.new_content.is_some()) {
                added.max(doc_edits.len())
            } else {
                added + doc_edits.len()
            }
        } else {
            doc_edits.len()
        };
        patches.push(Patch {
            doc_id,
            path,
            target,
            original,
            patched,
        });
    }

    // Everything is planned and checked; only now change anything.
    commit_patches(store, patches)?;
    Ok(affected)
}

/// A block to insert via `INSERT INTO blocks`.
struct NewBlockSpec {
    document_id: DocumentId,
    pub(super) block_type: BlockType,
    pub(super) content: String,
    /// Required (1-6) iff `block_type` is `Heading`.
    pub(super) depth: Option<u8>,
    /// Info-string language; only valid for `Code`.
    lang: Option<String>,
    /// `pre` of the block to insert after; `None` appends at document end.
    after_pre: Option<u32>,
    /// Position within `VALUES`, to preserve order among same-anchor rows.
    row_index: usize,
}

#[derive(Clone, Copy)]
enum InsertColumn {
    DocumentId,
    BlockType,
    Content,
    Depth,
    AfterPre,
    Lang,
}

impl InsertColumn {
    fn parse(name: &str) -> Result<Self, MqdbError> {
        match name {
            "document_id" => Ok(Self::DocumentId),
            "block_type" => Ok(Self::BlockType),
            "content" => Ok(Self::Content),
            "depth" => Ok(Self::Depth),
            "after_pre" => Ok(Self::AfterPre),
            "lang" => Ok(Self::Lang),
            _ => Err(MqdbError::SqlExec(format!(
                "write-back INSERT INTO blocks does not support column '{name}'"
            ))),
        }
    }
}

/// Rejects rather than truncates, so a wrong number never names another document or block.
fn integer<T: TryFrom<i64>>(value: &Value, column: &str) -> Result<T, MqdbError> {
    let whole = match *value {
        Value::Int(n) => Some(n),
        Value::Float(f) if f.fract() == 0.0 => float_to_i64(f),
        _ => None,
    };
    let n = whole.ok_or_else(|| MqdbError::SqlExec(format!("{column} must be an integer")))?;

    T::try_from(n).map_err(|_| MqdbError::SqlExec(format!("{column} is out of range: {n}")))
}

/// Parses `INSERT INTO blocks`; needs a column list and literal `VALUES`.
fn collect_new_blocks(ins: &Insert) -> Result<Vec<NewBlockSpec>, MqdbError> {
    if ins.columns.is_empty() {
        return Err(MqdbError::SqlExec(
            "write-back INSERT INTO blocks requires an explicit column list".into(),
        ));
    }

    let columns = ins
        .columns
        .iter()
        .map(|c| {
            let name = c.0.last().map(ident_value).unwrap_or("").to_lowercase();
            InsertColumn::parse(&name)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let source = ins
        .source
        .as_ref()
        .ok_or_else(|| MqdbError::SqlExec("INSERT requires VALUES".into()))?;
    let SetExpr::Values(Values { rows, .. }) = source.body.as_ref() else {
        return Err(MqdbError::SqlExec(
            "write-back INSERT INTO blocks only supports VALUES, not INSERT ... SELECT".into(),
        ));
    };

    rows.iter()
        .enumerate()
        .map(|(row_index, row)| {
            if row.len() != columns.len() {
                return Err(MqdbError::SqlExec(format!(
                    "expected {} values, got {}",
                    columns.len(),
                    row.len()
                )));
            }

            let mut document_id: Option<u32> = None;
            let mut block_type: Option<BlockType> = None;
            let mut content: Option<String> = None;
            let mut depth: Option<u8> = None;
            let mut after_pre: Option<u32> = None;
            let mut lang: Option<String> = None;

            for (&column, expr) in columns.iter().zip(row.iter()) {
                validate_expr_columns(expr, &[])?;

                if expr_has_subquery(expr) {
                    return Err(MqdbError::SqlExec(format!(
                        "unsupported: a subquery in INSERT INTO blocks: {expr}"
                    )));
                }

                let value = eval_const(expr);
                let text = || (!value.is_null()).then(|| value.display());

                match column {
                    InsertColumn::DocumentId => {
                        document_id = Some(integer(&value, "document_id")?);
                    }
                    InsertColumn::BlockType => {
                        let s = value.as_str().ok_or_else(|| {
                            MqdbError::SqlExec("block_type must be a string".into())
                        })?;
                        let bt = BlockType::from_str(&s.to_lowercase())
                            .filter(is_insertable_type)
                            .ok_or_else(|| {
                                MqdbError::SqlExec(format!(
                                    "write-back is only supported for {WRITABLE_TYPES} blocks (found {s})"
                                ))
                            })?;
                        block_type = Some(bt);
                    }
                    InsertColumn::Content => content = text(),
                    InsertColumn::Depth => {
                        depth = match value {
                            Value::Null => None,
                            _ => Some(integer(&value, "depth")?),
                        };
                    }
                    InsertColumn::Lang => lang = text(),
                    InsertColumn::AfterPre => {
                        after_pre = match value {
                            Value::Null => None,
                            _ => Some(integer(&value, "after_pre")?),
                        };
                    }
                }
            }

            let document_id = DocumentId::new(document_id.ok_or_else(|| {
                MqdbError::SqlExec("INSERT INTO blocks requires document_id".into())
            })?);
            let block_type = block_type
                .ok_or_else(|| MqdbError::SqlExec("INSERT INTO blocks requires block_type".into()))?;
            let content = content.ok_or_else(|| {
                MqdbError::SqlExec("INSERT INTO blocks requires non-NULL content".into())
            })?;

            if block_type == BlockType::List {
                single_line("list item", &content)?;
            }

            match block_type {
                BlockType::Heading => match depth {
                    None => {
                        return Err(MqdbError::SqlExec(
                            "INSERT INTO blocks requires depth (1-6) for block_type 'heading'"
                                .into(),
                        ));
                    }
                    Some(d) if !(1..=6).contains(&d) => {
                        return Err(MqdbError::SqlExec(
                            "depth must be between 1 and 6 for block_type 'heading'".into(),
                        ));
                    }
                    Some(_) => {}
                },
                _ if depth.is_some() => {
                    return Err(MqdbError::SqlExec(
                        "depth is only valid for block_type 'heading'".into(),
                    ));
                }
                _ => {}
            }

            if lang.is_some() && block_type != BlockType::Code {
                return Err(MqdbError::SqlExec(
                    "lang is only valid for block_type 'code'".into(),
                ));
            }

            Ok(NewBlockSpec {
                document_id,
                block_type,
                content,
                depth,
                lang,
                after_pre,
                row_index,
            })
        })
        .collect()
}

/// What to write for one inserted block.
enum Rendered {
    /// Ready-made text, separated from its neighbours by blank lines.
    Block(String),
    /// A sibling list item: copies the indent and marker of the item at
    /// (`marker_line`, `text_col`), with no blank lines.
    ListItem {
        marker_line: usize,
        text_col: usize,
        content: String,
    },
}

struct Insertion {
    /// 0-indexed line to insert before; `usize::MAX` = end of file.
    at: usize,
    row_index: usize,
    rendered: Rendered,
}

/// Splices rendered blocks into source files and re-parses them. Returns the
/// number of `specs` or, if `count_parsed`, of blocks they parse to.
fn apply_new_blocks(
    store: &mut DocumentStore,
    specs: Vec<NewBlockSpec>,
    count_parsed: bool,
) -> Result<usize, MqdbError> {
    let mut by_doc: FxHashMap<DocumentId, Vec<NewBlockSpec>> = FxHashMap::default();

    for spec in specs {
        by_doc.entry(spec.document_id).or_default().push(spec);
    }

    let mut inserted = 0usize;
    let mut patches = Vec::with_capacity(by_doc.len());

    for (doc_id, doc_specs) in by_doc {
        limits::check()?;
        let (path, target, original, mut insertions) = {
            let doc = store
                .get_document(doc_id)
                .ok_or_else(|| MqdbError::SqlExec(format!("no such document: {doc_id}")))?;
            let path = doc.path.clone().ok_or_else(|| {
                MqdbError::SqlExec(
                    "cannot write back: document has no source file (added via add_str)".into(),
                )
            })?;

            let (target, original) = read_source(store, &path)?;
            source_file::ensure_fresh(doc, &original)?;

            let mut insertions = Vec::with_capacity(doc_specs.len());

            for spec in &doc_specs {
                let anchor = match spec.after_pre {
                    Some(pre) => {
                        Some(doc.blocks.iter().find(|b| b.pre == pre).ok_or_else(|| {
                            MqdbError::SqlExec(format!(
                                "after_pre {pre} does not match any block in document {doc_id}"
                            ))
                        })?)
                    }
                    None => None,
                };
                let anchor_span = match anchor {
                    Some(block) => Some(block.span.as_ref().ok_or_else(|| {
                        MqdbError::SqlExec(
                            "write-back requires source spans; reindex without --no-spans".into(),
                        )
                    })?),
                    None => None,
                };
                let mut at = anchor_span.map_or(usize::MAX, |span| span.end_line);

                let rendered = match (&spec.block_type, anchor, anchor_span) {
                    (BlockType::List, Some(block), Some(span))
                        if block.block_type == BlockType::List =>
                    {
                        // After the anchor's whole subtree, not between it and
                        // its nested items.
                        let subtree_end = list_descendants(&doc.blocks, block)
                            .iter()
                            .filter_map(|b| b.span.as_ref())
                            .map(|s| s.end_line)
                            .fold(span.end_line, usize::max);
                        at = subtree_end;
                        Rendered::ListItem {
                            marker_line: span.start_line,
                            text_col: span.start_col,
                            content: spec.content.clone(),
                        }
                    }
                    // A list item with no list item to follow starts a new list.
                    (BlockType::List, _, _) => Rendered::Block(format!("- {}", spec.content)),
                    _ => {
                        let opts = RenderOpts {
                            depth: spec.depth,
                            lang: spec.lang.clone(),
                            ..RenderOpts::default()
                        };
                        Rendered::Block(render_markdown_for(
                            &spec.block_type,
                            &opts,
                            &spec.content,
                        )?)
                    }
                };
                insertions.push(Insertion {
                    at,
                    row_index: spec.row_index,
                    rendered,
                });
            }

            (path, target, original, insertions)
        };

        let mut source = source_file::SourceLines::parse(&original)?;
        let lines = &mut source.lines;

        for insertion in &mut insertions {
            if insertion.at == usize::MAX {
                insertion.at = lines.len();
            }
        }

        // Bottom-up; ties keep `VALUES` order.
        insertions.sort_by_key(|ins| (std::cmp::Reverse(ins.at), std::cmp::Reverse(ins.row_index)));

        for insertion in &insertions {
            let at = insertion.at.min(lines.len());
            let (text, tight) = match &insertion.rendered {
                Rendered::Block(text) => (text.clone(), false),
                Rendered::ListItem {
                    marker_line,
                    text_col,
                    content,
                } => {
                    let stale = || {
                        MqdbError::SqlExec(format!(
                            "line {marker_line} no longer matches the index; the file changed since it was indexed (re-run `mq-db index`)"
                        ))
                    };
                    let line = lines.get(marker_line - 1).ok_or_else(stale)?;
                    let offset = text_edit::byte_offset(line, *text_col).ok_or_else(stale)?;
                    let prefix = text_edit::sibling_prefix(&line[..offset]).ok_or_else(stale)?;
                    (format!("{prefix}{content}"), true)
                }
            };
            let mut new_lines = vec![text];

            if !tight {
                let needs_leading_blank = at > 0 && !lines[at - 1].trim().is_empty();
                let needs_trailing_blank = at < lines.len() && !lines[at].trim().is_empty();

                if needs_trailing_blank {
                    new_lines.push(String::new());
                }

                if needs_leading_blank {
                    new_lines.insert(0, String::new());
                }
            }

            lines.splice(at..at, new_lines);
        }

        let patched = source.join();
        inserted += if count_parsed {
            count_new_blocks(store, doc_id, &FxHashSet::default(), &patched)?
        } else {
            doc_specs.len()
        };
        patches.push(Patch {
            doc_id,
            path,
            target,
            original,
            patched,
        });
    }

    // Everything is planned and checked; only now change anything.
    commit_patches(store, patches)?;
    Ok(inserted)
}

impl DocumentStore {
    /// Executes a statement that may mutate the store.
    ///
    /// `UPDATE`/`DELETE`/`INSERT` on `blocks` rewrite the source Markdown files, so
    /// gate this behind an opt-in where users might not expect that. Everything
    /// else delegates to [`SqlEngine::execute`].
    pub fn execute_sql_mut(&mut self, sql: &str) -> Result<QueryOutput, MqdbError> {
        self.execute_parsed_mut(&ParsedStatement::parse(sql)?)
    }

    /// [`execute_sql_mut`](Self::execute_sql_mut) for an already parsed statement.
    pub fn execute_parsed_mut(
        &mut self,
        parsed: &ParsedStatement,
    ) -> Result<QueryOutput, MqdbError> {
        let _commit_scope = CommitScope::enter();
        // Before write-back touches any Markdown file.
        self.check_commit_certain()?;
        if !parsed.user_functions.is_empty() {
            return Err(MqdbError::SqlExec(
                "a statement that changes the store cannot call registered functions".into(),
            ));
        }

        // Mutations read and replace `documents` in place.
        self.make_resident()?;
        let out = self.execute_parsed_mut_inner(parsed)?;
        // Already committed; a failed compaction isn't an error.
        if let Err(e) = self.auto_vacuum() {
            eprintln!("mq-db: auto-vacuum failed: {e}");
        }

        Ok(out)
    }

    /// [`execute_parsed_mut`](Self::execute_parsed_mut), aborted once `limits`
    /// are exceeded or `cancel` becomes true. An aborted statement changes
    /// nothing; see [`SqlEngine::cancel_on`].
    pub fn execute_parsed_mut_bounded(
        &mut self,
        parsed: &ParsedStatement,
        limits: QueryLimits,
        cancel: Arc<AtomicBool>,
    ) -> Result<QueryOutput, MqdbError> {
        let _limit_scope = LimitScope::enter(limits);
        let _cancel_scope = CancelScope::enter(cancel);
        self.execute_parsed_mut(parsed)
    }

    fn execute_parsed_mut_inner(
        &mut self,
        parsed: &ParsedStatement,
    ) -> Result<QueryOutput, MqdbError> {
        let Kind::Sql(stmt, _) = &parsed.kind else {
            return SqlEngine::with_session(self, self.write_session)?.execute_parsed(parsed);
        };
        let writes_markdown = statement_writes_markdown(stmt);

        if writes_markdown && has_row_clauses(stmt) {
            return Err(MqdbError::SqlExec(
                "unsupported: conflict clauses and RETURNING on blocks".into(),
            ));
        }

        match stmt.as_ref() {
            Statement::Update(_) | Statement::Delete(_) if !writes_markdown => {
                SqlEngine::with_session(self, self.write_session)?.execute_parsed(parsed)
            }
            Statement::Update(update) => {
                if update.from.is_some() {
                    return Err(MqdbError::SqlExec(
                        "UPDATE ... FROM is not supported for write-back".into(),
                    ));
                }

                if update.assignments.len() != 1 {
                    return Err(MqdbError::SqlExec(
                        "write-back UPDATE supports exactly one assignment: SET content = ..."
                            .into(),
                    ));
                }

                let assignment = &update.assignments[0];
                let column = match &assignment.target {
                    AssignmentTarget::ColumnName(name) => {
                        name.0.last().map(ident_value).unwrap_or("").to_lowercase()
                    }
                    AssignmentTarget::Tuple(_) => {
                        return Err(MqdbError::SqlExec(
                            "write-back UPDATE does not support tuple assignment targets".into(),
                        ));
                    }
                };
                if column != "content" {
                    return Err(MqdbError::SqlExec(format!(
                        "write-back UPDATE only supports the 'content' column (got '{column}')"
                    )));
                }

                let edits = collect_matched_edits(
                    self,
                    &update.table,
                    update.selection.as_ref(),
                    Some(&assignment.value),
                )?;
                let n = apply_matched_edits(self, edits, parsed.expects_rows())?;
                Ok(QueryOutput {
                    columns: vec!["updated".to_string()],
                    rows: vec![vec![Value::Int(n as i64)]],
                })
            }
            Statement::Delete(delete) => {
                let tables = match &delete.from {
                    FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => {
                        tables
                    }
                };
                if delete.using.is_some() {
                    return Err(MqdbError::SqlExec(
                        "DELETE ... USING is not supported for write-back".into(),
                    ));
                }

                if tables.len() != 1 {
                    return Err(MqdbError::SqlExec(
                        "write-back DELETE supports exactly one target table".into(),
                    ));
                }

                let edits =
                    collect_matched_edits(self, &tables[0], delete.selection.as_ref(), None)?;
                let n = apply_matched_edits(self, edits, parsed.expects_rows())?;
                Ok(QueryOutput {
                    columns: vec!["deleted".to_string()],
                    rows: vec![vec![Value::Int(n as i64)]],
                })
            }
            Statement::Insert(ins) => {
                let table_name = match &ins.table {
                    TableObject::TableName(name) => require_unqualified(name)?,
                    _ => return Err(MqdbError::SqlExec("unsupported INSERT target".into())),
                };
                if table_name == "blocks" {
                    let specs = collect_new_blocks(ins)?;
                    let n = apply_new_blocks(self, specs, parsed.expects_rows())?;
                    Ok(QueryOutput {
                        columns: vec!["inserted".to_string()],
                        rows: vec![vec![Value::Int(n as i64)]],
                    })
                } else {
                    SqlEngine::with_session(self, self.write_session)?.execute_parsed(parsed)
                }
            }
            Statement::Rollback { savepoint, .. } => {
                match savepoint {
                    Some(name) => self.roll_back_to(self.write_session, &name.value)?,
                    None => self.rollback_transaction(self.write_session)?,
                }

                Ok(ok_result())
            }
            _ => SqlEngine::with_session(self, self.write_session)?.execute_parsed(parsed),
        }
    }
}
