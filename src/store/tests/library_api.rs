use std::time::{Duration, Instant};

use crate::{DocumentStore, MqdbError, OpenOptions, ParsedStatement, SqlEngine, Value};

fn saved(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let db = dir.path().join("s.mq-db");
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nbody\n").unwrap();
    store.save(&db).unwrap();
    db
}

fn contents(store: &DocumentStore) -> Result<Vec<(String,)>, MqdbError> {
    SqlEngine::new(store)?
        .execute("SELECT content FROM blocks ORDER BY pre")?
        .rows_as()
}

#[test]
fn an_opened_store_is_queryable() {
    let dir = tempfile::tempdir().unwrap();
    let store = DocumentStore::open(saved(&dir)).unwrap();

    assert_eq!(contents(&store).unwrap().len(), 2);
}

#[test]
fn a_query_over_unloaded_blocks_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = DocumentStore::load_catalog_only(saved(&dir)).unwrap();

    assert!(matches!(contents(&store), Err(MqdbError::Storage(_))));
}

#[test]
fn a_held_lock_is_reported_and_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let db = saved(&dir);
    let holder = DocumentStore::open(&db).unwrap();

    assert!(matches!(
        DocumentStore::open(&db),
        Err(MqdbError::Locked { .. })
    ));

    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        drop(holder);
    });
    OpenOptions::new()
        .busy_timeout(Duration::from_secs(30))
        .open(&db)
        .unwrap();
    release.join().unwrap();
}

#[test]
fn a_transaction_commits_or_rolls_back_as_a_whole() {
    let mut store = DocumentStore::new();
    store
        .execute_sql_mut("CREATE TABLE t (n INTEGER UNIQUE)")
        .unwrap();
    let insert = ParsedStatement::parse("INSERT INTO t VALUES ($1)").unwrap();

    store
        .transaction(|tx| {
            tx.execute_parsed(&insert.bind_values(&[Value::from(1)])?)?;
            Ok::<_, MqdbError>(())
        })
        .unwrap();

    let failed = store.transaction(|tx| {
        tx.execute("INSERT INTO t VALUES (2)")?;
        tx.execute("INSERT INTO t VALUES (1)")
    });
    assert!(matches!(failed, Err(MqdbError::Constraint(_))));

    let refused = store.transaction(|tx| tx.execute("COMMIT"));
    assert!(matches!(refused, Err(MqdbError::SqlExec(_))));

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT n FROM t")
        .unwrap();
    assert_eq!(out.rows_as::<(i64,)>().unwrap(), [(1,)]);
    assert!(out.rows_as::<(i64, i64)>().is_err());
    assert!(out.rows_as::<(String,)>().is_err());
}

#[test]
fn a_loaded_store_refuses_changes_until_copied() {
    let dir = tempfile::tempdir().unwrap();
    let db = saved(&dir);
    let loaded = DocumentStore::load(&db).unwrap();

    for sql in ["CREATE TABLE t (a TEXT)", "BEGIN"] {
        let refused = SqlEngine::new(&loaded).unwrap().execute(sql);
        assert!(
            matches!(refused, Err(MqdbError::ReadOnly)),
            "{sql}: {refused:?}"
        );
    }
    SqlEngine::new(&loaded)
        .unwrap()
        .execute("BEGIN READ ONLY")
        .unwrap();

    let mut copy = loaded.into_in_memory().unwrap();
    copy.execute_sql_mut("CREATE TABLE t (a TEXT)").unwrap();

    let catalog = DocumentStore::load_catalog_only(&db).unwrap();
    assert!(catalog.into_in_memory().is_err());
}

fn rows(store: &DocumentStore, table: &str) -> usize {
    let sql = format!("SELECT * FROM {table}");
    SqlEngine::new(store)
        .unwrap()
        .execute(&sql)
        .unwrap()
        .rows
        .len()
}

#[test]
fn a_transaction_refuses_what_it_cannot_undo() {
    let dir = tempfile::tempdir().unwrap();
    let db = saved(&dir);
    let csv = dir.path().join("report.csv");
    std::fs::write(&csv, "old").unwrap();

    let mut store = DocumentStore::new();
    store
        .execute_sql_mut(&format!("ATTACH DATABASE '{}' AS kept", db.display()))
        .unwrap();

    for sql in [
        format!("COPY (SELECT 1 AS n) TO '{}'", csv.display()),
        format!("ATTACH DATABASE '{}' AS other", db.display()),
        "DETACH kept".to_string(),
        "detach database kept".to_string(),
    ] {
        let refused = store.transaction(|tx| tx.execute(&sql));
        assert!(
            matches!(&refused, Err(MqdbError::SqlExec(m)) if m.contains("not allowed")),
            "{sql}: {refused:?}"
        );
    }

    assert_eq!(std::fs::read_to_string(&csv).unwrap(), "old");
    assert_eq!(rows(&store, "kept.blocks"), 2);
    assert!(store.execute_sql_mut("DETACH other").is_err());
}

#[test]
fn a_transaction_stages_markdown_until_it_commits() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "# A\n\nbody\n").unwrap();
    let mut store = DocumentStore::new();
    store.add_file(&md).unwrap();
    store.save(dir.path().join("s.mq-db")).unwrap();
    let mut store = DocumentStore::open(dir.path().join("s.mq-db")).unwrap();
    let update = "UPDATE blocks SET content = 'new' WHERE block_type = 'paragraph'";

    let failed = store.transaction(|tx| {
        tx.execute(update)?;
        Err::<(), _>(MqdbError::SqlExec("stop".into()))
    });
    assert!(failed.is_err());
    assert_eq!(std::fs::read_to_string(&md).unwrap(), "# A\n\nbody\n");

    // A mismatch puts the documents back too.
    let guarded = ParsedStatement::parse(update)
        .unwrap()
        .expect_rows(2)
        .unwrap();
    store
        .transaction(|tx| {
            assert!(tx.execute_parsed(&guarded).is_err());
            Ok::<_, MqdbError>(())
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(&md).unwrap(), "# A\n\nbody\n");

    store.transaction(|tx| tx.execute(update)).unwrap();
    assert_eq!(std::fs::read_to_string(&md).unwrap(), "# A\n\nnew\n");
}

#[rstest::rstest]
#[case::one("INSERT", "One", Some(1))]
#[case::two_paragraphs("INSERT", "One\n\nTwo", Some(2))]
#[case::nothing("INSERT", "", Some(0))]
#[case::same_as_another("INSERT", "body", Some(1))]
#[case::swallows_the_next("INSERT", "```", None)]
#[case::update("UPDATE", "One", Some(1))]
#[case::update_to_the_same("UPDATE", "body", Some(1))]
#[case::update_to_two("UPDATE", "One\n\nTwo", Some(2))]
#[case::update_swallows_the_next("UPDATE", "```", None)]
#[case::delete("DELETE", "body", Some(1))]
fn expected_rows_count_the_blocks_that_change(
    #[case] verb: &str,
    #[case] content: &str,
    #[case] changed: Option<usize>,
) {
    const TEXT: &str = "# A\n\nbody\n\nend\n";
    let sql = match verb {
        "INSERT" => {
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'paragraph', $1, 1)"
        }
        "UPDATE" => "UPDATE blocks SET content = $1 WHERE content = 'body'",
        _ => "DELETE FROM blocks WHERE content = $1",
    };

    for expected in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("a.md");
        std::fs::write(&md, TEXT).unwrap();
        let mut store = DocumentStore::new();
        store.add_file(&md).unwrap();
        let before = store.documents()[0].blocks.clone();
        let stmt = ParsedStatement::parse(sql)
            .and_then(|s| s.bind(&[content.into()]))
            .and_then(|s| s.expect_rows(expected))
            .unwrap();

        // A mismatch is caught, so that the commit shows what it left behind.
        let result = store
            .transaction(|tx| Ok::<_, MqdbError>(tx.execute_parsed(&stmt)))
            .unwrap();

        if changed == Some(expected) {
            result.unwrap();
            continue;
        }

        match (result, changed) {
            (Err(MqdbError::UnexpectedRows { actual, .. }), Some(n)) => assert_eq!(actual, n),
            (Err(MqdbError::SqlExec(_)), None) => {}
            (other, _) => panic!("{other:?}"),
        }

        assert_eq!(std::fs::read_to_string(&md).unwrap(), TEXT);
        assert_eq!(store.documents()[0].blocks, before);
    }
}

#[test]
fn a_transaction_enforces_expected_rows() {
    let mut store = DocumentStore::new();
    for sql in [
        "CREATE TABLE audit (n INTEGER)",
        "CREATE TABLE jobs (id INTEGER, status TEXT)",
        "INSERT INTO jobs VALUES (1, 'open'), (2, 'open')",
    ] {
        store.execute_sql_mut(sql).unwrap();
    }
    let guarded = |filter: &str| {
        ParsedStatement::parse(&format!("UPDATE jobs SET status = 'done' WHERE {filter}"))
            .unwrap()
            .expect_rows(1)
            .unwrap()
    };

    for (filter, changed) in [("id = 42", 0), ("id > 0", 2)] {
        let failed = store.transaction(|tx| {
            tx.execute("INSERT INTO audit VALUES (1)")?;
            tx.execute_parsed(&guarded(filter))
        });
        assert!(
            matches!(failed, Err(MqdbError::UnexpectedRows { expected: 1, actual }) if actual == changed)
        );
        assert_eq!(rows(&store, "audit"), 0);
    }

    // A caught mismatch leaves only the other changes.
    store
        .transaction(|tx| {
            tx.execute("INSERT INTO audit VALUES (1)")?;
            assert!(tx.execute_parsed(&guarded("id > 0")).is_err());
            tx.execute_parsed(&guarded("id = 1"))
        })
        .unwrap();
    assert_eq!(rows(&store, "audit"), 1);
    assert_eq!(rows(&store, "jobs WHERE status = 'done'"), 1);
}

#[test]
fn a_lock_is_not_waited_for_past_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db = saved(&dir);
    let alias = dir.path().join("alias.mq-db");
    std::fs::hard_link(&db, &alias).unwrap();
    let _holder = DocumentStore::open(&db).unwrap();

    // The alias has a path lock of its own, so only the inode lock is contended.
    for path in [&db, &alias] {
        for timeout in [Duration::ZERO, Duration::from_millis(30)] {
            let options = OpenOptions::new().busy_timeout(timeout);
            // The fastest of several, as a busy machine may delay any one.
            let waited = (0..5)
                .map(|_| {
                    let start = Instant::now();
                    assert!(matches!(options.open(path), Err(MqdbError::Locked { .. })));
                    start.elapsed()
                })
                .min()
                .unwrap();

            assert!(waited >= timeout, "{path:?}: {waited:?}");
            // Far less than the 190 ms an inode lock is otherwise given to settle.
            assert!(
                waited < timeout + Duration::from_millis(60),
                "{path:?}: {waited:?}"
            );
        }
    }
}

#[test]
fn an_unbounded_timeout_opens() {
    let dir = tempfile::tempdir().unwrap();
    OpenOptions::new()
        .busy_timeout(Duration::MAX)
        .open(saved(&dir))
        .unwrap();
}
