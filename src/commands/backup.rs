//! `backup`, `backups`, `restore`, `wal` commands.

use crate::{cli::*, open::*};

pub(crate) fn backup(args: BackupArgs) -> anyhow::Result<()> {
    let BackupArgs { db, to } = args;
    if !db.exists() {
        anyhow::bail!("Store file not found: {}", db.display());
    }
    maybe_migrate(&db)?;
    let info = mq_db::backup::take_backup(&db, &to)?;
    let logs = if mq_db::wal::path_for(&db).exists() {
        mq_db::backup::archive_wal(&db, &to)?
    } else {
        Vec::new()
    };
    println!(
        "{}",
        serde_json::json!({ "backup": info, "archived_logs": logs })
    );

    Ok(())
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
    use mq_db::backup::Target;
    let target = match (to_time, to_generation) {
        (Some(t), _) => Target::Time(mq_db::backup::parse_timestamp(&t).ok_or_else(|| {
            anyhow::anyhow!("Cannot read time {t:?}; use RFC 3339, e.g. 2026-12-06T09:05:03Z")
        })?),
        (None, Some(g)) => Target::Generation(g),
        (None, None) => Target::Latest,
    };
    let report = mq_db::backup::restore(&from, target, &output)?;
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
