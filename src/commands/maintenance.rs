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
                "store_format": mq_db::internal::page::FILE_VERSION,
                "block_types": counts(
                    stats.block_type_counts.iter().map(|(t, n)| (t.as_str().to_string(), *n)).collect(),
                    "type"
                ),
                "code_languages": counts(stats.code_lang_counts.clone(), "language"),
            })
        );
        return Ok(());
    }

    print_fields(
        13,
        &[("Documents", stats.documents), ("Blocks", stats.blocks)],
    );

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
            let show = |v: Option<String>| v.unwrap_or_else(|| "-".into());

            let mut fields = vec![
                ("Store", report.path.clone()),
                ("Format", show(report.store_format.map(|v| format!("v{v}")))),
                ("Generation", show(report.generation.map(|v| v.to_string()))),
                ("Documents", show(report.documents.map(|v| v.to_string()))),
                ("Blocks", show(report.blocks.map(|v| v.to_string()))),
                (
                    "Pages",
                    format!(
                        "{} committed, {} in file",
                        show(report.committed_pages.map(|v| v.to_string())),
                        show(report.physical_pages.map(|v| v.to_string()))
                    ),
                ),
            ];
            if let Some([a, b]) = report.superblocks {
                fields.push(("Superblocks", format!("A {a}, B {b}")));
            }

            if let Some(n) = report.unreachable_pages {
                fields.push(("Unreachable", n.to_string()));
            }

            if let Some(w) = &report.wal {
                fields.push(("Log", format!("timeline {} ({})", w.timeline, w.state)));
            }

            print_fields(16, &fields);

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

/// Exit status of `branch merge --json` when the merge conflicts, apart from
/// the 1 of every other failure.
const MERGE_CONFLICT_EXIT: i32 = 2;

pub(crate) fn branch(args: BranchArgs) -> anyhow::Result<()> {
    use crate::cli::BranchAction;
    use mq_db::internal::Storage;
    let BranchArgs {
        db,
        to,
        json,
        action,
    } = args;
    let show = |value: serde_json::Value| println!("{value}");
    match action {
        Some(BranchAction::Reset { branch, to_fork }) => {
            let storage = if to_fork {
                Storage::reset_branch_to_fork(&branch)
            } else {
                Storage::reset_branch_to_base(&branch)
            }
            .map_err(|e| anyhow::anyhow!("Failed to reset branch: {}", e))?;
            if json {
                show(serde_json::json!({
                    "branch": branch.display().to_string(),
                    "to_fork": to_fork,
                    "generation": storage.generation(),
                    "shared_pages": storage.num_pages(),
                }));
            } else {
                print_fields(
                    17,
                    &[
                        ("Branch", branch.display().to_string()),
                        ("Generation", storage.generation().to_string()),
                        ("Shared pages", storage.num_pages().to_string()),
                    ],
                );
            }
        }
        Some(BranchAction::Merge { branch }) => {
            let fail = |e: mq_db::MqdbError| anyhow::anyhow!("Failed to merge branch: {}", e);
            let (base, unmoved) = Storage::branch_fork_state(&branch).map_err(fail)?;
            if unmoved {
                let (generation, pages) = Storage::fast_forward_branch(&branch).map_err(fail)?;
                if json {
                    show(serde_json::json!({
                        "branch": branch.display().to_string(),
                        "base": base.display().to_string(),
                        "strategy": "fast-forward",
                        "generation": generation,
                        "pages_merged": pages,
                    }));
                } else {
                    print_fields(
                        17,
                        &[
                            ("Branch", branch.display().to_string()),
                            ("Base", base.display().to_string()),
                            ("Strategy", "fast-forward".to_string()),
                            ("Generation", generation.to_string()),
                            ("Pages merged", pages.to_string()),
                        ],
                    );
                }
            } else {
                let report = mq_db::DocumentStore::merge_branch(&branch).map_err(fail)?;
                if !report.conflicts.is_empty() {
                    if json {
                        let conflicts: Vec<_> = report
                            .conflicts
                            .iter()
                            .map(|(p, why)| {
                                serde_json::json!({ "path": p.display().to_string(), "reason": why })
                            })
                            .collect();
                        show(serde_json::json!({
                            "branch": branch.display().to_string(),
                            "base": base.display().to_string(),
                            "strategy": "by document path",
                            "conflicts": conflicts,
                        }));
                        std::process::exit(MERGE_CONFLICT_EXIT);
                    }
                    let list: Vec<String> = report
                        .conflicts
                        .iter()
                        .map(|(p, why)| format!("  {}: {why}", p.display()))
                        .collect();
                    anyhow::bail!("Merge conflict, nothing was merged:\n{}", list.join("\n"));
                }
                if json {
                    let paths = |v: &[std::path::PathBuf]| -> Vec<String> {
                        v.iter().map(|p| p.display().to_string()).collect()
                    };
                    show(serde_json::json!({
                        "branch": branch.display().to_string(),
                        "base": base.display().to_string(),
                        "strategy": "by document path",
                        "added": paths(&report.added),
                        "changed": paths(&report.changed),
                        "deleted": paths(&report.deleted),
                        "already_applied": report.already_applied,
                    }));
                } else {
                    print_fields(
                        17,
                        &[
                            ("Branch", branch.display().to_string()),
                            ("Base", base.display().to_string()),
                            ("Strategy", "by document path".to_string()),
                            ("Added", report.added.len().to_string()),
                            ("Changed", report.changed.len().to_string()),
                            ("Deleted", report.deleted.len().to_string()),
                            ("Already there", report.already_applied.to_string()),
                        ],
                    );
                }
            }
        }
        Some(BranchAction::Revert { branch }) => {
            let fail = |e: mq_db::MqdbError| anyhow::anyhow!("Failed to revert merge: {}", e);
            let (base, _) = Storage::branch_fork_state(&branch).map_err(fail)?;
            let report = mq_db::DocumentStore::revert_branch(&branch).map_err(fail)?;
            if !report.conflicts.is_empty() {
                let list: Vec<String> = report
                    .conflicts
                    .iter()
                    .map(|(p, why)| format!("  {}: {why}", p.display()))
                    .collect();
                anyhow::bail!(
                    "Revert conflict, nothing was reverted:\n{}",
                    list.join("\n")
                );
            }
            print_fields(
                17,
                &[
                    ("Branch", branch.display().to_string()),
                    ("Base", base.display().to_string()),
                    ("Removed", report.removed.len().to_string()),
                    ("Reverted", report.reverted.len().to_string()),
                    ("Restored", report.restored.len().to_string()),
                    ("Already there", report.already_reverted.to_string()),
                ],
            );
        }
        None => {
            let to = to.expect("clap requires --to without a subcommand");
            let storage = Storage::create_branch(&db, &to)
                .map_err(|e| anyhow::anyhow!("Failed to create branch: {}", e))?;
            if json {
                show(serde_json::json!({
                    "branch": to.display().to_string(),
                    "base": db.display().to_string(),
                    "generation": storage.generation(),
                    "shared_pages": storage.num_pages(),
                }));
            } else {
                print_fields(
                    17,
                    &[
                        ("Branch", to.display().to_string()),
                        ("Base", db.display().to_string()),
                        ("Generation", storage.generation().to_string()),
                        ("Shared pages", storage.num_pages().to_string()),
                    ],
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn vacuum(args: VacuumArgs) -> anyhow::Result<()> {
    let VacuumArgs { db, backup_to } = args;
    let mut store = open_store_for_sql(&db)?;

    let report = store
        .vacuum(&db)
        .map_err(|e| anyhow::anyhow!("Failed to vacuum store: {}", e))?;
    let reclaimed = report.bytes_reclaimed();

    print_fields(
        17,
        &[
            ("Pages before", report.pages_before.to_string()),
            ("Pages after", report.pages_after.to_string()),
            ("Reclaimed", format_bytes(reclaimed)),
        ],
    );

    let logged = mq_db::internal::wal::path_for(&db).exists();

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
