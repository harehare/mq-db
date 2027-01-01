mod alter;
mod alter_column;
mod attach;
mod cancel;
mod chunks;
mod column_names;
mod column_types;
mod columns;
mod compiled_exprs;
mod cte;
mod ddl;
mod dml;
mod document_pruning;
mod document_versions;
mod explain;
mod fts;
mod function_coverage;
mod functions;
mod group_by_expressions;
mod hybrid;
mod interval;
mod join;
mod join_kinds;
mod join_limit;
mod key_lookup;
mod links;
mod more_functions;
mod null_semantics;
mod operators;
mod parallel_scan;
mod path_array_series;
mod planner;
mod prepared;
mod properties;
mod pruning;
mod pushdown;
mod qualify_subqueries;
mod range_index;
mod result_bytes;
mod review_findings;
mod scalar_robustness;
mod section_path;
mod select;
mod streaming_join;
mod streaming_table;
mod subquery;
mod subquery_scopes;
mod syntax;
mod table_functions;
mod table_nulls;
mod text_and_picking_functions;
mod transaction;
mod unique_index;
mod unsupported;
mod update_from;
mod upsert;
mod user_function;
mod value_fixes;
mod view_filter;
mod window;
mod write_back;

use crate::DocumentStore;
use crate::block::BlockType;
use crate::indexes::{IndexHint, TokenizerKind};
use crate::sql::engine::SqlEngine;
use crate::sql::limits::QueryLimits;
use crate::sql::output::QueryOutput;
use crate::sql::plan::candidate_hints_for_where;
use crate::sql::value::Value;
use rstest::rstest;
use sqlparser::ast::{SetExpr, Statement};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

fn make_store() -> DocumentStore {
    let mut s = DocumentStore::new();
    s.add_str(
        "# Doc\n\n## Architecture\n\nDetails\n\n```rust\nfn main(){}\n```\n\n## Other\n\nOther\n",
    )
    .unwrap();
    s
}

// Doc B (no code, depth 1) sits between two rust/depth-3 docs.
fn make_multi_doc_store() -> DocumentStore {
    let mut s = DocumentStore::new();
    s.add_str("# A\n\n```rust\nfn a(){}\n```\n").unwrap();
    s.add_str("# B\n\nParagraph\n").unwrap();
    s.add_str("# C\n\n## C2\n\n### C3\n\n```rust\nfn c(){}\n```\n")
        .unwrap();
    s
}

// UPDATE/DELETE write-back

fn write_md(dir: &tempfile::TempDir, name: &str, content: &str) -> std::path::PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path
}

fn people_engine_store() -> DocumentStore {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER)")
        .unwrap();
    engine
        .execute("INSERT INTO p VALUES (1, 'ann', 30), (2, 'bob', 25), (3, 'cy', 41)")
        .unwrap();
    store
}

fn names(store: &DocumentStore) -> Vec<String> {
    SqlEngine::new(store)
        .unwrap()
        .execute("SELECT name FROM p ORDER BY id")
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| r[0].clone())
        .collect()
}

/// Runs `sql` on mq-db and on SQLite and compares the rows, numbers by value.
fn assert_same_as_sqlite(sql: &str) {
    let store = DocumentStore::new();
    let ours = SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let ncols = stmt.column_count();
    let theirs: Vec<Vec<Value>> = stmt
        .query_map([], |row| {
            Ok((0..ncols)
                .map(|i| match row.get_ref(i).unwrap() {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(n) => Value::Int(n),
                    rusqlite::types::ValueRef::Real(f) => Value::Float(f),
                    rusqlite::types::ValueRef::Text(t) => {
                        Value::str(std::str::from_utf8(t).unwrap())
                    }
                    rusqlite::types::ValueRef::Blob(_) => unreachable!(),
                })
                .collect())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let same = |a: &Value, b: &Value| match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-9,
        _ => a == b,
    };
    assert!(
        ours.rows.len() == theirs.len()
            && ours
                .rows
                .iter()
                .zip(&theirs)
                .all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))),
        "{sql}\nmq-db:  {:?}\nsqlite: {:?}",
        ours.rows,
        theirs
    );
}

const WINDOW_DATA: &str = "WITH t(g, x, k) AS (VALUES ('a', 1, 1), ('a', 2, 2), ('a', 2, 3), \
     ('b', 5, 4), ('b', NULL, 5), ('b', 7, 6), ('c', 3, 7))";
