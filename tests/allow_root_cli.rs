//! `--allow-root` confines `COPY ... TO` and write-back.

use std::path::Path;
use std::process::{Command, Output};

fn mq_db(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mq-db"))
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap()
}

fn copy_to(cwd: &Path, target: &str) -> Output {
    let sql = format!("COPY (SELECT 1) TO '{target}'");
    mq_db(cwd, &["sql", &sql, "--allow-root", "in"])
}

fn assert_refused(out: &Output) {
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot write"), "{stderr}");
}

#[test]
fn copy_is_limited_to_the_allowed_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("in")).unwrap();

    assert!(copy_to(dir, "in/ok.csv").status.success());
    assert!(dir.join("in/ok.csv").exists());

    for target in ["out.csv", "in/../out.csv"] {
        assert_refused(&copy_to(dir, target));
    }

    assert!(!dir.join("out.csv").exists());

    let both = mq_db(
        dir,
        &[
            "sql",
            "COPY (SELECT 1) TO 'out.csv'",
            "--allow-root",
            "in",
            "--allow-root",
            ".",
        ],
    );
    assert!(both.status.success());
}

#[cfg(unix)]
#[test]
fn copy_does_not_follow_links_out_of_the_root() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("in")).unwrap();
    std::fs::create_dir(dir.join("out")).unwrap();
    std::fs::write(dir.join("out/kept.csv"), "keep").unwrap();
    symlink("../out/kept.csv", dir.join("in/file.csv")).unwrap();
    symlink("../out/new.csv", dir.join("in/dangling.csv")).unwrap();
    symlink("../out", dir.join("in/dir")).unwrap();

    for target in [
        "in/file.csv",
        "in/dangling.csv",
        "in/dangling.csv/",
        "in/dir/new.csv",
    ] {
        assert_refused(&copy_to(dir, target));
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out/kept.csv")).unwrap(),
        "keep"
    );
    assert!(!dir.join("out/new.csv").exists());
}

#[test]
fn write_back_is_limited_to_the_allowed_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("in")).unwrap();
    std::fs::write(dir.join("in/a.md"), "# A\n").unwrap();
    std::fs::write(dir.join("b.md"), "# B\n").unwrap();
    assert!(mq_db(dir, &["index", "in/a.md", "b.md"]).status.success());

    let update = "UPDATE blocks SET content = 'New' WHERE block_type = 'heading'";
    let args = ["sql", update, "--write-back", "--allow-root", "in"];
    // One file outside the root stops the whole statement.
    assert_refused(&mq_db(dir, &args));
    assert_eq!(
        std::fs::read_to_string(dir.join("in/a.md")).unwrap(),
        "# A\n"
    );
    assert_eq!(std::fs::read_to_string(dir.join("b.md")).unwrap(), "# B\n");

    let only_a = format!("{update} AND content = 'A'");
    let args = ["sql", &only_a, "--write-back", "--allow-root", "in"];
    assert!(mq_db(dir, &args).status.success());
    assert_eq!(
        std::fs::read_to_string(dir.join("in/a.md")).unwrap(),
        "# New\n"
    );
}

#[test]
fn missing_root_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let out = mq_db(tmp.path(), &["sql", "SELECT 1", "--allow-root", "nope"]);
    assert!(!out.status.success());
}

#[cfg(unix)]
#[test]
fn write_back_updates_hard_linked_file_without_touching_the_other_link() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("in")).unwrap();
    std::fs::create_dir(dir.join("backup")).unwrap();
    std::fs::write(dir.join("in/a.md"), "# A\n").unwrap();
    std::fs::hard_link(dir.join("in/a.md"), dir.join("backup/a.md")).unwrap();
    assert!(mq_db(dir, &["index", "in/a.md"]).status.success());

    let update = "UPDATE blocks SET content = 'New' WHERE block_type = 'heading'";
    let args = ["sql", update, "--write-back", "--allow-root", "in"];
    assert!(mq_db(dir, &args).status.success());
    assert_eq!(
        std::fs::read_to_string(dir.join("in/a.md")).unwrap(),
        "# New\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("backup/a.md")).unwrap(),
        "# A\n"
    );
}
