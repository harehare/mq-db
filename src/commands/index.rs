//! `index`, `embed` commands.

use mq_db::{DocumentStore, indexes::TokenizerKind};

use crate::{cli::*, open::*};

pub(crate) fn index(args: IndexArgs) -> anyhow::Result<()> {
    let IndexArgs {
        paths,
        output,
        recursive,
        no_spans,
        tokenizer,
        prune,
        #[cfg(feature = "watch")]
        watch,
        #[cfg(feature = "watch")]
        watch_debounce_ms,
    } = args;
    // Subscribe before reading anything, so an edit made while indexing is
    // queued rather than lost.
    #[cfg(feature = "watch")]
    let early_watcher = if watch && paths.iter().all(|p| p.exists()) {
        let mut cfg = mq_db::watch::WatchConfig::new(paths.clone(), recursive);
        cfg.debounce = std::time::Duration::from_millis(watch_debounce_ms);
        let watcher =
            mq_db::watch::Watcher::start(cfg.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        Some((cfg, watcher))
    } else {
        None
    };
    let files = mq_db::discover::collect_markdown_files(&paths, recursive);
    if files.is_empty() {
        if let Some(missing) = paths.iter().find(|p| !p.exists()) {
            anyhow::bail!("Path not found: {}", missing.display());
        }
        eprintln!("note: no Markdown files found in the specified paths");
    }

    let is_new_store = !output.exists();
    let mut store = if is_new_store {
        let mut store = DocumentStore::new();
        if no_spans {
            store.set_store_spans(false);
        }
        let kind = match tokenizer {
            Some(t) => t.into(),
            None => {
                let detected = mq_db::indexes::detect_tokenizer(&files);
                if detected != TokenizerKind::Word {
                    eprintln!(
                        "note: CJK text detected, using the {detected:?} tokenizer (override with --tokenizer)"
                    );
                }
                detected
            }
        };
        store.set_tokenizer(kind).map_err(|e| anyhow::anyhow!(e))?;
        store
    } else {
        maybe_migrate(&output)?;
        let store = DocumentStore::open(&output)
            .map_err(|e| anyhow::anyhow!("Failed to open store: {}", e))?;
        if let Some(arg) = tokenizer {
            let requested: TokenizerKind = arg.into();
            if requested != store.tokenizer() {
                eprintln!(
                    "warning: --tokenizer {arg:?} ignored; {} already uses {:?}",
                    output.display(),
                    store.tokenizer()
                );
            }
        }
        store
    };

    let report = store
        .reindex_paths(&files, prune)
        .map_err(|e| anyhow::anyhow!("Failed to reindex: {}", e))?;

    if is_new_store {
        store
            .save(&output)
            .map_err(|e| anyhow::anyhow!("Failed to save store: {}", e))?;
    }

    for path in &report.added {
        eprintln!("  + {}", path.display());
    }
    for path in &report.updated {
        eprintln!("  ~ {}", path.display());
    }
    for path in &report.removed {
        eprintln!("  - {}", path.display());
    }
    for (path, err) in &report.failed {
        eprintln!("  ✗ {}: {}", path.display(), err);
    }

    println!(
        "\n{} added, {} updated, {} unchanged, {} removed{} → {}",
        report.added.len(),
        report.updated.len(),
        report.unchanged,
        report.removed.len(),
        if report.failed.is_empty() {
            String::new()
        } else {
            format!(", {} failed", report.failed.len())
        },
        output.display()
    );

    #[cfg(feature = "watch")]
    if watch {
        drop(store);
        let (cfg, watcher) = match early_watcher {
            Some(w) => w,
            None => {
                let mut cfg = mq_db::watch::WatchConfig::new(paths, recursive);
                cfg.debounce = std::time::Duration::from_millis(watch_debounce_ms);
                let watcher = mq_db::watch::Watcher::start(cfg.clone())
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                (cfg, watcher)
            }
        };
        return watch_loop(&output, cfg, watcher);
    }

    Ok(())
}

/// Keeps `output` current until interrupted. Each batch of changes is one
/// flush; if a flush fails the store is reopened, which also clears its error.
#[cfg(feature = "watch")]
fn watch_loop(
    output: &std::path::Path,
    cfg: mq_db::watch::WatchConfig,
    watcher: mq_db::watch::Watcher,
) -> anyhow::Result<()> {
    use mq_db::watch::{Poll, apply};

    let open =
        || DocumentStore::open(output).map_err(|e| anyhow::anyhow!("Failed to open store: {}", e));
    let mut store = open()?;
    eprintln!("watching for changes (Ctrl-C to stop)");
    loop {
        let Poll::Batch(batch) = watcher.poll(std::time::Duration::from_secs(1)) else {
            continue;
        };
        match apply(&mut store, &cfg, &batch) {
            Ok(report) => {
                for path in &report.added {
                    eprintln!("  + {}", path.display());
                }
                for path in &report.updated {
                    eprintln!("  ~ {}", path.display());
                }
                for path in &report.removed {
                    eprintln!("  - {}", path.display());
                }
                for (path, err) in &report.failed {
                    eprintln!("  ✗ {}: {}", path.display(), err);
                }
            }
            Err(e) => {
                eprintln!("update failed, reopening the store: {e}");
                drop(store);
                store = open()?;
                // What the failed batch held is compared again.
                if let Err(e) = apply(
                    &mut store,
                    &cfg,
                    &mq_db::watch::Batch {
                        paths: Vec::new(),
                        rescan: true,
                    },
                ) {
                    anyhow::bail!("update failed again: {e}");
                }
            }
        }
    }
}

#[cfg(feature = "embed")]
pub(crate) fn embed(args: EmbedArgs) -> anyhow::Result<()> {
    let EmbedArgs {
        db,
        api,
        model,
        table,
        batch_size,
        concurrency,
        cache_dir,
        rebuild,
        no_index,
    } = args;
    let store = open_store_for_sql(&db)?;
    let cfg = mq_db::embed::EmbedConfig {
        batch_size,
        concurrency,
        cache_dir,
        rebuild,
        build_index: !no_index,
        ..api.config(model)
    };
    let report = mq_db::embed::sync_embeddings(&store, &cfg, &table, |done, total| {
        eprint!("\r  embedded {done}/{total}");
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    if report.embedded > 0 {
        eprintln!();
    }
    println!(
        "{} embedded{}, {} up to date, {} removed → table '{}'{}",
        report.embedded,
        if report.cached > 0 {
            format!(" ({} from cache)", report.cached)
        } else {
            String::new()
        },
        report.up_to_date,
        report.removed,
        table,
        if report.index_built {
            ", index rebuilt"
        } else {
            ""
        }
    );

    Ok(())
}
