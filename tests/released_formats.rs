//! Stores and backups written by past releases still open, migrate and restore with
//! what those releases stored. See `fixtures/released/generate.sh`.

use mq_db::backup::{self, Target};
use mq_db::storage::page::{FILE_VERSION, FormatVersion};
use mq_db::{DocumentStore, SqlEngine};
use rstest::rstest;
use std::path::{Path, PathBuf};

fn released(version: u32) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/released/v{version}"))
}

/// A copy of `name` and its log to work on.
fn copy(version: u32, name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();

    for file in [name.to_string(), format!("{name}.wal")] {
        if let Ok(bytes) = std::fs::read(released(version).join(&file)) {
            std::fs::write(dir.path().join(file), bytes).unwrap();
        }
    }

    let path = dir.path().join(name);
    (dir, path)
}

/// Rows as text: releases before 0.5 printed text like `1` as a number.
fn as_text(rows: &str) -> Vec<Vec<(String, Option<String>)>> {
    let rows: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_str(rows).unwrap();
    let text = |value: serde_json::Value| match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s),
        other => Some(other.to_string()),
    };

    rows.into_iter()
        .map(|row| row.into_iter().map(|(k, v)| (k, text(v))).collect())
        .collect()
}

fn answer(store: &DocumentStore, sql: &str) -> Vec<Vec<(String, Option<String>)>> {
    as_text(
        &SqlEngine::new(store)
            .unwrap()
            .execute(sql)
            .unwrap()
            .to_json(),
    )
}

fn first_column(store: &DocumentStore, sql: &str) -> Vec<String> {
    let out = SqlEngine::new(store).unwrap().execute(sql).unwrap();
    out.text_rows().into_iter().map(|r| r[0].clone()).collect()
}

/// Compares `store` to what the release that wrote it answered. `logged` tells
/// whether it includes the row that was inserted after the backup.
fn assert_as_released(store: &DocumentStore, version: u32, logged: bool) {
    for (file, sql) in [
        (
            "blocks.json",
            "SELECT document_id, pre, post, depth, block_type, content FROM blocks",
        ),
        ("documents.json", "SELECT id, path FROM documents"),
        ("emb.json", "SELECT name, v FROM emb"),
    ] {
        let text = std::fs::read_to_string(released(version).join(file)).unwrap();
        let mut want = as_text(&text);

        // Releases before v9 stored NULL as that text and only printed it as null.
        if version < 9 {
            for (_, value) in want.iter_mut().flatten() {
                value.get_or_insert_with(|| "NULL".to_string());
            }
        }

        if logged && file == "emb.json" {
            want.extend(as_text(r#"[{"name": "logged", "v": "[1,1]"}]"#));
        }

        let got = answer(store, sql);
        assert_eq!(got.len(), want.len(), "v{version} {file}");

        for (got, want) in got.iter().zip(&want) {
            assert_eq!(got, want, "v{version} {file}");
        }
    }

    // Through the indexes, stored or rebuilt.
    let found = first_column(
        store,
        "SELECT content FROM blocks WHERE match(content, 'marker7')",
    );
    assert_eq!(found.len(), 1);
    assert!(found[0].starts_with("Paragraph 7 "));
    assert_eq!(
        first_column(
            store,
            "SELECT name FROM vector_search('emb', 'v', '[0.1,1]', 1)"
        ),
        ["y"]
    );

    if version >= 5 {
        assert_eq!(
            first_column(store, "SELECT content FROM titles"),
            ["Guide", "Long", "メモ", "次の手順"]
        );
    }

    if version >= 8 && !logged {
        assert_eq!(first_column(store, "SHOW INDEXES"), ["emb_v"]);
    }
}

fn open(path: &Path) -> DocumentStore {
    let mut store = DocumentStore::open(path).unwrap();
    store.load_all_blocks().unwrap();
    store.load_all_indexes().unwrap();
    store
}

#[test]
fn every_past_format_has_a_fixture() {
    let past = FormatVersion::readable()
        .into_iter()
        .filter(|v| !v.is_current());

    for version in past {
        let store = released(version.get()).join("store.mq-db");
        assert_eq!(
            DocumentStore::file_version(&store).unwrap(),
            version.get(),
            "add one with generate.sh and the last release that wrote v{}",
            version.get()
        );
    }
}

#[rstest]
fn a_released_store_can_be_read_as_it_is(
    #[values(4, 5, 6, 7, 8, 9)] version: u32,
    #[values(true, false)] lazy: bool,
) {
    let (_dir, path) = copy(version, "store.mq-db");
    let before = std::fs::read(&path).unwrap();
    let store = if lazy {
        DocumentStore::open_lazy(&path).unwrap()
    } else {
        DocumentStore::load(&path).unwrap()
    };
    assert_as_released(&store, version, false);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[rstest]
fn a_released_store_is_migrated_before_it_is_changed(#[values(4, 5, 6, 7, 8, 9)] version: u32) {
    let (_dir, path) = copy(version, "store.mq-db");
    let before = std::fs::read(&path).unwrap();
    let error = DocumentStore::open(&path).err().unwrap().to_string();
    assert!(error.contains("migrate"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);

    assert_eq!(DocumentStore::migrate(&path).unwrap(), version);
    assert_eq!(DocumentStore::file_version(&path).unwrap(), FILE_VERSION);
    let report = backup::check(&path);
    assert!(report.ok, "{:?}", report.problems);

    let mut store = open(&path);
    assert_as_released(&store, version, false);
    store
        .execute_sql_mut("INSERT INTO emb VALUES ('logged', '[1,1]')")
        .unwrap();
    drop(store);
    assert_as_released(&DocumentStore::load(&path).unwrap(), version, true);

    let mut store = open(&path);
    let (id, added) = store
        .upsert_document(Path::new("docs/new.md"), "# New\n")
        .unwrap();
    assert!(added);
    assert_eq!(id.get(), 3);
    drop(store);
    assert!(backup::check(&path).ok);
}

#[rstest]
fn a_released_store_with_a_log_is_migrated(#[values(9)] version: u32) {
    let (_dir, path) = copy(version, "logged.mq-db");
    assert_as_released(&DocumentStore::load(&path).unwrap(), version, true);

    assert_eq!(DocumentStore::migrate(&path).unwrap(), version);
    assert_as_released(&open(&path), version, true);
    let report = backup::check(&path);
    assert!(report.ok, "{:?}", report.problems);
}

#[rstest]
fn a_released_backup_is_restored(#[values(9)] version: u32) {
    let dir = tempfile::tempdir().unwrap();
    let from = released(version).join("backup");
    let base = backup::list_backups(&from).unwrap().bases[0].generation;

    for (target, commits) in [(Target::Latest, 1), (Target::Generation(base), 0)] {
        let path = dir.path().join(format!("restored-{commits}.mq-db"));
        let report = backup::restore(&from, target, &path).unwrap();
        assert_eq!(report.applied_commits, commits);
        assert_as_released(&DocumentStore::load(&path).unwrap(), version, commits > 0);

        DocumentStore::migrate(&path).unwrap();
        assert_as_released(&open(&path), version, commits > 0);
    }
}
