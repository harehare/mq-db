//! `backup`, `backups`, `restore`, `wal` commands.

use std::path::Path;

use mq_db::backup::{ArchivedLog, BackupInfo, Target};

use crate::{cli::*, open::*};

pub(crate) fn backup(args: BackupArgs) -> anyhow::Result<()> {
    let BackupArgs { db, to } = args;

    if !db.exists() {
        anyhow::bail!("Store file not found: {}", db.display());
    }

    maybe_migrate(&db)?;

    let (info, logs) = backup_and_archive(&db, &to)?;

    println!(
        "{}",
        serde_json::json!({ "backup": info, "archived_logs": logs })
    );

    Ok(())
}

/// A base backup of `db` in `to`, and its log archived beside it if it has one.
pub(crate) fn backup_and_archive(
    db: &Path,
    to: &Path,
) -> anyhow::Result<(BackupInfo, Vec<ArchivedLog>)> {
    let info = mq_db::backup::take_backup(db, to)?;
    let logs = if mq_db::wal::path_for(db).exists() {
        mq_db::backup::archive_wal(db, to)?
    } else {
        Vec::new()
    };

    Ok((info, logs))
}

pub(crate) fn backups(args: BackupsArgs) -> anyhow::Result<()> {
    let BackupsArgs { from } = args;

    println!(
        "{}",
        serde_json::to_string(&mq_db::backup::list_backups(&from)?)?
    );

    Ok(())
}

pub(crate) fn restore(args: RestoreArgs) -> anyhow::Result<()> {
    let RestoreArgs {
        from,
        output,
        to_time,
        to_generation,
    } = args;
    let target = match (to_time, to_generation) {
        (Some(t), _) => Target::Time(mq_db::backup::parse_timestamp(&t).ok_or_else(|| {
            anyhow::anyhow!("Cannot read time {t:?}; use RFC 3339, e.g. 2026-12-06T09:05:03Z")
        })?),
        (None, Some(g)) => Target::Generation(mq_db::storage::page::Generation::new(g)),
        (None, None) => Target::Latest,
    };
    let report = mq_db::backup::restore(&from, target, &output)?;

    for w in &report.warnings {
        eprintln!("warning: {w}");
    }

    println!("{}", serde_json::to_string(&report)?);

    Ok(())
}

pub(crate) fn wal(args: WalArgs) -> anyhow::Result<()> {
    let WalArgs { command } = args;

    match command {
        WalCommands::Enable { db } => {
            let store = open_store(&db, false)?;
            let h = store.enable_wal()?;

            println!(
                "{}",
                serde_json::json!({
                    "timeline": format!("{:016x}", h.timeline),
                    "base_generation": h.base_generation,
                    "log": mq_db::wal::path_for(&db),
                    "next": "take a base backup with `mq-db backup` so the log has something to continue",
                })
            );
        }
        WalCommands::Status { db } => {
            let report = mq_db::backup::check(&db);

            println!(
                "{}",
                serde_json::json!({
                    "enabled": report.wal.is_some(),
                    "generation": report.generation,
                    "wal": report.wal,
                })
            );
        }
        WalCommands::Archive { db, to } => {
            println!(
                "{}",
                serde_json::to_string(&mq_db::backup::archive_wal(&db, &to)?)?
            );
        }
    }

    Ok(())
}
