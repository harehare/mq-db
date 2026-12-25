use super::*;

// ATTACH / DETACH

fn saved_store(dir: &tempfile::TempDir, name: &str, md: &str) -> std::path::PathBuf {
    let mut s = DocumentStore::new();
    s.add_str(md).unwrap();
    let path = dir.path().join(name);
    s.save(&path).unwrap();
    path
}

#[test]
fn attach_selects_rows_from_other_store() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute("SELECT content FROM other.blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Other Doc".to_string()]]);
}

#[test]
fn attach_join_across_local_and_other_store() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT b.content, o.content FROM blocks b JOIN other.blocks o \
             ON b.block_type = o.block_type WHERE b.block_type = 'heading'",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
}

#[test]
fn attach_match_uses_other_stores_tokenizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute("SELECT content FROM other.blocks WHERE match(content, '良い天気')")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["今日は良い天気です".to_string()]]
    );
}

#[test]
fn attach_match_on_non_driving_joined_table_uses_its_own_tokenizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // Driving table `b` is the local (Word-tokenized) store; the
    // matched column belongs to the non-driving joined `other` table.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT o.content FROM blocks b JOIN other.blocks o \
             ON b.block_type = o.block_type \
             WHERE match(o.content, '良い天気')",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
    assert!(
        out.text_rows()
            .iter()
            .all(|r| r == &vec!["今日は良い天気です".to_string()])
    );
}

#[test]
fn attach_bm25_on_non_driving_joined_table_uses_its_own_corpus() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // Driving table `b` is the local (Word-tokenized) store; `bm25()`
    // scores content from the non-driving joined `other` table, so it
    // must use `other`'s own corpus stats/tokenizer, not the local one.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT bm25(o.content, '良い天気') FROM blocks b \
             JOIN other.blocks o ON b.block_type = o.block_type \
             WHERE o.block_type = 'paragraph'",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());

    for row in &out.text_rows() {
        let score: f64 = row[0].parse().unwrap();
        assert!(score > 0.0, "expected positive bm25 score, got {score}");
    }
}

#[test]
fn attach_match_on_wrapped_joined_column_uses_its_own_tokenizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // Same table setup as `attach_match_on_non_driving_joined_table_uses_its_own_tokenizer`,
    // but the reference to `o.content` is wrapped in `lower(...)` instead
    // of appearing bare; it must still resolve to `other`'s tokenizer.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT o.content FROM blocks b JOIN other.blocks o \
             ON b.block_type = o.block_type \
             WHERE match(lower(o.content), '良い天気')",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
    assert!(
        out.text_rows()
            .iter()
            .all(|r| r == &vec!["今日は良い天気です".to_string()])
    );
}

#[test]
fn attach_view_bm25_does_not_reuse_local_corpus() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    {
        let view_engine = SqlEngine::new(&other).unwrap();
        view_engine
            .execute(
                "CREATE VIEW ranked AS SELECT block_type, bm25(content, '良い天気') AS score FROM blocks",
            )
            .unwrap();
    }
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // The outer, local (Word-tokenized) query's own `bm25()` call caches
    // its corpus under the top-level engine's key first; `other.ranked`'s
    // own unqualified `bm25()` then runs in a nested `SqlEngine` and must
    // not receive that cached local corpus.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT r.score FROM blocks b JOIN other.ranked r \
             ON b.block_type = r.block_type \
             WHERE bm25(b.content, 'Details') >= 0 AND r.block_type = 'paragraph'",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());

    for row in &out.text_rows() {
        let score: f64 = row[0].parse().unwrap();
        assert!(score > 0.0, "expected positive bm25 score, got {score}");
    }
}

#[test]
fn detach_makes_alias_unknown_again() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();
    engine.execute("DETACH other").unwrap();

    let err = engine.execute("SELECT * FROM other.blocks").unwrap_err();
    assert!(err.to_string().contains("unknown database"));

    let err = engine.execute("DETACH other").unwrap_err();
    assert!(err.to_string().contains("not attached"));
}

#[test]
fn attach_rejects_duplicate_alias() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let attach_sql = format!("ATTACH DATABASE '{}' AS other", other_path.display());
    engine.execute(&attach_sql).unwrap();

    let err = engine.execute(&attach_sql).unwrap_err();
    assert!(err.to_string().contains("already attached"));
}

#[test]
fn attach_does_not_block_a_concurrent_writer_on_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let _writer = DocumentStore::open(&other_path).unwrap();

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let result = engine.execute("SELECT content FROM other.blocks").unwrap();
    assert!(!result.text_rows().is_empty());
}

#[test]
fn qualified_writes_to_attached_store_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let mut store = make_store();
    {
        let engine = SqlEngine::new(&store).unwrap();
        engine
            .execute(&format!(
                "ATTACH DATABASE '{}' AS other",
                other_path.display()
            ))
            .unwrap();
    }

    let err = SqlEngine::new(&store)
        .unwrap()
        .execute("CREATE TABLE other.t (a TEXT)")
        .unwrap_err();
    assert!(err.to_string().contains("not supported"));

    let err = store
        .execute_sql_mut("UPDATE other.blocks SET content = 'x' WHERE block_type = 'heading'")
        .unwrap_err();
    assert!(err.to_string().contains("not supported"));

    let err = store
        .execute_sql_mut("INSERT INTO other.blocks (block_type, content) VALUES ('paragraph', 'x')")
        .unwrap_err();
    assert!(err.to_string().contains("not supported"));
}

#[rstest::rstest]
#[case::wildcard("SELECT 1 NOT IN (SELECT * FROM other.e)", &["true"])]
#[case::nested("SELECT k FROM (SELECT *, 1 AS x FROM other.e) AS s", &[])]
fn an_empty_attached_table_keeps_its_columns(#[case] sql: &str, #[case] expected: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.mq-db");
    let mut other = DocumentStore::new();
    other.execute_sql_mut("CREATE TABLE e (k INTEGER)").unwrap();
    other.save(&path).unwrap();

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!("ATTACH DATABASE '{}' AS other", path.display()))
        .unwrap();

    assert_eq!(engine.execute(sql).unwrap().text_rows().concat(), expected);
}
