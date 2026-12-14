//! The backup, restore, check and log commands as a user runs them, with a
//! writable server producing the changes.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_mq-db");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn json(o: &Output) -> serde_json::Value {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stdout)))
}

struct Server {
    child: Child,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve(db: &Path) -> Server {
    let mut child = Command::new(BIN)
        .args(["serve", "--port", "0", "--writable", "--db"])
        .arg(db)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = serde_json::from_str::<serde_json::Value>(&line).unwrap()["addr"]
        .as_str()
        .unwrap()
        .to_owned();
    Server { child, addr }
}

fn call(addr: &str, method: &str, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    (
        out[9..12].parse().unwrap(),
        serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap_or_default(),
    )
}

fn put(addr: &str, path: &str, text: &str) {
    assert_eq!(
        call(
            addr,
            "PUT",
            "/documents",
            serde_json::json!({"path": path, "content": text})
        )
        .0,
        200
    );
}

fn documents(db: &Path) -> Vec<String> {
    let o = run(&[
        "sql",
        "SELECT path FROM documents ORDER BY path",
        "--format",
        "json",
        "--db",
        db.to_str().unwrap(),
    ]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap().to_owned())
        .collect()
}

#[cfg(unix)]
fn stop(mut s: Server) {
    let st = Command::new("kill")
        .args(["-TERM", &s.child.id().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(s.child.wait().unwrap().code(), Some(0));
}

/// No SIGTERM here, so dropping the server kills it.
#[cfg(not(unix))]
fn stop(s: Server) {
    drop(s);
}

fn make_store(dir: &Path) -> PathBuf {
    std::fs::write(dir.join("a.md"), "# hello\n").unwrap();
    let db = dir.join("s.mq-db");
    let o = Command::new(BIN)
        .current_dir(dir)
        .args(["index", "a.md", "--output"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    db
}

#[test]
fn back_up_a_running_server_then_restore_to_a_chosen_moment() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (dbs, bk) = (db.to_str().unwrap(), dir.path().join("backups"));
    let bks = bk.to_str().unwrap();

    let w = json(&run(&["wal", "enable", "--db", dbs]));
    assert!(w["timeline"].as_str().unwrap().len() == 16);

    let srv = serve(&db);
    put(&srv.addr, "one.md", "# One\n");
    // A base backup while the server holds the store open.
    let b = json(&run(&["backup", "--db", dbs, "--to", bks]));
    assert_eq!(b["backup"]["timeline"], w["timeline"]);
    std::thread::sleep(Duration::from_millis(30));
    put(&srv.addr, "two.md", "# Two\n");
    std::thread::sleep(Duration::from_millis(30));
    let between = {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        // Wall time as RFC 3339 through the same formatter the server logs with.
        mq_db::accesslog::format_timestamp(std::time::UNIX_EPOCH + Duration::from_millis(ms))
    };
    std::thread::sleep(Duration::from_millis(30));
    put(&srv.addr, "three.md", "# Three\n");
    assert_eq!(
        call(
            &srv.addr,
            "DELETE",
            "/documents?path=one.md",
            serde_json::Value::Null
        )
        .0,
        200
    );
    let a = json(&run(&["wal", "archive", "--db", dbs, "--to", bks]));
    assert_eq!(a[0]["commits"], 4);
    stop(srv);

    let l = json(&run(&["backups", "--from", bks]));
    assert_eq!(
        (
            l["bases"].as_array().unwrap().len(),
            l["logs"].as_array().unwrap().len()
        ),
        (1, 1)
    );

    let latest = dir.path().join("latest.mq-db");
    let r = json(&run(&[
        "restore",
        "--from",
        bks,
        "--output",
        latest.to_str().unwrap(),
    ]));
    assert_eq!(r["applied_commits"], 3, "the base already contains one.md");
    assert_eq!(documents(&latest), ["a.md", "three.md", "two.md"]);

    let at = dir.path().join("at.mq-db");
    let r = json(&run(&[
        "restore",
        "--from",
        bks,
        "--to-time",
        &between,
        "--output",
        at.to_str().unwrap(),
    ]));
    assert_eq!(r["applied_commits"], 1, "{r}");
    assert_eq!(
        documents(&at),
        ["a.md", "one.md", "two.md"],
        "as of just before three.md was added"
    );

    // A restored store is an ordinary store: check passes and it can be served again.
    assert!(
        run(&["check", "--db", at.to_str().unwrap()])
            .status
            .success()
    );
    let again = serve(&at);
    put(&again.addr, "four.md", "# Four\n");
    stop(again);
    assert_eq!(documents(&at), ["a.md", "four.md", "one.md", "two.md"]);

    // Restore will not overwrite and rejects bad times.
    assert!(
        !run(&["restore", "--from", bks, "--output", at.to_str().unwrap()])
            .status
            .success()
    );
    let bad = run(&[
        "restore",
        "--from",
        bks,
        "--to-time",
        "yesterday-ish",
        "--output",
        dir.path().join("x.mq-db").to_str().unwrap(),
    ]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("RFC 3339"));
}

#[test]
fn check_exits_nonzero_on_a_damaged_store_and_names_the_problem() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let ok = run(&["check", "--db", db.to_str().unwrap(), "--format", "json"]);
    let v = json(&ok);
    assert_eq!(
        (v["ok"].as_bool(), v["documents"].as_u64()),
        (Some(true), Some(1))
    );
    assert!(v["readable_formats"].as_array().unwrap().len() >= 2);

    let mut bytes = std::fs::read(&db).unwrap();
    let n = bytes.len();
    bytes[n - 8192 * 2 + 50] ^= 0xff;
    let bad = dir.path().join("bad.mq-db");
    std::fs::write(&bad, bytes).unwrap();
    let o = run(&["check", "--db", bad.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stdout).contains("PROBLEM"));
    assert_eq!(
        run(&[
            "check",
            "--db",
            dir.path().join("none.mq-db").to_str().unwrap()
        ])
        .status
        .code(),
        Some(1)
    );
}

#[test]
fn wal_status_and_the_migration_flags() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let dbs = db.to_str().unwrap();
    assert_eq!(
        json(&run(&["wal", "status", "--db", dbs]))["enabled"],
        false
    );
    json(&run(&["wal", "enable", "--db", dbs]));
    let s = json(&run(&["wal", "status", "--db", dbs]));
    assert_eq!(
        (s["enabled"].as_bool(), s["wal"]["state"].as_str()),
        (Some(true), Some("in_sync"))
    );
    // A second enable is refused, not silently replaced.
    assert!(!run(&["wal", "enable", "--db", dbs]).status.success());

    // The flags are accepted by any command; together they conflict.
    assert!(
        run(&["--no-migrate", "stats", "--db", dbs])
            .status
            .success()
    );
    assert!(run(&["--yes", "stats", "--db", dbs]).status.success());
    assert!(
        !run(&["--no-migrate", "--yes", "stats", "--db", dbs])
            .status
            .success()
    );
}
