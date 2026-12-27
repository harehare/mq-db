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
