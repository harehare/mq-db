# External Files (`read_*` / `COPY`)

<!-- verify: handbook -->

Table functions read files where a table name goes (`FROM`, `JOIN`, `CREATE TABLE ... AS SELECT`), and `COPY ... TO` writes a result to a file. Paths are relative to the current directory.

> `mq-db serve` refuses any statement that reads or writes files (`read_*()`, `COPY ... TO 'file'`, `ATTACH`), since its SQL comes from remote clients.

## `read_markdown(glob)`

Parses Markdown files on the fly, without an index: one row per block, with the block's `path` alongside the usual [`blocks` columns](sql-schema.md). The argument is a file, a directory (searched recursively) or a glob with `*`, `?` and `**`.

```sql
SELECT path, count(*) AS code_blocks
FROM read_markdown('handbook/**/*.md')
WHERE block_type = 'code'
GROUP BY ALL
ORDER BY 2 DESC, 1
```

```text
┌───────────────────────────────┬─────────────┐
│ path                          │ code_blocks │
├───────────────────────────────┼─────────────┤
│ handbook/architecture.md      │ 3           │
│ handbook/api/auth.md          │ 2           │
│ handbook/runbooks/deploy.md   │ 2           │
│ handbook/onboarding.md        │ 1           │
│ handbook/runbooks/incident.md │ 1           │
└───────────────────────────────┴─────────────┘
(5 rows)
```

Each call parses its files again, so reference a large glob once, in a CTE, rather than in several places. To query the same files many times, or to use `documents`, `links` and the indexes, use [`mq-db sql --files`](../start/cli.md#sql) or build a store with `mq-db index`.

## `read_csv(path)` / `read_json(path)`

```sql
SELECT name, age FROM read_csv('people.csv') WHERE age > 26;
SELECT name FROM read_json('people.jsonl') WHERE active = true;

-- Persist as a custom table
CREATE TABLE people AS SELECT * FROM read_csv('people.csv');
```

`read_csv` parses RFC 4180 (quoted fields, embedded commas/quotes/newlines); the first row is the header. `read_json` expects one JSON object per line (JSON Lines): the column set is the union of every line's keys, in first-seen order. In both, integers and decimals are typed as such, and a short or missing cell becomes `NULL`. A CSV field stays text if it has a leading zero (`007`), is not finite (`nan`, `inf`), or is neither a 64-bit integer nor a decimal of at most 15 significant digits; JSON booleans stay booleans. `CREATE TABLE AS` keeps such text in a column that also holds numbers, which stays numeric. Parquet is not supported; an unknown table function (including `read_parquet`) is rejected with an error.

## Restricting Writes

Pass `--allow-root DIR` to `mq-db sql`, `repl` or `tui` to limit which files SQL can write. It is repeatable and covers both `COPY ... TO` and [write-back](write-back.md):

```bash
mq-db sql "COPY documents TO 'out/documents.csv'" --allow-root out
mq-db repl --write-back --allow-root docs
```

Paths are compared after resolving `..` and symlinks, so a link inside an allowed directory that points outside it is refused. Without the option any path can be written. It does not limit reads (`read_*()`, `ATTACH`) or writes to the store file and its log, and it is not a sandbox against other programs that change the directories while a statement runs.

## `COPY ... TO`

Writes the result of a query, or a whole table, to a file. The result of `COPY` is the number of rows written:

```sql
COPY (
  SELECT d.path, b.content AS heading
  FROM blocks b JOIN documents d ON d.id = b.document_id
  WHERE b.block_type = 'heading' AND b.depth = 1
) TO 'titles.csv'
```

```text
┌──────┐
│ rows │
├──────┤
│ 9    │
└──────┘
(1 row)
```

```sql
COPY documents TO 'documents.ndjson';
COPY (SELECT ...) TO 'report.md';                 -- Markdown table
COPY (SELECT ...) TO 'out.txt' (FORMAT json);     -- format overrides the extension
COPY (SELECT ...) TO 'out.csv' (HEADER false);
COPY (SELECT ...) TO STDOUT;                      -- print instead of writing
```

| Format | Extension | `FORMAT` |
|---|---|---|
| CSV (default) | `.csv` | `csv` |
| TSV | `.tsv` | `tsv`, or `DELIMITER '\t'` |
| JSON array | `.json` | `json` |
| JSON Lines | `.ndjson`, `.jsonl` | `ndjson`, `jsonl` |
| Markdown table | `.md` | `markdown`, `md` |
| HTML table | `.html` | `html` |

`HEADER false` drops the header row from CSV and TSV. `COPY ... FROM` is not supported; read files with the table functions above.
