use super::*;
use crate::SqlEngine;
use crate::storage::tests::patch_version;

fn upsert(s: &mut DocumentStore, path: &str, content: &str) {
    s.upsert_document(Path::new(path), content).unwrap();
}

fn seeded() -> DocumentStore {
    let mut s = DocumentStore::new();
    upsert(&mut s, "a.md", "# A\n\nalpha\n");
    upsert(&mut s, "b.md", "# B\n\nbeta\n");
    s
}

fn seed(root: &Path) {
    seeded().save(root.join(DB)).unwrap();
}

fn seed_logged(root: &Path) {
    seed(root);
    let s = DocumentStore::open(root.join(DB)).unwrap();
    s.enable_wal().unwrap();
}

fn edit_documents(root: &Path, mark: &mut dyn FnMut()) {
    let mut s = DocumentStore::open(root.join(DB)).unwrap();
    upsert(&mut s, "c.md", "# C\n\ngamma\n");
    mark();
    // Spans several pages.
    upsert(&mut s, "a.md", &"## Section\n\nsome text\n\n".repeat(300));
    mark();
    assert!(s.remove_document(Path::new("b.md")).unwrap());
    mark();
}

#[test]
fn document_commits() {
    explore(Workload {
        setup: seed,
        run: edit_documents,
        ..Default::default()
    });
}

#[test]
fn document_commits_with_a_log() {
    explore(Workload {
        setup: seed_logged,
        run: edit_documents,
        ..Default::default()
    });
}

#[test]
fn enabling_the_log() {
    explore(Workload {
        setup: seed,
        run: |root, mark| {
            let mut s = DocumentStore::open(root.join(DB)).unwrap();
            s.enable_wal().unwrap();
            mark();
            upsert(&mut s, "c.md", "# C\n");
            mark();
        },
        ..Default::default()
    });
}

#[test]
fn creating_and_replacing_a_store_with_save() {
    explore(Workload {
        run: |root, mark| {
            let db = root.join(DB);
            let mut s = DocumentStore::new();
            upsert(&mut s, "a.md", "# A\n");
            s.save(&db).unwrap();
            mark();
            upsert(&mut s, "b.md", "# B\n");
            s.save(&db).unwrap();
            mark();
        },
        ..Default::default()
    });
}

fn run_sql(s: &DocumentStore, statements: &[&str]) {
    let engine = SqlEngine::new(s).unwrap();

    for sql in statements {
        engine.execute(sql).unwrap();
    }
}

fn rows(range: std::ops::Range<u32>) -> String {
    let values: Vec<String> = range.map(|i| format!("('{i}', 'row {i}')")).collect();
    format!("INSERT INTO t VALUES {}", values.join(", "))
}

fn edit_tables(root: &Path, mark: &mut dyn FnMut()) {
    let s = DocumentStore::open(root.join(DB)).unwrap();
    // Enough rows for more than one segment.
    let many = rows(0..300);
    let more = rows(300..310);
    let steps: &[&[&str]] = &[
        &["CREATE TABLE t (id TEXT, v TEXT)"],
        &[&many],
        &["UPDATE t SET v = 'changed' WHERE id = '7'"],
        &["DELETE FROM t WHERE id = '8'"],
        &["CREATE VIEW headings AS SELECT content FROM blocks WHERE block_type = 'heading'"],
        &["CREATE TABLE e (v TEXT)"],
        &["INSERT INTO e VALUES ('[1.0, 0.0]'), ('[0.0, 1.0]')"],
        &["CREATE INDEX e_v ON e USING hnsw (v)"],
        &["INSERT INTO e VALUES ('[0.5, 0.5]')"],
        &[
            "BEGIN",
            &more,
            "UPDATE t SET v = 'in tx' WHERE id = '1'",
            "CREATE TABLE u (v TEXT)",
            "INSERT INTO u VALUES ('x')",
            "COMMIT",
        ],
        &["BEGIN", "DELETE FROM t", "ROLLBACK"],
        &["DROP TABLE e"],
        &["DROP VIEW headings"],
    ];
    for step in steps {
        run_sql(&s, step);
        mark();
    }
}

#[test]
fn sql_commits() {
    explore(Workload {
        setup: seed,
        run: edit_tables,
        ..Default::default()
    });
}

#[test]
fn sql_commits_with_a_log() {
    explore(Workload {
        setup: seed_logged,
        run: edit_tables,
        ..Default::default()
    });
}

/// Dead pages for a vacuum to reclaim, and one of every kind of object.
fn bloat(root: &Path) {
    let mut s = DocumentStore::open(root.join(DB)).unwrap();

    for i in 0..5 {
        upsert(&mut s, "a.md", &format!("# A\n\nrevision {i}\n"));
    }

    run_sql(
        &s,
        &[
            "CREATE TABLE e (v TEXT)",
            "INSERT INTO e VALUES ('[1.0, 0.0]'), ('[0.0, 1.0]')",
            "CREATE INDEX e_v ON e USING hnsw (v)",
        ],
    );
}

fn vacuum(root: &Path, mark: &mut dyn FnMut()) {
    let db = root.join(DB);
    let before = observe(&db);
    // Blocks are deliberately left unloaded.
    let mut s = DocumentStore::open(&db).unwrap();
    s.vacuum(&db).unwrap();
    assert_eq!(observe(&db), before, "vacuum changed the contents");
    mark();
    upsert(&mut s, "c.md", "# C\n");
    mark();
}

#[test]
fn vacuum_without_a_log() {
    explore(Workload {
        setup: |root| {
            seed(root);
            bloat(root);
        },
        run: vacuum,
        ..Default::default()
    });
}

#[test]
fn vacuum_with_a_log() {
    explore(Workload {
        setup: |root| {
            seed_logged(root);
            bloat(root);
        },
        run: vacuum,
        ..Default::default()
    });
}

fn migrate(root: &Path, mark: &mut dyn FnMut()) {
    DocumentStore::migrate(root.join(DB)).unwrap();
    mark();
}

/// Reruns the migration, as the user would, if it did not finish.
fn recover_migration(db: &Path) -> Result<(), crate::MqdbError> {
    DocumentStore::migrate(db)?;
    DocumentStore::open(db).map(drop)
}

#[test]
fn migrating_from_v8() {
    explore(Workload {
        setup: |root| {
            seeded().save_as_v9(root.join(DB)).unwrap();
            patch_version(&root.join(DB), 8);
        },
        run: migrate,
        recover: recover_migration,
        ..Default::default()
    });
}

#[test]
fn migrating_from_v8_with_a_log() {
    explore(Workload {
        setup: |root| {
            seeded().save_as_v9(root.join(DB)).unwrap();
            DocumentStore::open_as_v9(root.join(DB))
                .unwrap()
                .enable_wal()
                .unwrap();
            patch_version(&root.join(DB), 8);
        },
        run: migrate,
        recover: recover_migration,
        ..Default::default()
    });
}

fn backups(root: &Path) -> std::path::PathBuf {
    root.join("backups")
}

/// Restores into a scratch directory and returns what came out.
fn restored(dir: &Path) -> Result<State, String> {
    let out = tempfile::tempdir().map_err(|e| e.to_string())?;
    let db = out.path().join("restored.mq-db");
    backup::restore(dir, backup::Target::Latest, &db).map_err(|e| format!("restore: {e}"))?;
    Ok(observe(&db))
}

/// Every listed backup restores to an acknowledged state, and backing up
/// again brings the backups up to date.
fn check_backups(root: &Path, state: &State, marks: &[Mark]) -> Result<(), String> {
    let dir = backups(root);
    let found = restored(&dir)?;
    ensure(marks.iter().any(|m| m.state == found), || {
        format!("restored a state that never existed:\n{found:?}")
    })?;
    let db = root.join(DB);
    backup::archive_wal(&db, &dir).map_err(|e| format!("archiving again: {e}"))?;
    // After a vacuum the new timeline has no base to replay onto until the
    // next backup.
    let live = wal::read_header(&wal::path_for(&db)).map_err(|e| e.to_string())?;
    let timeline = live.timeline.to_string();
    let based = backup::list_backups(&dir)
        .map_err(|e| e.to_string())?
        .bases
        .iter()
        .any(|b| b.timeline.as_ref() == Some(&timeline));
    let found = restored(&dir)?;
    ensure(!based || found == *state, || {
        "restoring after archiving again does not give the live state".into()
    })?;
    backup::take_backup(&db, &dir).map_err(|e| format!("backing up again: {e}"))?;
    ensure(restored(&dir)? == *state, || {
        "restoring after backing up again does not give the live state".into()
    })
}

#[test]
fn backup_and_log_archiving() {
    explore(Workload {
        setup: |root| {
            seed_logged(root);
            backup::take_backup(&root.join(DB), &backups(root)).unwrap();
        },
        run: |root, mark| {
            let (db, dir) = (root.join(DB), backups(root));
            let mut s = DocumentStore::open(&db).unwrap();
            upsert(&mut s, "c.md", "# C\n");
            mark();
            backup::archive_wal(&db, &dir).unwrap();
            mark();
            upsert(&mut s, "d.md", "# D\n");
            mark();
            backup::take_backup(&db, &dir).unwrap();
            mark();
            // A new timeline to archive.
            s.vacuum(&db).unwrap();
            mark();
            upsert(&mut s, "e.md", "# E\n");
            mark();
            backup::archive_wal(&db, &dir).unwrap();
            mark();
        },
        check: check_backups,
        ..Default::default()
    });
}

/// A commit large enough to reach an existing archive in several writes.
#[test]
fn appending_to_an_archived_log() {
    explore(Workload {
        setup: |root| {
            seed_logged(root);
            let (db, dir) = (root.join(DB), backups(root));
            backup::take_backup(&db, &dir).unwrap();
            let mut s = DocumentStore::open(&db).unwrap();
            upsert(&mut s, "c.md", "# C\n");
            backup::archive_wal(&db, &dir).unwrap();
            upsert(&mut s, "d.md", &"## D\n\nsome text\n\n".repeat(2000));
        },
        run: |root, mark| {
            backup::archive_wal(&root.join(DB), &backups(root)).unwrap();
            mark();
        },
        check: |root, state, _| {
            let dir = backups(root);
            backup::archive_wal(&root.join(DB), &dir)
                .map_err(|e| format!("archiving again: {e}"))?;
            ensure(restored(&dir)? == *state, || {
                "restoring after archiving again does not give the live state".into()
            })
        },
        ..Default::default()
    });
}

#[test]
fn restoring_a_backup() {
    explore(Workload {
        setup: |root| {
            seed_logged(root);
            let (db, dir) = (root.join(DB), backups(root));
            backup::take_backup(&db, &dir).unwrap();
            upsert(&mut DocumentStore::open(&db).unwrap(), "c.md", "# C\n");
            backup::archive_wal(&db, &dir).unwrap();
        },
        run: |root, mark| {
            let output = root.join("restored.mq-db");
            backup::restore(&backups(root), backup::Target::Latest, &output).unwrap();
            mark();
        },
        check: |root, state, _| {
            let output = root.join("restored.mq-db");
            ensure(!output.exists() || observe(&output) == *state, || {
                "a partially restored file was left at the output path".into()
            })
        },
        ..Default::default()
    });
}

const SOURCES: [&str; 2] = ["one.md", "two.md"];

fn source(name: &str, title: &str) -> String {
    format!("# {title}\n\nbody of {name}\n")
}

/// Every source file holds the text the store was committed with.
fn sources_match_the_store(root: &Path) -> Result<(), String> {
    let mut s = DocumentStore::load(root.join(DB))
        .map_err(|e| e.to_string())?
        .into_in_memory()
        .map_err(|e| e.to_string())?;
    s.load_all_blocks().map_err(|e| e.to_string())?;
    let headings: Vec<_> = s
        .documents()
        .iter()
        .flat_map(|d| &d.blocks)
        .filter(|b| b.block_type == crate::block::BlockType::Heading)
        .map(|b| b.content.clone())
        .collect();
    ensure(headings.len() == SOURCES.len(), || {
        format!("headings {headings:?}")
    })?;

    for (name, title) in SOURCES.iter().zip(&headings) {
        let text = std::fs::read_to_string(root.join(name)).map_err(|e| e.to_string())?;
        ensure(text == source(name, title), || {
            format!("the store has {title:?} but {name} holds {text:?}")
        })?;
    }

    Ok(())
}

fn index_sources(root: &Path) {
    let mut s = DocumentStore::new();

    for name in SOURCES {
        std::fs::write(root.join(name), source(name, "Old")).unwrap();
        s.add_file(root.join(name)).unwrap();
    }

    s.save(root.join(DB)).unwrap();
}

fn write_back_transactions(root: &Path, mark: &mut dyn FnMut()) {
    let mut s = DocumentStore::open(root.join(DB)).unwrap();
    s.load_all_blocks().unwrap();
    let update =
        |to: &str| format!("UPDATE blocks SET content = '{to}' WHERE block_type = 'heading'");

    for sql in ["BEGIN", &update("Dropped"), "ROLLBACK"] {
        s.execute_sql_mut(sql).unwrap();
    }

    mark();

    for sql in ["BEGIN", &update("Draft"), &update("New"), "COMMIT"] {
        s.execute_sql_mut(sql).unwrap();
    }

    mark();
}

#[test]
fn write_back_in_a_transaction() {
    explore(Workload {
        setup: index_sources,
        run: write_back_transactions,
        check: |root, _, _| sources_match_the_store(root),
        ..Default::default()
    });
}

#[test]
fn write_back_in_a_transaction_with_a_log() {
    explore(Workload {
        setup: |root| {
            index_sources(root);
            let s = DocumentStore::open(root.join(DB)).unwrap();
            s.enable_wal().unwrap();
        },
        run: write_back_transactions,
        check: |root, _, _| sources_match_the_store(root),
        ..Default::default()
    });
}

/// A statement that changes several files applies to all of them and the store, or
/// to none.
#[test]
fn write_back_to_source_files() {
    explore(Workload {
        setup: index_sources,
        run: |root, mark| {
            let mut s = DocumentStore::open(root.join(DB)).unwrap();
            s.load_all_blocks().unwrap();
            s.execute_sql_mut("UPDATE blocks SET content = 'New' WHERE block_type = 'heading'")
                .unwrap();
            for name in SOURCES {
                let text = std::fs::read_to_string(root.join(name)).unwrap();
                assert_eq!(text, source(name, "New"), "nothing was written back");
            }

            mark();
        },
        check: |root, _, _| sources_match_the_store(root),
        ..Default::default()
    });
}
