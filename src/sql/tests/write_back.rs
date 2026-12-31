use super::*;
use crate::MqdbError;

fn headings(store: &DocumentStore) -> Vec<String> {
    store
        .documents()
        .iter()
        .flat_map(|d| &d.blocks)
        .filter(|b| b.block_type == BlockType::Heading)
        .map(|b| b.content.to_string())
        .collect()
}

fn set_heading(store: &mut DocumentStore, from: &str, to: &str) -> Result<(), MqdbError> {
    let sql = format!(
        "UPDATE blocks SET content = '{to}' WHERE block_type = 'heading' AND content = '{from}'"
    );
    let out = store.execute_sql_mut(&sql)?;
    assert_eq!(out.text_rows()[0][0], "1");
    Ok(())
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn write_back_rollback_leaves_the_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "Old", "New").unwrap();
    assert_eq!(headings(&store), ["New"]);
    assert_eq!(read(&path), "# Old\n\nBody\n");
    store.execute_sql_mut("ROLLBACK").unwrap();

    assert_eq!(headings(&store), ["Old"]);
    assert_eq!(read(&path), "# Old\n\nBody\n");
    set_heading(&mut store, "Old", "Later").unwrap();
    assert_eq!(read(&path), "# Later\n\nBody\n");
}

#[test]
fn write_back_commit_writes_every_change_of_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n\nBody\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let db = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    let id = store.add_file(&a).unwrap();
    store.add_file(&b).unwrap();
    store.save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "A", "A2").unwrap();
    set_heading(&mut store, "A2", "A3").unwrap();
    store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content) VALUES ({id}, 'paragraph', 'End')"
        ))
        .unwrap();
    store
        .execute_sql_mut("DELETE FROM blocks WHERE content = 'Body'")
        .unwrap();
    set_heading(&mut store, "B", "B2").unwrap();
    assert_eq!(
        (read(&a), read(&b)),
        ("# A\n\nBody\n".into(), "# B\n".into())
    );
    store.execute_sql_mut("COMMIT").unwrap();

    assert_eq!(
        (read(&a), read(&b)),
        ("# A3\n\nEnd\n".into(), "# B2\n".into())
    );
    drop(store);
    let mut store = DocumentStore::load(&db).unwrap().into_in_memory().unwrap();
    assert_eq!(headings(&store), ["A3", "B2"]);
    let report = store.reindex_paths(&[a, b], false).unwrap();
    assert_eq!(report.unchanged, 2);
}

#[test]
fn write_back_rollback_to_a_savepoint_drops_only_later_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# One\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "One", "Two").unwrap();
    store.execute_sql_mut("SAVEPOINT s").unwrap();
    set_heading(&mut store, "Two", "Three").unwrap();
    store.execute_sql_mut("ROLLBACK TO s").unwrap();
    assert_eq!(headings(&store), ["Two"]);
    store.execute_sql_mut("COMMIT").unwrap();

    assert_eq!(read(&path), "# Two\n");
}

#[test]
fn write_back_commit_refuses_a_file_edited_meanwhile_and_writes_none() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let mut store = DocumentStore::new();
    store.add_file(&a).unwrap();
    store.add_file(&b).unwrap();

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "A", "A2").unwrap();
    set_heading(&mut store, "B", "B2").unwrap();
    std::fs::write(&b, "# Edited\n").unwrap();
    let err = store.execute_sql_mut("COMMIT").unwrap_err().to_string();

    assert!(err.contains("changed while it was being edited"), "{err}");
    assert_eq!((read(&a), read(&b)), ("# A\n".into(), "# Edited\n".into()));
    // The transaction is still open.
    store.execute_sql_mut("ROLLBACK").unwrap();
    assert_eq!(headings(&store), ["A", "B"]);
}

#[test]
fn files_are_not_indexed_again_while_their_changes_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let files = [path.clone()];

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "Old", "New").unwrap();
    assert!(store.reindex_paths(&files, false).is_err());
    assert!(store.reindex_changed(&files).is_err());
    store.execute_sql_mut("COMMIT").unwrap();

    store.reindex_paths(&files, false).unwrap();
    assert_eq!(headings(&store), ["New"]);
}

fn saved_store(dir: &tempfile::TempDir, files: &[&std::path::Path]) -> DocumentStore {
    let db = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();

    for file in files {
        store.add_file(file).unwrap();
    }

    store.save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    store
}

#[rstest]
#[case::not_committed(|s: &mut crate::storage::Storage| s.fail_superblock_write_for_test(), "Old")]
#[case::committed(|s: &mut crate::storage::Storage| s.fail_superblock_sync_for_test(), "New")]
fn reopening_after_an_uncertain_commit_brings_file_and_store_in_step(
    #[case] fail: fn(&mut crate::storage::Storage),
    #[case] expected: &str,
    #[values(false, true)] in_transaction: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old\n");
    let mut store = saved_store(&dir, &[&path]);
    fail(store.storage.lock().unwrap().as_mut().unwrap());

    let result = if in_transaction {
        store.execute_sql_mut("BEGIN").unwrap();
        set_heading(&mut store, "Old", "New").unwrap();
        store.execute_sql_mut("COMMIT").map(drop)
    } else {
        set_heading(&mut store, "Old", "New")
    };
    assert!(matches!(result, Err(MqdbError::CommitUncertain(_))));
    assert!(dir.path().join("store.mq-db.undo").exists());

    assert!(store.reopen_if_uncertain().unwrap());
    assert_eq!(headings(&store), [expected]);
    assert_eq!(read(&path), format!("# {expected}\n"));
    assert!(!dir.path().join("store.mq-db.undo").exists());
}

#[test]
fn undoing_a_commit_leaves_a_file_edited_since() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old\n");
    let mut store = saved_store(&dir, &[&path]);
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .fail_superblock_write_for_test();
    set_heading(&mut store, "Old", "New").unwrap_err();
    std::fs::write(&path, "# Edited\n").unwrap();

    store.reopen_if_uncertain().unwrap();
    assert_eq!(read(&path), "# Edited\n");
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_written_aborts_the_commit() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("z");
    std::fs::create_dir(&sub).unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = sub.join("b.md");
    std::fs::write(&b, "# B\n").unwrap();
    let mut store = saved_store(&dir, &[&a, &b]);
    let mode = |m| std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(m)).unwrap();

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "A", "A2").unwrap();
    set_heading(&mut store, "B", "B2").unwrap();
    mode(0o500);
    // Root ignores permissions.
    let writable = std::fs::write(sub.join("probe"), "").is_ok();
    let result = store.execute_sql_mut("COMMIT");
    mode(0o700);

    if writable {
        return;
    }

    result.unwrap_err();
    assert_eq!((read(&a), read(&b)), ("# A\n".into(), "# B\n".into()));
    assert!(!dir.path().join("store.mq-db.undo").exists());
    store.execute_sql_mut("COMMIT").unwrap();
    assert_eq!((read(&a), read(&b)), ("# A2\n".into(), "# B2\n".into()));
}

#[test]
fn files_that_could_not_be_put_back_close_the_store_until_they_are() {
    use crate::sql::source_file::WRITES_LEFT;
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let mut store = saved_store(&dir, &[&a, &b]);
    let undo = dir.path().join("store.mq-db.undo");

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "A", "A2").unwrap();
    set_heading(&mut store, "B", "B2").unwrap();
    // Replaces `a.md`, then neither replaces `b.md` nor puts `a.md` back.
    WRITES_LEFT.set(Some(1));
    let failed = store.execute_sql_mut("COMMIT").unwrap_err();

    assert!(matches!(failed, MqdbError::CommitUncertain(_)), "{failed}");
    assert_eq!((read(&a), read(&b)), ("# A2\n".into(), "# B\n".into()));
    assert!(matches!(
        store.execute_sql_mut("CREATE TABLE t (x TEXT)"),
        Err(MqdbError::ReopenRequired)
    ));

    store.reopen_if_uncertain().unwrap_err();
    assert!(store.needs_reopen());
    assert!(undo.exists());

    WRITES_LEFT.set(None);
    assert!(store.reopen_if_uncertain().unwrap());
    assert_eq!((read(&a), read(&b)), ("# A\n".into(), "# B\n".into()));
    assert_eq!(headings(&store), ["A", "B"]);
    assert!(!undo.exists());
}

#[cfg(unix)]
#[rstest]
fn write_back_refuses_a_link_that_leads_elsewhere_since(#[values(false, true)] dangling: bool) {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let draft = write_md(&dir, "draft.md", "# Old\n");
    let published = write_md(&dir, "published.md", "# Published\n");
    let link = dir.path().join("current.md");
    symlink(&draft, &link).unwrap();
    let mut store = saved_store(&dir, &[&link]);

    store.execute_sql_mut("BEGIN").unwrap();
    set_heading(&mut store, "Old", "New").unwrap();
    std::fs::remove_file(&link).unwrap();
    let elsewhere = if dangling {
        dir.path().join("missing.md")
    } else {
        published.clone()
    };
    symlink(elsewhere, &link).unwrap();
    let err = store.execute_sql_mut("COMMIT").unwrap_err().to_string();

    assert!(err.contains("no longer leads to"), "{err}");
    assert_eq!(read(&draft), "# Old\n");
    assert_eq!(read(&published), "# Published\n");
    store.execute_sql_mut("ROLLBACK").unwrap();
    assert_eq!(headings(&store), ["Old"]);
}

#[test]
fn write_back_refuses_a_store_with_several_hard_links() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old\n");
    let mut store = saved_store(&dir, &[&path]);
    let alias = dir.path().join("alias.mq-db");
    std::fs::hard_link(dir.path().join("store.mq-db"), &alias).unwrap();

    let err = set_heading(&mut store, "Old", "New")
        .unwrap_err()
        .to_string();
    assert!(err.contains("several hard links"), "{err}");
    assert_eq!(read(&path), "# Old\n");
    assert_eq!(headings(&store), ["Old"]);

    std::fs::remove_file(&alias).unwrap();
    set_heading(&mut store, "Old", "New").unwrap();
    assert_eq!(read(&path), "# New\n");
}

#[test]
fn write_back_update_rewrites_heading_and_keeps_rest_of_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old Title\n\nBody text\n");

    let mut store = DocumentStore::new();
    let doc_id = store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("UPDATE blocks SET content = 'New Title' WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# New Title\n\nBody text\n");

    assert_eq!(store.documents()[0].id, doc_id);
    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| &*b.content == "New Title")
    );
}

#[test]
fn write_back_update_rewrites_paragraph_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nOld body\n\nAnother paragraph\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = 'New body' WHERE content = 'Old body'")
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nNew body\n\nAnother paragraph\n");
}

#[test]
fn write_back_delete_removes_matched_block_and_blank_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nKeep me\n\nRemove me\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("DELETE FROM blocks WHERE content = 'Remove me'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nKeep me\n");
    assert!(
        !store.documents()[0]
            .blocks
            .iter()
            .any(|b| &*b.content == "Remove me")
    );
}

#[test]
fn write_back_rejects_document_with_no_source_path() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();

    let err = store
        .execute_sql_mut("UPDATE blocks SET content = 'x' WHERE block_type = 'heading'")
        .unwrap_err();
    assert!(err.to_string().contains("no source file"));
}

#[test]
fn write_back_rejects_column_other_than_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut("UPDATE blocks SET pre = 5 WHERE block_type = 'heading'")
        .unwrap_err();
    assert!(err.to_string().contains("'content'"));
}

#[test]
fn write_back_rejects_joins() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "UPDATE blocks b JOIN blocks c ON c.document_id = b.document_id SET b.content = 'x'",
        )
        .unwrap_err();
    assert!(err.to_string().contains("joins"));
}

#[test]
fn write_back_read_only_statements_still_work_via_execute_sql_mut() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Title".to_string()]]);
}

fn title_pre(store: &DocumentStore) -> String {
    SqlEngine::new(store)
        .unwrap()
        .execute("SELECT pre FROM blocks WHERE content = 'Title'")
        .unwrap()
        .text_rows()[0][0]
        .clone()
}

#[test]
fn write_back_insert_heading_after_pre_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let pre = title_pre(&store);

    let out = store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, depth, after_pre) VALUES (0, 'heading', 'Subsection', 2, {pre})"
        ))
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\n## Subsection\n\nBody\n");
    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| &*b.content == "Subsection")
    );
}

#[test]
fn write_back_insert_paragraph_append_at_end_no_after_pre() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'Appended')",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nBody\n\nAppended\n");
}

#[test]
fn write_back_insert_append_preserves_missing_trailing_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("doc.md");
    std::fs::write(&path, "# Title\n\nBody").unwrap();

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'Appended')",
        )
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nBody\n\nAppended");
}

#[test]
fn write_back_insert_two_rows_same_after_pre_preserves_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let pre = title_pre(&store);

    store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) VALUES (0, 'paragraph', 'First', {pre}), (0, 'paragraph', 'Second', {pre})"
        ))
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nFirst\n\nSecond\n\nBody\n");
}

#[test]
fn write_back_insert_mixed_anchors_same_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let pre = title_pre(&store);

    store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) VALUES \
             (0, 'paragraph', 'AfterTitle', {pre}), \
             (0, 'paragraph', 'AtEnd', NULL)"
        ))
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nAfterTitle\n\nBody\n\nAtEnd\n");
}

#[test]
fn write_back_insert_multi_row_different_documents() {
    let dir = tempfile::tempdir().unwrap();
    let path_a = write_md(&dir, "a.md", "# A\n\nBodyA\n");
    let path_b = write_md(&dir, "b.md", "# B\n\nBodyB\n");

    let mut store = DocumentStore::new();
    store.add_file(&path_a).unwrap();
    store.add_file(&path_b).unwrap();

    let out = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES \
             (0, 'paragraph', 'ExtraA'), (1, 'paragraph', 'ExtraB')",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "2");

    assert_eq!(
        std::fs::read_to_string(&path_a).unwrap(),
        "# A\n\nBodyA\n\nExtraA\n"
    );
    assert_eq!(
        std::fs::read_to_string(&path_b).unwrap(),
        "# B\n\nBodyB\n\nExtraB\n"
    );
}

#[test]
fn write_back_insert_rejects_unsupported_block_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'table_cell', 'x')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("only supported for"));
}

#[test]
fn write_back_insert_rejects_missing_depth_for_heading() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'heading', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("depth"));
}

#[test]
fn write_back_insert_rejects_depth_for_paragraph() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, depth) VALUES (0, 'paragraph', 'New', 2)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("depth"));
}

#[test]
fn write_back_insert_rejects_positional_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut("INSERT INTO blocks VALUES (0, 'paragraph', 'New', NULL, NULL)")
        .unwrap_err();
    assert!(err.to_string().contains("column list"));
}

#[test]
fn write_back_insert_rejects_unknown_after_pre() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) VALUES (0, 'paragraph', 'New', 999)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("after_pre"));
}

#[test]
fn write_back_insert_rejects_unknown_document_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (99, 'paragraph', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("no such document"));
}

#[test]
fn write_back_insert_rejects_document_with_no_source_path() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("no source file"));
}

#[test]
fn write_back_read_only_insert_into_blocks_still_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("blocks"));
}

#[test]
fn write_back_insert_into_custom_table_still_works_via_execute_sql_mut() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("CREATE TABLE notes (name TEXT)")
        .unwrap();
    let out = store
        .execute_sql_mut("INSERT INTO notes (name) VALUES ('hello')")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");
}

#[test]
fn write_back_update_code_block_keeps_lang_and_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "doc.md",
        "# Title\n\n```rust\nfn main() {}\n```\n\nTail\n",
    );
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = 'fn other() {}' WHERE block_type = 'code'")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Title\n\n```rust\nfn other() {}\n```\n\nTail\n"
    );
}

#[test]
fn write_back_update_code_block_with_backticks_uses_longer_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# T\n\n```md\nx\n```\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = '```inner```' WHERE block_type = 'code'")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# T\n\n````md\n```inner```\n````\n"
    );
    let code = store.documents()[0]
        .blocks
        .iter()
        .find(|b| b.block_type == crate::block::BlockType::Code)
        .unwrap();
    assert_eq!(&*code.content, "```inner```");
}

#[test]
fn write_back_update_blockquote() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# T\n\n> old\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = 'new' WHERE block_type = 'blockquote'")
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# T\n\n> new\n");
}

#[test]
fn write_back_insert_code_block_with_lang() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, lang) \
             VALUES (0, 'code', 'let x = 1;', 'rust')",
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Title\n\nBody\n\n```rust\nlet x = 1;\n```\n"
    );
}

#[test]
fn write_back_insert_lang_only_valid_for_code() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, lang) \
             VALUES (0, 'paragraph', 'x', 'rust')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("lang is only valid"));
}

#[test]
fn write_back_where_in_subquery_uses_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nKeep\n\nDrop me\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let out = store
        .execute_sql_mut(
            "DELETE FROM blocks WHERE content IN \
             (SELECT content FROM blocks WHERE content = 'Drop me')",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Title\n\nKeep\n");
}

/// Runs `sql` with write-back against a file holding `md`; returns the file
/// afterwards, and the store.
fn write_back(md: &str, sql: &str) -> (String, DocumentStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", md);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    store.execute_sql_mut(sql).unwrap();
    let out = std::fs::read_to_string(&path).unwrap();
    (out, store)
}

fn write_back_err(md: &str, sql: &str) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", md);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let err = store.execute_sql_mut(sql).unwrap_err().to_string();
    (err, std::fs::read_to_string(&path).unwrap())
}

fn contents(store: &DocumentStore, block_type: &str) -> Vec<String> {
    store.documents()[0]
        .blocks
        .iter()
        .filter(|b| b.block_type.as_str() == block_type)
        .map(|b| b.content.to_string())
        .collect()
}

#[test]
fn write_back_update_list_item_keeps_marker_checkbox_and_indent() {
    let md = "# T\n\n- one\n- two\n\n1. first\n2. [x] done\n   - nested\n";
    let (out, store) = write_back(
        md,
        "UPDATE blocks SET content = '2' WHERE block_type = 'list' AND content = 'two'",
    );
    assert_eq!(
        out,
        "# T\n\n- one\n- 2\n\n1. first\n2. [x] done\n   - nested\n"
    );
    assert_eq!(
        contents(&store, "list"),
        ["one", "2", "first", "done", "nested"]
    );

    let (out, _) = write_back(
        md,
        "UPDATE blocks SET content = 'finished' WHERE block_type = 'list' AND content = 'done'",
    );
    assert!(out.contains("\n2. [x] finished\n"), "{out}");
    let (out, _) = write_back(
        md,
        "UPDATE blocks SET content = 'inner' WHERE block_type = 'list' AND content = 'nested'",
    );
    assert!(out.contains("\n   - inner\n"), "{out}");
}

#[test]
fn write_back_update_list_item_with_continuation_lines_and_unicode() {
    let (out, store) = write_back(
        "- two with `code`\n  continued\n- next\n",
        "UPDATE blocks SET content = 'short' WHERE content LIKE 'two%'",
    );
    assert_eq!(out, "- short\n- next\n");
    assert_eq!(contents(&store, "list"), ["short", "next"]);

    // Japanese and an emoji before the end of the item's text.
    let (out, _) = write_back(
        "- a😀b\n- 日本語です\n",
        "UPDATE blocks SET content = 'X' WHERE block_type = 'list'",
    );
    assert_eq!(out, "- X\n- X\n");
}

#[test]
fn write_back_list_rejects_multi_line_content() {
    let (err, file) = write_back_err(
        "- a\n",
        "UPDATE blocks SET content = 'x\ny' WHERE block_type = 'list'",
    );
    assert!(err.contains("single line"), "{err}");
    assert_eq!(file, "- a\n");
    let (err, _) = write_back_err(
        "# T\n",
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'list', 'x\ny')",
    );
    assert!(err.contains("single line"), "{err}");
}

#[test]
fn write_back_delete_list_items_without_disturbing_the_rest() {
    let md = "para\n\n- a\n- b\n- c\n\nafter\n";
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'b'");
    assert_eq!(out, "para\n\n- a\n- c\n\nafter\n");
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'a'");
    assert_eq!(out, "para\n\n- b\n- c\n\nafter\n");
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'c'");
    assert_eq!(out, "para\n\n- a\n- b\n\nafter\n");
    let (out, store) = write_back(md, "DELETE FROM blocks WHERE block_type = 'list'");
    assert_eq!(out, "para\n\nafter\n");
    assert!(contents(&store, "list").is_empty());
}

#[test]
fn write_back_delete_list_item_with_nested_items_needs_them_too() {
    let md = "- a\n  - a1\n  - a2\n- b\n";
    let (err, file) = write_back_err(md, "DELETE FROM blocks WHERE content = 'a'");
    assert!(err.contains("nested items"), "{err}");
    assert_eq!(
        file, md,
        "nothing is written when the statement is rejected"
    );

    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content IN ('a', 'a1', 'a2')");
    assert_eq!(out, "- b\n");
    // A nested item alone is fine.
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'a1'");
    assert_eq!(out, "- a\n  - a2\n- b\n");
}

#[test]
fn write_back_delete_block_followed_directly_by_text_keeps_paragraphs_apart() {
    let (out, _) = write_back(
        "para\n\n# H\ntext\n",
        "DELETE FROM blocks WHERE block_type = 'heading'",
    );
    assert_eq!(out, "para\n\ntext\n");
}

#[test]
fn write_back_insert_list_item_after_an_item() {
    let md = "# T\n\n- one\n- two\n\nTail\n";
    // after_pre of "one"
    let pre: u32 = {
        let mut s = DocumentStore::new();
        s.add_str(md).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .find(|b| &*b.content == "one")
            .unwrap()
            .pre
    };
    let (out, store) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'new', {pre})"
        ),
    );
    assert_eq!(out, "# T\n\n- one\n- new\n- two\n\nTail\n");
    assert_eq!(contents(&store, "list"), ["one", "new", "two"]);
}

#[test]
fn write_back_insert_list_item_goes_after_nested_items_and_copies_the_marker() {
    let md = "1. [x] first\n   - child\n2. second\n";
    let pre = |text: &str| -> u32 {
        let mut s = DocumentStore::new();
        s.add_str(md).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .find(|b| &*b.content == text)
            .unwrap()
            .pre
    };
    // After the checked, ordered parent: past its child, unchecked, same marker.
    let (out, _) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'mid', {})",
            pre("first")
        ),
    );
    assert_eq!(out, "1. [x] first\n   - child\n1. mid\n2. second\n");
    // After the nested child: keeps the child's indent.
    let (out, _) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'sibling', {})",
            pre("child")
        ),
    );
    assert_eq!(out, "1. [x] first\n   - child\n   - sibling\n2. second\n");
}

#[test]
fn write_back_insert_list_item_in_order_and_as_a_new_list() {
    let md = "# T\n\n- a\n- b\n";
    let pre_a: u32 = {
        let mut s = DocumentStore::new();
        s.add_str(md).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .find(|b| &*b.content == "a")
            .unwrap()
            .pre
    };
    // Several rows after the same item keep their VALUES order.
    let (out, _) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'x', {pre_a}), (0, 'list', 'y', {pre_a})"
        ),
    );
    assert_eq!(out, "# T\n\n- a\n- x\n- y\n- b\n");
    // No list item to follow: a new bullet list, set off by a blank line.
    let (out, _) = write_back(
        "# T\n\ntext\n",
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'list', 'first')",
    );
    assert_eq!(out, "# T\n\ntext\n\n- first\n");
}

const TABLE_MD: &str = "# T\n\n| a | b |\n|---|:-:|\n| 1 \\| x |   2|\n| 3 | 4 |\n\nTail\n";

#[test]
fn write_back_update_table_cell_changes_only_that_cell() {
    let (out, store) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'B' WHERE block_type = 'table_cell' AND content = 'b'",
    );
    assert_eq!(
        out,
        "# T\n\n| a | B |\n|---|:-:|\n| 1 \\| x |   2|\n| 3 | 4 |\n\nTail\n"
    );
    assert_eq!(
        contents(&store, "table_cell"),
        ["a", "B", "1 | x", "2", "3", "4"]
    );

    // A body cell whose neighbour has an escaped pipe and odd spacing.
    let (out, _) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'two' WHERE block_type = 'table_cell' AND content = '2'",
    );
    assert!(out.contains("| 1 \\| x | two |\n"), "{out}");
}

#[test]
fn write_back_update_several_cells_of_one_row() {
    let (out, store) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'z' WHERE block_type = 'table_cell' AND content IN ('3', '4')",
    );
    assert!(out.contains("\n| z | z |\n"), "{out}");
    assert_eq!(
        contents(&store, "table_cell"),
        ["a", "b", "1 | x", "2", "z", "z"]
    );
}

#[test]
fn write_back_update_table_cell_escapes_pipes_and_rejects_line_breaks() {
    let (out, store) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'p|q' WHERE block_type = 'table_cell' AND content = '3'",
    );
    assert!(out.contains("| p\\|q | 4 |"), "{out}");
    assert_eq!(
        contents(&store, "table_cell")[4],
        "p|q",
        "the escaped pipe reads back as the text that was written"
    );

    let (err, file) = write_back_err(
        TABLE_MD,
        "UPDATE blocks SET content = 'a\nb' WHERE block_type = 'table_cell' AND content = '3'",
    );
    assert!(err.contains("line break"), "{err}");
    assert_eq!(file, TABLE_MD);
}

#[test]
fn write_back_cannot_delete_or_insert_table_cells() {
    let (err, file) = write_back_err(
        TABLE_MD,
        "DELETE FROM blocks WHERE block_type = 'table_cell' AND content = '3'",
    );
    assert!(err.contains("table cell"), "{err}");
    assert_eq!(file, TABLE_MD);
    let (err, _) = write_back_err(
        TABLE_MD,
        "DELETE FROM blocks WHERE block_type = 'table_align'",
    );
    assert!(err.contains("table cell"), "{err}");
    let (err, _) = write_back_err(
        TABLE_MD,
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'table_cell', 'x')",
    );
    assert!(err.contains("only supported for"), "{err}");
}

/// Updating any one list item or table cell changes that block's content to
/// the new text and nothing else: the block count and every other block's
/// content stay as they were. Covers nesting, ordered/checked items, wrapped
/// items, Japanese and emoji text, escaped pipes and uneven table spacing.
#[test]
fn write_back_update_of_any_single_list_item_or_cell_is_isolated() {
    let md = "# Title\n\nintro 😀 text\n\n- one\n- two with `code`\n  wrapped line\n  - nested 日本語\n    - deeper 😀x\n- [ ] todo\n- [x] done\n\n1. first\n2. second\n   - child\n10. tenth\n\n| a | b | c |\n|---|:-:|--:|\n| 1 \\| x |   2| `p` |\n|  日本 | 😀 | z |\n| 3 | 4 | 5 |\n\n- other list\n\nTail paragraph\n";
    let mut baseline = DocumentStore::new();
    baseline.add_str(md).unwrap();
    let blocks: Vec<(u32, String, String)> = baseline.documents()[0]
        .blocks
        .iter()
        .map(|b| {
            (
                b.pre,
                b.block_type.as_str().to_string(),
                b.content.to_string(),
            )
        })
        .collect();
    let targets: Vec<&(u32, String, String)> = blocks
        .iter()
        .filter(|(_, t, _)| t == "list" || t == "table_cell")
        .collect();
    assert!(
        targets.len() >= 20,
        "the document should have plenty to edit"
    );

    for (pre, block_type, original) in targets {
        let dir = tempfile::tempdir().unwrap();
        let path = write_md(&dir, "doc.md", md);
        let mut store = DocumentStore::new();
        store.add_file(&path).unwrap();
        store
            .execute_sql_mut(&format!(
                "UPDATE blocks SET content = 'NEW' WHERE pre = {pre}"
            ))
            .unwrap_or_else(|e| panic!("{block_type} {original:?}: {e}"));

        let after: Vec<(String, String)> = store.documents()[0]
            .blocks
            .iter()
            .map(|b| (b.block_type.as_str().to_string(), b.content.to_string()))
            .collect();
        assert_eq!(
            after.len(),
            blocks.len(),
            "{block_type} {original:?}: block count changed\n{}",
            std::fs::read_to_string(&path).unwrap()
        );
        for (i, ((_, t, before), (t_after, c_after))) in blocks.iter().zip(&after).enumerate() {
            assert_eq!(
                t, t_after,
                "{block_type} {original:?}: block {i} changed type"
            );
            let expected = if blocks[i].0 == *pre {
                "NEW"
            } else {
                before.as_str()
            };
            assert_eq!(
                c_after,
                expected,
                "{block_type} {original:?}: block {i} is wrong\n{}",
                std::fs::read_to_string(&path).unwrap()
            );
        }
    }
}

/// Deleting any one block (that can be deleted on its own) removes exactly
/// that block: every other block keeps its type and content, so removing
/// lines never glues a paragraph to a list or two lists together.
#[test]
fn write_back_delete_of_any_single_block_removes_only_that_block() {
    let md = "---\ntitle: x\n---\n\n# Title\ntext right under the heading\n\nintro\n\n- one\n- two\n  - nested\n- three\n\n1. first\n2. second\n\n```rust\nfn f() {}\n```\n\n> quoted\n\nplain paragraph\n## Sub\n\n- last list\n\nTail\n";
    let mut baseline = DocumentStore::new();
    baseline.add_str(md).unwrap();
    let blocks: Vec<(u32, String, String)> = baseline.documents()[0]
        .blocks
        .iter()
        .map(|b| {
            (
                b.pre,
                b.block_type.as_str().to_string(),
                b.content.to_string(),
            )
        })
        .collect();

    let mut deleted = 0;

    for (i, (pre, block_type, content)) in blocks.iter().enumerate() {
        // A nested parent is only deletable together with its children.
        let has_children = baseline.documents()[0]
            .blocks
            .get(i + 1)
            .zip(baseline.documents()[0].blocks.get(i))
            .is_some_and(|(next, this)| {
                this.block_type.as_str() == "list"
                    && next.block_type.as_str() == "list"
                    && next.properties.get("level").and_then(|v| v.as_int())
                        > this.properties.get("level").and_then(|v| v.as_int())
            });
        if has_children {
            continue;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = write_md(&dir, "doc.md", md);
        let mut store = DocumentStore::new();
        store.add_file(&path).unwrap();
        store
            .execute_sql_mut(&format!("DELETE FROM blocks WHERE pre = {pre}"))
            .unwrap_or_else(|e| panic!("{block_type} {content:?}: {e}"));
        deleted += 1;

        let after: Vec<(String, String)> = store.documents()[0]
            .blocks
            .iter()
            .map(|b| (b.block_type.as_str().to_string(), b.content.to_string()))
            .collect();
        let expected: Vec<(String, String)> = blocks
            .iter()
            .enumerate()
            .filter(|(j, _)| j != &i)
            .map(|(_, (_, t, c))| (t.clone(), c.clone()))
            .collect();
        assert_eq!(
            after,
            expected,
            "deleting {block_type} {content:?} changed something else\n{}",
            std::fs::read_to_string(&path).unwrap()
        );
    }

    assert!(deleted >= 12, "only {deleted} blocks were exercised");
}

#[test]
fn write_back_refuses_a_file_edited_since_it_was_indexed() {
    let md = "# Title\n\nfirst\n\nsecond\n\n- item\n";
    for sql in [
        "UPDATE blocks SET content = 'x' WHERE content = 'first'",
        "DELETE FROM blocks WHERE content = 'first'",
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'new')",
        "UPDATE blocks SET content = 'x' WHERE content = 'item'",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = write_md(&dir, "doc.md", md);
        let mut store = DocumentStore::new();
        store.add_file(&path).unwrap();
        // The file gains a line above everything after it was indexed.
        let edited = format!("added above\n\n{md}");
        std::fs::write(&path, &edited).unwrap();
        let err = store.execute_sql_mut(sql).unwrap_err().to_string();
        assert!(err.contains("changed since it was indexed"), "{sql}: {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "{sql}");
    }
}

#[test]
fn write_back_works_on_a_store_read_back_from_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(
        &dir,
        "doc.md",
        "# T\n\nfirst\n\n- a\n\n| x | y |\n|---|---|\n| 1 | 2 |\n",
    );
    let db = dir.path().join("s.mq-db");
    let mut base = DocumentStore::new();
    base.add_file(&md_path).unwrap();
    base.save(&db).unwrap();

    // Like the CLI: open lazily, load everything, then write back. The blocks
    // decoded from the file must compare equal to a fresh parse.
    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    store.load_all_indexes().unwrap();
    for sql in [
        "UPDATE blocks SET content = 'one' WHERE content = 'first'",
        "UPDATE blocks SET content = 'b' WHERE content = 'a'",
        "UPDATE blocks SET content = '9' WHERE content = '2'",
    ] {
        store.execute_sql_mut(sql).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&md_path).unwrap(),
        "# T\n\none\n\n- b\n\n| x | y |\n|---|---|\n| 1 | 9 |\n"
    );
}

#[test]
fn write_back_keeps_crlf_line_endings() {
    let md =
        "# Title\r\n\r\nfirst\r\n\r\n- a\r\n- b\r\n\r\n| x | y |\r\n|---|---|\r\n| 1 | 2 |\r\n";
    let (out, _) = write_back(
        md,
        "UPDATE blocks SET content = 'edited' WHERE content = 'first'",
    );
    assert_eq!(out, md.replace("first", "edited"));
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'a'");
    assert_eq!(out, md.replace("- a\r\n", ""));
    let (out, _) = write_back(md, "UPDATE blocks SET content = '9' WHERE content = '2'");
    assert_eq!(out, md.replace("| 2 |", "| 9 |"));
    // A multi-line replacement (a code block) uses CRLF too.
    let (out, _) = write_back(
        md,
        "INSERT INTO blocks (document_id, block_type, content, lang) VALUES (0, 'code', 'let x = 1;\nlet y = 2;', 'rust')",
    );
    assert!(
        out.ends_with("```rust\r\nlet x = 1;\r\nlet y = 2;\r\n```\r\n"),
        "{out:?}"
    );
    assert!(
        !out.replace("\r\n", "").contains('\n'),
        "no bare line feeds: {out:?}"
    );
}

#[test]
fn write_back_refuses_mixed_line_endings_and_leaves_the_file_alone() {
    let md = "# Title\r\n\r\nfirst\n\nsecond\r\n";
    let (err, file) = write_back_err(
        md,
        "UPDATE blocks SET content = 'x' WHERE content = 'first'",
    );
    assert!(err.contains("mixes"), "{err}");
    assert_eq!(file, md);
}

#[test]
fn write_back_preserves_a_missing_final_newline_and_a_lone_blank_line() {
    let (out, _) = write_back(
        "# T\n\nbody",
        "UPDATE blocks SET content = 'x' WHERE content = 'body'",
    );
    assert_eq!(out, "# T\n\nx");
    let (out, _) = write_back(
        "# T\n\nbody\n\n\n",
        "UPDATE blocks SET content = 'x' WHERE content = 'body'",
    );
    assert_eq!(out, "# T\n\nx\n\n\n");
}

#[test]
fn write_back_statements_can_follow_one_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# T\n\none\n\ntwo\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    store
        .execute_sql_mut("UPDATE blocks SET content = '1' WHERE content = 'one'")
        .unwrap();
    store
        .execute_sql_mut("DELETE FROM blocks WHERE content = 'two'")
        .unwrap();
    store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'three')",
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# T\n\n1\n\nthree\n"
    );
}

#[cfg(unix)]
#[test]
fn write_back_over_several_files_is_all_or_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let a = write_md(&dir_a, "a.md", "# A\n\nshared\n");
    let b = write_md(&dir_b, "b.md", "# B\n\nshared\n");
    let mut store = DocumentStore::new();
    store.add_file(&a).unwrap();
    store.add_file(&b).unwrap();

    // The second file's directory refuses new files, so replacing it fails.
    std::fs::set_permissions(dir_b.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let result =
        store.execute_sql_mut("UPDATE blocks SET content = 'changed' WHERE content = 'shared'");
    std::fs::set_permissions(dir_b.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    if result.is_ok() {
        return; // running as root: directory permissions do not apply
    }

    assert_eq!(
        std::fs::read_to_string(&a).unwrap(),
        "# A\n\nshared\n",
        "rolled back"
    );
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "# B\n\nshared\n");
    // The store still agrees with the files.
    let still = store
        .execute_sql_mut("SELECT count(*) FROM blocks WHERE content = 'shared'")
        .unwrap();
    assert_eq!(still.text_rows()[0][0], "2");
}

#[rstest]
#[case::same_path_twice(false)]
#[cfg_attr(unix, case::symlink_alias(true))]
fn write_back_refuses_two_documents_sharing_one_file(#[case] via_symlink: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "a.md", "# A\n\nBody\n");
    let second = if via_symlink {
        #[cfg(unix)]
        {
            let link = dir.path().join("link.md");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            link
        }
        #[cfg(not(unix))]
        unreachable!()
    } else {
        path.clone()
    };
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    store.add_file(&second).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES \
             (0, 'paragraph', 'A'), (1, 'paragraph', 'B')",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("share the source file"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# A\n\nBody\n");
}

#[test]
fn write_back_failure_on_second_file_restores_first_file_and_store() {
    let dir = tempfile::tempdir().unwrap();
    let path_a = write_md(&dir, "a.md", "# A\n\nBodyA\n");
    let path_b = write_md(&dir, "b.md", "# B\n\nBodyB\n");
    let mut store = DocumentStore::new();
    store.add_file(&path_a).unwrap();
    store.add_file(&path_b).unwrap();
    // The second document's file disappears after indexing.
    std::fs::remove_file(&path_b).unwrap();

    let res = store.execute_sql_mut(
        "INSERT INTO blocks (document_id, block_type, content) VALUES \
         (0, 'paragraph', 'ExtraA'), (1, 'paragraph', 'ExtraB')",
    );
    assert!(res.is_err());
    assert_eq!(std::fs::read_to_string(&path_a).unwrap(), "# A\n\nBodyA\n");
    let out = store
        .execute_sql_mut("SELECT count(*) FROM blocks WHERE content = 'ExtraA'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "0");
}

#[cfg(unix)]
#[test]
fn write_back_in_an_unreadable_directory_fails_without_changing_the_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let path = sub.join("a.md");
    std::fs::write(&path, "# A\n\nBody\n").unwrap();
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o300)).unwrap();
    let res = store.execute_sql_mut("UPDATE blocks SET content = 'New' WHERE content = 'Body'");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();

    if res.is_ok() {
        return; // root ignores directory modes
    }

    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# A\n\nBody\n");
}

mod write_back_props {
    use crate::DocumentStore;
    use proptest::prelude::*;

    /// A document of distinct paragraphs, headings and list items.
    fn arb_doc() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(0u8..3, 1..8).prop_map(|kinds| {
            kinds
                .iter()
                .enumerate()
                .map(|(i, k)| match k {
                    0 => format!("para{i}x"),
                    1 => format!("# head{i}x"),
                    _ => format!("- item{i}x"),
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Updating one block rewrites exactly that block's text in the file,
        /// whatever the line endings or trailing newline, and the file stays
        /// in sync with the store (a second edit still works).
        #[test]
        fn update_touches_only_the_matched_block(
            blocks in arb_doc(),
            pick in any::<prop::sample::Index>(),
            crlf in any::<bool>(),
            trailing in any::<bool>(),
        ) {
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let mut text = blocks.join(&sep);
            if trailing { text.push_str(eol); }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            let i = pick.index(blocks.len());
            let target = &blocks[i];
            let visible = target.trim_start_matches(['#', '-', ' ']);
            let (prefix, _) = target.split_at(target.len() - visible.len());
            let sql = format!("UPDATE blocks SET content = 'NEW' WHERE content = '{visible}'");
            let out = store.execute_sql_mut(&sql).unwrap();
            prop_assert_eq!(&out.text_rows()[0][0], "1");

            let mut expected = blocks.clone();
            expected[i] = format!("{prefix}NEW");
            let mut want = expected.join(&sep);
            if trailing { want.push_str(eol); }
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), want);

            let again = store
                .execute_sql_mut("UPDATE blocks SET content = 'NEWER' WHERE content = 'NEW'")
                .unwrap();
            prop_assert_eq!(&again.text_rows()[0][0], "1");
        }

        /// Several blocks of one document updated in a single statement.
        #[test]
        fn multi_block_update_rewrites_each_matched_block(
            blocks in arb_doc(),
            mask in prop::collection::vec(any::<bool>(), 8),
            crlf in any::<bool>(),
        ) {
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let text = blocks.join(&sep) + eol;
            let chosen: Vec<usize> = (0..blocks.len()).filter(|i| mask[*i]).collect();
            prop_assume!(!chosen.is_empty());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            let mut expected = blocks.clone();
            let mut visibles = Vec::new();

            for &i in &chosen {
                let visible = blocks[i].trim_start_matches(['#', '-', ' ']).to_string();
                let prefix = &blocks[i][..blocks[i].len() - visible.len()];
                expected[i] = format!("{prefix}NEW");
                visibles.push(format!("'{visible}'"));
            }

            let sql = format!(
                "UPDATE blocks SET content = 'NEW' WHERE content IN ({})",
                visibles.join(", ")
            );
            let out = store.execute_sql_mut(&sql).unwrap();
            prop_assert_eq!(out.text_rows()[0][0].clone(), chosen.len().to_string());
            prop_assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                expected.join(&sep) + eol
            );
        }

        /// Deleting a paragraph leaves the other blocks as they were.
        #[test]
        fn delete_removes_only_the_paragraph(
            blocks in arb_doc(),
            pick in any::<prop::sample::Index>(),
            crlf in any::<bool>(),
            trailing in any::<bool>(),
        ) {
            let i = pick.index(blocks.len());
            prop_assume!(blocks[i].starts_with("para"));
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let mut text = blocks.join(&sep);
            if trailing { text.push_str(eol); }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            let sql = format!("DELETE FROM blocks WHERE content = '{}'", blocks[i]);
            store.execute_sql_mut(&sql).unwrap();

            let rest: Vec<&String> = blocks.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, b)| b).collect();
            let mut want = rest.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(&sep);
            if trailing && !rest.is_empty() { want.push_str(eol); }
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        }

        /// A paragraph inserted without an anchor lands at the end.
        #[test]
        fn insert_appends_a_paragraph(
            blocks in arb_doc(),
            crlf in any::<bool>(),
            trailing in any::<bool>(),
        ) {
            // A one-line file with no line break has no line ending to keep.
            prop_assume!(!(crlf && !trailing && blocks.len() == 1));
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let mut text = blocks.join(&sep);
            if trailing { text.push_str(eol); }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            store
                .execute_sql_mut(
                    "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'inserted')",
                )
                .unwrap();
            let mut want = format!("{}{sep}inserted", blocks.join(&sep));
            if trailing { want.push_str(eol); }
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        }

        /// A file edited behind the store's back is never written over.
        #[test]
        fn stale_files_are_refused(blocks in arb_doc(), extra in "[a-z]{1,6}") {
            let text = blocks.join("\n\n") + "\n";
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();
            let changed = format!("{extra}zz\n\n{text}");
            std::fs::write(&path, &changed).unwrap();
            let visible = blocks[0].trim_start_matches(['#', '-', ' ']).to_string();
            let sql = format!("UPDATE blocks SET content = 'NEW' WHERE content = '{visible}'");
            prop_assert!(store.execute_sql_mut(&sql).is_err());
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        }
    }
}

#[test]
fn write_back_transaction_without_commit_leaves_store_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let md = write_md(&dir, "doc.md", "# Old Title\n\nBody text\n");
    let path = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    store.add_file(&md).unwrap();
    store.save(&path).unwrap();
    drop(store);

    let mut store = DocumentStore::open(&path).unwrap();
    store.load_all_blocks().unwrap();
    store.execute_sql_mut("BEGIN").unwrap();
    let out = store
        .execute_sql_mut("UPDATE blocks SET content = 'New Title' WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");
    drop(store);
    assert_eq!(read(&md), "# Old Title\n\nBody text\n");

    let mut reopened = DocumentStore::load(&path)
        .unwrap()
        .into_in_memory()
        .unwrap();
    reopened.load_all_blocks().unwrap();
    assert!(
        reopened.documents()[0]
            .blocks
            .iter()
            .any(|b| &*b.content == "Old Title")
    );
}

#[rstest]
#[case(
    "replace(content, '90 days', '30 days')",
    "Rotate every 30 days, see [Error codes](errors.md) for *details*."
)]
#[case(
    "replace(content, 'Error codes', 'Errors')",
    "Rotate every 90 days, see [Errors](errors.md) for *details*."
)]
#[case(
    "replace(content, 'details', 'more')",
    "Rotate every 90 days, see [Error codes](errors.md) for *more*."
)]
#[case(
    "content || ' Thanks.'",
    "Rotate every 90 days, see [Error codes](errors.md) for *details*. Thanks."
)]
fn write_back_update_keeps_inline_markup_in_a_paragraph(#[case] set: &str, #[case] expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "doc.md",
        "# T\n\nRotate every 90 days, see [Error codes](errors.md) for *details*.\n",
    );
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(&format!(
            "UPDATE blocks SET content = {set} WHERE block_type = 'paragraph'"
        ))
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, format!("# T\n\n{expected}\n"));
}

#[test]
fn write_back_refuses_a_paragraph_change_it_cannot_place() {
    let dir = tempfile::tempdir().unwrap();
    let source = "# T\n\nSee [docs](d.md) now.\n";
    let path = write_md(&dir, "doc.md", source);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "UPDATE blocks SET content = 'Something else' WHERE block_type = 'paragraph'",
        )
        .unwrap_err();
    assert!(err.to_string().contains("DELETE it and INSERT"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
}

#[rstest]
#[case("DELETE FROM blocks WHERE nope IS NULL")]
#[case("DELETE FROM blocks b WHERE blocks.content IS NOT NULL")]
#[case("UPDATE blocks SET content = nope")]
#[case("UPDATE blocks SET content = 'x' WHERE nope IS DISTINCT FROM 1")]
fn write_back_rejects_a_misspelled_column(#[case] sql: &str) {
    let dir = tempfile::tempdir().unwrap();
    let text = "# Title\n\nBody text\n";
    let path = write_md(&dir, "doc.md", text);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let error = store.execute_sql_mut(sql).unwrap_err().to_string();
    assert!(error.contains("unknown column"), "{sql}: {error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{sql}");
}

#[rstest]
#[case::wraps_to_document_0(
    "(4294967296, 'paragraph', 'x', NULL, NULL)",
    "document_id is out of range"
)]
#[case::negative_document("(-1, 'paragraph', 'x', NULL, NULL)", "document_id is out of range")]
#[case::fraction(
    "(0.5, 'paragraph', 'x', NULL, NULL)",
    "document_id must be an integer"
)]
#[case::wraps_to_depth_2("(0, 'heading', 'x', 258, NULL)", "depth is out of range")]
#[case::wraps_after_title("(0, 'paragraph', 'x', NULL, 4294967297)", "after_pre is out of range")]
fn insert_rejects_a_number_it_would_have_to_truncate(#[case] row: &str, #[case] error: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, depth, after_pre) VALUES {row}"
        ))
        .unwrap_err();

    assert!(err.to_string().contains(error), "{err}");
    assert_eq!(read(&path), "# Title\n\nBody\n");
}
