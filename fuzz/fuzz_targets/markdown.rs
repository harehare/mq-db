//! Markdown as `PUT /documents` ingests it.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mq_db::{DocumentStore, SqlEngine};

fuzz_target!(|text: &str| {
    let mut store = DocumentStore::new();

    if store.add_str(text).is_ok() {
        let engine = SqlEngine::new(&store).unwrap();
        let _ = engine.execute("SELECT * FROM blocks");
    }
});
