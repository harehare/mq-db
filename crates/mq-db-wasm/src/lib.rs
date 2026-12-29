//! JavaScript bindings for an in-memory mq-db store.

use mq_db::{DocumentStore, MqdbError, SqlEngine};
use serde::Serialize;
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

    /// Adds the Markdown `content` as the document at `path`. Fails while a
    /// transaction is open.
    #[wasm_bindgen(js_name = addMarkdown)]
    pub fn add_markdown(&mut self, path: &str, content: &str) -> Result<(), JsError> {
        self.store.add_str_with_path(content, Some(path.into()))?;
        Ok(())
    }

    /// Runs `sql` and returns `{ columns, rows }`, with every cell as text. A
    /// transaction it begins stays open for later calls.
    pub fn query(&self, sql: &str) -> Result<JsValue, JsError> {
        Ok(serde_wasm_bindgen::to_value(&self.run(sql)?)?)
    }
}

impl MqDb {
    fn run(&self, sql: &str) -> Result<Table, MqdbError> {
        let out = SqlEngine::with_session(&self.store, self.session)?.execute(sql)?;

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
}
