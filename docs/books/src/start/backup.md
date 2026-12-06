# Backup and Restore

mq-db can copy a store while it is being served, keep a write-ahead log of every change, and rebuild the store as it was at an earlier moment (point-in-time restore).

```bash
mq-db check   --db store.mq-db                 # is the store healthy?
mq-db wal enable --db store.mq-db              # start logging commits
mq-db backup  --db store.mq-db --to backups/   # base copy + archive the log
mq-db restore --from backups/ --output restored.mq-db --to-time 2026-12-06T09:05:03Z
```

## Check

`mq-db check` verifies a store without modifying it: the file format, the newest commit, every page the catalog reaches (checksums, page chains, decoding, stored indexes), and the log if there is one. It exits with status `1` when something is wrong. `--format json` prints the same facts as one object, including the formats this build can read (`readable_formats`) and whether the log matches the store.

## Backup

`mq-db backup --to DIR` copies the store into `DIR` as a base backup (`base-<time>-g<generation>.mq-db` plus a `.json` description with the time, generation, size and SHA-256) and prints the result as JSON. It does not take the write lock, so it is safe while `mq-db serve --writable` is running: the copy is of one committed generation, and is retried if a commit lands while copying. Only the current file format can be backed up; add `--yes` to a command on an older store to migrate it first.

`mq-db backups --from DIR` lists the base backups and the archived logs.

## The write-ahead log

`mq-db wal enable` creates `<db>.wal` and from then on every commit is written to it **before** the store file changes. The log holds the pages each commit wrote, so it gives two things:

- **Crash safety.** If a crash leaves the log one commit ahead of the file, the next writable open redoes that commit. An unfinished record at the end of the log is cut off.
- **Point-in-time restore.** A base backup plus the log's later commits can be replayed to any commit made after the backup was taken.

The log is ordinary append-only data; it is not shortened automatically. `mq-db wal archive --db X --to DIR` copies the commits that are new since the last time into `DIR/wal/<timeline>.wal` (`mq-db backup` does this too). Run it regularly to keep the archive close to the live store; changes after the last archive cannot be restored from `DIR`. `mq-db wal status` shows the log's timeline and whether it matches the store (`in_sync`, `redo_pending`, `out_of_step`).

A **timeline** is one unbroken chain of commits. A new timeline begins when the chain cannot be continued: after `vacuum` (the file is rewritten with a new layout), or when the store file is not the one the log was written for. The previous log is kept as `<db>.wal.<timeline>.old` and is archived like the live one, so older backups still restore.

## Restore

`mq-db restore --from DIR --output NEW` writes a **new** store; it never overwrites a file and never changes `DIR`. With no other option it restores the latest archived commit. `--to-time T` (RFC 3339, e.g. `2026-12-06T09:05:03Z` or `2026-12-06T18:05:03+09:00`) restores the last commit made at or before `T`; `--to-generation N` restores that commit. Generations restart on each timeline, so prefer `--to-time` when the directory holds more than one.

Restore picks the base backup that reaches furthest without passing the target, checks the base against its recorded SHA-256, replays the log, and verifies the result with the same checks as `mq-db check` before putting it in place. It stops at the first damaged or missing commit in the log and restores up to the one before it.

## Migrating old stores

Commands that open a store written in an older file format offer to migrate it when run on a terminal. `--yes` migrates without asking (the original is kept as `<db>.v<N>.bak`); `--no-migrate` never migrates and never asks. Neither is needed for read-only use: the older formats stay readable.
