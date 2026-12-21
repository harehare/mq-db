# CLI

Every subcommand operates on a `.mq-db` store file (`--db` / `-d`, default `store.mq-db`). Output-producing commands accept `--format` / `-F`: `table` (default), `json`, `csv`, `tsv`, `markdown`, `html`.

```bash
mq-db --help
mq-db <command> --help
```

## `index`

Index Markdown files or directories into a store file.

```bash
mq-db index docs/ --recursive --output store.mq-db
mq-db index README.md DESIGN.md
mq-db index docs/ --no-spans   # omit source spans (~21 bytes/block saved)
```

| Flag | Description |
| --- | --- |
| `paths` | Markdown files or directories to index (required) |
| `-o, --output <PATH>` | Output store file (default `store.mq-db`) |
| `-r, --recursive` | Recursively walk directories |
| `--no-spans` | Do not store source line/column spans |
| `--prune` | Remove documents whose path is no longer among `paths` |
| `--watch` | After indexing, keep running and update the store as files change |
| `--watch-debounce-ms <MS>` | Quiet time after the last change before updating (default `300`) |

### Watching for changes

```bash
mq-db index docs/ --recursive --output store.mq-db --watch
```

Re-running `index` reads every file to find what changed. `--watch` instead listens for file system events and updates only the files that changed, in one write per burst of events: an edit replaces the document, a new file is added, and a deleted file (or directory) is removed. Only documents under the given `paths` are ever removed. If the operating system drops events, or the update fails, it compares everything under `paths` again.

It holds the store's write lock until you stop it with Ctrl-C, so no other writer, such as `serve --writable`, can open the store meanwhile. Readers that open the file on demand are not affected.

```text
  ✓ docs/DESIGN.md
  ✓ docs/API.md

Indexed 2 files → store.mq-db
```

## `list`

List all indexed documents.

```bash
mq-db list --db store.mq-db
mq-db list --db store.mq-db --format json
```

```text
┌──────┬────────────────────────────────────────────────────┬────────┬──────────┐
│   ID │ Path / Title                                       │ Blocks │ Tags     │
├──────┼────────────────────────────────────────────────────┼────────┼──────────┤
│    0 │ docs/DESIGN.md                                     │    142 │          │
│    1 │ docs/API.md                                        │     87 │ api, v2  │
└──────┴────────────────────────────────────────────────────┴────────┴──────────┘
2 documents
```

## `find`

Full-text search shortcut for `match()`/`bm25()`, no SQL needed. See [Full-Text Search](../reference/full-text-search.md).

```bash
mq-db find "error handling" --db store.mq-db
mq-db find "error handling" --db store.mq-db -n 5 -F json   # top 5, JSON
```

## `sql`

Run a SQL query over a store, or directly over Markdown files with `--files`. See the [Reference](../reference/index.md) for the virtual schema and function library, including [CTEs](../reference/cte.md), [full-text search](../reference/full-text-search.md), [`EXPLAIN`](../reference/explain.md), [external files](../reference/external-files.md), and [write-back](../reference/write-back.md).

```bash
mq-db sql "SELECT block_type, count(*) FROM blocks GROUP BY block_type" --db store.mq-db
mq-db sql --file query.sql --db store.mq-db
mq-db sql "SELECT ..." --db store.mq-db --format json

# No index needed: parse the files in memory for this one query
mq-db sql --files 'docs/**/*.md' "SELECT path, title FROM documents"
```

Without `--db` or `--files`, `sql` uses `./store.mq-db` if it exists, and otherwise an empty in-memory store, which can still read files with [`read_markdown()`](../reference/external-files.md#read_markdownglob). The [Cookbook](../cookbook/index.md) has recipes for common questions.

| Flag | Description |
| --- | --- |
| `query` | SQL query string (omit when using `--file`) |
| `-d, --db <PATH>` | Store to query (default `./store.mq-db` when it exists) |
| `--files <PATH\|GLOB>` | Query Markdown files directly instead of a store: a file, a directory or a glob such as `'docs/**/*.md'` (repeatable) |
| `-f, --file <PATH>` | Read SQL from a file |
| `--attach <PATH:ALIAS>` | Mount another `.mq-db` store as `alias.<table>` (repeatable) |
| `--write-back` | Allow `INSERT`/`UPDATE`/`DELETE` on `blocks` to write back to the source file, see [Write-Back](../reference/write-back.md) |
| `--allow-root DIR` | Only let SQL write files under `DIR` (repeatable), see [Restricting Writes](../reference/external-files.md#restricting-writes) |

## `repl`

Interactive SQL REPL.

```bash
mq-db repl --db store.mq-db
```

See [REPL](repl.md) for the full command list.

## `stats`

Show store-wide statistics: document/block counts, block-type distribution, code-language distribution.

```bash
mq-db stats --db store.mq-db
```

```text
  Documents  5
  Blocks     632

  Block types
  ────────────────────────────────────────────────────────
   ¶  paragraph    ████████████████████░░░░   241  (38%)
   #  heading      ████████░░░░░░░░░░░░░░░░    89  (14%)
  {}  code         ███████░░░░░░░░░░░░░░░░░    73  (12%)
   •  list         ██████░░░░░░░░░░░░░░░░░░    58   (9%)
```

## `embed`

Computes embeddings for new or changed blocks through an OpenAI-compatible API and stores them for [vector search](../reference/vector-search.md):

```bash
mq-db embed --db store.mq-db --endpoint http://localhost:11434/v1 --model nomic-embed-text
mq-db find "how do I handle errors?" --semantic --db store.mq-db
```

`embed` also keeps an HNSW index up to date; `find --semantic` ranks by meaning instead of keywords.

## `vacuum`

`UPDATE`/`DELETE` write-back, `DROP TABLE`/`DROP VIEW`, and re-indexing a changed file all replace or remove data by writing a fresh page chain and abandoning the old one, so the `.mq-db` file only grows. `vacuum` rewrites the file from scratch (same compaction `save`/`index` already do for a brand-new file) and reclaims that dead space:

```bash
mq-db vacuum --db store.mq-db
```

```text
  Pages before   190
  Pages after    123
  Reclaimed      536.0 KB
```

`VACUUM` as a SQL statement is recognized but redirects to this command rather than doing something different or silently failing: mq-db's compaction operates on the whole store file, not per-table, so it doesn't fit the `--write-back`/`execute_sql_mut` path the way `UPDATE`/`DELETE` do.

## `branch`

`branch` creates a new store that starts as the base's newest commit. It does not copy the base's pages: the branch file holds only the pages it writes itself, so it is created at once whatever the size of the base, and changes in either store stay out of the other.

```bash
mq-db branch --db main.mq-db --to experiment.mq-db
mq-db sql --db experiment.mq-db --write "DELETE FROM ..."   # main.mq-db is untouched
```

Any command works on a branch, and a branch can itself be branched. A few rules follow from the shared pages:

- The base has to stay where it is. Commits to it are fine, but `vacuum` and `save` replace its pages, so they are refused while a branch listed in `<base>.branches` still reads it. A branch moved elsewhere is not known to its base; if its base is replaced anyway, it refuses to open (an error names the base).
- A branch cannot be backed up or get a write-ahead log, since its file does not hold the base's pages.
- `mq-db vacuum --db experiment.mq-db` rewrites a branch as a standalone store with no base.

### `branch reset`

```bash
mq-db branch reset experiment.mq-db            # back to the base's newest commit
mq-db branch reset experiment.mq-db --to-fork  # back to the commit it was cut from
```

Both drop the branch's own commits. The first re-creates the branch from the base as it is now; the second keeps the fork point and truncates the branch to the pages it shares with the base.

### `branch merge`

```bash
mq-db branch merge experiment.mq-db
```

Publishes the branch's commits on its base.

- **Base unchanged since the fork**: fast-forward. The branch's pages are copied onto the end of the base as they are, and one commit makes them live.
- **Base has committed since**: documents are compared by path between the fork point, the branch and the base. Additions, changes and deletions made on the branch are applied to the base in one commit. A path changed to different results on both sides is a conflict: the command lists the paths and merges nothing. Custom tables, views and vector indexes are not merged, and neither are changes within one document (the whole document conflicts).

The branch stays after a merge; `branch reset` brings it up to the base.

### `branch revert`

```bash
mq-db branch revert experiment.mq-db
```

Undoes the newest merge of the branch that was made by document path: paths it added are removed, paths it changed or deleted get their earlier content back. The base may have committed since; paths the merge did not touch stay as they are. A path changed since the merge to something else is a conflict, and the command lists the paths and reverts nothing.

A fast-forward merge is not recorded and cannot be reverted. Custom tables, views and vector indexes are not covered, as in `branch merge`. The record is kept in `<base>.merges` and survives `branch reset`; making a new branch at the same path discards it.

### `--json`

`branch`, `branch reset` and `branch merge` take `--json`, which prints the result as one JSON object for a program to read (`branch`: `branch`, `base`, `generation`, `shared_pages`; `reset`: `branch`, `to_fork`, `generation`, `shared_pages`; `merge`: `strategy` and, for a fast-forward, `generation` and `pages_merged`, or by document path `added`, `changed`, `deleted` and `already_applied`). A merge that conflicts prints `{"conflicts": [{"path", "reason"}]}` on stdout, merges nothing and exits with status **2**; any other failure exits with 1 and prints nothing on stdout.

## `show`

Show the full block structure of one document by ID (see `list` for IDs).

```bash
mq-db show 0 --db store.mq-db
```

```text
  docs/DESIGN.md
  title   Design Document
  blocks  142

  pre   post  type               content
  ────  ────  ────────────────   ──────────────────────────────────────────
     0   141  heading H1         Design Document
     2    55  heading H2         Architecture
     4    21  paragraph          The system is built on…
```

## `tui`

Launch the interactive TUI. See [TUI](tui.md).

```bash
mq-db tui --db store.mq-db
```

## `serve`

Start an HTTP server exposing SQL query endpoint. See [HTTP Server](http-server.md).

```bash
mq-db serve --db store.mq-db --host 0.0.0.0 --port 8080
```
