use super::*;

// register_table / custom table query
#[test]
fn test_custom_table_query() {
    let mut store = DocumentStore::new();
    store
        .register_table(
            "kv",
            vec!["key".to_string(), "value".to_string()],
            vec![
                vec!["foo".to_string(), "bar".to_string()],
                vec!["hello".to_string(), "world".to_string()],
            ],
        )
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT key, value FROM kv WHERE key = 'hello'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][1], "world");
}

// CREATE TABLE (empty) then INSERT then SELECT
#[test]
fn test_ddl_create_insert_select() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    // create
    engine
        .execute("CREATE TABLE notes (id TEXT, body TEXT)")
        .unwrap();
    // insert two rows
    engine
        .execute("INSERT INTO notes VALUES ('1', 'hello')")
        .unwrap();
    engine
        .execute("INSERT INTO notes VALUES ('2', 'world')")
        .unwrap();
    // select with filter
    let out = engine
        .execute("SELECT body FROM notes WHERE id = '1'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "hello");
    // total rows
    let all = engine.execute("SELECT * FROM notes").unwrap();
    assert_eq!(all.text_rows().len(), 2);
}

#[test]
fn test_ddl_primary_key_rejects_null_and_duplicate() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE notes (id TEXT PRIMARY KEY, body TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO notes VALUES ('1', 'hello')")
        .unwrap();

    let dup = engine
        .execute("INSERT INTO notes VALUES ('1', 'again')")
        .unwrap_err();
    assert!(dup.to_string().contains("UNIQUE"));

    let null = engine
        .execute("INSERT INTO notes (body) VALUES ('no id')")
        .unwrap_err();
    assert!(null.to_string().contains("NOT NULL"));

    // Rejected batch must not leave partial rows committed.
    let all = engine.execute("SELECT * FROM notes").unwrap();
    assert_eq!(all.text_rows().len(), 1);
}

#[test]
fn test_ddl_table_level_unique_constraint() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE pairs (a TEXT, b TEXT, UNIQUE (a, b))")
        .unwrap();
    engine
        .execute("INSERT INTO pairs VALUES ('x', 'y')")
        .unwrap();
    // Same 'a' alone is fine; uniqueness is on the (a, b) pair.
    engine
        .execute("INSERT INTO pairs VALUES ('x', 'z')")
        .unwrap();
    let dup = engine
        .execute("INSERT INTO pairs VALUES ('x', 'y')")
        .unwrap_err();
    assert!(dup.to_string().contains("UNIQUE"));
}

// CREATE TABLE AS SELECT
#[test]
fn test_ddl_create_as_select() {
    let store = {
        let mut s = DocumentStore::new();
        s.add_str("# H1\n\n## H2\n\nParagraph\n").unwrap();
        s
    };
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(
            "CREATE TABLE headings AS \
             SELECT block_type, content FROM blocks WHERE block_type = 'heading'",
        )
        .unwrap();
    let out = engine.execute("SELECT content FROM headings").unwrap();
    assert_eq!(out.text_rows().len(), 2);
}

#[test]
fn test_ddl_create_as_select_rejects_existing_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    let err = engine
        .execute("CREATE TABLE t AS SELECT 2 AS x")
        .unwrap_err();
    assert!(err.to_string().contains("already exists"));
    // The original table must survive the rejected statement.
    let out = engine.execute("SELECT x FROM t").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
}

#[test]
fn test_ddl_create_as_select_or_replace_overwrites() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    engine
        .execute("CREATE OR REPLACE TABLE t AS SELECT 2 AS x")
        .unwrap();
    let out = engine.execute("SELECT x FROM t").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["2".to_string()]]);
}

// DROP TABLE
#[test]
fn test_ddl_drop_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE tmp (x TEXT)").unwrap();
    engine.execute("DROP TABLE tmp").unwrap();
    let err = engine.execute("SELECT * FROM tmp").unwrap_err();
    assert!(err.to_string().contains("unknown table"));
}

#[test]
fn test_ddl_drop_tables_multi_name_missing_is_atomic() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE a (x TEXT)").unwrap();
    let err = engine.execute("DROP TABLE a, missing").unwrap_err();
    assert!(err.to_string().contains("does not exist"));
    // 'a' must not have been dropped by the time 'missing' failed.
    engine.execute("SELECT * FROM a").unwrap();
}

#[test]
fn test_ddl_drop_views_multi_name_missing_is_atomic() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW a AS SELECT 1").unwrap();
    let err = engine.execute("DROP VIEW a, missing").unwrap_err();
    assert!(err.to_string().contains("does not exist"));
    // 'a' must not have been dropped by the time 'missing' failed.
    engine.execute("SELECT * FROM a").unwrap();
}

#[test]
fn concurrent_create_table_statements_all_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.mq-db");
    DocumentStore::new().save(&db_path).unwrap();
    let store = DocumentStore::open(&db_path).unwrap();

    const N: usize = 16;
    std::thread::scope(|scope| {
        for i in 0..N {
            let store = &store;
            scope.spawn(move || {
                let engine = SqlEngine::new(store).unwrap();
                engine
                    .execute(&format!("CREATE TABLE t{i} (x INT)"))
                    .unwrap();
            });
        }
    });
    drop(store);

    let reopened = DocumentStore::open(&db_path).unwrap();
    let engine = SqlEngine::new(&reopened).unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();

    for i in 0..N {
        assert!(
            out.text_rows().iter().any(|r| r[0] == format!("t{i}")),
            "table t{i} missing after reopen — a concurrent flush lost it"
        );
    }
}

#[test]
fn concurrent_create_table_and_view_with_same_name_do_not_both_win() {
    let store = DocumentStore::new();

    let barrier = std::sync::Barrier::new(2);
    let (table_result, view_result) = std::thread::scope(|scope| {
        let table_handle = scope.spawn(|| {
            let engine = SqlEngine::new(&store).unwrap();
            barrier.wait();
            engine.execute("CREATE TABLE dup (x INT)")
        });
        let view_handle = scope.spawn(|| {
            let engine = SqlEngine::new(&store).unwrap();
            barrier.wait();
            engine.execute("CREATE VIEW dup AS SELECT 1 AS x")
        });
        (table_handle.join().unwrap(), view_handle.join().unwrap())
    });

    assert_ne!(
        table_result.is_ok(),
        view_result.is_ok(),
        "exactly one of the racing CREATE TABLE / CREATE VIEW must win"
    );

    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    assert_eq!(
        out.text_rows().iter().filter(|r| r[0] == "dup").count(),
        1,
        "the catalog must contain exactly one 'dup' entry"
    );
}

// DESC blocks (built-in)
#[test]
fn test_desc_builtin() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("DESC blocks").unwrap();
    assert_eq!(out.columns, vec!["column", "type"]);
    assert!(out.text_rows().iter().any(|r| r[0] == "block_type"));
    assert!(out.text_rows().iter().any(|r| r[0] == "content"));
}

// DESC custom table
#[test]
fn test_desc_custom() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE meta (k TEXT, v TEXT)")
        .unwrap();
    let out = engine.execute("DESC meta").unwrap();
    assert_eq!(out.text_rows().len(), 2);
    assert_eq!(out.text_rows()[0][0], "k");
    assert_eq!(out.text_rows()[1][0], "v");
}

// SHOW TABLES
#[test]
fn test_show_tables() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE extra (a TEXT)").unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    let out_text = out.text_rows();
    let names: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert!(names.contains(&"blocks"));
    assert!(names.contains(&"documents"));
    assert!(names.contains(&"extra"));
}

// CREATE VIEW / DROP VIEW

#[test]
fn create_view_then_select_reflects_current_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nOld Content\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(
            "CREATE VIEW paras AS SELECT content FROM blocks WHERE block_type = 'paragraph'",
        )
        .unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT content FROM paras")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Old Content".to_string()]]);

    store
        .execute_sql_mut("UPDATE blocks SET content = 'New Content' WHERE content = 'Old Content'")
        .unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT content FROM paras")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["New Content".to_string()]]);
}

#[test]
fn create_view_rejects_builtin_name() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("CREATE VIEW blocks AS SELECT 1")
        .unwrap_err();
    assert!(err.to_string().contains("built-in"));
}

#[test]
fn create_view_or_replace_overwrites() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    engine
        .execute("CREATE OR REPLACE VIEW v AS SELECT 2")
        .unwrap();
    let out = engine.execute("SELECT * FROM v").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["2".to_string()]]);
}

#[test]
fn create_view_rejects_name_colliding_with_custom_table() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x TEXT)").unwrap();
    let err = engine.execute("CREATE VIEW t AS SELECT 1").unwrap_err();
    assert!(err.to_string().contains("table"));
}

#[test]
fn create_table_rejects_name_colliding_with_view() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    let err = engine.execute("CREATE TABLE v (x TEXT)").unwrap_err();
    assert!(err.to_string().contains("view"));
}

#[test]
fn view_detects_circular_reference() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW a AS SELECT 1").unwrap();
    engine.execute("CREATE VIEW b AS SELECT * FROM a").unwrap();
    // At validation time this only sees b's current (non-circular)
    // definition, so it succeeds; but now a -> b -> a is a real cycle.
    engine
        .execute("CREATE OR REPLACE VIEW a AS SELECT * FROM b")
        .unwrap();

    let err = engine.execute("SELECT * FROM a").unwrap_err();
    assert!(err.to_string().contains("circular"));
}

#[test]
fn drop_view_removes_it() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    engine.execute("DROP VIEW v").unwrap();
    let err = engine.execute("SELECT * FROM v").unwrap_err();
    assert!(err.to_string().contains("unknown table"));
}

#[test]
fn show_tables_lists_views() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    assert!(
        out.text_rows()
            .iter()
            .any(|r| r[0] == "v" && r[1] == "view")
    );
}

#[test]
fn desc_view_reports_query_columns() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW headings AS SELECT content, depth FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    let out = engine.execute("DESC headings").unwrap();
    let out_text = out.text_rows();
    let cols: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(cols, vec!["content", "depth"]);
}

#[test]
fn view_persists_across_save_and_load() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "doc.md", "# Title\n\nHello\n");
    let path = dir.path().join("test.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store
        .execute_sql_mut(
            "CREATE VIEW paras AS SELECT content FROM blocks WHERE block_type = 'paragraph'",
        )
        .unwrap();
    store.save(&path).unwrap();

    let reloaded = DocumentStore::load(&path).unwrap();
    let engine = SqlEngine::new(&reloaded).unwrap();
    let out = engine.execute("SELECT content FROM paras").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Hello".to_string()]]);

    // Still live after reload, not a frozen snapshot.
    let mut reloaded = reloaded.into_in_memory().unwrap();
    reloaded
        .execute_sql_mut("UPDATE blocks SET content = 'Updated' WHERE content = 'Hello'")
        .unwrap();
    let out = SqlEngine::new(&reloaded)
        .unwrap()
        .execute("SELECT content FROM paras")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Updated".to_string()]]);
}

#[test]
fn view_works_through_execute_sql_mut() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("CREATE VIEW v AS SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    let out = store.execute_sql_mut("SELECT content FROM v").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Title".to_string()]]);
}

#[test]
fn vacuum_statement_redirects_to_cli() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine.execute("VACUUM").unwrap_err();
    assert!(err.to_string().contains("mq-db vacuum"));

    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();
    let err = store.execute_sql_mut("VACUUM").unwrap_err();
    assert!(err.to_string().contains("mq-db vacuum"));
}

#[test]
fn test_sql_content_hash_through_view_and_wildcard() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nsame\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW all_blocks AS SELECT * FROM blocks")
        .unwrap();
    for sql in [
        "SELECT content_hash FROM blocks WHERE block_type = 'paragraph'",
        "SELECT content_hash FROM all_blocks WHERE block_type = 'paragraph'",
        "WITH t AS (SELECT content_hash AS h FROM blocks WHERE block_type = 'paragraph') SELECT h FROM t",
    ] {
        let rows = engine.execute(sql).unwrap().text_rows();
        assert_eq!(rows[0][0].len(), 64, "{sql}");
    }
    let out = engine
        .execute("SELECT * FROM blocks WHERE block_type = 'paragraph'")
        .unwrap();
    let i = out
        .columns
        .iter()
        .position(|c| c == "content_hash")
        .unwrap();
    assert_eq!(out.text_rows()[0][i].len(), 64);
}

#[test]
fn create_view_with_column_list() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW v (x, y) AS SELECT 1, 2")
        .unwrap();
    let out = engine.execute("SELECT y, x FROM v").unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["2".to_string(), "1".to_string()]]
    );
    let err = engine
        .execute("CREATE VIEW w (x) AS SELECT 1, 2")
        .unwrap_err();
    assert!(err.to_string().contains("column names"));
}

/// Names the catalog cannot store fail the statement, not the process.
#[test]
fn a_name_too_long_to_store_is_an_error_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store
        .execute_sql_mut("CREATE TABLE e (id INTEGER, emb TEXT)")
        .unwrap();
    store
        .execute_sql_mut("INSERT INTO e VALUES (1, '[1,0]')")
        .unwrap();
    let long = "n".repeat(70_000);
    let columns = (0..70_000)
        .map(|i| format!("c{i} TEXT"))
        .collect::<Vec<_>>()
        .join(", ");

    for sql in [
        format!("CREATE TABLE {long} (a TEXT)"),
        format!("CREATE TABLE t ({long} TEXT)"),
        format!("CREATE TABLE t ({columns})"),
        format!("CREATE TABLE t AS SELECT 1 AS {long}"),
        format!("CREATE VIEW {long} AS SELECT 1 AS x"),
        format!("CREATE INDEX {long} ON e USING hnsw (emb)"),
    ] {
        assert!(store.execute_sql_mut(&sql).is_err(), "{:.60}", sql);
    }

    // Nothing refused is left behind to fail the next commit.
    store
        .execute_sql_mut("INSERT INTO e VALUES (2, '[0,1]')")
        .unwrap();
    drop(store);
    let store = DocumentStore::open(&db).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(engine.execute("SELECT * FROM e").unwrap().rows.len(), 2);
    assert!(engine.execute("SELECT * FROM t").is_err());
}

#[rstest::rstest]
#[case::replace(&format!("CREATE OR REPLACE TABLE e AS SELECT 1 AS {}", "n".repeat(70_000)), false)]
#[case::drop("DROP TABLE e", true)]
#[case::update("UPDATE e SET id = 2", true)]
#[case::delete("DELETE FROM e", true)]
#[case::insert("INSERT INTO e VALUES (2, '[0,1]')", true)]
fn a_failed_write_keeps_the_vector_index(#[case] sql: &str, #[case] block_flush: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();

    for setup in [
        "CREATE TABLE e (id INTEGER, emb TEXT)",
        "INSERT INTO e VALUES (1, '[1,0]')",
        "CREATE INDEX i ON e USING hnsw (emb)",
    ] {
        store.execute_sql_mut(setup).unwrap();
    }

    if block_flush {
        store
            .register_table("bad", vec!["n".repeat(70_000)], vec![])
            .unwrap();
    }

    assert!(store.execute_sql_mut(sql).is_err());
    assert_eq!(store.find_vector_index("e", "emb").as_deref(), Some("i"));

    store.unregister_table("bad").unwrap();
    store
        .execute_sql_mut("CREATE TABLE other (a TEXT)")
        .unwrap();
    drop(store);
    let store = DocumentStore::open(&db).unwrap();
    assert_eq!(store.find_vector_index("e", "emb").as_deref(), Some("i"));
}
