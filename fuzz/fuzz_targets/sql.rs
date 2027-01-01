//! SQL as `POST /sql` runs it.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mq_db::{DocumentStore, QueryLimits, SqlEngine, sql::ParsedStatement};

const DOC: &str = "---\ntitle: T\ntags: [a, b]\n---\n# H1\n\ntext 日本語 [l](u)\n\n## H2\n\n- [ ] item\n\n```rust\nfn f() {}\n```\n\n|a|b|\n|-|-|\n|1|2|\n";

fuzz_target!(|sql: &str| {
    let Ok(parsed) = ParsedStatement::parse(sql) else {
        return;
    };
    if parsed.touches_files() || parsed.is_transaction_control() {
        return;
    }

    let mut store = DocumentStore::new();
    store.add_str(DOC).unwrap();
    for setup in [
        "CREATE TABLE t (a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 'x'), (2, NULL)",
    ] {
        SqlEngine::new(&store).unwrap().execute(setup).unwrap();
    }
    let limits = QueryLimits {
        deadline: None,
        max_intermediate_rows: Some(1000),
        max_result_bytes: Some(64 << 20),
    };
    if let Ok(engine) = SqlEngine::new(&store) {
        let _ = engine.deny_files().with_limits(limits).execute_parsed(&parsed);
    }
});
