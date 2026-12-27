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
    interrupted_with(false)
}

/// [`interrupted`], where a write-ahead log, if there is one, has the commit already.
fn interrupted_with(logged: bool) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("work");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("doc.md"), OLD).unwrap();
    let out = mq_db(&dir, &["index", "doc.md", "-o", "s.mq-db"], None);
    assert!(out.status.success(), "{out:?}");

    if logged {
        let store = mq_db::DocumentStore::open(dir.join("s.mq-db")).unwrap();
        store.enable_wal().unwrap();
    }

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

const CREATE: &str = "CREATE TABLE IF NOT EXISTS t (a TEXT)";

/// Links the store as `alias.mq-db`, beside it or in a directory of its own.
fn link(dir: &Path, elsewhere: bool) -> PathBuf {
    let to = if elsewhere {
        dir.parent().unwrap().join("elsewhere")
    } else {
        dir.to_path_buf()
    };
    std::fs::create_dir_all(&to).unwrap();
    let alias = to.join("alias.mq-db");
    std::fs::hard_link(dir.join("s.mq-db"), &alias).unwrap();
    alias
}

#[test]
fn opening_a_hard_link_in_another_directory_puts_the_file_back() {
    let (_tmp, dir) = interrupted();
    let alias = link(&dir, true);
    let args = ["sql", CREATE, "--db", alias.to_str().unwrap()];
    let out = mq_db(&dir, &args, None);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), OLD);
    assert!(!dir.join("s.mq-db.undo").exists());
}

#[test]
fn opening_a_renamed_store_puts_the_file_back() {
    let (_tmp, dir) = interrupted();
    std::fs::rename(dir.join("s.mq-db"), dir.join("moved.mq-db")).unwrap();
    let out = mq_db(&dir, &["sql", CREATE, "--db", "moved.mq-db"], None);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), OLD);
    assert!(!dir.join("s.mq-db.undo").exists());
}

/// Undoing the files would contradict the commit that the log still replays.
#[rstest::rstest]
fn a_hard_link_does_not_undo_a_commit_in_the_log(#[values(false, true)] elsewhere: bool) {
    let (_tmp, dir) = interrupted_with(true);
    let alias = link(&dir, elsewhere);
    let before = std::fs::read(&alias).unwrap();
    let args = ["sql", CREATE, "--db", alias.to_str().unwrap()];
    let out = mq_db(&dir, &args, None);

    assert!(!out.status.success(), "{out:?}");
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(message.contains("s.mq-db for writing first"), "{message}");
    assert_eq!(read(&dir), NEW);
    assert!(dir.join("s.mq-db.undo").exists());
    assert!(std::fs::read(&alias).unwrap() == before);

    let out = mq_db(&dir, &["index", "doc.md", "-o", "s.mq-db"], None);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 unchanged"));
    assert_eq!(read(&dir), NEW);
    assert!(!dir.join("s.mq-db.undo").exists());

    let out = mq_db(&dir, &args, None);
    assert!(out.status.success(), "{out:?}");
}

/// Whether `bytes` have the journal's name as a note stores it: UTF-16 on Windows.
fn noted(bytes: &[u8]) -> bool {
    let name = "s.mq-db.undo";
    let name: Vec<u8> = if cfg!(windows) {
        name.encode_utf16().flat_map(u16::to_le_bytes).collect()
    } else {
        name.into()
    };
    bytes.windows(name.len()).any(|w| w == name)
}

/// The note is past the committed pages, which must stay valid.
#[test]
fn an_interrupted_write_back_leaves_a_sound_store() {
    let (_tmp, dir) = interrupted();
    let out = mq_db(&dir, &["check", "--db", "s.mq-db"], None);
    assert!(out.status.success(), "{out:?}");

    let bytes = || std::fs::read(dir.join("s.mq-db")).unwrap();
    let before = bytes();
    assert!(noted(&before[before.len() - PAGE..]));
    assert!(!noted(&before[..before.len() - PAGE]));

    let out = mq_db(&dir, &["index", "doc.md", "-o", "s.mq-db"], None);
    assert!(out.status.success(), "{out:?}");
    assert!(!noted(&bytes()));
}

#[test]
fn a_finished_write_back_leaves_no_note() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("doc.md"), OLD).unwrap();
    let update = "UPDATE blocks SET content = 'New' WHERE block_type = 'heading'";

    for args in [
        &["index", "doc.md", "-o", "s.mq-db"][..],
        &["sql", update, "--db", "s.mq-db", "--write-back"],
    ] {
        let out = mq_db(tmp.path(), args, None);
        assert!(out.status.success(), "{out:?}");
    }

    assert_eq!(read(tmp.path()), NEW);
    let bytes = std::fs::read(tmp.path().join("s.mq-db")).unwrap();
    assert!(!noted(&bytes));
}

const PAGE: usize = 8192;

/// Overwrites half of the superblock that the interrupted commit was to replace.
fn tear_superblock(db: &Path, half: usize) {
    let mut bytes = std::fs::read(db).unwrap();
    let generation = |page: usize| {
        let at = page * PAGE + 16 + 4;
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    };
    let older = if generation(1) < generation(2) { 1 } else { 2 };
    let start = older * PAGE + half * PAGE / 2;
    bytes[start..start + PAGE / 2].fill(0xa5);
    std::fs::write(db, bytes).unwrap();
}

#[rstest::rstest]
fn a_torn_commit_does_not_lose_the_journal(#[values(0, 1)] half: usize) {
    let (_tmp, dir) = interrupted();
    tear_superblock(&dir.join("s.mq-db"), half);
    std::fs::rename(dir.join("s.mq-db"), dir.join("moved.mq-db")).unwrap();
    let out = mq_db(&dir, &["sql", CREATE, "--db", "moved.mq-db"], None);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), OLD);
    assert!(!dir.join("s.mq-db.undo").exists());
}

#[test]
fn a_store_renamed_in_a_moved_directory_puts_the_file_back() {
    let (tmp, dir) = interrupted();
    let moved = tmp.path().join("moved");
    std::fs::rename(&dir, &moved).unwrap();
    std::fs::rename(moved.join("s.mq-db"), moved.join("t.mq-db")).unwrap();
    let out = mq_db(&moved, &["sql", CREATE, "--db", "t.mq-db"], None);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&moved), OLD);
    assert!(!moved.join("s.mq-db.undo").exists());
}

/// Copies only the store, whose note still leads to the journal of the original.
#[cfg(unix)]
fn copy_store(tmp: &Path, dir: &Path) -> PathBuf {
    let copy = tmp.join("copy.mq-db");
    std::fs::copy(dir.join("s.mq-db"), &copy).unwrap();
    copy
}

#[cfg(unix)]
#[test]
fn a_copied_store_does_not_read_the_journal_of_the_original() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, dir) = interrupted();
    let copy = copy_store(tmp.path(), &dir);
    let journal = dir.join("s.mq-db.undo");
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o000)).unwrap();
    let args = ["sql", CREATE, "--db", copy.to_str().unwrap()];
    let out = mq_db(&dir, &args, None);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), NEW);
    assert!(journal.exists());

    // Root ignores permissions.
    if std::fs::read(&journal).is_ok() {
        return;
    }

    // The store it belongs to needs it, whatever its name.
    std::fs::rename(dir.join("s.mq-db"), dir.join("moved.mq-db")).unwrap();
    let out = mq_db(&dir, &["sql", CREATE, "--db", "moved.mq-db"], None);
    assert!(!out.status.success(), "{out:?}");
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(message.contains("cannot read"), "{message}");
}

/// Opening a pipe for reading would wait for a writer.
#[cfg(unix)]
#[rstest::rstest]
fn a_pipe_in_place_of_the_journal_does_not_block(#[values(false, true)] copied: bool) {
    let (tmp, dir) = interrupted();
    let journal = dir.join("s.mq-db.undo");
    std::fs::remove_file(&journal).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&journal)
            .status()
            .unwrap()
            .success()
    );
    let db = if copied {
        copy_store(tmp.path(), &dir)
    } else {
        let db = dir.join("moved.mq-db");
        std::fs::rename(dir.join("s.mq-db"), &db).unwrap();
        db
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_mq-db"))
        .args(["sql", CREATE, "--db"])
        .arg(db)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();

    for _ in 0..300 {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            assert_eq!(read(&dir), NEW);
            return;
        }

        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    child.kill().unwrap();
    child.wait().unwrap();
    panic!("opening the store blocked");
}

/// Other systems may refuse such a file name.
#[cfg(target_os = "linux")]
#[test]
fn a_store_whose_name_is_not_utf8_is_recovered_after_a_rename() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("work");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("doc.md"), OLD).unwrap();
    let name = std::ffi::OsStr::from_bytes(b"s\xff.mq-db");
    let run = |args: &[&str], db: &std::ffi::OsStr, fail: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mq-db"));
        cmd.current_dir(&dir).args(args).arg(db);

        if let Some(flag) = fail {
            std::fs::write(flag, "").unwrap();
            cmd.env("MQ_DB_TEST_FAIL_COMMIT", flag);
        }

        cmd.output().unwrap()
    };
    let out = run(&["index", "doc.md", "-o"], name, None);
    assert!(out.status.success(), "{out:?}");

    let update = "UPDATE blocks SET content = 'New' WHERE block_type = 'heading'";
    let fail = tmp.path().join("fail");
    let out = run(&["sql", update, "--write-back", "--db"], name, Some(&fail));
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(read(&dir), NEW);

    std::fs::rename(dir.join(name), dir.join("moved.mq-db")).unwrap();
    let out = run(&["sql", CREATE, "--db"], "moved.mq-db".as_ref(), None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(&dir), OLD);
}
