//! Opening stores: format migration, loading, attaching.

use std::{
    io::{BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

use mq_db::{DatabaseAlias, DocumentStore, ReadOnlyStore};

/// What `maybe_migrate` does: 0 asks on a terminal, 1 never migrates, 2 always does.
pub(crate) static MIGRATE_POLICY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Set by `--replay-legacy-wal`: migrate with `migrate_replaying_legacy_log`.
pub(crate) static REPLAY_LEGACY_WAL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Offers to migrate an older-format store. Prompts only on an interactive
/// terminal, so scripts and `serve` never block.
pub(crate) fn maybe_migrate(db: &Path) -> anyhow::Result<()> {
    let version = match DocumentStore::file_version(db) {
        Ok(v) => v,
        Err(_) => return Ok(()), // let the real loader below surface the error
    };
    let policy = MIGRATE_POLICY.load(std::sync::atomic::Ordering::SeqCst);
    if version == mq_db::internal::page::FILE_VERSION
        || policy == 1
        || (policy == 0 && !std::io::stdin().is_terminal())
    {
        return Ok(());
    }

    let is_branch = mq_db::internal::Storage::branch_base(db)?.is_some();
    if is_branch {
        eprintln!(
            "'{}' is a branch: migrating makes it a standalone store that can no \
             longer be merged. To keep that option, merge it before migrating.",
            db.display()
        );
    }

    if policy == 0 {
        eprint!(
            "'{}' uses mq-db file format v{version}; the current format is v{}.\n\
             Migrate it now? Secondary indexes will be rebuilt and the original \
             file backed up. [y/N] ",
            db.display(),
            mq_db::internal::page::FILE_VERSION
        );
        std::io::stderr().flush().ok();
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;

        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(());
        }
    }

    let backup = PathBuf::from(format!("{}.v{version}.bak", db.display()));

    if backup.exists() {
        anyhow::bail!(
            "Refusing to migrate: backup path already exists: {}",
            backup.display()
        );
    }

    // A copy of a branch file alone is unreadable once its base is rewritten.
    if is_branch {
        mq_db::internal::Storage::export_branch(db, &backup)?;
    } else {
        std::fs::copy(db, &backup)?;
    }
    sync_backup(&backup)?;

    let replay = REPLAY_LEGACY_WAL.load(std::sync::atomic::Ordering::SeqCst);
    let migrated = if replay {
        DocumentStore::migrate_replaying_legacy_log(db)
    } else {
        DocumentStore::migrate(db)
    };
    match migrated {
        Ok(_) => {
            eprintln!(
                "Migrated '{}' to v{}. Backup kept at '{}'.",
                db.display(),
                mq_db::internal::page::FILE_VERSION,
                backup.display()
            );
            if is_branch {
                eprintln!(
                    "The backup includes the pages shared with the base. It is a standalone \
                     v{version} store, not a branch, and cannot be merged."
                );
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&backup);

            if !replay && mq_db::internal::wal::path_for(db).exists() {
                anyhow::bail!(
                    "Migration failed: {e}\nIf the log belongs to this store, rerun with --replay-legacy-wal to apply it (--yes alone does not)."
                );
            }

            anyhow::bail!("Migration failed: {e}");
        }
    }
}

/// The migration replaces the store durably, so its backup must be durable first.
fn sync_backup(backup: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(backup)?
        .sync_all()?;
    #[cfg(unix)]
    {
        let dir = backup.parent().filter(|p| !p.as_os_str().is_empty());
        std::fs::File::open(dir.unwrap_or(Path::new(".")))?.sync_all()?;
    }
    Ok(())
}

pub(crate) fn load_store(db: &Path) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }

    maybe_migrate(db)?;
    DocumentStore::load(db)
        .map(ReadOnlyStore::into_unchanging)
        .map_err(|e| anyhow::anyhow!("Failed to load store: {}", e))
}

pub(crate) const DEFAULT_DB: &str = "store.mq-db";

pub(crate) fn store_from_files(patterns: &[String]) -> anyhow::Result<DocumentStore> {
    let mut files = Vec::new();

    for pattern in patterns {
        files.extend(mq_db::discover::expand_markdown_glob(pattern)?);
    }

    files.sort();
    files.dedup();

    if files.is_empty() {
        anyhow::bail!("--files matched no Markdown files");
    }

    let mut store = DocumentStore::new();
    store.set_tokenizer(mq_db::indexes::detect_tokenizer(&files))?;
    let report = store.reindex_paths(&files, false)?;

    for (path, err) in &report.failed {
        eprintln!("Warning: {}: {}", path.display(), err);
    }

    store.load_all_indexes()?;
    Ok(store)
}

// Long-lived stores would otherwise rebuild every index in each `SqlEngine::new`.
pub(crate) fn load_store_for_queries(db: &Path) -> anyhow::Result<DocumentStore> {
    let mut store = load_store(db)?;
    store
        .load_all_indexes()
        .map_err(|e| anyhow::anyhow!("Failed to build indexes: {}", e))?;
    Ok(store)
}

/// Open the store in lazy mode and load blocks + indexes ready for SQL execution.
pub(crate) fn open_store_for_sql(db: &Path) -> anyhow::Result<DocumentStore> {
    open_store(db, true)
}

/// Opens the store read-only with every document left on disk until a query
/// needs it (see [`DocumentStore::open_lazy`]). For statements that only read.
pub(crate) fn open_store_lazy(db: &Path) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }

    maybe_migrate(db)?;
    DocumentStore::open_lazy(db)
        .map(ReadOnlyStore::into_unchanging)
        .map_err(|e| anyhow::anyhow!("Failed to open store: {}", e))
}

/// Opens the store for writes without reading its documents (see
/// [`DocumentStore::open_deferred`]); call `make_resident` before changing it.
pub(crate) fn open_store_deferred(db: &Path) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }

    maybe_migrate(db)?;
    DocumentStore::open_deferred(db).map_err(|e| anyhow::anyhow!("Failed to open store: {}", e))
}

/// Like [`open_store_for_sql`], but skips loading blocks and indexes when
/// `with_blocks` is false (the query reads catalog metadata only).
pub(crate) fn open_store(db: &Path, with_blocks: bool) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }

    maybe_migrate(db)?;
    let mut store = DocumentStore::open_without_blocks(db)
        .map_err(|e| anyhow::anyhow!("Failed to open store: {}", e))?;
    if !with_blocks {
        return Ok(store);
    }

    store
        .load_all_blocks()
        .map_err(|e| anyhow::anyhow!("Failed to load blocks: {}", e))?;
    store
        .load_all_indexes()
        .map_err(|e| anyhow::anyhow!("Failed to load indexes: {}", e))?;
    Ok(store)
}

/// Attaches each `PATH:ALIAS`, splitting on the last `:` for Windows paths.
pub(crate) fn attach_all(store: &DocumentStore, specs: &[String]) -> anyhow::Result<()> {
    for spec in specs {
        let (path, alias) = spec.rsplit_once(':').ok_or_else(|| {
            anyhow::anyhow!("--attach expects PATH:ALIAS, e.g. other.mq-db:other")
        })?;
        let alias = DatabaseAlias::parse(alias)
            .map_err(|e| anyhow::anyhow!("Failed to attach '{}': {}", path, e))?;
        store
            .attach(alias, Path::new(path))
            .map_err(|e| anyhow::anyhow!("Failed to attach '{}': {}", path, e))?;
    }

    Ok(())
}

/// Loads catalog metadata only, no block data.
pub(crate) fn load_catalog_store(db: &Path) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }

    maybe_migrate(db)?;
    DocumentStore::load_catalog_only(db)
        .map(ReadOnlyStore::into_unchanging)
        .map_err(|e| anyhow::anyhow!("Failed to load store: {}", e))
}
