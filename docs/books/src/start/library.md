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

// Full load: all blocks read into memory, indexes built on first SqlEngine use
let store = DocumentStore::load("store.mq-db")?;

// Lazy open: catalog only, call load_all_blocks() + load_all_indexes() before SQL
let mut store = DocumentStore::open("store.mq-db")?;
store.load_all_blocks()?;
store.load_all_indexes()?;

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
| `DocumentStore::load()` | Catalog + all blocks + indexes | One-shot CLI queries |
| `DocumentStore::open()` | Catalog only, lazily | Long-lived processes that defer block/index loading |
| `DocumentStore::load_catalog_only()` | Catalog only | `list` / `stats`-style metadata commands |

When using `open()`, call `load_all_blocks()` and `load_all_indexes()` before running any `SqlEngine` query.
