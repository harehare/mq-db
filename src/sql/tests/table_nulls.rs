use super::*;

// A stored table keeps cells as optional text: NULL is its own state, never a
// text value. A NULL written to a table must read back as NULL, and text as text.

fn engine_with(store: &DocumentStore, sql: &[&str]) {
    let engine = SqlEngine::new(store).unwrap();

    for s in sql {
        engine.execute(s).unwrap();
    }
}

fn texts(store: &DocumentStore, sql: &str) -> Vec<String> {
    SqlEngine::new(store)
        .unwrap()
        .execute(sql)
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| r.join("|"))
        .collect()
}

#[test]
fn an_inserted_null_is_null() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (id INTEGER, v TEXT)",
            "INSERT INTO t VALUES (1, 'a'), (2, NULL), (3, 'NULL'), (4, '')",
        ],
    );
    assert_eq!(texts(&store, "SELECT id FROM t WHERE v IS NULL"), ["2"]);
    assert_eq!(
        texts(&store, "SELECT id FROM t WHERE v IS NOT NULL ORDER BY id"),
        ["1", "3", "4"]
    );
    assert_eq!(texts(&store, "SELECT id FROM t WHERE v = 'NULL'"), ["3"]);
    assert_eq!(texts(&store, "SELECT id FROM t WHERE v = ''"), ["4"]);
    assert_eq!(
        texts(&store, "SELECT id FROM t WHERE v = NULL"),
        Vec::<String>::new()
    );
    assert_eq!(
        texts(&store, "SELECT id FROM t WHERE v <> 'a' ORDER BY id"),
        ["3", "4"]
    );
    assert_eq!(
        texts(&store, "SELECT id, typeof(v) FROM t ORDER BY id"),
        ["1|text", "2|null", "3|text", "4|text"]
    );
    assert_eq!(
        texts(&store, "SELECT id, v FROM t WHERE id = 2"),
        ["2|NULL"]
    );
}

#[test]
fn omitted_columns_are_null() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (id INTEGER, a TEXT, b TEXT)",
            "INSERT INTO t (id, a) VALUES (1, 'x')",
        ],
    );
    assert_eq!(texts(&store, "SELECT id FROM t WHERE b IS NULL"), ["1"]);
    assert_eq!(
        texts(&store, "SELECT id FROM t WHERE a IS NULL"),
        Vec::<String>::new()
    );
}

#[test]
fn update_and_delete_see_nulls() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (id INTEGER, v TEXT)",
            "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, NULL)",
            "UPDATE t SET v = NULL WHERE id = 1",
            "UPDATE t SET v = 'c' WHERE v IS NULL AND id = 3",
        ],
    );
    assert_eq!(texts(&store, "SELECT id FROM t WHERE v IS NULL"), ["1"]);
    assert_eq!(texts(&store, "SELECT v FROM t WHERE id = 3"), ["c"]);
    // `<>` skips the NULL row, as in standard SQL.
    engine_with(&store, &["DELETE FROM t WHERE v <> 'b'"]);
    assert_eq!(texts(&store, "SELECT id FROM t ORDER BY id"), ["1", "2"]);
    engine_with(&store, &["DELETE FROM t WHERE v IS NULL"]);
    assert_eq!(texts(&store, "SELECT id FROM t"), ["2"]);
}

#[test]
fn unique_allows_several_nulls_but_not_equal_values() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (a TEXT UNIQUE, b TEXT)",
            "INSERT INTO t VALUES (NULL, '1'), (NULL, '2'), ('x', '3')",
            "INSERT INTO t (b) VALUES ('4')",
        ],
    );
    assert_eq!(
        texts(&store, "SELECT count(*) FROM t WHERE a IS NULL"),
        ["3"]
    );
    let engine = SqlEngine::new(&store).unwrap();
    let dup = engine
        .execute("INSERT INTO t VALUES ('x', '5')")
        .unwrap_err();
    assert!(
        dup.to_string().contains("UNIQUE constraint failed"),
        "{dup}"
    );
    // An update that keeps the table unique is fine, one that clashes is not.
    engine
        .execute("UPDATE t SET a = NULL WHERE a = 'x'")
        .unwrap();
    engine
        .execute("UPDATE t SET a = 'y' WHERE b = '1'")
        .unwrap();
    let clash = engine
        .execute("UPDATE t SET a = 'y' WHERE b = '2'")
        .unwrap_err();
    assert!(
        clash.to_string().contains("UNIQUE constraint failed"),
        "{clash}"
    );
}

#[test]
fn composite_unique_ignores_keys_with_a_null() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (a TEXT, b TEXT, UNIQUE (a, b))",
            "INSERT INTO t VALUES ('x', NULL), ('x', NULL), ('x', 'y')",
        ],
    );
    let engine = SqlEngine::new(&store).unwrap();
    let dup = engine
        .execute("INSERT INTO t VALUES ('x', 'y')")
        .unwrap_err();
    assert!(
        dup.to_string().contains("UNIQUE constraint failed"),
        "{dup}"
    );
    assert_eq!(texts(&store, "SELECT count(*) FROM t"), ["3"]);
}

#[test]
fn not_null_rejects_a_null() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (id INTEGER, v TEXT NOT NULL)",
            "INSERT INTO t VALUES (1, 'a')",
        ],
    );
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "INSERT INTO t VALUES (2, NULL)",
        "INSERT INTO t (id) VALUES (2)",
        "UPDATE t SET v = NULL WHERE id = 1",
    ] {
        let err = engine.execute(sql).unwrap_err();
        assert!(
            err.to_string().contains("NOT NULL constraint failed"),
            "{sql}: {err}"
        );
    }
    assert_eq!(texts(&store, "SELECT v FROM t"), ["a"]);
}

#[test]
fn create_table_as_and_insert_select_keep_nulls() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE l (id INTEGER, k INTEGER)",
            "CREATE TABLE r (k INTEGER, w TEXT)",
            "INSERT INTO l VALUES (1, 1), (2, 2), (3, NULL)",
            "INSERT INTO r VALUES (1, 'x')",
            "CREATE TABLE j AS SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k",
            "CREATE TABLE k (id INTEGER, w TEXT)",
            "INSERT INTO k SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k",
        ],
    );
    for table in ["j", "k"] {
        assert_eq!(
            texts(
                &store,
                &format!("SELECT id FROM {table} WHERE w IS NULL ORDER BY id")
            ),
            ["2", "3"],
            "{table}"
        );
        assert_eq!(
            texts(&store, &format!("SELECT id FROM {table} WHERE w = 'x'")),
            ["1"]
        );
    }
}

#[test]
fn null_keys_do_not_join_and_group_together() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE l (id INTEGER, k TEXT)",
            "CREATE TABLE r (id INTEGER, k TEXT)",
            "INSERT INTO l VALUES (1, 'a'), (2, NULL), (3, NULL)",
            "INSERT INTO r VALUES (1, 'a'), (2, NULL)",
        ],
    );
    assert_eq!(
        texts(&store, "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k"),
        ["1|1"]
    );
    assert_eq!(
        texts(
            &store,
            "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.id"
        ),
        ["1|1", "2|NULL", "3|NULL"]
    );
    assert_eq!(
        texts(
            &store,
            "SELECT l.id, r.id FROM l JOIN r ON l.k IS NOT DISTINCT FROM r.k ORDER BY 1, 2"
        ),
        ["1|1", "2|2", "3|2"]
    );
    assert_eq!(texts(&store, "SELECT count(*), count(k) FROM l"), ["3|1"]);
    assert_eq!(
        texts(&store, "SELECT count(*) FROM (SELECT DISTINCT k FROM l) d"),
        ["2"]
    );
    assert_eq!(
        texts(&store, "SELECT k, count(*) FROM l GROUP BY k ORDER BY k"),
        ["NULL|2", "a|1"]
    );
}

#[test]
fn nulls_survive_saving_and_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nulls.mq-db");
    let mut store = DocumentStore::new();
    store.add_str("# Doc\n\nbody\n").unwrap();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (id INTEGER, v TEXT)",
            "INSERT INTO t VALUES (1, 'a'), (2, NULL), (3, 'NULL')",
        ],
    );
    store.save(&path).unwrap();
    for reopened in [
        DocumentStore::load(&path).unwrap(),
        DocumentStore::open(&path).unwrap(),
        DocumentStore::open_lazy(&path).unwrap(),
    ] {
        assert_eq!(texts(&reopened, "SELECT id FROM t WHERE v IS NULL"), ["2"]);
        assert_eq!(texts(&reopened, "SELECT id FROM t WHERE v = 'NULL'"), ["3"]);
        assert_eq!(texts(&reopened, "SELECT count(*) FROM t"), ["3"]);
    }
}

#[test]
fn a_table_written_before_the_marker_still_reads_as_text() {
    // Older files stored NULL as the text `NULL`; it stays what it was.
    let store = DocumentStore::new();
    engine_with(&store, &["CREATE TABLE t (id INTEGER, v TEXT)"]);
    {
        let mut guard = store.custom_tables.write().unwrap();
        let state = guard.get_mut("t").unwrap();
        state.rows.push(vec![Some("1".into()), Some("NULL".into())]);
        state.rows.push(vec![Some("2".into()), Some("a".into())]);
    }
    assert_eq!(
        texts(&store, "SELECT id, typeof(v) FROM t ORDER BY id"),
        ["1|text", "2|text"]
    );
    assert_eq!(
        texts(&store, "SELECT id FROM t WHERE v IS NULL"),
        Vec::<String>::new()
    );
    assert_eq!(texts(&store, "SELECT id FROM t WHERE v = 'NULL'"), ["1"]);
}

#[test]
fn a_null_vector_cell_is_skipped_by_vector_search() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE emb (id INTEGER, v TEXT)",
            "INSERT INTO emb VALUES (1, '[1,0]'), (2, NULL), (3, '[0,1]')",
        ],
    );
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT id FROM emb ORDER BY cosine_similarity(v, '[1,0]') DESC LIMIT 1")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
}

#[test]
fn text_equal_to_the_old_marker_stays_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("marker.mq-db");
    let mut store = DocumentStore::new();
    store.add_str("# Doc\n\nbody\n").unwrap();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (id INTEGER, v TEXT UNIQUE)",
            "INSERT INTO t VALUES (1, CHR(1) || 'NULL'), (2, NULL), (3, NULL)",
        ],
    );
    let check = |s: &DocumentStore| {
        assert_eq!(
            texts(s, "SELECT id, typeof(v) FROM t ORDER BY id"),
            ["1|text", "2|null", "3|null"]
        );
        assert_eq!(
            texts(s, "SELECT id FROM t WHERE v IS NULL ORDER BY id"),
            ["2", "3"]
        );
    };
    check(&store);
    // The text takes part in UNIQUE like any other value.
    let engine = SqlEngine::new(&store).unwrap();
    assert!(
        engine
            .execute("INSERT INTO t VALUES (4, CHR(1) || 'NULL')")
            .is_err()
    );
    store.save(&path).unwrap();
    check(&DocumentStore::open(&path).unwrap());
    check(&DocumentStore::open_lazy(&path).unwrap());
}

#[test]
fn negating_the_minimum_integer_text_does_not_overflow() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (v TEXT)",
            "INSERT INTO t VALUES ('-9223372036854775808')",
        ],
    );
    assert_eq!(texts(&store, "SELECT -v > 0 FROM t"), ["true"]);
    engine_with(&store, &["UPDATE t SET v = -v"]);
    assert_eq!(texts(&store, "SELECT v + 0 > 0 FROM t"), ["true"]);
}

#[test]
fn window_sum_skips_non_numeric_text_like_plain_sum() {
    let store = DocumentStore::new();
    engine_with(
        &store,
        &[
            "CREATE TABLE t (v TEXT)",
            "INSERT INTO t VALUES ('9007199254740993'), ('n/a')",
        ],
    );
    assert_eq!(texts(&store, "SELECT sum(v) FROM t"), ["9007199254740993"]);
    assert_eq!(
        texts(&store, "SELECT sum(v) OVER () FROM t"),
        ["9007199254740993", "9007199254740993"]
    );
}
