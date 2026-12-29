# Library API (Rust)

`mq-db` is usable directly as a Rust library, without shelling out to the CLI.

```toml
[dependencies]
mq-db = "0.5"
```

```rust
use mq_db::{DocumentStore, SqlEngine};

// Build in memory
let mut store = DocumentStore::new();
store.add_file("docs/DESIGN.md")?;
store.add_str("# Hello\n\n## Architecture\n\nDetails\n")?;

// SQL engine (custom sqlparser-based evaluator, no SQLite dependency)
let engine = SqlEngine::new(&store)?;
let out = engine.execute(
    "SELECT content FROM blocks WHERE block_type = 'heading' ORDER BY pre"
)?;
print!("{}", out.to_table());

// UPDATE/DELETE with write-back: rewrites the affected block's source file
// (heading, paragraph, code, blockquote, math, html and list blocks, and table cells), then re-parses it in place
store.execute_sql_mut(
    "UPDATE blocks SET content = 'New Title' WHERE block_type = 'heading' AND content = 'Old Title'"
)?;

// Persist / load
store.save("store.mq-db")?;

// Open for reading and writing: changes are written as they are made
let store = DocumentStore::open("store.mq-db")?;

// The same, reading blocks only as queries need them
let store = DocumentStore::open_deferred("store.mq-db")?;

// Read-only, without the writer lock
let store = DocumentStore::load("store.mq-db")?;

// A copy to change in memory: the file changes only on `save`
let mut copy = store.into_in_memory()?;

// Catalog-only: for metadata commands (list, stats) that don't need block data
let store = DocumentStore::load_catalog_only("store.mq-db")?;
```

## Features

The default features build the `mq-db` program too. A library needs none of them:

```toml
mq-db = { version = "0.5", default-features = false }
```

| Feature | Adds |
|---|---|
| `cli` | The `mq-db` binary, with its HTTP server; includes `tui` |
| `tui` | The `tui` module |
| `embed` | The `embed` module, to compute embeddings |
| `watch` | The `watch` module |

## Prepared statements

Parse once and run many times. Parameters are typed values, never SQL text, so they need no escaping.

```rust
use mq_db::{ParsedStatement, Value};

let stmt = ParsedStatement::parse("SELECT content FROM blocks WHERE depth = $1")?;

for depth in 1..=3 {
    let out = engine.execute_with(&stmt, &[Value::Int(depth)])?;

    if !out.rows.is_empty() {
        let first: &str = out.get(0, "content")?;
        println!("{first}");
    }
}
```

## Typed rows

`rows_as` reads each row as a tuple, one type per column. `Option` reads `NULL`, and a value of another type is an error.

```rust
let out = engine.execute("SELECT content, depth FROM blocks WHERE block_type = 'heading'")?;
let headings: Vec<(String, i64)> = out.rows_as()?;
```

Implement `FromRow` to read a row into your own struct. Parameters convert from Rust values with `Value::from`.

## Transactions

`transaction` commits when the closure returns `Ok`, and rolls back on `Err` or panic.

```rust
store.transaction(|tx| {
    tx.execute("CREATE TABLE notes (body TEXT)")?;
    tx.execute("INSERT INTO notes VALUES ('hello')")?;
    Ok::<_, mq_db::MqdbError>(())
})?;
```

`ATTACH`, `DETACH` and `COPY` are refused in the closure, because a rollback could not undo them. Changes to Markdown files through `blocks` are allowed: they are written on commit.

To fail unless a statement changes or returns a given number of rows, run it with `tx.execute_parsed` after `ParsedStatement::expect_rows`. On a mismatch it changes nothing and returns `MqdbError::UnexpectedRows`; pass the error on to roll back the rest.

For `blocks`, the rows counted are the blocks that the new Markdown parses to, so inserting one paragraph whose content has a blank line in it counts as two. A guarded statement that would also change other blocks, say by opening a code fence it does not close, fails with `MqdbError::SqlExec`.

## Read-only stores

`load`, `open_lazy` and `load_catalog_only` return a `ReadOnlyStore`. It can be queried like a `DocumentStore`, but methods that change documents do not compile on it, and SQL that would change it fails with `MqdbError::ReadOnly`.

## Errors and locking

`MqdbError::Locked` means another process has the file open for writing, `MqdbError::Busy` that another session has a transaction open, and `MqdbError::Constraint` that `NOT NULL` or `UNIQUE` refused a change. To wait for a lock instead of failing:

```rust
let store = mq_db::OpenOptions::new()
    .busy_timeout(std::time::Duration::from_secs(5))
    .open("store.mq-db")?;
```

## Your own functions

```rust
let engine = SqlEngine::new(&store)?.with_function("is_draft", 1, |args| {
    Value::Bool(args[0].as_str().is_some_and(|s| s.starts_with("DRAFT")))
})?;
engine.execute("SELECT content FROM blocks WHERE is_draft(content)")?;
```

A function belongs to the engine it was added to, so the HTTP server and the CLI have none. Use `engine.prepare(sql)` rather than `ParsedStatement::parse` for a statement that calls one. Views, column defaults and statements that write to Markdown cannot call them, so opening a database someone else made never runs your code.

## Threads

A `WHERE` that does much per row, such as `LIKE` or `match()`, is evaluated on several threads once the store has about 16,000 blocks. `engine.with_threads(1)` keeps queries on the calling thread.

## Loading strategies

| Function | Loads | Use for |
| --- | --- | --- |
| `DocumentStore::new()` | Nothing (empty, in-memory) | Building a store from scratch |
| `DocumentStore::open()` | Catalog + all blocks, holds the writer lock | Reading and writing |
| `DocumentStore::open_deferred()` | Catalog, blocks on demand, holds the writer lock | Long-lived processes; call `make_resident()` before changing documents |
| `DocumentStore::load()` | Catalog + all blocks, no lock | Read-only use |
| `DocumentStore::load_catalog_only()` | Catalog only | `list` / `stats`-style metadata commands |
