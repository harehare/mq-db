//! JavaScript bindings for an in-memory mq-db store.

use mq_db::{DocumentStore, MqdbError, ParsedStatement, SqlEngine};
use serde::Serialize;
use std::path::Path;
use wasm_bindgen::prelude::*;

#[derive(Serialize)]
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

/// A database held in memory.
#[wasm_bindgen]
pub struct MqDb {
    store: DocumentStore,
    session: u64,
}

impl Default for MqDb {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl MqDb {
    /// An empty database.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            store: DocumentStore::new(),
            session: DocumentStore::new_session_id(),
        }
    }

    /// Adds or replaces the document at `path`, keeping tables. Fails while a
    /// transaction is open.
    #[wasm_bindgen(js_name = addMarkdown)]
    pub fn add_markdown(&mut self, path: &str, content: &str) -> Result<(), JsError> {
        self.check_no_transaction()?;
        self.store.upsert_document(Path::new(path), content)?;
        Ok(())
    }

    /// Removes the document at `path`, if there is one. Fails while a transaction
    /// is open.
    #[wasm_bindgen(js_name = removeMarkdown)]
    pub fn remove_markdown(&mut self, path: &str) -> Result<(), JsError> {
        self.check_no_transaction()?;
        self.store.remove_document(Path::new(path))?;
        Ok(())
    }

    /// Whether a transaction, `READ ONLY` included, is open.
    #[wasm_bindgen(getter, js_name = inTransaction)]
    pub fn in_transaction(&self) -> bool {
        self.store.has_transaction(self.session)
    }

    /// Runs the single statement `sql` and returns `{ columns, rows }`, with every
    /// cell as text. A transaction it begins stays open for later calls.
    pub fn query(&self, sql: &str) -> Result<JsValue, JsError> {
        Ok(serde_wasm_bindgen::to_value(&self.run(sql)?)?)
    }
}

impl MqDb {
    fn check_no_transaction(&self) -> Result<(), JsError> {
        if self.in_transaction() {
            return Err(JsError::new("cannot change documents during a transaction"));
        }

        Ok(())
    }

    fn run(&self, sql: &str) -> Result<Table, MqdbError> {
        let parsed = ParsedStatement::parse_single(sql)?;
        let out = SqlEngine::with_session(&self.store, self.session)?.execute_parsed(&parsed)?;

        Ok(Table {
            rows: out.text_rows(),
            columns: out.columns,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::MqDb;

    fn rows(db: &MqDb, sql: &str) -> Vec<Vec<String>> {
        db.run(sql).unwrap().rows
    }

    #[test]
    fn a_transaction_spans_calls() {
        let db = MqDb::new();
        rows(&db, "CREATE TABLE t (id INTEGER)");

        rows(&db, "BEGIN");
        rows(&db, "INSERT INTO t VALUES (1)");
        rows(&db, "ROLLBACK");
        assert_eq!(rows(&db, "SELECT count(*) FROM t"), [["0"]]);

        rows(&db, "BEGIN");
        rows(&db, "INSERT INTO t VALUES (2)");
        rows(&db, "COMMIT");
        assert_eq!(rows(&db, "SELECT id FROM t"), [["2"]]);
    }

    #[test]
    fn a_second_statement_is_refused() {
        let db = MqDb::new();
        rows(&db, "CREATE TABLE t (id INTEGER)");

        assert!(
            db.run("INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)")
                .is_err()
        );
        assert_eq!(rows(&db, "SELECT count(*) FROM t;"), [["0"]]);
    }

    #[test]
    fn changing_documents_keeps_tables() {
        let mut db = MqDb::new();
        db.add_markdown("a.md", "# Old").ok().unwrap();
        rows(&db, "CREATE TABLE t AS SELECT content FROM blocks");

        db.add_markdown("a.md", "# New").ok().unwrap();
        assert_eq!(rows(&db, "SELECT content FROM blocks"), [["New"]]);
        db.remove_markdown("a.md").ok().unwrap();
        assert!(rows(&db, "SELECT content FROM blocks").is_empty());
        assert_eq!(rows(&db, "SELECT content FROM t"), [["Old"]]);
    }

    #[test]
    fn a_read_only_transaction_counts_as_open() {
        let db = MqDb::new();
        rows(&db, "BEGIN READ ONLY");
        assert!(db.in_transaction());
        rows(&db, "ROLLBACK");
        assert!(!db.in_transaction());
    }
}
