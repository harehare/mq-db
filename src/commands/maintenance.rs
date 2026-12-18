//! `stats`, `check`, `vacuum` commands.

use crate::{cli::*, open::*, render::*};

pub(crate) fn stats(args: StatsArgs) -> anyhow::Result<()> {
    let StatsArgs { db, format } = args;
    let store = load_store(&db)?;
    let stats = store.stats();

    if matches!(format, StatsFormat::Json) {
        let counts = |v: Vec<(String, usize)>, key: &str| {
            v.into_iter()
                .map(|(k, n)| serde_json::json!({ key: k, "count": n }))
                .collect::<Vec<_>>()
        };
        println!(
            "{}",
            serde_json::json!({
                "documents": stats.documents,
                "blocks": stats.blocks,
                "store_bytes": std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0),
                "store_format": mq_db::storage::page::FILE_VERSION,
                "block_types": counts(
                    stats.block_type_counts.iter().map(|(t, n)| (t.as_str().to_string(), *n)).collect(),
                    "type"
                ),
                "code_languages": counts(stats.code_lang_counts.clone(), "language"),
            })
        );
        return Ok(());
    }

    println!("  Documents  {}", stats.documents);
    println!("  Blocks     {}", stats.blocks);

    let max_type = stats
        .block_type_counts
        .first()
        .map(|(_, v)| *v)
        .unwrap_or(1);

    println!("\n  Block types");
    println!("  {}", "─".repeat(56));

    for (bt, count) in &stats.block_type_counts {
        let pct = count * 100 / stats.blocks.max(1);
        let b = bar(*count, max_type, 20);
        let icon = block_type_icon(bt);
        println!(
            "  {:>2}  {:<12}  {}  {:>5}  ({:>2}%)",
            icon,
            bt.as_str(),
            b,
            count,
            pct,
        );
    }

    if !stats.code_lang_counts.is_empty() {
        let max_lang = stats.code_lang_counts.first().map(|(_, v)| *v).unwrap_or(1);
        let total_code: usize = stats.code_lang_counts.iter().map(|(_, v)| v).sum();

        println!("\n  Code languages");
        println!("  {}", "─".repeat(56));

        for (lang, count) in &stats.code_lang_counts {
            let pct = count * 100 / total_code.max(1);
            let b = bar(*count, max_lang, 20);
            println!("  {{}}  {:<12}  {}  {:>5}  ({:>2}%)", lang, b, count, pct);
        }
    }

    Ok(())
}

pub(crate) fn check(args: CheckArgs) -> anyhow::Result<()> {
    let CheckArgs { db, format } = args;
    let report = mq_db::backup::check(&db);

    match format {
        StatsFormat::Json => println!("{}", serde_json::to_string(&report)?),
        StatsFormat::Table => {
            println!("  Store         {}", report.path);

            let show = |v: Option<String>| v.unwrap_or_else(|| "-".into());

            println!(
                "  Format        {}",
                show(report.store_format.map(|v| format!("v{v}")))
            );
            println!(
                "  Generation    {}",
                show(report.generation.map(|v| v.to_string()))
            );
            println!(
                "  Documents     {}",
                show(report.documents.map(|v| v.to_string()))
            );
            println!(
                "  Blocks        {}",
                show(report.blocks.map(|v| v.to_string()))
            );
            println!(
                "  Pages         {} committed, {} in file",
                show(report.committed_pages.map(|v| v.to_string())),
                show(report.physical_pages.map(|v| v.to_string()))
            );

            if let Some([a, b]) = report.superblocks {
                println!("  Superblocks   A {a}, B {b}");
            }

            if let Some(n) = report.unreachable_pages {
                println!("  Unreachable   {n}");
            }

            if let Some(w) = &report.wal {
                println!("  Log           timeline {} ({})", w.timeline, w.state);
            }

            for w in &report.warnings {
                println!("  WARNING  {w}");
            }

            if report.ok {
                println!("\n  OK");
            } else {
                println!();
                for p in &report.problems {
                    println!("  PROBLEM  {p}");
                }
            }
        }
    }
    if !report.ok {
        std::process::exit(1);
    }

    Ok(())
}

pub(crate) fn branch(args: BranchArgs) -> anyhow::Result<()> {
    let BranchArgs { db, to } = args;
    let storage = mq_db::storage::Storage::create_branch(&db, &to)
        .map_err(|e| anyhow::anyhow!("Failed to create branch: {}", e))?;
    println!("  Branch         {}", to.display());
    println!("  Base           {}", db.display());
    println!("  Generation     {}", storage.generation());
    println!("  Shared pages   {}", storage.num_pages());
    Ok(())
}

pub(crate) fn vacuum(args: VacuumArgs) -> anyhow::Result<()> {
    let VacuumArgs { db, backup_to } = args;
    let mut store = open_store_for_sql(&db)?;

    let report = store
        .vacuum(&db)
        .map_err(|e| anyhow::anyhow!("Failed to vacuum store: {}", e))?;
    let reclaimed = report.bytes_reclaimed();

    println!("  Pages before   {}", report.pages_before);
    println!("  Pages after    {}", report.pages_after);
    println!("  Reclaimed      {}", format_bytes(reclaimed));

    let logged = mq_db::wal::path_for(&db).exists();

    match backup_to {
        Some(to) => {
            let (info, logs) = super::backup::backup_and_archive(&db, &to)?;

            println!(
                "  Base backup    {} (generation {}) in {}",
                info.file,
                info.generation,
                to.display()
            );
            println!("  Logs archived  {}", logs.len());
        }
        None if logged => eprintln!(
            "warning: the vacuum started a new write-ahead log, which earlier backups \
             cannot continue. Take a base backup now (`mq-db backup --db {} --to <DIR>`, \
             or run vacuum with --backup-to), or later commits cannot be restored.",
            db.display()
        ),
        None => {}
    }

    drop(store);

    Ok(())
}
