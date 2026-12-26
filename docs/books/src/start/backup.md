# Backup and Restore

mq-db can copy a store while it is being served, keep a write-ahead log of every change, and rebuild the store as it was at an earlier moment (point-in-time restore).

```bash
mq-db check   --db store.mq-db                 # is the store healthy?
mq-db wal enable --db store.mq-db              # start logging commits
mq-db backup  --db store.mq-db --to backups/   # base copy + archive the log
mq-db restore --from backups/ --output restored.mq-db --to-time 2026-12-06T09:05:03Z
```

## Check

`mq-db check` verifies a store without modifying it and exits with status `1` when it finds a problem. It covers:

- the file format and both superblocks;
- the checksum of every page, and that each page the newest commit reaches is referenced once and lies within that commit;
- that documents, tables and vector indexes decode, and that stored secondary indexes and zone maps match the document blocks;
- the write-ahead log, if there is one: it must continue this store and have no gap between commits.

Some findings are reported as warnings and do not fail the check, because an interrupted commit leaves them behind: a damaged superblock that the newest commit does not use, a damaged page nothing refers to, a partial page at the end of the file, and an unfinished record at the end of the log. A damaged superblock can also mean the newest commit itself was lost, so look into warnings on a file that was not interrupted.

`--format json` prints the same facts as one object, including the formats this build can read (`readable_formats`) and whether the log matches the store.

### From SQL

`PRAGMA integrity_check` runs the same check on the store's file from `mq-db sql`, the REPL, the library and `POST /sql`. It returns `severity` and `message` columns: one row per finding (`error` or `warning`), or a single `ok` row. A check passed if no row is `error`.

```bash
mq-db sql --db store.mq-db "PRAGMA integrity_check"
```

It checks what is committed to disk, not the uncommitted changes of a transaction, and a store with no file is an error. The command exits with status `0` whatever it finds, so use `mq-db check` in scripts.

Over HTTP the key needs both `read` and `metrics`. The check reads the whole file, so a server runs one at a time; `--timeout` applies, and writes are not blocked while it runs.

## Backup

`mq-db backup --to DIR` copies the store into `DIR` as a base backup (`base-<time>-g<generation>.mq-db` plus a `.json` description with the time, generation, size and SHA-256) and prints the result as JSON. It does not take the write lock, so it is safe while `mq-db serve --writable` is running: the copy is of one committed generation, and is retried if a commit lands while copying. Only the current file format can be backed up; add `--yes` to a command on an older store to migrate it first.

`mq-db backups --from DIR` lists the base backups and the archived logs.

## The write-ahead log

`mq-db wal enable` creates `<db>.wal` and from then on every commit is written to it **before** the store file changes. The log holds the pages each commit wrote, so it gives two things:

- **Crash safety.** If a crash leaves the log one commit ahead of the file, the next writable open redoes that commit. An unfinished record at the end of the log is cut off.
- **Point-in-time restore.** A base backup plus the log's later commits can be replayed to any commit made after the backup was taken.

The log is ordinary append-only data; it is not shortened automatically. `mq-db wal archive --db X --to DIR` copies the commits that are new since the last time into `DIR/wal/<timeline>.wal` (`mq-db backup` does this too). Run it regularly to keep the archive close to the live store; changes after the last archive cannot be restored from `DIR`. `mq-db wal status` shows the log's timeline and whether it matches the store (`in_sync`, `redo_pending`, `out_of_step`).

A **timeline** is one unbroken chain of commits. A new timeline begins when the chain cannot be continued: after `vacuum` (the file is rewritten with a new layout), or when the store file is not the one the log was written for. The previous log is kept as `<db>.wal.<timeline>.old` and is archived like the live one, so older backups still restore.

A base backup belongs to the timeline it was taken on, because the log records page images, which only fit the layout they were written for. Commits made after a `vacuum` are on the new timeline, so a base taken **before** the vacuum cannot reach them. Take a new base after vacuuming, or let `vacuum` do it:

```bash
mq-db vacuum --db store.mq-db --backup-to backups/
```

`--backup-to` takes a base backup and archives the logs right after the rewrite. Without it, `vacuum` warns when the store has a log, and `restore` warns about archived commits that no base backup continues (they are not in the restored store).

## Restore

`mq-db restore --from DIR --output NEW` writes a **new** store; it never overwrites a file and never changes `DIR`. With no other option it restores the latest archived commit. `--to-time T` (RFC 3339, e.g. `2026-12-06T09:05:03Z` or `2026-12-06T18:05:03+09:00`) restores the last commit made at or before `T`; `--to-generation N` restores that commit. Generations restart on each timeline, so prefer `--to-time` when the directory holds more than one.

Restore picks the base backup that reaches furthest without passing the target, checks the base against its recorded SHA-256, replays the log, and verifies the result with the same checks as `mq-db check` before putting it in place. It stops at the first damaged or missing commit in the log and restores up to the one before it.

## Migrating old stores

Commands that open a store written in an older file format offer to migrate it when run on a terminal. `--yes` migrates without asking (the original is kept as `<db>.v<N>.bak`); `--no-migrate` never migrates and never asks. Neither is needed for read-only use: the older formats stay readable.

Migrating a [branch](cli.md#branch) makes it standalone, so its backup is standalone too: it holds the pages shared with the base and stays readable after the base is migrated, but it cannot be merged. Merge first to keep that option. A v9 base can still take a merge before it is migrated; if it has a write-ahead log that does not provably continue the store, the merge is refused and nothing changes.

A crash can leave a commit only in the write-ahead log, and migration applies it first. If only the log's header ties it to the store, which cannot tell a replaced store with the same table layout apart, migration stops and leaves both files as they were. Rerun with `--replay-legacy-wal` if the log belongs to this store, or move the log aside to discard it.
