# DDL Statements

`mq-db` supports a small set of DDL statements for defining **custom in-memory tables** alongside the built-in `documents`/`blocks` virtual tables. Custom tables are saved in the `.mq-db` store file, so they are there the next time it is opened.

| Statement | Description |
| --- | --- |
| `CREATE TABLE name AS SELECT …` | Create a custom table from a query result |
| `CREATE TABLE name (col TYPE, …)` | Create an empty custom table with explicit schema |
| `INSERT INTO name VALUES (…)` | Insert a row into a custom table |
| `UPDATE name SET col = expr, … [WHERE …]` | Change rows of a custom table. Every expression sees the row as it was before the statement, so `SET a = b, b = a` swaps |
| `DELETE FROM name [WHERE …]` | Delete rows of a custom table |
| `ALTER TABLE name ADD COLUMN col TYPE …` | [Add a column](#adding-columns) to a custom table |
| `DROP TABLE name` | Drop a custom table |
| `SHOW TABLES` | List all custom tables and views |
| `DESC name` | Show the schema of a custom table or view |
| `CREATE VIEW name AS SELECT …` | Create a live (non-materialized) [view](#views) |
| `CREATE OR REPLACE VIEW name AS …` | Overwrite an existing view's definition |
| `DROP VIEW name` | Drop a view |
| `CREATE INDEX [name] ON t (col, …)` | [Index columns](#indexes) of a custom table |
| `CREATE INDEX [name] ON t USING hnsw (col)` | Build a [vector index](vector-search.md#hnsw-index) on a column of JSON-array vectors |
| `DROP INDEX name` | Drop an index |
| `SHOW INDEXES` | List indexes and whether each is current |
| `ATTACH DATABASE 'path' AS alias` | Mount another `.mq-db` store as `alias.<table>` |
| `DETACH alias` | Unmount a previously attached store |

`UPDATE` and `DELETE` accept an alias and subqueries in `WHERE`, enforce `NOT NULL` and `UNIQUE`, and take effect atomically: a failing statement leaves the table unchanged. They roll back with `ROLLBACK`. `JOIN` on the target, `ORDER BY` and `LIMIT` are not supported. The same statements on `blocks` are [write-back](write-back.md) and need `--write-back`.

`UPDATE ... FROM` and `DELETE ... USING` match the rows of the target against other tables, views or subqueries:

```sql
UPDATE tasks SET owner = p.name FROM people AS p WHERE p.id = tasks.owner_id
DELETE FROM tasks USING archived AS a WHERE a.id = tasks.id
```

A row changes at most once: where several source rows match, the first is used. A `column = column` condition between the two sides is looked up by hash; without one every pair is tried. The source cannot have the name of the target, and the `WHERE` cannot hold a correlated subquery. Neither form writes to Markdown.

### Column types

A column declared as an integer (`INTEGER`, `BIGINT`, …) or a real number (`REAL`, `DOUBLE`, `DECIMAL`, …) gives numbers, so comparisons and `ORDER BY` are numeric. Every other column is text. Cells are stored as text either way.

- A value that is not a number is kept as text, as in SQLite.
- A number is stored in one spelling (`007` becomes `7`), so `UNIQUE` sees equal numbers as equal. More than 15 significant digits that don't fit an integer are kept as written and read as text.
- `REAL` and `DECIMAL` values are floating point, not exact decimals.
- `CREATE TABLE … AS SELECT` from one table keeps the types of the columns it copies; any other column is numeric when all of its values are numbers or text such as `002`. Text written to such a column, then or later, keeps its spelling (`002` stays `002`).
- Tables created by earlier versions have no types; all their columns are text. Writing to a store with an earlier version drops the types.

In arithmetic a text cell holding a number counts as that number.

### Defaults

`DEFAULT` gives the value of a column that an `INSERT` leaves out, or names as `DEFAULT` in `VALUES`. An explicit `NULL` stays `NULL`. It is a constant, or `CURRENT_TIMESTAMP`, `CURRENT_DATE` or `CURRENT_TIME`, which give the time of the `INSERT`:

```sql
CREATE TABLE tasks (id INTEGER PRIMARY KEY, state TEXT NOT NULL DEFAULT 'open', added TEXT DEFAULT CURRENT_TIMESTAMP)
```

`DESC` shows the defaults of a table that has any. Writing to a store with an earlier version drops them, like the types.

### Adding columns

```sql
ALTER TABLE tasks ADD COLUMN priority INTEGER NOT NULL DEFAULT 0, ADD COLUMN note TEXT
```

The columns go last, and earlier rows get the default, or `NULL` without one. `NOT NULL` needs a default if the table has rows. `ADD COLUMN IF NOT EXISTS` skips a column that is there. All rows are written again, so it takes longer on a large table; vector indexes are kept. A view shows the new columns where it says `SELECT *`, unless it was created with column names (`CREATE VIEW v (a, b) AS …`): it keeps the columns it had, and where that is not possible, such as when it reads another view that grows, the `ALTER TABLE` is refused. `UNIQUE` and `PRIMARY KEY` cannot be added.

`ALTER TABLE t DROP COLUMN [IF EXISTS] col` and `ALTER TABLE t RENAME COLUMN col TO name` each take one change per statement. A change is refused if a view would stop working, if the column to drop is part of a key or an index or is the only one, and while the table has a vector index that the change would affect. No other form of `ALTER TABLE` is supported.

### Indexes

```sql
CREATE INDEX tasks_state ON tasks (state)
```

The first column of an index, or of a `UNIQUE` key, also serves `<`, `<=`, `>`, `>=` and `BETWEEN` against constants. The order it needs is kept in memory, built on the second such lookup after a change, so a table that is written between every read is scanned as before.

`SELECT`, `UPDATE` and `DELETE` then find the rows for `state = 'open'` or `state IN ('open', 'late')` without reading the whole table. An index on several columns is used when `WHERE` sets all of them. It does not help with `LIKE` or `ORDER BY`, and is left aside when more than half of the rows match. `EXPLAIN` shows whether it is used, as `index lookup tasks_state (state)`.

Without a name it is called `<table>_<columns>_idx`; vector indexes share the names. `CREATE UNIQUE INDEX` also refuses rows that repeat the values, as `UNIQUE` in `CREATE TABLE` does, and fails if the table already has such rows; `DROP INDEX` lifts it. `ON CONFLICT` and `INSERT OR REPLACE` treat it like any other `UNIQUE` key. After an earlier version of mq-db has written to the file, the values still have to be unique but `DROP INDEX` no longer lifts that. Only the definition is stored. The index is built in memory the first time it is needed after a start, takes 16 bytes or more per row, and is kept up to date by every change. Writing to a store with a version that predates indexes drops it.

## Conflicts and `RETURNING`

These apply to custom tables. A conflict is a repeated `UNIQUE` or `PRIMARY KEY`. A `NOT NULL` violation is an error, except that `INSERT OR IGNORE` skips the row.

| Statement | A conflicting row |
| --- | --- |
| `INSERT OR IGNORE INTO …`, `INSERT … ON CONFLICT DO NOTHING` | is skipped |
| `INSERT … ON CONFLICT (key) DO NOTHING` | is skipped if it conflicts on `key`, otherwise an error |
| `INSERT OR REPLACE INTO …`, `REPLACE INTO …` | replaces the rows it conflicts with |
| `INSERT … ON CONFLICT (key) DO UPDATE SET … [WHERE …]` | updates the stored row; `excluded.column` is the value being inserted |

```sql
INSERT INTO counters VALUES ('builds', 1)
ON CONFLICT (name) DO UPDATE SET n = counters.n + excluded.n
RETURNING name, n
```

`INSERT`, `UPDATE` and `DELETE` take `RETURNING`, which returns the rows as written (as they were, for `DELETE`). `RETURNING` and `DO UPDATE` cannot contain subqueries or aggregates.

Comparing two text columns compares them as text; declare numbers as `INTEGER` or `REAL` (see [Column types](#column-types)).

## Transactions

`BEGIN`, `COMMIT` and `ROLLBACK` group statements in one session (the REPL, or one `execute_sql_mut` caller). Nothing a transaction changes is written to the store file until `COMMIT`, which publishes all of it at once. If the process exits or crashes before `COMMIT`, the store is left as it was at `BEGIN`; `ROLLBACK` does the same deliberately. A statement outside a transaction is committed on its own as soon as it finishes.

`SAVEPOINT name` marks a point inside a transaction. `ROLLBACK TO name` undoes what came after it and keeps the transaction open and the savepoint in place, so it can be used again; `RELEASE name` forgets the savepoint and keeps the changes. Both also forget the savepoints set after `name`. A name used twice refers to the newest one. Names ignore case, and all three fail outside a transaction. [Markdown files](write-back.md#safety) changed through `blocks` are written by `COMMIT`, so both kinds of rollback undo those changes too.

```sql
BEGIN;
INSERT INTO notes VALUES ('kept');
SAVEPOINT before_import;
INSERT INTO notes VALUES ('dropped');
ROLLBACK TO before_import;
COMMIT;
```

`BEGIN READ ONLY` starts a transaction that only reads. Every statement in it sees the documents, tables, views and vector indexes of the last commit before it, whatever is committed meanwhile, so several queries give one consistent picture. Any number can be open at once, and they neither wait for changes nor hold them up. Changes, savepoints, `ATTACH` and `DETACH` in it are errors; end it with `COMMIT` or `ROLLBACK`.

`ISOLATION LEVEL …` is accepted with any level: transactions are always serializable, which meets all of them.

One session at a time can have a transaction open that writes. This matters when a program shares one `DocumentStore` between several `SqlEngine`s, each of which is its own session:

- **Changes by other sessions are refused** until the transaction ends, with `MqdbError::Busy` ("the store is busy"). Nothing was changed, so retry later, or call `DocumentStore::set_busy_timeout` to have SQL wait that long first. This covers SQL, `BEGIN`, changes to documents, and `register_table` and `unregister_table`. `vacuum` is refused while any transaction is open, `READ ONLY` ones included.
- **Only the session that ran `BEGIN` can `COMMIT` or `ROLLBACK`.** If its engine is dropped first, the transaction is rolled back. A session made with `DocumentStore::new_session_id` can outlive its engines, so its transaction stays open until that session ends it.
- **Reads do not wait for changes and never see uncommitted changes**, be it to documents, tables, views or vector indexes. Outside a transaction, each statement reads the last commit as of its start, whatever is committed while it runs (read committed). Inside one, a session sees the state at `BEGIN` plus its own changes; as nobody else can write meanwhile, transactions are serializable. The one wait: the first search with a vector index after opening a store reads it from the file, after any write in progress.
- **Only `execute_sql_mut` changes `blocks`**, always as the same session. Until its transaction ends, other sessions query the documents from before it, and `save` writes those. `DocumentStore::documents` and the other methods that read documents directly include its changes.

A separate process, or a store opened separately, only ever sees committed data. The HTTP server runs each change alone, so its requests never see uncommitted data either.

## Examples

```bash
# Create from a SELECT result
mq-db sql "CREATE TABLE headings AS SELECT content, depth FROM blocks WHERE block_type = 'heading'" --db store.mq-db

# Create with explicit schema, then insert
mq-db sql "CREATE TABLE notes (id TEXT, body TEXT)" --db store.mq-db
mq-db sql "INSERT INTO notes VALUES ('1', 'Hello world')" --db store.mq-db

# Inspect
mq-db sql "SHOW TABLES" --db store.mq-db
mq-db sql "DESC notes"  --db store.mq-db

# Drop
mq-db sql "DROP TABLE notes" --db store.mq-db
```

Custom tables can be queried and joined exactly like `documents`/`blocks`:

```sql
SELECT h.content, n.body
FROM headings h
JOIN notes n ON n.id = h.content;
```

## ATTACH / DETACH

`ATTACH DATABASE '<path>' AS <alias>` mounts another `.mq-db` store for the session, queryable as `<alias>.blocks`, `<alias>.documents`, or any of its views/custom tables, usable in `SELECT`, `JOIN`, subqueries, and CTEs. `DETACH <alias>` unmounts it. Like SQLite, this is session-scoped only (not saved into either store's file); pass `--attach path.mq-db:alias` (repeatable) to `sql`, `repl`, or `serve` to attach automatically on startup.

```bash
mq-db repl --db project-a.mq-db --attach project-b.mq-db:b

sql> SELECT a.content, b.content FROM blocks a
     JOIN b.blocks b ON a.block_type = b.block_type
     WHERE a.block_type = 'heading';
```

Writes (`INSERT`/`UPDATE`/`DELETE`/`CREATE TABLE`) through an attached alias are rejected, only the local store can be written to.

## Views

Unlike `CREATE TABLE name AS SELECT …` (a frozen snapshot), a view is **not materialized**: its `SELECT` re-runs on every reference, so it always reflects current data, including [write-back](write-back.md) edits and re-indexing. View definitions persist to the `.mq-db` file, same as custom tables.

| Statement | Description |
| --- | --- |
| `CREATE VIEW name AS SELECT …` | Create a live (non-materialized) view |
| `CREATE OR REPLACE VIEW name AS …` | Overwrite an existing view's definition |
| `DROP VIEW name` | Drop a view |

```bash
mq-db sql "CREATE VIEW headings AS SELECT content, depth FROM blocks WHERE block_type = 'heading'" --db store.mq-db
mq-db sql "SELECT * FROM headings WHERE depth = 1" --db store.mq-db

mq-db sql "SHOW TABLES" --db store.mq-db   # views are listed with kind = "view"
mq-db sql "DESC headings" --db store.mq-db

mq-db sql "CREATE OR REPLACE VIEW headings AS SELECT content FROM blocks WHERE block_type = 'heading'" --db store.mq-db
mq-db sql "DROP VIEW headings" --db store.mq-db
```

Limitations in this version:

- A view and a custom table can't share a name
- A view's output columns are recovered from their rendered text, same as `WITH` CTEs, see the [CTE](cte.md) page for the trade-off this implies
