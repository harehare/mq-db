use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mq-db"))
}

#[test]
fn export_refuses_to_overwrite_input_db() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "# A\n\ntext\n").unwrap();
    let db = dir.path().join("store.mq-db");
    let ok = bin()
        .args(["index"])
        .arg(&md)
        .arg("-o")
        .arg(&db)
        .status()
        .unwrap();
    assert!(ok.success());
    let before = std::fs::read(&db).unwrap();

    let link = dir.path().join("link.mq-db");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&db, &link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&db, &link).unwrap();
    let hard = dir.path().join("hard.mq-db");
    std::fs::hard_link(&db, &hard).unwrap();

    for out in [&db, &link, &hard] {
        let st = bin()
            .args(["export", "0", "-d"])
            .arg(&db)
            .arg("-o")
            .arg(out)
            .output()
            .unwrap();
        assert!(!st.status.success());
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }
}
