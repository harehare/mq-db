//! An interrupted write-back is undone by the next process that opens the store.
//! Unlike the crash tests, this checks the real identity of the store file.
#![cfg(debug_assertions)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const OLD: &str = "# Old\n\nBody\n";
const NEW: &str = "# New\n\nBody\n";

fn mq_db(dir: &Path, args: &[&str], fail_commit: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mq-db"));
    cmd.current_dir(dir).args(args);

    if let Some(flag) = fail_commit {
        std::fs::write(flag, "").unwrap();
        cmd.env("MQ_DB_TEST_FAIL_COMMIT", flag);
    }

    cmd.output().unwrap()
}

/// A store whose write-back stopped after the file and before the commit.
fn interrupted() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("work");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("doc.md"), OLD).unwrap();
    let out = mq_db(&dir, &["index", "doc.md", "-o", "s.mq-db"], None);
    assert!(out.status.success(), "{out:?}");

    let update = "UPDATE blocks SET content = 'New' WHERE block_type = 'heading'";
    let args = ["sql", update, "--db", "s.mq-db", "--write-back"];
    let out = mq_db(&dir, &args, Some(&tmp.path().join("fail")));
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(read(&dir), NEW);
    assert!(dir.join("s.mq-db.undo").exists());
    (tmp, dir)
}

fn read(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("doc.md")).unwrap()
}

#[test]
fn the_next_process_puts_the_file_back() {
    let (_tmp, dir) = interrupted();
    let out = mq_db(&dir, &["index", "doc.md", "-o", "s.mq-db"], None);

    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 unchanged"));
    assert_eq!(read(&dir), OLD);
    assert!(!dir.join("s.mq-db.undo").exists());
}

#[test]
fn a_journal_that_came_with_a_copied_store_changes_no_file() {
    let (tmp, dir) = interrupted();
    let copy = tmp.path().join("copy");
    std::fs::create_dir(&copy).unwrap();

    for name in ["doc.md", "s.mq-db", "s.mq-db.undo"] {
        std::fs::copy(dir.join(name), copy.join(name)).unwrap();
    }

    let out = mq_db(&copy, &["index", "doc.md", "-o", "s.mq-db"], None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&copy), NEW);
    assert!(!copy.join("s.mq-db.undo").exists());
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_put_back_keeps_the_journal() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, dir) = interrupted();
    // The store stays writable while the file is not.
    let docs = tmp.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::rename(dir.join("doc.md"), docs.join("doc.md")).unwrap();
    std::os::unix::fs::symlink(docs.join("doc.md"), dir.join("doc.md")).unwrap();
    let mode = |m| std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(m)).unwrap();
    let create = ["sql", "CREATE TABLE t (a TEXT)", "--db", "s.mq-db"];

    mode(0o500);
    // Root ignores permissions.
    let writable = std::fs::write(docs.join("probe"), "").is_ok();
    let out = mq_db(&dir, &create, None);
    mode(0o700);

    if writable {
        return;
    }

    assert!(!out.status.success(), "{out:?}");
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(message.contains("cannot undo"), "{message}");
    assert_eq!(read(&dir), NEW);
    assert!(dir.join("s.mq-db.undo").exists());

    let out = mq_db(&dir, &create, None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), OLD);
    assert!(!dir.join("s.mq-db.undo").exists());
}

#[test]
fn opening_another_hard_link_puts_the_file_back() {
    let (_tmp, dir) = interrupted();
    std::fs::hard_link(dir.join("s.mq-db"), dir.join("alias.mq-db")).unwrap();
    // Belongs to no store here, so it must stay.
    let foreign = std::fs::read_to_string(dir.join("s.mq-db.undo"))
        .unwrap()
        .replace("\"store\":\"", "\"store\":\"x");
    std::fs::write(dir.join("a.undo"), foreign).unwrap();

    let create = ["sql", "CREATE TABLE t (a TEXT)", "--db", "alias.mq-db"];
    let out = mq_db(&dir, &create, None);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), OLD);
    assert!(!dir.join("s.mq-db.undo").exists());
    assert!(dir.join("a.undo").exists());
}
