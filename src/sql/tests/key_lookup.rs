use super::*;

/// `keyed` and `indexed`, and `plain` with the same rows but nothing to look them up by.
fn store() -> DocumentStore {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let odd = "('007','a',1), ('7','b',1), ('7.5','c',1), ('-0','d',1), ('0','e',2), \
               ('9007199254740993','f',2), ('9007199254740992','g',2), ('1e3','h',2), \
               ('true','i',3), ('','j',3), ('NULL','k',3), ('x','l',3), ('X','m',3)";

    for (table, key) in [
        ("keyed", ", UNIQUE (k), UNIQUE (n, s)"),
        ("indexed", ""),
        ("plain", ""),
    ] {
        engine
            .execute(&format!(
                "CREATE TABLE {table} (k TEXT, s TEXT, n INTEGER{key})"
            ))
            .unwrap();
        engine
            .execute(&format!("INSERT INTO {table} VALUES {odd}"))
            .unwrap();
        engine
            .execute(&format!(
                "INSERT INTO {table} SELECT 'r' || value, 's' || (value % 10), value \
                 FROM generate_series(100, 400)"
            ))
            .unwrap();
        engine
            .execute(&format!(
                "INSERT INTO {table} VALUES (NULL,'z',5), (NULL,'z',NULL)"
            ))
            .unwrap();
    }

    for sql in [
        "CREATE INDEX by_k ON indexed (k)",
        "CREATE INDEX by_ns ON indexed (n, s)",
        "CREATE INDEX by_s ON indexed USING hash (s)",
    ] {
        engine.execute(sql).unwrap();
    }

    store
}

fn rows(engine: &SqlEngine, sql: &str) -> Vec<Vec<String>> {
    engine.execute(sql).unwrap().text_rows()
}

#[rstest::rstest]
#[case("k = 'r250'")]
#[case("'r250' = k")]
#[case("t.k = 'r250' AND n > 1")]
#[case("k = 'r250' AND n > 9000")]
#[case("k = 'r250' AND k = 'r251'")]
#[case("k = 'r250' OR n = 101")]
#[case("NOT k = 'r250'")]
#[case("k = 'missing'")]
#[case("k = 7")]
#[case("k = 7.0")]
#[case("k = '7'")]
#[case("k = '007'")]
#[case("k = 7.5")]
#[case("k = 0")]
#[case("k = -0.0")]
#[case("k = 1000")]
#[case("k = 9007199254740993")]
#[case("k = 9007199254740992.0")]
#[case("k = true")]
#[case("k = ''")]
#[case("k = NULL")]
#[case("k IS NULL")]
#[case("k IN ('r300', 'r120', 'r300', 7, NULL)")]
#[case("k NOT IN ('r300', 'r120')")]
#[case("n = 250 AND s = 's0'")]
#[case("n = '250' AND s = 's0'")]
#[case("n = 250.0 AND s = 's1'")]
#[case("n IN (250, 251) AND s IN ('s0', 's1')")]
#[case("n = 250")]
#[case("n = 5 AND s = 'z'")]
#[case("s = 's3'")]
#[case("s IN ('s3', 's4', 'a')")]
#[case("s = 's3' AND n > 300")]
#[case("s = 's3' AND k = 'r203'")]
#[case("k = (SELECT 'r250')")]
#[case("k = 'r250' AND EXISTS (SELECT 1 FROM plain p WHERE p.n = t.n)")]
fn a_lookup_finds_what_a_scan_does(#[case] filter: &str) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();

    for query in [
        "SELECT k, s, n FROM {} t WHERE {f}",
        "SELECT k FROM {} t WHERE {f} LIMIT 2",
        "SELECT count(*), max(n) FROM {} t WHERE {f}",
        "SELECT t.k, o.s FROM {} t JOIN plain o ON o.n = t.n WHERE ({f}) AND t.n > 0",
        "SELECT (SELECT count(*) FROM {} t WHERE {f}) FROM plain LIMIT 1",
    ] {
        // Ambiguous in the join.
        if query.contains("JOIN") && !filter.starts_with("t.") {
            continue;
        }

        let sql = |table: &str| query.replace("{}", table).replace("{f}", filter);
        for table in ["keyed", "indexed"] {
            assert_eq!(
                rows(&engine, &sql(table)),
                rows(&engine, &sql("plain")),
                "{query}"
            );
        }
    }

    for change in [
        "UPDATE {} AS t SET s = 'new' WHERE {f}",
        "DELETE FROM {} AS t WHERE {f}",
    ] {
        let mut left = Vec::new();

        for table in ["keyed", "indexed", "plain"] {
            engine.execute("BEGIN").unwrap();
            let sql = change.replace("{}", table).replace("{f}", filter);
            // Some of these changes break the key, which only one table has.
            let done = engine.execute(&sql).map(|o| o.text_rows());
            let ok = done.is_ok();
            left.push((
                ok,
                done.ok(),
                rows(&engine, &format!("SELECT * FROM {table}")),
            ));
            engine.execute("ROLLBACK").unwrap();
        }

        if left[0].0 {
            assert_eq!(left[0], left[2], "{change}");
        }

        assert_eq!(left[1], left[2], "{change}");
    }
}

#[test]
fn explain_names_the_key() {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let plan = |sql: &str| format!("{:?}", rows(&engine, &format!("EXPLAIN {sql}")));

    let lookup = plan("SELECT * FROM keyed WHERE k = 'r250'");
    assert!(lookup.contains("unique key lookup (k)"), "{lookup}");
    let both = plan("SELECT * FROM keyed WHERE s = 's0' AND n = 250");
    assert!(both.contains("unique key lookup (n, s)"), "{both}");
    let joined = plan("SELECT * FROM plain p JOIN keyed t ON t.n = p.n WHERE t.k = 'r250'");
    assert!(joined.contains("unique key lookup (k)"), "{joined}");

    for sql in [
        "SELECT * FROM keyed WHERE n = 250",
        "SELECT * FROM plain WHERE k = 'r250'",
        "WITH keyed AS (SELECT * FROM plain) SELECT * FROM keyed WHERE k = 'r250'",
    ] {
        assert!(!plan(sql).contains("key lookup"), "{sql}");
    }
}

/// Random changes to a keyed table, checked against a model.
#[test]
fn keys_hold_through_many_changes() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    let mut model: Vec<(u64, u64)> = Vec::new();
    let mut seed = 7u64;
    let mut random = |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };

    for step in 0..1500 {
        let (id, other, v) = (random(60), random(60), random(1000));
        let at = model.iter().position(|r| r.0 == id);
        let taken = model.iter().position(|r| r.0 == other);
        let (sql, ok) = match random(6) {
            0 => {
                if at.is_none() {
                    model.push((id, v));
                }
                (format!("INSERT INTO t VALUES ({id}, {v})"), at.is_none())
            }
            1 => {
                let ok = at.is_none() || taken.is_none() || at == taken;
                if let (Some(at), true) = (at, ok) {
                    model[at] = (other, v);
                }
                (
                    format!("UPDATE t SET id = {other}, v = {v} WHERE id = {id}"),
                    ok,
                )
            }
            2 => {
                model.retain(|r| r.0 != id);
                (format!("DELETE FROM t WHERE id = {id}"), true)
            }
            3 => {
                match at {
                    Some(at) => model[at].1 = v,
                    None => model.push((id, v)),
                }
                (
                    format!(
                        "INSERT INTO t VALUES ({id}, {v}) \
                         ON CONFLICT (id) DO UPDATE SET v = excluded.v"
                    ),
                    true,
                )
            }
            4 => {
                model.retain(|r| r.0 != id && r.0 != other);
                if id != other {
                    model.push((id, v));
                }
                model.push((other, v + 1));
                (
                    format!("REPLACE INTO t VALUES ({id}, {v}), ({other}, {})", v + 1),
                    true,
                )
            }
            _ => {
                if at.is_none() {
                    model.push((id, v));
                }
                (format!("INSERT OR IGNORE INTO t VALUES ({id}, {v})"), true)
            }
        };
        assert_eq!(engine.execute(&sql).is_ok(), ok, "step {step}: {sql}");

        let expected: Vec<Vec<String>> = model
            .iter()
            .map(|(id, v)| vec![id.to_string(), v.to_string()])
            .collect();
        assert_eq!(
            rows(&engine, "SELECT id, v FROM t"),
            expected,
            "step {step}: {sql}"
        );
        let one: Vec<_> = expected
            .iter()
            .filter(|r| r[0] == id.to_string())
            .cloned()
            .collect();
        assert_eq!(
            rows(&engine, &format!("SELECT id, v FROM t WHERE id = {id}")),
            one
        );
    }
}

#[rstest::rstest]
#[case::other_column("UPDATE t SET note = 'x' WHERE id = 2", true)]
#[case::other_column_upsert(
    "INSERT INTO t VALUES (2, '[1,0]', ''), (9, '[0.9,0.1]', '') \
     ON CONFLICT (id) DO UPDATE SET note = 'x'",
    true
)]
#[case::vector("UPDATE t SET v = '[1,1]' WHERE id = 2", false)]
#[case::row_moves("DELETE FROM t WHERE id = 1", false)]
fn a_vector_index_outlives_changes_to_other_columns(#[case] sql: &str, #[case] kept: bool) {
    let (_dir, path) = super::transaction::empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT, note TEXT)",
        "INSERT INTO t VALUES (1, '[1,0]', ''), (2, '[0,1]', ''), (3, '[1,1]', '')",
        "CREATE INDEX i ON t USING hnsw (v)",
        sql,
    ] {
        engine.execute(sql).unwrap();
    }
    let reopened = DocumentStore::load(&path).unwrap();

    for store in [&store, &reopened] {
        let engine = SqlEngine::new(store).unwrap();
        assert_eq!(!rows(&engine, "SHOW INDEXES").is_empty(), kept);
        let nearest = "SELECT id FROM vector_search('t', 'v', '[0,1]', 1)";

        if kept {
            assert_eq!(rows(&engine, nearest), [["2"]]);
        }
    }
}

fn error(engine: &SqlEngine, sql: &str) -> String {
    engine.execute(sql).unwrap_err().to_string()
}

#[test]
fn explain_names_the_index() {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let plan = |sql: &str| format!("{:?}", rows(&engine, &format!("EXPLAIN {sql}")));

    for (filter, expected) in [
        ("s = 's3'", "index lookup by_s (s)"),
        ("k = 'r250' AND s = 's0'", "index lookup by_k (k)"),
        ("s = 's0' AND n = 250", "index lookup by_ns (n, s)"),
    ] {
        let found = plan(&format!("SELECT * FROM indexed WHERE {filter}"));
        assert!(found.contains(expected), "{filter}: {found}");
    }

    // A scan is as good for most of the rows.
    let all: Vec<String> = (0..10).map(|i| format!("'s{i}'")).collect();
    let most = format!("SELECT * FROM indexed WHERE s IN ({})", all.join(", "));
    assert!(!plan(&most).contains("index lookup"));
}

#[test]
fn an_index_is_kept_and_dropped() {
    let (_dir, path) = super::transaction::empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, state TEXT, v TEXT)",
        "INSERT INTO t SELECT value, 's' || (value % 50), '[1,' || value || ']' \
         FROM generate_series(1, 3000)",
        "CREATE INDEX ON t (State)",
        "CREATE INDEX IF NOT EXISTS t_state_idx ON t (id)",
        "CREATE INDEX i ON t (id, state)",
        "CREATE INDEX vectors ON t USING hnsw (v)",
        "UPDATE t SET state = 'done' WHERE state = 's7'",
        "ALTER TABLE t ADD COLUMN n INTEGER DEFAULT 1",
        "BEGIN",
        "DROP INDEX t_state_idx",
        "CREATE INDEX other ON t (n)",
        "ROLLBACK",
    ] {
        engine.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let reopened = DocumentStore::load(&path).unwrap();

    for store in [&store, &reopened] {
        let engine = SqlEngine::new(store).unwrap();
        assert_eq!(
            rows(&engine, "SHOW INDEXES"),
            [
                ["i", "t", "id, state", "hash", "ready"],
                ["t_state_idx", "t", "state", "hash", "ready"],
                ["vectors", "t", "v", "hnsw", "ready"],
            ]
        );
        assert_eq!(
            rows(&engine, "SELECT count(*) FROM t WHERE state = 'done'"),
            [["60"]]
        );
        assert_eq!(
            rows(&engine, "SELECT count(*) FROM t WHERE state = 's7'"),
            [["0"]]
        );
        let plan = format!(
            "{:?}",
            rows(&engine, "EXPLAIN SELECT * FROM t WHERE state = 's8'")
        );
        assert!(plan.contains("index lookup t_state_idx (state)"), "{plan}");
    }

    assert!(error(&engine, "CREATE INDEX vectors ON t (n)").contains("already exists"));
    assert!(error(&engine, "CREATE INDEX i ON t USING hnsw (v)").contains("already exists"));
    assert!(error(&engine, "DROP INDEX i, nope").contains("does not exist"));
    engine.execute("DROP INDEX i, vectors").unwrap();
    assert_eq!(rows(&engine, "SHOW INDEXES").len(), 1);
    drop(engine);
    drop(store);
    drop(reopened);

    let mut store = DocumentStore::open(&path).unwrap();
    store.vacuum(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(rows(&engine, "SHOW INDEXES").len(), 1);
    engine.execute("DROP TABLE t").unwrap();
    assert!(rows(&engine, "SHOW INDEXES").is_empty());
}

#[rstest::rstest]
#[case("CREATE INDEX i ON t (nope)", "no column")]
#[case("CREATE INDEX i ON t (a, A)", "twice")]
#[case("CREATE INDEX i ON t (a DESC)", "no order")]
#[case("CREATE INDEX i ON t (lower(a))", "plain column")]
#[case("CREATE INDEX i ON t USING btree (a)", "USING hnsw")]
#[case("CREATE INDEX i ON t (a) WHERE a = 1", "takes only")]
#[case("CREATE UNIQUE INDEX i ON t (a)", "UNIQUE")]
#[case("CREATE INDEX i ON missing (a)", "missing")]
#[case("CREATE INDEX i ON blocks (content)", "built-in")]
fn a_wrong_index_is_refused(#[case] sql: &str, #[case] reason: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (a INT)").unwrap();
    let error = error(&engine, sql);
    assert!(error.contains(reason), "{error}");
    assert!(rows(&engine, "SHOW INDEXES").is_empty());
}
