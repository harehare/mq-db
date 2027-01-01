//! `list`, `find`, `sql`, `repl`, `show`, `tui` commands.

use std::{borrow::Cow, io::IsTerminal, path::Path};

use mq_db::{
    DocumentStore, QueryOutput, SqlEngine,
    block::BlockType,
    sql::{ParsedStatement, StatementClass, Value},
};

use crate::{cli::*, open::*, render::*, repl::*};

/// `s`, or its end behind an ellipsis if it is longer than `width` characters.
fn keep_end(s: &str, width: usize) -> Cow<'_, str> {
    let extra = s.chars().count().saturating_sub(width);

    if extra == 0 {
        return s.into();
    }

    let tail: String = s.chars().skip(extra + 1).collect();
    format!("…{tail}").into()
}

pub(crate) fn list(args: ListArgs) -> anyhow::Result<()> {
    let ListArgs { db, format } = args;
    // Catalog-only: skip deserialising all block data for a listing.
    let store = load_catalog_store(&db)?;

    if store.is_empty() {
        println!("(no documents indexed)");
        return Ok(());
    }

    match format {
        OutputFormat::Json
        | OutputFormat::Csv
        | OutputFormat::Tsv
        | OutputFormat::Markdown
        | OutputFormat::Html => {
            let engine = SqlEngine::new(&store).map_err(|e| anyhow::anyhow!("{}", e))?;
            let out = engine
                .execute("SELECT id, path, title, tags FROM documents")
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            match format {
                OutputFormat::Json => print!("{}", out.to_json()),
                OutputFormat::Csv => print!("{}", out.to_csv()),
                OutputFormat::Tsv => print!("{}", out.to_tsv()),
                OutputFormat::Markdown => print!("{}", out.to_markdown_table()),
                OutputFormat::Html => print!("{}", out.to_html_table()),
                OutputFormat::Table => unreachable!(),
            }
        }
        OutputFormat::Table => {
            let path_width = store
                .documents()
                .iter()
                .map(|d| {
                    d.path
                        .as_ref()
                        .map(|p| p.to_string_lossy().chars().count())
                        .unwrap_or(10)
                        .min(52)
                })
                .max()
                .unwrap_or(10)
                .max(12); // "Path / Title" header
            let tag_width = store
                .documents()
                .iter()
                .map(|d| d.zone_maps.tags.join(", ").chars().count())
                .max()
                .unwrap_or(0)
                .max(4); // "Tags" header

            let sep_id = "──────";
            let sep_path = "─".repeat(path_width + 2);
            let sep_blocks = "────────";
            let sep_tags = "─".repeat(tag_width.max(4) + 2);

            println!("┌{}┬{}┬{}┬{}┐", sep_id, sep_path, sep_blocks, sep_tags);
            println!(
                "│ {:<4} │ {:<path_width$} │ {:>6} │ {:<tag_w$} │",
                "ID",
                "Path / Title",
                "Blocks",
                "Tags",
                path_width = path_width,
                tag_w = tag_width.max(4),
            );
            println!("├{}┼{}┼{}┼{}┤", sep_id, sep_path, sep_blocks, sep_tags);

            for doc in store.documents() {
                let path_str = doc
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| {
                        doc.zone_maps
                            .title
                            .clone()
                            .unwrap_or_else(|| format!("<doc {}>", doc.id))
                    });
                let path_display = keep_end(&path_str, path_width);
                let tags = doc.zone_maps.tags.join(", ");
                println!(
                    "│ {:>4} │ {:<path_width$} │ {:>6} │ {:<tag_w$} │",
                    doc.id,
                    path_display,
                    doc.block_count,
                    tags,
                    path_width = path_width,
                    tag_w = tag_width.max(4),
                );
            }

            println!("└{}┴{}┴{}┴{}┘", sep_id, sep_path, sep_blocks, sep_tags);
            println!(
                "{} document{}",
                store.len(),
                if store.len() == 1 { "" } else { "s" }
            );
        }
    }

    Ok(())
}

pub(crate) fn find(args: FindArgs) -> anyhow::Result<()> {
    let FindArgs {
        query,
        db,
        limit,
        format,
        #[cfg(feature = "embed")]
        semantic,
        #[cfg(feature = "embed")]
        hybrid,
        #[cfg(feature = "embed")]
        table,
        #[cfg(feature = "embed")]
        api,
    } = args;
    let store = open_store_for_sql(&db)?;
    #[cfg(feature = "embed")]
    let hits = if semantic {
        // The model is read from the table; this one is only a fallback.
        mq_db::embed::semantic_hits(&store, &api.config(String::new()), &table, &query, limit)
    } else if hybrid {
        mq_db::embed::hybrid_hits(&store, &api.config(String::new()), &table, &query, limit)
    } else {
        mq_db::search::find_hits(&store, &query, limit)
    };
    #[cfg(not(feature = "embed"))]
    let hits = mq_db::search::find_hits(&store, &query, limit);
    let hits = hits.map_err(|e| anyhow::anyhow!("{}", e))?;

    if hits.is_empty() {
        println!("(no matches for \"{}\")", query);
        return Ok(());
    }

    match format {
        OutputFormat::Table => {
            let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();

            for hit in &hits {
                let (snippet, ranges) = mq_db::search::snippet(&hit.content, &query, 100);
                let snippet = if color {
                    highlight_ansi(&snippet, &ranges)
                } else {
                    snippet
                };
                println!(
                    "{}  {}  {:>5.2}  {}",
                    hit.path,
                    block_type_icon_str(&hit.block_type),
                    hit.score,
                    snippet
                );
            }

            println!(
                "\n{} match{}",
                hits.len(),
                if hits.len() == 1 { "" } else { "es" }
            );
        }
        _ => {
            let out = QueryOutput {
                columns: vec![
                    "path".to_string(),
                    "type".to_string(),
                    "content".to_string(),
                    "score".to_string(),
                ],
                rows: hits
                    .iter()
                    .map(|h| {
                        vec![
                            Value::str(h.path.as_str()),
                            Value::str(h.block_type.as_str()),
                            Value::str(h.content.as_str()),
                            Value::Float(h.score),
                        ]
                    })
                    .collect(),
            };
            match format {
                OutputFormat::Json => print!("{}", out.to_json()),
                OutputFormat::Csv => print!("{}", out.to_csv()),
                OutputFormat::Tsv => print!("{}", out.to_tsv()),
                OutputFormat::Markdown => print!("{}", out.to_markdown_table()),
                OutputFormat::Html => print!("{}", out.to_html_table()),
                OutputFormat::Table => unreachable!(),
            }
        }
    }

    Ok(())
}

pub(crate) fn sql(args: SqlArgs) -> anyhow::Result<()> {
    let SqlArgs {
        query,
        db,
        files,
        file,
        format,
        write_back,
        attach,
        allow_roots,
    } = args;
    let sql = if let Some(f) = file {
        std::fs::read_to_string(&f)
            .map_err(|e| anyhow::anyhow!("Cannot read file {}: {}", f.display(), e))?
    } else if let Some(q) = query {
        q
    } else {
        anyhow::bail!("Provide a query argument or --file <path>");
    };

    let parsed = ParsedStatement::parse(&sql).map_err(|e| anyhow::anyhow!("{}", e))?;

    if !write_back && parsed.needs_write_back() {
        anyhow::bail!(
            "UPDATE/DELETE would write back to the source Markdown file; pass --write-back to allow this."
        );
    }

    if parsed.is_integrity_check() {
        if !files.is_empty() {
            anyhow::bail!("PRAGMA integrity_check checks a store file, not --files");
        }

        let db = db.unwrap_or_else(|| DEFAULT_DB.into());

        if !db.exists() {
            anyhow::bail!("Store file not found: {}", db.display());
        }

        let out = mq_db::sql::integrity_check(&db, Default::default(), Default::default())
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        print_output(&out, format);
        return Ok(());
    }

    let needs_blocks = write_back || !attach.is_empty() || parsed.needs_blocks();
    // A plain read never needs the whole store in memory.
    let lazy = needs_blocks && !write_back && parsed.class() == StatementClass::Read;
    let open = |db: &Path| {
        if lazy {
            open_store_lazy(db)
        } else {
            open_store(db, needs_blocks)
        }
    };
    let mut store = if !files.is_empty() {
        store_from_files(&files)?
    } else {
        match db {
            Some(db) => open(&db)?,
            None if Path::new(DEFAULT_DB).exists() => open(Path::new(DEFAULT_DB))?,
            None => DocumentStore::new(),
        }
    };
    attach_all(&store, &attach)?;
    restrict_writes(&mut store, &allow_roots)?;
    let out = if write_back {
        store.execute_parsed_mut(&parsed)
    } else {
        SqlEngine::new(&store).and_then(|e| e.execute_parsed(&parsed))
    }
    .map_err(|e| anyhow::anyhow!("{}", e))?;
    print_output(&out, format);

    Ok(())
}

fn restrict_writes(store: &mut DocumentStore, roots: &[std::path::PathBuf]) -> anyhow::Result<()> {
    if !roots.is_empty() {
        store
            .restrict_writes_to(roots)
            .map_err(|e| anyhow::anyhow!("--allow-root: {e}"))?;
    }

    Ok(())
}

fn print_output(out: &mq_db::QueryOutput, format: OutputFormat) {
    match format {
        OutputFormat::Table => print!("{}", out.to_table()),
        OutputFormat::Json => print!("{}", out.to_json()),
        OutputFormat::Csv => print!("{}", out.to_csv()),
        OutputFormat::Tsv => print!("{}", out.to_tsv()),
        OutputFormat::Markdown => print!("{}", out.to_markdown_table()),
        OutputFormat::Html => print!("{}", out.to_html_table()),
    }
}

pub(crate) fn repl(args: ReplArgs) -> anyhow::Result<()> {
    let ReplArgs {
        db,
        write_back,
        auto_vacuum,
        attach,
        allow_roots,
    } = args;
    let mut store = open_store_for_sql(&db)?;
    attach_all(&store, &attach)?;
    restrict_writes(&mut store, &allow_roots)?;

    if auto_vacuum {
        store.set_auto_vacuum(mq_db::AutoVacuum::enabled());
    }

    run_repl(store, write_back)?;

    Ok(())
}

pub(crate) fn export(args: ExportArgs) -> anyhow::Result<()> {
    let ExportArgs { doc_id, db, output } = args;
    if let Some(p) = &output
        && mq_db::internal::same_file(&db, p)
    {
        anyhow::bail!("--output must not be the input database: {}", db.display());
    }
    let store = load_store(&db)?;
    let doc = store
        .get_document(mq_db::DocumentId::new(doc_id))
        .ok_or_else(|| anyhow::anyhow!("Document {} not found", doc_id))?;
    let md = mq_db::export::document_to_markdown(doc);

    match output {
        Some(p) => std::fs::write(p, md)?,
        None => print!("{md}"),
    }

    Ok(())
}

pub(crate) fn show(args: ShowArgs) -> anyhow::Result<()> {
    let ShowArgs { doc_id, db } = args;
    let store = load_store(&db)?;
    let doc = store
        .get_document(mq_db::DocumentId::new(doc_id))
        .ok_or_else(|| anyhow::anyhow!("Document {} not found", doc_id))?;

    let path = doc
        .path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("<doc {}>", doc.id));

    let mut fields = Vec::new();

    if let Some(title) = &doc.zone_maps.title {
        fields.push(("title", title.clone()));
    }

    fields.push(("blocks", doc.blocks.len().to_string()));

    if !doc.zone_maps.tags.is_empty() {
        fields.push(("tags", doc.zone_maps.tags.join(", ")));
    }

    println!("  {path}");
    print_fields(10, &fields);
    println!();

    let pre_w = doc
        .blocks
        .iter()
        .map(|b| digits(b.pre))
        .max()
        .unwrap_or(3)
        .max(3);
    let post_w = doc
        .blocks
        .iter()
        .map(|b| digits(b.post))
        .max()
        .unwrap_or(4)
        .max(4);

    println!(
        "  {:<pre_w$}  {:<post_w$}  {:<16}  content",
        "pre",
        "post",
        "type",
        pre_w = pre_w,
        post_w = post_w,
    );
    println!(
        "  {}  {}  {}  {}",
        "─".repeat(pre_w),
        "─".repeat(post_w),
        "─".repeat(16),
        "─".repeat(40),
    );

    for block in &doc.blocks {
        let depth = block.heading_depth().unwrap_or(0) as usize;
        let indent = if depth > 1 {
            "  ".repeat(depth - 1).to_string()
        } else {
            String::new()
        };
        let type_label = match block.block_type {
            BlockType::Heading => {
                format!("heading H{}", block.heading_depth().unwrap_or(0))
            }
            ref bt => bt.as_str().to_string(),
        };
        let preview: String = block.content.chars().take(48).collect();
        let preview = if block.content.chars().count() > 48 {
            format!("{}…", preview)
        } else {
            preview
        };
        let preview = preview.replace('\n', " ");
        println!(
            "  {:<pre_w$}  {:<post_w$}  {:<16}  {}{}",
            block.pre,
            block.post,
            type_label,
            indent,
            preview,
            pre_w = pre_w,
            post_w = post_w,
        );
    }

    Ok(())
}

pub(crate) fn tui(args: TuiArgs) -> anyhow::Result<()> {
    let TuiArgs { db, allow_roots } = args;
    let mut store = if db.exists() {
        load_store_for_queries(&db)?
    } else {
        eprintln!(
            "No store found at {}. Starting with empty store.",
            db.display()
        );
        DocumentStore::new()
    };
    restrict_writes(&mut store, &allow_roots)?;
    mq_db::tui::run(store).map_err(|e| anyhow::anyhow!("{}", e))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("notes.md", 8, "notes.md")]
    #[case("notes/a.md", 6, "…/a.md")]
    #[case("日本語のメモ.md", 9, "日本語のメモ.md")]
    #[case("日本語のメモ.md", 6, "…メモ.md")]
    fn a_long_path_keeps_its_end(#[case] path: &str, #[case] width: usize, #[case] expected: &str) {
        assert_eq!(keep_end(path, width), expected);
    }
}
