//! Process-level checks of `mq-db serve`: the listening line, health/version
//! endpoints, environment configuration and graceful shutdown.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_mq-db");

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

fn make_store(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::write(dir.join("a.md"), "# hello\n\ntext\n").unwrap();
    let db = dir.join("s.mq-db");
    let st = Command::new(BIN)
        .current_dir(dir)
        .args(["index", "a.md", "--output"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
    db
}

fn start(db: &std::path::Path, configure: impl FnOnce(&mut Command)) -> Server {
    let mut cmd = Command::new(BIN);
    cmd.arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure(&mut cmd);
    let cmd_has_tls = cmd.get_args().any(|a| a == "--tls-cert");
    cmd.env("MQ_DB_DB", db);
    let mut child = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).expect("first stdout line is JSON");
    assert_eq!(v["event"], "listening");
    assert_eq!(v["tls"], cmd_has_tls);
    Server {
        child,
        addr: v["addr"].as_str().unwrap().to_owned(),
    }
}

fn get(addr: &str, path: &str, key: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = key.map(|k| format!("Api-Key: {k}\r\n")).unwrap_or_default();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    (code, out.split("\r\n\r\n").nth(1).unwrap_or("").to_owned())
}

fn post_sql(addr: &str, sql: &str) -> (u16, serde_json::Value) {
    post_json(addr, "/sql", &serde_json::json!({ "query": sql }))
}

fn post_json(addr: &str, route: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
    let body = body.to_string();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST {route} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    let body = out.split("\r\n\r\n").nth(1).unwrap_or("");
    (
        code,
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    )
}

fn stop(srv: &mut Server) {
    stop_child(&mut srv.child);
}

#[cfg(unix)]
fn stop_child(child: &mut Child) {
    term(child);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

/// No SIGTERM here, so kill: a graceful stop is only tested on Unix.
#[cfg(not(unix))]
fn stop_child(child: &mut Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(unix)]
fn term(child: &Child) {
    let st = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn port_zero_reports_the_real_port_and_probes_need_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]).env("MQ_DB_API_KEY", "secret");
    });
    assert!(!srv.addr.ends_with(":0"), "{}", srv.addr);

    assert_eq!(get(&srv.addr, "/health/live", None).0, 200);
    let (code, body) = get(&srv.addr, "/health/ready", None);
    assert_eq!((code, body.contains("ready")), (200, true));

    // Everything else still needs the key.
    assert_eq!(get(&srv.addr, "/version", None).0, 401);
    assert_eq!(get(&srv.addr, "/health", None).0, 401);
    let (code, body) = get(&srv.addr, "/version", Some("secret"));
    assert_eq!(code, 200);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["documents"], 1);
    assert!(v["store_bytes"].as_u64().unwrap() > 0);
    assert!(v["store_format"].as_u64().unwrap() > 0);
}

#[test]
fn every_serve_option_can_come_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    // No arguments at all besides `serve`: db, host and port come from MQ_DB_*.
    let srv = start(&db, |c| {
        c.env("MQ_DB_HOST", "127.0.0.1")
            .env("MQ_DB_PORT", "0")
            .env("MQ_DB_TIMEOUT", "5");
    });
    assert_eq!(get(&srv.addr, "/health/live", None).0, 200);
}

#[cfg(unix)]
#[test]
fn sigterm_stops_cleanly_with_status_zero() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    term(&srv.child);
    let t = Instant::now();
    let st = loop {
        if let Some(st) = srv.child.try_wait().unwrap() {
            break st;
        }

        assert!(t.elapsed() < Duration::from_secs(10), "did not stop");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(st.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn a_running_request_finishes_before_the_process_exits() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--shutdown-timeout", "10"]);
    });
    // An open connection that has sent half a request is "in flight": the
    // server must wait for it rather than cut it off.
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(b"GET /health/live HTTP/1.1\r\nHost: localhost\r\n")
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    term(&srv.child);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        srv.child.try_wait().unwrap().is_none(),
        "exited with a request still running"
    );
    s.write_all(b"Connection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    let st = srv.child.wait().unwrap();
    assert_eq!(st.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn requests_that_outlast_the_grace_period_make_it_exit_with_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--shutdown-timeout", "1"]);
    });
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.write_all(b"GET /health/live HTTP/1.1\r\nHost: localhost\r\n")
        .unwrap(); // never finished
    std::thread::sleep(Duration::from_millis(200));
    term(&srv.child);
    let t = Instant::now();
    let st = loop {
        if let Some(st) = srv.child.try_wait().unwrap() {
            break st;
        }

        assert!(t.elapsed() < Duration::from_secs(10), "did not give up");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(st.code(), Some(1));
    assert!(
        t.elapsed() >= Duration::from_millis(800),
        "gave up before the grace period"
    );
}

#[test]
fn a_server_without_writable_refuses_every_kind_of_change() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    for sql in [
        "CREATE TABLE t (id INTEGER)",
        "INSERT INTO t VALUES (1)",
        "UPDATE t SET id = 2",
        "DELETE FROM t",
        "DROP TABLE t",
        "CREATE VIEW v AS SELECT 1",
        "DETACH x",
    ] {
        let (code, body) = post_sql(&srv.addr, sql);
        assert_eq!(code, 403, "{sql}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("--writable"),
            "{sql}"
        );
    }
    // Reads still work, including EXPLAIN / SHOW / DESC.
    for sql in [
        "SELECT count(*) AS n FROM documents",
        "SHOW TABLES",
        "DESC blocks",
    ] {
        assert_eq!(post_sql(&srv.addr, sql).0, 200, "{sql}");
    }
}

#[test]
fn writable_changes_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    assert_eq!(
        post_sql(&srv.addr, "CREATE TABLE notes (id INTEGER, body TEXT)").0,
        200
    );
    assert_eq!(
        post_sql(&srv.addr, "INSERT INTO notes VALUES (1, 'one'), (2, 'two')").0,
        200
    );
    assert_eq!(post_sql(&srv.addr, "DELETE FROM notes WHERE id = 1").0, 200);
    let (code, rows) = post_sql(&srv.addr, "SELECT body FROM notes");
    assert_eq!((code, rows[0]["body"].as_str()), (200, Some("two")));
    stop(&mut srv);

    // A new process, read-only this time, sees exactly what was committed.
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    let (code, rows) = post_sql(&srv.addr, "SELECT id, body FROM notes");
    assert_eq!(code, 200, "{rows}");
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["body"], "two");
}

#[test]
fn a_writable_server_holds_the_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let _srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    // Another writer on the same file is refused while it runs.
    let out = Command::new(BIN)
        .args(["serve", "--port", "0", "--writable", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already open"));
}

fn send(
    addr: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    let text = out.split("\r\n\r\n").nth(1).unwrap_or("");
    (
        code,
        serde_json::from_str(text).unwrap_or(serde_json::Value::Null),
    )
}

fn put_doc(addr: &str, path: &str, content: &str) -> (u16, serde_json::Value) {
    send(
        addr,
        "PUT",
        "/documents",
        Some(serde_json::json!({"path": path, "content": content})),
    )
}

fn paths_in(addr: &str) -> Vec<String> {
    let (code, rows) = post_sql(addr, "SELECT path FROM documents ORDER BY path");
    assert_eq!(code, 200, "{rows}");
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap().replace('\\', "/"))
        .collect()
}

#[test]
fn documents_can_be_added_replaced_and_removed_and_are_searchable_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let (code, body) = put_doc(&srv.addr, "notes/one.md", "# Zebra crossing\n\nstripes\n");
    assert_eq!(
        (code, body["created"].as_bool()),
        (200, Some(true)),
        "{body}"
    );
    let id = body["document_id"].clone();
    assert_eq!(paths_in(&srv.addr), ["a.md", "notes/one.md"]);

    // Visible to blocks right away, not after a restart.
    let (_, rows) = post_sql(
        &srv.addr,
        "SELECT count(*) AS n FROM blocks WHERE content LIKE '%Zebra%'",
    );
    assert_eq!(rows[0]["n"], 1, "{rows}");

    // Same path again replaces in place: same id, new content.
    let (code, body) = put_doc(&srv.addr, "notes/one.md", "# Giraffe\n");
    assert_eq!(
        (code, body["created"].as_bool(), &body["document_id"]),
        (200, Some(false), &id)
    );
    let (_, rows) = post_sql(
        &srv.addr,
        "SELECT count(*) AS n FROM blocks WHERE content LIKE '%Zebra%'",
    );
    assert_eq!(rows[0]["n"], 0, "{rows}");
    assert_eq!(paths_in(&srv.addr).len(), 2);

    assert_eq!(
        send(&srv.addr, "DELETE", "/documents?path=notes/one.md", None).0,
        200
    );
    assert_eq!(
        send(&srv.addr, "DELETE", "/documents?path=notes/one.md", None).0,
        404
    );
    assert_eq!(paths_in(&srv.addr), ["a.md"]);

    // Durable: add one more, restart read-only, it is there.
    put_doc(&srv.addr, "kept.md", "# Kept\n");
    stop(&mut srv);
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    assert_eq!(paths_in(&srv.addr), ["a.md", "kept.md"]);
}

#[test]
fn document_writes_need_writable_and_a_plain_relative_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let ro = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    assert_eq!(put_doc(&ro.addr, "x.md", "# x\n").0, 403);
    assert_eq!(
        send(&ro.addr, "DELETE", "/documents?path=a.md", None).0,
        403
    );
    drop(ro);

    let rw = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    for bad in [
        "",
        "/etc/passwd",
        "../x.md",
        "a/../b.md",
        "a//b.md",
        "./a.md",
        "a\\b.md",
        "a\u{0}b.md",
    ] {
        let (code, body) = put_doc(&rw.addr, bad, "# x\n");
        assert_eq!(code, 400, "{bad:?}: {body}");
    }
    assert_eq!(paths_in(&rw.addr), ["a.md"]);
}

#[test]
fn reads_keep_working_while_documents_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let addr = srv.addr.clone();
    let reader = std::thread::spawn(move || {
        let mut worst = Duration::ZERO;

        for _ in 0..200 {
            let t = Instant::now();
            assert_eq!(
                post_sql(&addr, "SELECT count(*) AS n FROM documents").0,
                200
            );
            worst = worst.max(t.elapsed());
        }

        worst
    });
    for i in 0..50 {
        assert_eq!(
            put_doc(
                &srv.addr,
                &format!("d/{i}.md"),
                &format!("# Doc {i}\n\ntext {i}\n")
            )
            .0,
            200
        );
    }

    let worst = reader.join().unwrap();
    assert_eq!(paths_in(&srv.addr).len(), 51);
    eprintln!("slowest read while writing: {worst:?}");
    assert!(worst < Duration::from_secs(2), "{worst:?}");
}

fn metrics_text(addr: &str, key: Option<&str>) -> (u16, String) {
    get(addr, "/metrics", key)
}

fn series(text: &str, name: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(' ')))
        .unwrap_or_else(|| panic!("no series {name}\n{text}"))
        .parse()
        .unwrap()
}

#[test]
fn metrics_count_requests_by_route_and_status_and_need_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"])
            .env("MQ_DB_API_KEY", "secret");
    });
    // Not public: the key is required.
    assert_eq!(metrics_text(&srv.addr, None).0, 401);

    let sql = |q: &str| {
        let body = serde_json::json!({ "query": q }).to_string();
        let mut s = TcpStream::connect(&srv.addr).unwrap();
        write!(
            s,
            "POST /sql HTTP/1.1\r\nHost: localhost\r\nApi-Key: secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out[9..12].parse::<u16>().unwrap()
    };
    assert_eq!(sql("SELECT 1 AS n"), 200);
    assert_eq!(sql("SELECT 1 AS n"), 200);
    assert_eq!(sql("SELEC nonsense"), 400);

    let (code, text) = metrics_text(&srv.addr, Some("secret"));
    assert_eq!(code, 200);
    assert_eq!(
        series(&text, "mqdb_requests_total{route=\"sql\",status=\"200\"}"),
        2.0
    );
    assert_eq!(
        series(&text, "mqdb_requests_total{route=\"sql\",status=\"400\"}"),
        1.0
    );
    // The refused scrape above was counted too, under its own route.
    assert_eq!(
        series(
            &text,
            "mqdb_requests_total{route=\"metrics\",status=\"401\"}"
        ),
        1.0
    );
    assert_eq!(
        series(&text, "mqdb_request_duration_seconds_count{route=\"sql\"}"),
        3.0
    );
    assert_eq!(series(&text, "mqdb_documents"), 1.0);
    assert_eq!(series(&text, "mqdb_writable"), 1.0);
    assert!(series(&text, "mqdb_store_bytes") > 0.0);
    // Only this scrape is running.
    assert_eq!(series(&text, "mqdb_inflight_requests"), 1.0);
    // No SQL text or client address leaks into labels.
    assert!(
        !text.contains("SELECT") && !text.contains("127.0.0.1"),
        "{text}"
    );
}

#[test]
fn metrics_report_query_types_zone_maps_and_the_doc_cache() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    let q = "SELECT content FROM blocks WHERE lang = 'rust'";
    let pruned = "mqdb_zone_map_documents_pruned_total";
    assert_eq!(series(&metrics_text(&srv.addr, None).1, pruned), 0.0);
    // The only document has no rust code.
    assert_eq!(post_sql(&srv.addr, q).0, 200);

    for _ in 0..2 {
        assert_eq!(post_sql(&srv.addr, "SELECT content FROM blocks").0, 200);
    }

    let text = metrics_text(&srv.addr, None).1;
    assert_eq!(series(&text, pruned), 1.0);
    assert_eq!(series(&text, "mqdb_zone_map_documents_checked_total"), 1.0);
    assert_eq!(series(&text, "mqdb_doc_cache_misses_total"), 1.0);
    assert_eq!(series(&text, "mqdb_doc_cache_hits_total"), 1.0);
    assert_eq!(
        series(&text, "mqdb_query_duration_seconds_count{type=\"select\"}"),
        3.0
    );
    for quantile in ["0.5", "0.95"] {
        let name =
            format!("mqdb_query_duration_seconds{{type=\"select\",quantile=\"{quantile}\"}}");
        assert!(series(&text, &name) > 0.0);
    }
}

#[test]
fn metrics_report_wal_commits_and_fsyncs() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let st = Command::new(BIN)
        .args(["wal", "enable", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(st.status.success());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    assert_eq!(put_doc(&srv.addr, "b.md", "# B\n").0, 200);

    let text = metrics_text(&srv.addr, None).1;
    for name in [
        "mqdb_wal_commit_duration_seconds",
        "mqdb_fsync_duration_seconds",
    ] {
        assert!(series(&text, &format!("{name}_count")) >= 1.0);
        assert!(series(&text, &format!("{name}_sum")) > 0.0);
    }
}

#[test]
fn stats_can_print_json() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let out = Command::new(BIN)
        .args(["stats", "--format", "json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["documents"], 1);
    assert!(v["blocks"].as_u64().unwrap() >= 2);
    assert!(v["store_bytes"].as_u64().unwrap() > 0);
    assert!(v["store_format"].as_u64().unwrap() > 0);
    assert!(
        v["block_types"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["type"] == "heading" || t["type"].is_string())
    );
    assert!(v["code_languages"].as_array().unwrap().is_empty());
    // The default stays the human table.
    let t = Command::new(BIN)
        .args(["stats", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&t.stdout).contains("Documents"));
}

/// Starts a server with stderr captured and returns the lines it printed
/// after it is stopped.
fn run_logged(
    db: &std::path::Path,
    extra: &[&str],
    drive: impl FnOnce(&str),
) -> Vec<serde_json::Value> {
    let mut cmd = Command::new(BIN);
    cmd.args(["serve", "--port", "0"])
        .args(extra)
        .env("MQ_DB_DB", db);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let addr = serde_json::from_str::<serde_json::Value>(&line).unwrap()["addr"]
        .as_str()
        .unwrap()
        .to_owned();
    drive(&addr);
    stop_child(&mut child);
    let o = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&o.stderr)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[test]
fn json_request_logs_carry_the_trace_id_and_never_the_sql() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let lines = run_logged(&db, &["--log-format", "json"], |addr| {
        let body = r#"{"query":"SELECT 'top-secret-literal' AS x"}"#;
        let mut s = TcpStream::connect(addr).unwrap();
        write!(
            s,
            "POST /sql HTTP/1.1\r\nHost: localhost\r\ntraceparent: 00-{trace}-00f067aa0ba902b7-01\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut o = String::new();
        s.read_to_string(&mut o).unwrap();
        assert!(o.starts_with("HTTP/1.1 200"), "{o}");
        get(addr, "/health/live", None);
        // A malformed header is ignored, not an error.
        let mut s = TcpStream::connect(addr).unwrap();
        write!(
            s,
            "GET /version HTTP/1.1\r\nHost: localhost\r\ntraceparent: nope\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut o = String::new();
        s.read_to_string(&mut o).unwrap();
        assert!(o.starts_with("HTTP/1.1 200"));
    });
    let reqs: Vec<_> = lines.iter().filter(|l| l["msg"] == "request").collect();
    assert_eq!(reqs.len(), 3, "{lines:?}");
    let sql = reqs.iter().find(|l| l["route"] == "sql").unwrap();
    assert_eq!(
        (sql["status"].as_u64(), sql["trace_id"].as_str()),
        (Some(200), Some(trace))
    );
    assert_eq!(sql["parent_span_id"], "00f067aa0ba902b7");
    assert!(sql["duration_ms"].as_f64().unwrap() >= 0.0);
    assert!(sql["ts"].as_str().unwrap().ends_with('Z'));
    assert!(
        reqs.iter()
            .filter(|l| l["route"] != "sql")
            .all(|l| l.get("trace_id").is_none())
    );
    assert!(!format!("{lines:?}").contains("top-secret-literal"));
}

#[test]
fn a_failing_statement_is_logged_without_its_sql() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let lines = run_logged(&db, &["--log-format", "json"], |addr| {
        let (code, _) = post_sql(addr, "SELECT 'failing-literal' FROM no_such_table");
        assert_eq!(code, 400);
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = lines[0].to_string();
    assert!(
        !line.contains("failing-literal") && !line.contains("no_such_table"),
        "{line}"
    );
}

#[test]
fn auth_failures_are_logged_with_their_reason_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (reader, e_reader) = new_key("reader", "read");
    let (old, mut e_old) = new_key("old", "read");
    e_old["expires_at"] = "2020-01-01T00:00:00Z".into();
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&e_reader, &e_old]);
    let args = [
        "--log-format",
        "json",
        "--api-key",
        "root-key-0123456789",
        "--keys-file",
        keys.to_str().unwrap(),
    ];
    let mut metrics = String::new();
    let lines = run_logged(&db, &args, |addr| {
        let status = |key, path| send_as(addr, key, "GET", path, None).0;
        assert_eq!(status(None, "/version"), 401);
        assert_eq!(status(Some("not-a-key"), "/version"), 401);
        assert_eq!(status(Some(old.as_str()), "/version"), 401);
        assert_eq!(status(Some(reader.as_str()), "/version"), 403);
        metrics = metrics_text(addr, Some("root-key-0123456789")).1;
    });
    let refused: Vec<_> = lines
        .iter()
        .filter(|l| l["route"] == "version")
        .map(|l| (l["reason"].as_str(), l["missing_scope"].as_str()))
        .collect();
    assert_eq!(
        refused,
        [
            (Some("missing_credentials"), None),
            (Some("invalid_credentials"), None),
            (Some("expired_key"), None),
            (Some("insufficient_scope"), Some("metrics")),
        ]
    );
    for reason in refused.iter().filter_map(|r| r.0) {
        let name = format!("mqdb_auth_failures_total{{reason=\"{reason}\"}}");
        assert_eq!(series(&metrics, &name), 1.0, "{reason}");
    }

    assert!(!format!("{lines:?}").contains("not-a-key"));
}

fn help(args: &[&str], env: &[(&str, &str)]) -> String {
    let out = Command::new(BIN)
        .args(args)
        .arg("--help")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn serve_help_does_not_print_secrets_from_the_environment() {
    let text = help(
        &["serve"],
        &[
            ("MQ_DB_API_KEY", "help-api-secret"),
            ("MQ_DB_READ_API_KEY", "help-read-secret"),
            ("MQ_DB_BASIC_AUTH", "user:help-password"),
        ],
    );
    assert!(text.contains("MQ_DB_API_KEY"), "{text}");

    for secret in ["help-api-secret", "help-read-secret", "help-password"] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[cfg(feature = "embed")]
#[test]
fn embedding_help_does_not_print_the_endpoint_from_the_environment() {
    for command in ["embed", "find"] {
        let text = help(
            &[command],
            &[("MQ_DB_EMBED_ENDPOINT", "https://u:help-password@host/v1")],
        );
        assert!(text.contains("MQ_DB_EMBED_ENDPOINT"), "{text}");
        assert!(!text.contains("help-password"), "{text}");
    }
}

#[test]
fn without_log_format_nothing_is_logged_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let lines = run_logged(&db, &[], |addr| {
        assert_eq!(post_sql(addr, "SELECT 1 AS n").0, 200);
    });
    assert!(lines.is_empty(), "{lines:?}");
}

#[test]
fn slow_queries_are_logged_even_without_log_format() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    // 0 ms: every query counts as slow; health probes are never "queries".
    let lines = run_logged(&db, &["--slow-query-ms", "0"], |addr| {
        assert_eq!(post_sql(addr, "SELECT 'slow-literal' AS n").0, 200);
        get(addr, "/health/live", None);
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(!lines[0].to_string().contains("slow-literal"));
    assert_eq!(
        (
            lines[0]["msg"].as_str(),
            lines[0]["level"].as_str(),
            lines[0]["route"].as_str()
        ),
        (Some("slow query"), Some("warn"), Some("sql"))
    );
}

#[cfg(unix)]
#[test]
fn a_tls_server_that_ran_longer_than_the_grace_period_still_stops_with_zero() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
    let made = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-keyout",
        ])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .output();
    let Ok(made) = made else {
        eprintln!("skipped: openssl is not installed");
        return;
    };
    assert!(made.status.success());
    let db = make_store(dir.path());
    let mut child = Command::new(BIN)
        .args([
            "serve",
            "--port",
            "0",
            "--shutdown-timeout",
            "1",
            "--tls-cert",
        ])
        .arg(&cert)
        .arg("--tls-key")
        .arg(&key)
        .env("MQ_DB_DB", &db)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line).unwrap()["tls"],
        true
    );
    // Longer than the grace period: the exit status must not depend on uptime.
    std::thread::sleep(Duration::from_millis(1500));
    term(&child);
    let t = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }

        assert!(t.elapsed() < Duration::from_secs(10), "did not stop");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(st.code(), Some(0));
}

fn send_as(
    addr: &str,
    key: Option<&str>,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let auth = key
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    let text = out.split("\r\n\r\n").nth(1).unwrap_or("");
    (
        code,
        serde_json::from_str(text).unwrap_or(serde_json::Value::Null),
    )
}

#[test]
fn a_read_key_can_read_and_never_change_anything() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args([
            "--port",
            "0",
            "--writable",
            "--api-key",
            "full-key",
            "--read-api-key",
            "read-key",
        ]);
    });
    let a = srv.addr.as_str();
    let sql = |key: Option<&str>, q: &str| {
        send_as(
            a,
            key,
            "POST",
            "/sql",
            Some(serde_json::json!({ "query": q })),
        )
    };

    assert_eq!(
        sql(Some("full-key"), "CREATE TABLE notes (n INTEGER)").0,
        200
    );
    assert_eq!(sql(Some("full-key"), "INSERT INTO notes VALUES (1)").0, 200);
    assert_eq!(
        send_as(
            a,
            Some("full-key"),
            "PUT",
            "/documents",
            Some(serde_json::json!({"path":"x.md","content":"# x"}))
        )
        .0,
        200
    );

    // The read key reads...
    let (code, rows) = sql(Some("read-key"), "SELECT count(*) AS n FROM notes");
    assert_eq!((code, rows[0]["n"].as_i64()), (200, Some(1)), "{rows}");
    assert_eq!(send_as(a, Some("read-key"), "GET", "/version", None).0, 200);
    assert_eq!(send_as(a, Some("read-key"), "GET", "/metrics", None).0, 200);

    // ...and cannot change anything, in any way the full key can.
    for q in [
        "INSERT INTO notes VALUES (2)",
        "UPDATE notes SET n = 9",
        "DELETE FROM notes",
        "CREATE TABLE sneaky (x INTEGER)",
        "DROP TABLE notes",
    ] {
        let (code, body) = sql(Some("read-key"), q);
        assert_eq!(code, 403, "{q}: {body}");
        assert!(body["error"].as_str().unwrap().contains("lacks"), "{body}");
    }
    assert_eq!(
        send_as(
            a,
            Some("read-key"),
            "PUT",
            "/documents",
            Some(serde_json::json!({"path":"y.md","content":"# y"}))
        )
        .0,
        403
    );
    assert_eq!(
        send_as(a, Some("read-key"), "DELETE", "/documents?path=x.md", None).0,
        403
    );

    // Nothing moved, as the full key sees it.
    let (_, rows) = sql(Some("full-key"), "SELECT count(*) AS n FROM notes");
    assert_eq!(rows[0]["n"].as_i64(), Some(1), "{rows}");
    let (_, rows) = sql(Some("full-key"), "SELECT path FROM documents ORDER BY path");
    assert_eq!(rows.as_array().unwrap().len(), 2, "{rows}"); // a.md and x.md

    // Other keys, and none, are not let in; the probes still need no key.
    assert_eq!(sql(Some("wrong"), "SELECT 1").0, 401);
    assert_eq!(sql(Some("read-ke"), "SELECT 1").0, 401);
    assert_eq!(sql(None, "SELECT 1").0, 401);
    assert_eq!(send_as(a, None, "GET", "/health/ready", None).0, 200);
}

#[test]
fn a_read_key_must_differ_from_the_api_key_and_needs_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(["serve", "--port", "0", "--db"])
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let same = run(&["--api-key", "k", "--read-api-key", "k"]);
    assert!(!same.status.success());
    assert!(String::from_utf8_lossy(&same.stderr).contains("must differ"));
    let alone = run(&["--read-api-key", "k"]);
    assert!(!alone.status.success());
    assert!(String::from_utf8_lossy(&alone.stderr).contains("--api-key"));
}

/// A new key and its keys-file entry, made by `mq-db key new`.
fn new_key(id: &str, scopes: &str) -> (String, serde_json::Value) {
    let out = Command::new(BIN)
        .args(["key", "new", "--id", id, "--scopes", scopes])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    (v["secret"].as_str().unwrap().to_owned(), v["entry"].clone())
}

fn write_keys(path: &std::path::Path, entries: &[&serde_json::Value]) {
    std::fs::write(path, serde_json::json!({ "keys": entries }).to_string()).unwrap();
}

#[test]
fn each_scope_allows_exactly_its_requests() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (reader, e_reader) = new_key("reader", "read");
    let (writer, e_writer) = new_key("writer", "read,write");
    let (schemer, e_schemer) = new_key("schemer", "read,write,schema");
    let (docs, e_docs) = new_key("docs", "documents");
    let (mon, e_mon) = new_key("mon", "metrics");
    let (blank, _) = new_key("blank", "read"); // a secret nobody registered
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&e_reader, &e_writer, &e_schemer, &e_docs, &e_mon]);
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable", "--api-key", "root"])
            .arg("--keys-file")
            .arg(&keys);
    });
    let a = srv.addr.as_str();
    let sql = |key: &str, q: &str| {
        send_as(
            a,
            Some(key),
            "POST",
            "/sql",
            Some(serde_json::json!({ "query": q })),
        )
    };
    let status = |key: &str, method: &str, path: &str, body: Option<serde_json::Value>| {
        send_as(a, Some(key), method, path, body).0
    };
    let doc = serde_json::json!({"path": "n/x.md", "content": "# x"});

    // (key, what it does, expected status). `root` is --api-key and may do everything.
    assert_eq!(sql("root", "CREATE TABLE t (n INTEGER)").0, 200);
    let table: &[(&str, &str, u16)] = &[
        (&reader, "SELECT count(*) AS n FROM t", 200),
        (&reader, "INSERT INTO t VALUES (1)", 403),
        (&reader, "CREATE TABLE r (n INTEGER)", 403),
        (&writer, "SELECT count(*) AS n FROM t", 200),
        (&writer, "INSERT INTO t VALUES (1)", 200),
        (&writer, "UPDATE t SET n = 2", 200),
        (&writer, "DELETE FROM t", 200),
        (&writer, "CREATE TABLE w (n INTEGER)", 403),
        (&writer, "DROP TABLE t", 403),
        (&writer, "TRUNCATE TABLE t", 403),
        (&schemer, "CREATE TABLE s (n INTEGER)", 200),
        (&schemer, "DROP TABLE s", 200),
        (&docs, "SELECT 1", 403),
        (&docs, "INSERT INTO t VALUES (1)", 403),
        (&mon, "SELECT 1", 403),
        (&blank, "SELECT 1", 401),
    ];
    for (key, q, want) in table {
        assert_eq!(sql(key, q).0, *want, "{q} with {key}");
    }

    let calls: &[(&str, &str, &str, Option<serde_json::Value>, u16)] = &[
        (&reader, "PUT", "/documents", Some(doc.clone()), 403),
        (&writer, "PUT", "/documents", Some(doc.clone()), 403),
        (&schemer, "PUT", "/documents", Some(doc.clone()), 403),
        (&mon, "PUT", "/documents", Some(doc.clone()), 403),
        (&docs, "PUT", "/documents", Some(doc.clone()), 200),
        (&reader, "DELETE", "/documents?path=n/x.md", None, 403),
        (&docs, "DELETE", "/documents?path=n/x.md", None, 200),
        (&reader, "GET", "/metrics", None, 403),
        (&reader, "GET", "/version", None, 403),
        (&docs, "GET", "/metrics", None, 403),
        (&mon, "GET", "/metrics", None, 200),
        (&mon, "GET", "/version", None, 200),
        (&blank, "GET", "/metrics", None, 401),
        (&blank, "PUT", "/documents", Some(doc.clone()), 401),
        ("root", "GET", "/metrics", None, 200),
    ];
    for (key, method, path, body, want) in calls {
        assert_eq!(
            status(key, method, path, body.clone()),
            *want,
            "{method} {path} with {key}"
        );
    }

    // The refusals changed nothing; the writes that were allowed did.
    let (_, rows) = sql("root", "SELECT count(*) AS n FROM t");
    assert_eq!(rows[0]["n"].as_i64(), Some(0), "{rows}");
    let (_, rows) = sql("root", "SELECT path FROM documents ORDER BY path");
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}"); // a.md; n/x.md was removed again
    // The message says which scope was missing.
    let (code, body) = sql(&reader, "DROP TABLE t");
    assert_eq!(code, 403);
    assert!(
        body["error"].as_str().unwrap().contains("\"schema\""),
        "{body}"
    );
    // The probes need no key.
    assert_eq!(send_as(a, None, "GET", "/health/live", None).0, 200);
}

#[cfg(unix)]
#[test]
fn sighup_reloads_the_keys_and_a_bad_file_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (old, e_old) = new_key("old", "read");
    let (new, e_new) = new_key("new", "read");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&e_old]);
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--api-key", "root"])
            .arg("--keys-file")
            .arg(&keys);
    });
    let a = srv.addr.as_str();
    let ok = |key: &str| {
        send_as(
            a,
            Some(key),
            "POST",
            "/sql",
            Some(serde_json::json!({"query": "SELECT 1"})),
        )
        .0
    };
    let hup = || {
        let st = Command::new("kill")
            .args(["-HUP", &srv.child.id().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
    };
    let until = |key: &str, want: u16| {
        for _ in 0..100 {
            if ok(key) == want {
                return;
            }

            std::thread::sleep(Duration::from_millis(50));
        }

        panic!("{key} never answered {want}");
    };

    assert_eq!((ok(&old), ok(&new)), (200, 401));
    // Add a key: both work (the old one keeps working while the new one arrives).
    write_keys(&keys, &[&e_old, &e_new]);
    hup();
    until(&new, 200);
    assert_eq!(ok(&old), 200);
    // Remove one: it stops working. The command-line key is never affected.
    write_keys(&keys, &[&e_new]);
    hup();
    until(&old, 401);
    assert_eq!((ok(&new), ok("root")), (200, 200));
    // A file that is wrong, empty or missing changes nothing.
    for bad in ["{not json", r#"{"keys":[]}"#] {
        std::fs::write(&keys, bad).unwrap();
        hup();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!((ok(&new), ok(&old), ok("root")), (200, 401, 200), "{bad}");
    }

    std::fs::remove_file(&keys).unwrap();
    hup();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((ok(&new), ok("root")), (200, 200));
}

#[test]
fn a_key_expires_while_the_server_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let out = Command::new(BIN)
        .args(["key", "new", "--id", "temp", "--scopes", "read"])
        .args(["--expires-in", "5s"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let secret = v["secret"].as_str().unwrap();
    assert!(v["entry"]["expires_at"].is_string(), "{v}");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&v["entry"]]);
    let srv = start(&db, |c| {
        c.args(["--port", "0"]).arg("--keys-file").arg(&keys);
    });
    let code = || {
        send_as(
            &srv.addr,
            Some(secret),
            "POST",
            "/sql",
            Some(serde_json::json!({"query": "SELECT 1"})),
        )
        .0
    };
    assert_eq!(code(), 200);

    for _ in 0..100 {
        if code() == 401 {
            // The only key has expired; the server must not become open.
            let anonymous = send_as(&srv.addr, None, "GET", "/metrics", None).0;
            assert_eq!(anonymous, 401);
            return;
        }

        std::thread::sleep(Duration::from_millis(100));
    }

    panic!("the key never expired");
}

#[test]
fn a_keys_file_that_would_leave_the_server_open_stops_it_starting() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (_, entry) = new_key("a", "read");
    let run = |text: Option<String>, extra: &[&str]| {
        let path = dir.path().join("k.json");

        match text {
            Some(t) => std::fs::write(&path, t).unwrap(),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }

        let out = Command::new(BIN)
            .args(["serve", "--port", "0", "--db"])
            .arg(&db)
            .arg("--keys-file")
            .arg(&path)
            .args(extra)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    for (text, expect) in [
        (None, "cannot read keys file"),
        (Some("nonsense".into()), "invalid keys file"),
        (Some(r#"{"keys":[]}"#.into()), "no keys"),
        (
            Some(serde_json::json!({"keys":[entry.clone(), entry.clone()]}).to_string()),
            "used twice",
        ),
    ] {
        let (ok, err) = run(text, &[]);
        assert!(!ok && err.contains(expect), "{expect}: {err}");
    }
    // A command-line key's secret may not also be registered under another id.
    let (secret, e) = new_key("clash", "read");
    let (ok, err) = run(
        Some(serde_json::json!({"keys":[e]}).to_string()),
        &["--api-key", &secret],
    );
    assert!(!ok && err.contains("same secret"), "{err}");
}

#[test]
fn the_request_log_names_the_key_and_never_its_secret() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (secret, entry) = new_key("gateway", "read");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&entry]);
    let lines = run_logged(
        &db,
        &[
            "--log-format",
            "json",
            "--keys-file",
            keys.to_str().unwrap(),
        ],
        |addr| {
            assert_eq!(
                send_as(
                    addr,
                    Some(&secret),
                    "POST",
                    "/sql",
                    Some(serde_json::json!({"query":"SELECT 1"}))
                )
                .0,
                200
            );
            assert_eq!(
                send_as(
                    addr,
                    Some("nope"),
                    "POST",
                    "/sql",
                    Some(serde_json::json!({"query":"SELECT 1"}))
                )
                .0,
                401
            );
        },
    );
    let reqs: Vec<_> = lines.iter().filter(|l| l["msg"] == "request").collect();
    assert_eq!(reqs.len(), 2, "{lines:?}");
    assert_eq!(reqs[0]["key_id"], "gateway");
    assert!(
        reqs[1].get("key_id").is_none(),
        "an unauthenticated request has no key: {:?}",
        reqs[1]
    );
    assert!(!lines.iter().any(|l| l.to_string().contains(&secret)));
}

#[test]
fn a_slow_upload_is_cut_off_at_the_request_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--timeout", "1"]);
    });
    let body = serde_json::json!({ "query": "SELECT 1" }).to_string();
    let head = &body[..5];
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST /sql HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}",
        body.len()
    )
    .unwrap();
    // Never send the rest: writing after the server closes resets the
    // connection on Windows and discards the 408.
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    assert!(out.starts_with("HTTP/1.1 408"), "{out}");

    let (code, _) = post_sql(&srv.addr, "SELECT 1");
    assert_eq!(code, 200, "a prompt upload still succeeds");
    stop(&mut srv);
}

#[test]
fn a_join_over_the_row_cap_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--max-intermediate-rows", "100"]);
    });
    let cte = "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t WHERE n < 20)";
    let (code, body) = post_sql(&srv.addr, &format!("{cte} SELECT count(*) FROM t a, t b"));
    assert_eq!(code, 400, "{body}");
    assert!(body.to_string().contains("intermediate rows"), "{body}");
    let (code, body) = post_sql(&srv.addr, &format!("{cte} SELECT count(*) FROM t"));
    assert_eq!(code, 200, "{body}");
    stop(&mut srv);
}

#[test]
fn a_result_over_the_byte_cap_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--max-result-bytes", "1000000"]);
    });
    let select = |rows: u32| {
        format!("SELECT repeat('a', 300000 + x * 0) AS r FROM generate_series(1, {rows}) AS s(x)")
    };
    assert_eq!(post_sql(&srv.addr, &select(3)).0, 200);

    let (code, body) = post_sql(&srv.addr, &select(4));
    assert_eq!(code, 400);
    assert!(
        body["error"].as_str().unwrap().contains("1000000 bytes"),
        "{body}"
    );

    let statements = serde_json::json!({ "statements": [select(2), select(2)] });
    let (code, body) = post_json(&srv.addr, "/sql/transaction", &statements);
    assert_eq!((code, &body["statement"]), (400, &2.into()), "{body}");
}

#[test]
fn a_timed_out_query_stops_and_frees_its_slot() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args([
            "--port",
            "0",
            "--timeout",
            "1",
            "--max-concurrent-queries",
            "1",
        ]);
    });
    // Many seconds of work if left running.
    let slow = "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t WHERE n < 9000) \
                SELECT count(*) FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE a.n + b.n < 0)";
    let (code, body) = post_sql(&srv.addr, slow);
    assert_eq!(code, 408, "{body}");
    let (code, body) = post_sql(&srv.addr, "SELECT 1");
    assert_eq!(code, 200, "the only slot is free again: {body}");
    stop(&mut srv);
}

#[test]
fn a_timed_out_change_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--timeout", "1", "--writable"]);
    });
    assert_eq!(post_sql(&srv.addr, "CREATE TABLE t (n TEXT)").0, 200);
    let slow = "INSERT INTO t WITH RECURSIVE r(n) AS \
                (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n < 9000) \
                SELECT n FROM r a WHERE NOT EXISTS (SELECT 1 FROM r b WHERE a.n + b.n < 0)";
    let (code, body) = post_sql(&srv.addr, slow);
    assert_eq!(code, 408, "{body}");
    let (code, body) = post_sql(&srv.addr, "SELECT count(*) AS c FROM t");
    assert_eq!((code, body), (200, serde_json::json!([{ "c": 0 }])));
    stop(&mut srv);
}

#[test]
fn a_disconnect_cancels_the_read_and_frees_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("big.md");
    std::fs::write(&md, "paragraph\n\n".repeat(30_000)).unwrap();
    let db = dir.path().join("big.mq-db");
    let status = Command::new(env!("CARGO_BIN_EXE_mq-db"))
        .args([
            "index",
            md.to_str().unwrap(),
            "--output",
            db.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });

    // 30,000 x 30,000 comparisons: far longer than the wait below.
    let slow = "SELECT id FROM blocks WHERE EXISTS \
        (SELECT 1 FROM blocks b WHERE b.content = blocks.content || 'x')";
    let body = serde_json::json!({ "query": slow }).to_string();
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    write!(
        s,
        "POST /sql HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    drop(s);

    // This needs the lock the read holds; `put_doc` gives up after a timeout.
    let (code, out) = put_doc(&srv.addr, "a.md", "# a");
    assert_eq!(code, 200, "{out}");
    stop(&mut srv);
}

#[test]
fn sql_streams_ndjson_when_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    let post = |accept: &str, sql: &str| {
        let body = serde_json::json!({ "query": sql }).to_string();
        let mut s = TcpStream::connect(&srv.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "POST /sql HTTP/1.1\r\nHost: localhost\r\nAccept: {accept}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };

    // 600 rows, so the body spans several chunks.
    let many = "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 600) \
        SELECT n FROM t";
    let out = post("application/x-ndjson", many);
    assert!(out.contains("content-type: application/x-ndjson"), "{out}");
    assert!(out.contains("transfer-encoding: chunked"), "{out}");
    let rows: Vec<&str> = out.lines().filter(|l| l.starts_with('{')).collect();
    assert_eq!(rows.len(), 600);
    assert_eq!(rows[599], r#"{"n":600}"#);

    for accept in ["application/json", "*/*", "application/x-ndjson;q=0"] {
        let out = post(accept, "SELECT 1 AS n");
        assert!(out.contains("content-type: application/json"), "{out}");
        assert!(out.ends_with(r#"[{"n":1}]"#), "{out}");
    }

    let out = post("application/x-ndjson", "SELECT * FROM missing");
    assert!(out.starts_with("HTTP/1.1 400"), "{out}");
    assert!(out.contains("content-type: application/json"), "{out}");
    stop(&mut srv);
}

#[test]
fn healthz_and_readyz_need_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]).env("MQ_DB_API_KEY", "secret");
    });
    assert_eq!(get(&srv.addr, "/healthz", None).0, 200);
    assert_eq!(get(&srv.addr, "/readyz", None).0, 200);
}

#[test]
fn health_probes_are_not_rate_limited() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--rate-limit", "1"]);
    });
    let limited = (0..5).any(|_| get(&srv.addr, "/version", None).0 == 429);
    assert!(limited);

    for path in ["/health/live", "/health/ready", "/healthz", "/readyz"] {
        for _ in 0..3 {
            assert_eq!(get(&srv.addr, path, None).0, 200, "{path}");
        }
    }
}

/// A server whose store takes `delay_ms` to load. The port is fixed because
/// the listening line only appears once it is ready.
#[cfg(debug_assertions)]
fn start_loading(db: &std::path::Path, delay_ms: u64) -> Server {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(BIN)
        .args(["serve", "--port", &port.to_string()])
        .env("MQ_DB_DB", db)
        .env("MQ_DB_TEST_LOAD_DELAY_MS", delay_ms.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let srv = Server {
        child,
        addr: format!("127.0.0.1:{port}"),
    };
    let t = Instant::now();

    while TcpStream::connect(&srv.addr).is_err() {
        assert!(t.elapsed() < Duration::from_secs(10), "never listened");
        std::thread::sleep(Duration::from_millis(20));
    }

    srv
}

#[cfg(debug_assertions)]
#[test]
fn while_the_store_loads_it_is_live_but_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start_loading(&db, 2000);
    assert_eq!(get(&srv.addr, "/healthz", None).0, 200);
    let (code, body) = get(&srv.addr, "/readyz", None);
    assert_eq!((code, body.contains("starting")), (503, true), "{body}");
    assert_eq!(get(&srv.addr, "/health", None).0, 503);
    assert_eq!(post_sql(&srv.addr, "SELECT 1").0, 503);

    let t = Instant::now();

    while get(&srv.addr, "/readyz", None).0 != 200 {
        assert!(t.elapsed() < Duration::from_secs(10), "never ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(post_sql(&srv.addr, "SELECT 1").0, 200);
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn sigterm_while_loading_stops_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start_loading(&db, 60_000);
    let t = Instant::now();
    stop(&mut srv);
    assert!(t.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_store_that_cannot_be_loaded_stops_the_server_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args(["serve", "--port", "0"])
        .env("MQ_DB_DB", dir.path().join("missing.mq-db"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "announced without a store");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Store file not found"));
}

/// Reads until the server closes the connection, returning what it sent.
fn read_until_closed(s: &mut TcpStream) -> String {
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut out = Vec::new();
    // A reset counts as closed too; only running out of time does not.
    if let Err(e) = s.read_to_end(&mut out) {
        assert!(
            !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "the server kept the connection open"
        );
    }

    String::from_utf8_lossy(&out).into_owned()
}

#[rstest::rstest]
#[case::silent("")]
#[case::partial_headers("GET /health HTTP/1.1\r\nHost: localhost\r\n")]
#[case::idle_after_a_request("GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")]
fn a_connection_that_stalls_on_headers_is_closed(#[case] sent: &str) {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--header-read-timeout", "1"]);
    });
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.write_all(sent.as_bytes()).unwrap();
    read_until_closed(&mut s);
}

#[test]
fn a_stalled_body_is_cut_off_without_a_request_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--body-read-timeout", "1"]);
    });
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.write_all(
        b"POST /sql HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
          Content-Length: 100\r\nConnection: close\r\n\r\n{",
    )
    .unwrap();
    assert!(read_until_closed(&mut s).starts_with("HTTP/1.1 408"));
}

#[test]
fn connections_over_the_cap_are_closed_until_one_is_freed() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--max-connections", "2"]);
    });
    let held: Vec<_> = (0..2)
        .map(|_| TcpStream::connect(&srv.addr).unwrap())
        .collect();
    let mut extra = TcpStream::connect(&srv.addr).unwrap();
    assert_eq!(read_until_closed(&mut extra), "");

    drop(held);
    let deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let mut s = TcpStream::connect(&srv.addr).unwrap();
        let _ =
            s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");

        if read_until_closed(&mut s).starts_with("HTTP/1.1 200") {
            break;
        }

        assert!(Instant::now() < deadline, "no slot was freed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_body_over_the_default_limit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    let limit = 2 << 20;
    write!(
        s,
        "POST /sql HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        limit * 2
    )
    .unwrap();
    // One byte over and no more, so the server leaves nothing unread when it closes.
    s.write_all(&vec![b'a'; limit + 1]).unwrap();
    assert!(read_until_closed(&mut s).starts_with("HTTP/1.1 413"));
}

#[rstest::rstest]
#[case::raised("4194304", 3 << 20, 200)]
#[case::lowered("100", 200, 413)]
fn max_body_bytes_bounds_the_request_body(
    #[case] max: &str,
    #[case] content: usize,
    #[case] status: u16,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"])
            .env("MQ_DB_MAX_BODY_BYTES", max);
    });
    assert_eq!(put_doc(&srv.addr, "big.md", &"a".repeat(content)).0, status);
}

#[test]
fn integrity_check_over_http_needs_the_metrics_scope() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    let (code, body) = post_sql(&srv.addr, "PRAGMA integrity_check");
    assert_eq!(code, 200, "{body}");
    assert!(body.to_string().contains("ok"), "{body}");

    let (secret, entry) = new_key("reader", "read");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&entry]);
    let srv = start(&db, |c| {
        c.args(["--port", "0"]).arg("--keys-file").arg(&keys);
    });
    let body = r#"{"query":"PRAGMA integrity_check"}"#;
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST /sql HTTP/1.1\r\nHost: localhost\r\nApi-Key: {secret}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert_eq!(&out[9..12], "403", "{out}");
}

fn post_transaction(addr: &str, key: Option<&str>, statements: &[&str]) -> (u16, String) {
    let body = serde_json::json!({ "statements": statements }).to_string();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = key.map(|k| format!("Api-Key: {k}\r\n")).unwrap_or_default();
    write!(
        s,
        "POST /sql/transaction HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    (code, out.split("\r\n\r\n").nth(1).unwrap_or("").to_owned())
}

#[test]
fn a_transaction_over_http_is_all_or_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let (code, body) = post_transaction(
        &srv.addr,
        None,
        &["CREATE TABLE t (a TEXT)", "INSERT INTO t VALUES ('1')"],
    );
    assert_eq!(code, 200, "{body}");

    let (code, body) = post_transaction(
        &srv.addr,
        None,
        &["INSERT INTO t VALUES ('2')", "SELECT * FROM missing"],
    );
    assert_eq!(code, 400, "{body}");
    assert!(body.contains("\"statement\":2"), "{body}");
    let (_, rows) = post_sql(&srv.addr, "SELECT a FROM t");
    assert_eq!(rows.to_string().matches('1').count(), 1, "{rows}");
    assert!(!rows.to_string().contains('2'), "{rows}");

    assert_eq!(post_transaction(&srv.addr, None, &[]).0, 400);
    assert_eq!(post_transaction(&srv.addr, None, &["SELECT 1"; 101]).0, 400);
}

#[test]
fn a_transaction_needs_every_statements_scope_and_a_writable_server() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let read_only = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    assert_eq!(
        post_transaction(&read_only.addr, None, &["DROP TABLE t"]).0,
        403
    );
    let reads = ["SELECT count(*) AS n FROM documents", "SELECT 1 AS one"];
    let (code, body) = post_transaction(&read_only.addr, None, &reads);
    assert_eq!(code, 200, "{body}");
    assert!(body.contains(r#"[[{"n":1}],[{"one":1}]]"#), "{body}");
    drop(read_only);

    let (writer, entry) = new_key("writer", "read,write");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&entry]);
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"])
            .arg("--keys-file")
            .arg(&keys);
    });
    let (code, body) = post_transaction(
        &srv.addr,
        Some(&writer),
        &["SELECT 1", "CREATE TABLE t (a TEXT)"],
    );
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("schema"), "{body}");
}

#[rstest::rstest]
#[case::without_log(false, 0)]
#[case::with_log(true, 2)]
fn the_server_recovers_from_an_uncertain_commit(#[case] wal: bool, #[case] survivors: usize) {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());

    if wal {
        mq_db::DocumentStore::open(&db)
            .unwrap()
            .enable_wal()
            .unwrap();
    }

    let fail = dir.path().join("fail-commit");
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"])
            .env("MQ_DB_TEST_FAIL_COMMIT", &fail);
    });
    assert_eq!(post_sql(&srv.addr, "CREATE TABLE t (x TEXT)").0, 200);

    std::fs::write(&fail, "").unwrap();
    let (code, body) = post_sql(&srv.addr, "INSERT INTO t VALUES ('a'), ('b')");
    assert_eq!(code, 500, "{body}");

    let (code, rows) = post_sql(&srv.addr, "SELECT x FROM t");
    assert_eq!(code, 200, "{rows}");
    assert_eq!(rows.as_array().unwrap().len(), survivors, "{rows}");
    assert_eq!(post_sql(&srv.addr, "INSERT INTO t VALUES ('c')").0, 200);
    stop(&mut srv);
}

#[test]
fn readiness_fails_until_recovery_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let fail = dir.path().join("fail-commit");
    let fail_recovery = dir.path().join("fail-recovery");
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"])
            .env("MQ_DB_TEST_FAIL_COMMIT", &fail)
            .env("MQ_DB_TEST_FAIL_RECOVERY", &fail_recovery);
    });
    assert_eq!(post_sql(&srv.addr, "CREATE TABLE t (x TEXT)").0, 200);

    std::fs::write(&fail, "").unwrap();
    std::fs::write(&fail_recovery, "").unwrap();
    assert_eq!(post_sql(&srv.addr, "INSERT INTO t VALUES ('a')").0, 500);
    let (code, body) = get(&srv.addr, "/readyz", None);
    assert_eq!(code, 503, "{body}");
    assert!(body.contains("recovering"), "{body}");
    assert_eq!(post_sql(&srv.addr, "SELECT x FROM t").0, 503);

    // No SQL traffic from here: the server has to retry on its own.
    std::fs::remove_file(&fail_recovery).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);

    while get(&srv.addr, "/readyz", None).0 != 200 {
        assert!(Instant::now() < deadline, "never recovered");
        std::thread::sleep(Duration::from_millis(100));
    }

    assert_eq!(post_sql(&srv.addr, "SELECT x FROM t").0, 200);
    stop(&mut srv);
}

#[cfg(unix)]
#[test]
fn a_stalled_recovery_retry_does_not_outlast_the_grace_period() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let fail = dir.path().join("fail-commit");
    let fail_recovery = dir.path().join("fail-recovery");
    let hang = dir.path().join("hang-recovery");
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--writable", "--shutdown-timeout", "1"])
            .env("MQ_DB_TEST_FAIL_COMMIT", &fail)
            .env("MQ_DB_TEST_FAIL_RECOVERY", &fail_recovery)
            .env("MQ_DB_TEST_HANG_RECOVERY", &hang);
    });
    assert_eq!(post_sql(&srv.addr, "CREATE TABLE t (x TEXT)").0, 200);
    std::fs::write(&fail, "").unwrap();
    std::fs::write(&fail_recovery, "").unwrap();
    assert_eq!(post_sql(&srv.addr, "INSERT INTO t VALUES ('a')").0, 500);

    // Only the background retry runs from here.
    std::fs::write(&hang, "").unwrap();
    let t = Instant::now();

    while !hang.with_extension("entered").exists() {
        assert!(t.elapsed() < Duration::from_secs(30), "never retried");
        std::thread::sleep(Duration::from_millis(20));
    }

    term(&srv.child);
    let t = Instant::now();
    let st = loop {
        if let Some(st) = srv.child.try_wait().unwrap() {
            break st;
        }

        assert!(t.elapsed() < Duration::from_secs(10), "did not give up");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(st.code(), Some(1));
}

#[test]
fn params_are_bound_as_values_not_sql_text() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let evil = "x'); DROP TABLE t; --";
    let (code, body) = post_json(
        &srv.addr,
        "/sql/transaction",
        &serde_json::json!({ "statements": [
            "CREATE TABLE t (a TEXT, n INTEGER)",
            { "query": "INSERT INTO t VALUES ($1, $2)", "params": [evil, 7] },
        ]}),
    );
    assert_eq!(code, 200, "{body}");
    let (code, rows) = post_json(
        &srv.addr,
        "/sql",
        &serde_json::json!({ "query": "SELECT n FROM t WHERE a = $1", "params": [evil] }),
    );
    assert_eq!(code, 200, "{rows}");
    assert_eq!(rows.to_string().matches('7').count(), 1, "{rows}");

    for bad in [
        serde_json::json!({ "query": "SELECT $1", "params": [] }),
        serde_json::json!({ "query": "SELECT 1", "params": [1] }),
        serde_json::json!({ "query": "SELECT $1", "params": [[1]] }),
    ] {
        assert_eq!(post_json(&srv.addr, "/sql", &bad).0, 400, "{bad}");
    }
    // A misspelt key is refused rather than ignored.
    let typo = serde_json::json!({ "query": "SELECT 1", "param": [1] });
    assert_eq!(post_json(&srv.addr, "/sql", &typo).0, 422);
    let (code, _) = post_json(
        &srv.addr,
        "/sql",
        &serde_json::json!({ "query": "SELECT * FROM read_csv($1)", "params": ["a.csv"] }),
    );
    assert_eq!(code, 403);
}

#[cfg(unix)]
fn gen_cert(
    dir: &std::path::Path,
    name: &str,
    cn: &str,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let (cert, key) = (
        dir.join(format!("{name}.crt")),
        dir.join(format!("{name}.key")),
    );
    let made = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj",
        ])
        .arg(format!("/CN={cn}"))
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .output()
        .ok()?;
    assert!(made.status.success());
    Some((cert, key))
}

/// A certificate for "client", signed by `ca`.
#[cfg(unix)]
fn gen_client_cert(
    dir: &std::path::Path,
    ca: &std::path::Path,
    cakey: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let (cert, key) = (dir.join("c.crt"), dir.join("c.key"));
    let csr = dir.join("c.csr");
    let sh = |args: &[&std::ffi::OsStr]| {
        let o = Command::new("openssl").args(args).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    sh(&[
        "req".as_ref(),
        "-new".as_ref(),
        "-newkey".as_ref(),
        "rsa:2048".as_ref(),
        "-nodes".as_ref(),
        "-subj".as_ref(),
        "/CN=client".as_ref(),
        "-keyout".as_ref(),
        key.as_os_str(),
        "-out".as_ref(),
        csr.as_os_str(),
    ]);
    sh(&[
        "x509".as_ref(),
        "-req".as_ref(),
        "-in".as_ref(),
        csr.as_os_str(),
        "-CA".as_ref(),
        ca.as_os_str(),
        "-CAkey".as_ref(),
        cakey.as_os_str(),
        "-CAcreateserial".as_ref(),
        "-days".as_ref(),
        "1".as_ref(),
        "-out".as_ref(),
        cert.as_os_str(),
    ]);
    (cert, key)
}

#[cfg(unix)]
fn served_cn(addr: &str, extra: &[&std::ffi::OsStr]) -> String {
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg(r#"openssl s_client -connect "$0" "$@" </dev/null 2>/dev/null | openssl x509 -noout -subject"#)
        .arg(addr)
        .args(extra);
    String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn sighup_reloads_the_tls_certificate_and_keeps_the_old_one_on_a_bad_file() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, key)) = gen_cert(dir.path(), "a", "before") else {
        eprintln!("skipped: openssl is not installed");
        return;
    };
    let (cert2, key2) = gen_cert(dir.path(), "b", "after").unwrap();
    let db = make_store(dir.path());
    let server = start(&db, |c| {
        c.args(["--port", "0", "--tls-cert"])
            .arg(&cert)
            .arg("--tls-key")
            .arg(&key);
    });
    let hup = || {
        Command::new("kill")
            .args(["-HUP", &server.child.id().to_string()])
            .status()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(served_cn(&server.addr, &[]).contains("before"));
    // A broken pair is rejected; the working certificate stays.
    std::fs::write(&cert, "garbage").unwrap();
    hup();
    assert!(served_cn(&server.addr, &[]).contains("before"));
    std::fs::copy(&cert2, &cert).unwrap();
    std::fs::copy(&key2, &key).unwrap();
    hup();
    assert!(served_cn(&server.addr, &[]).contains("after"));
}

#[cfg(unix)]
#[test]
fn a_client_ca_makes_the_server_refuse_clients_without_a_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, key)) = gen_cert(dir.path(), "s", "server") else {
        eprintln!("skipped: openssl is not installed");
        return;
    };
    let (ca, cakey) = gen_cert(dir.path(), "ca", "test-ca").unwrap();
    let (ccert, ckey) = gen_client_cert(dir.path(), &ca, &cakey);
    let db = make_store(dir.path());
    let server = start(&db, |c| {
        c.args(["--port", "0", "--tls-cert"])
            .arg(&cert)
            .arg("--tls-key")
            .arg(&key)
            .arg("--tls-client-ca")
            .arg(&ca);
    });
    let probe = |extra: &[&std::ffi::OsStr]| {
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(r#"printf 'GET /health/live HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n' | openssl s_client -connect "$0" -quiet "$@" 2>/dev/null"#)
            .arg(&server.addr)
            .args(extra);
        String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned()
    };
    assert!(!probe(&[]).contains("200 OK"));
    let with = probe(&[
        "-cert".as_ref(),
        ccert.as_os_str(),
        "-key".as_ref(),
        ckey.as_os_str(),
    ]);
    assert!(with.contains("200 OK"), "{with}");
}

#[cfg(unix)]
#[test]
fn sighup_rejects_a_broken_intermediate_and_a_file_with_two_keys() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, key)) = gen_cert(dir.path(), "a", "before") else {
        eprintln!("skipped: openssl is not installed");
        return;
    };
    let (cert2, key2) = gen_cert(dir.path(), "b", "after").unwrap();
    let db = make_store(dir.path());
    let server = start(&db, |c| {
        c.args(["--port", "0", "--tls-cert"])
            .arg(&cert)
            .arg("--tls-key")
            .arg(&key);
    });
    let hup = || {
        Command::new("kill")
            .args(["-HUP", &server.child.id().to_string()])
            .status()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
    };
    let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
    let (leaf, leaf_key) = (read(&cert2), read(&key2));
    // Valid PEM, but the payload is not a certificate.
    let junk = "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n";
    std::fs::write(&cert, format!("{leaf}{junk}")).unwrap();
    std::fs::write(&key, &leaf_key).unwrap();
    hup();
    assert!(served_cn(&server.addr, &[]).contains("before"));
    // The first key matches the leaf, the second does not.
    std::fs::write(&cert, &leaf).unwrap();
    std::fs::write(
        &key,
        format!("{leaf_key}{}", read(&dir.path().join("a.key"))),
    )
    .unwrap();
    hup();
    assert!(served_cn(&server.addr, &[]).contains("before"));
    std::fs::write(&key, &leaf_key).unwrap();
    hup();
    assert!(served_cn(&server.addr, &[]).contains("after"));
}

#[cfg(unix)]
const V1_ROOT: &str = "\
-----BEGIN CERTIFICATE-----
MIIBEjCBuQIJAPybN+Z/+KrAMAkGByqGSM49BAEwEjEQMA4GA1UEAwwHdjEtcm9v
dDAeFw0yNjEyMTYxMzM2MjVaFw0yNjEyMTcxMzM2MjVaMBIxEDAOBgNVBAMMB3Yx
LXJvb3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAATK7zn3WebHLngw/LBDlO37
o9HOi+OTTpQlHT7nGTtTClADwm/LKrrlXtCho5+qGGOyQSX8F8HJXIJPqwbpgmxU
MAkGByqGSM49BAEDSQAwRgIhAIcLuEhG+E65ojnsX/Cr2Po4vnIMT2BPkdpShhcI
YnS1AiEAhXo5Bnh1D2biX0vtiU7Ri/f99mvKl/iiN1N+E/TrXJg=
-----END CERTIFICATE-----
";

#[cfg(unix)]
#[test]
fn a_bundle_ending_in_an_x509_v1_root_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, key)) = gen_cert(dir.path(), "s", "server") else {
        eprintln!("skipped: openssl is not installed");
        return;
    };
    // A fixture: OpenSSL 3.5 cannot write v1.
    let root = dir.path().join("v1.crt");
    std::fs::write(&root, V1_ROOT).unwrap();
    let bundle = [&cert, &root].map(|p| std::fs::read_to_string(p).unwrap());
    std::fs::write(&cert, bundle.concat()).unwrap();
    let db = make_store(dir.path());
    let server = start(&db, |c| {
        c.args(["--port", "0", "--tls-cert"])
            .arg(&cert)
            .arg("--tls-key")
            .arg(&key);
    });
    assert!(served_cn(&server.addr, &[]).contains("server"));
}

#[cfg(unix)]
#[test]
fn removing_a_client_ca_closes_the_connections_it_authenticated() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, key)) = gen_cert(dir.path(), "s", "server") else {
        eprintln!("skipped: openssl is not installed");
        return;
    };
    let (ca, cakey) = gen_cert(dir.path(), "ca", "test-ca").unwrap();
    let (other, _) = gen_cert(dir.path(), "other", "other-ca").unwrap();
    let (ccert, ckey) = gen_client_cert(dir.path(), &ca, &cakey);
    let trusted = dir.path().join("trusted.crt");
    std::fs::copy(&ca, &trusted).unwrap();
    let db = make_store(dir.path());
    let server = start(&db, |c| {
        c.args(["--port", "0", "--tls-cert"])
            .arg(&cert)
            .arg("--tls-key")
            .arg(&key)
            .arg("--tls-client-ca")
            .arg(&trusted);
    });
    let hup = || {
        Command::new("kill")
            .args(["-HUP", &server.child.id().to_string()])
            .status()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
    };
    let mut client = Command::new("openssl")
        .args(["s_client", "-quiet", "-connect", &server.addr, "-cert"])
        .arg(&ccert)
        .arg("-key")
        .arg(&ckey)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    let mut output = BufReader::new(client.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();

        while output.read_line(&mut line).is_ok_and(|n| n > 0) {
            if line.contains("HTTP/1.1") {
                tx.send(line.clone()).unwrap();
            }

            line.clear();
        }
    });
    let mut get = || {
        let request = b"GET /health/live HTTP/1.1\r\nHost: localhost\r\n\r\n";
        std::io::Write::write_all(&mut input, request).unwrap();
    };
    let wait = Duration::from_secs(5);
    get();
    assert!(rx.recv_timeout(wait).unwrap().contains("200"));

    // Renewing the CA with the same key and subject keeps the connection.
    let renewed = Command::new("openssl")
        .args(["req", "-x509", "-days", "2", "-subj", "/CN=test-ca", "-key"])
        .arg(&cakey)
        .arg("-out")
        .arg(&trusted)
        .output()
        .unwrap();
    assert!(renewed.status.success());
    assert_ne!(
        std::fs::read(&ca).unwrap(),
        std::fs::read(&trusted).unwrap()
    );
    hup();
    get();
    assert!(rx.recv_timeout(wait).unwrap().contains("200"));

    // Adding a CA keeps the connection.
    let both = [&ca, &other].map(|p| std::fs::read_to_string(p).unwrap());
    std::fs::write(&trusted, both.concat()).unwrap();
    hup();
    get();
    assert!(rx.recv_timeout(wait).unwrap().contains("200"));

    std::fs::copy(&other, &trusted).unwrap();
    hup();
    // The reader ends, without another response, when the server closes.
    assert_eq!(
        rx.recv_timeout(wait),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
    let _ = client.kill();
    let _ = client.wait();
}

#[test]
fn binding_beyond_loopback_without_tls_warns() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let run = |host: &str| {
        let mut child = Command::new(BIN)
            .args(["serve", "--port", "0", "--host", host])
            .env("MQ_DB_DB", &db)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _ = child.kill();
        let mut err = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let _ = child.wait();
        err
    };
    let exposed = run("0.0.0.0");
    assert!(exposed.contains("without TLS"), "{exposed}");
    assert!(exposed.contains("without authentication"), "{exposed}");

    let local = run("127.0.0.1");
    assert!(!local.contains("without"), "{local}");
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);

    while Instant::now() < end {
        if ok() {
            return;
        }

        std::thread::sleep(Duration::from_millis(100));
    }

    panic!("timed out waiting for {what}");
}

fn body_of(addr: &str, path: &str) -> Vec<String> {
    // Stored paths use the platform separator; compare with `/`.
    let (_, rows) = post_sql(
        addr,
        "SELECT d.path, b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
         WHERE b.block_type = 'paragraph' ORDER BY b.id",
    );
    rows.as_array()
        .map(|r| {
            r.iter()
                .filter(|x| x["path"].as_str().unwrap_or("").replace('\\', "/") == path)
                .map(|x| x["content"].as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_watching_server_follows_the_files_and_leaves_other_documents_alone() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    std::fs::write(notes.join("a.md"), "# A\n\none\n").unwrap();
    let db = dir.path().join("s.mq-db");
    let out = Command::new(BIN)
        .current_dir(dir.path())
        .args(["index", "notes", "-o"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success());
    // Changes made while the server is down are caught up at start.
    std::fs::write(notes.join("a.md"), "# A\n\ntwo\n").unwrap();
    std::fs::write(notes.join("c.md"), "# C\n\nsee\n").unwrap();

    let srv = start(&db, |c| {
        c.current_dir(dir.path()).args([
            "--port",
            "0",
            "--writable",
            "--watch",
            "notes",
            "--watch-debounce-ms",
            "50",
        ]);
    });
    wait_until("the startup catch-up", || {
        paths_in(&srv.addr) == ["notes/a.md", "notes/c.md"]
            && body_of(&srv.addr, "notes/a.md") == ["two"]
    });

    // A document written through the API lives outside the watched files.
    assert_eq!(put_doc(&srv.addr, "api/x.md", "# X\n\napi\n").0, 200);

    std::fs::write(notes.join("b.md"), "# B\n\nnew\n").unwrap();
    wait_until("a new file", || {
        paths_in(&srv.addr).contains(&"notes/b.md".to_string())
    });
    std::fs::write(notes.join("b.md"), "# B\n\nedited\n").unwrap();
    wait_until("an edit", || body_of(&srv.addr, "notes/b.md") == ["edited"]);
    std::fs::remove_file(notes.join("c.md")).unwrap();
    wait_until("a removal", || {
        !paths_in(&srv.addr).contains(&"notes/c.md".to_string())
    });
    assert_eq!(
        paths_in(&srv.addr),
        ["api/x.md", "notes/a.md", "notes/b.md"],
        "the API document is untouched"
    );
    assert_eq!(get(&srv.addr, "/health/ready", None).0, 200);
}

#[test]
fn watch_needs_writable_and_an_existing_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let run = |args: &[&str]| {
        Command::new(BIN)
            .current_dir(dir.path())
            .args(["serve", "--port", "0", "--db"])
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let out = run(&["--watch", "a.md"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--writable"));
    let out = run(&["--writable", "--watch", "missing-dir"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot watch"));
}

#[test]
fn a_branch_is_cut_and_served_while_its_base_is_being_served_writable() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let main = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let (code, _) = put_doc(&main.addr, "before.md", "# before\n");
    assert_eq!(code, 200);

    // No write lock on the base is needed to branch it.
    let branch = dir.path().join("exp.mq-db");
    let out = Command::new(BIN)
        .args(["branch", "--db"])
        .arg(&db)
        .arg("--to")
        .arg(&branch)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let exp = start(&branch, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    assert!(paths_in(&exp.addr).contains(&"before.md".to_string()));

    // Each side takes writes the other does not see.
    assert_eq!(put_doc(&exp.addr, "branch-only.md", "# b\n").0, 200);
    assert_eq!(put_doc(&main.addr, "main-only.md", "# m\n").0, 200);
    let (in_exp, in_main) = (paths_in(&exp.addr), paths_in(&main.addr));
    assert!(in_exp.contains(&"branch-only.md".to_string()));
    assert!(!in_exp.contains(&"main-only.md".to_string()));
    assert!(in_main.contains(&"main-only.md".to_string()));
    assert!(!in_main.contains(&"branch-only.md".to_string()));
}

#[test]
fn a_branch_is_created_over_http_from_a_name_and_can_be_served() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let main = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let create = |name: &str| {
        send(
            &main.addr,
            "POST",
            "/branches",
            Some(serde_json::json!({ "name": name })),
        )
    };
    let (code, body) = create("exp");
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["file"], "s.exp.mq-db");
    assert!(dir.path().join("s.exp.mq-db").exists());

    assert_eq!(create("exp").0, 409);

    for bad in ["", "../x", "a/b", "a.b", &"x".repeat(65)] {
        assert_eq!(create(bad).0, 400, "{bad:?}");
    }

    let exp = start(&dir.path().join("s.exp.mq-db"), |c| {
        c.args(["--port", "0", "--writable"]);
    });
    assert_eq!(put_doc(&exp.addr, "branch-only.md", "# b\n").0, 200);
    assert!(!paths_in(&main.addr).contains(&"branch-only.md".to_string()));
}

#[test]
fn a_read_only_server_does_not_create_branches() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    let (code, _) = send(
        &srv.addr,
        "POST",
        "/branches",
        Some(serde_json::json!({ "name": "exp" })),
    );
    assert_eq!(code, 403);
    assert!(!dir.path().join("s.exp.mq-db").exists());
}

#[test]
fn a_branch_is_merged_and_reset_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let main = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let post = |path: &str| send(&main.addr, "POST", path, None);
    let (code, body) = send(
        &main.addr,
        "POST",
        "/branches",
        Some(serde_json::json!({ "name": "exp" })),
    );
    assert_eq!(code, 200, "{body}");
    let branch = dir.path().join("s.exp.mq-db");

    {
        let mut s = mq_db::DocumentStore::open(&branch).unwrap();
        s.upsert_document(std::path::Path::new("from-branch.md"), "# b\n")
            .unwrap();
        s.upsert_document(std::path::Path::new("clash.md"), "# branch\n")
            .unwrap();
    }
    assert_eq!(put_doc(&main.addr, "from-main.md", "# m\n").0, 200);
    assert_eq!(put_doc(&main.addr, "clash.md", "# main\n\nmore\n").0, 200);

    // A conflict merges nothing.
    let (code, body) = post("/branches/exp/merge");
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["conflicts"][0]["path"], "clash.md");
    assert!(!paths_in(&main.addr).contains(&"from-branch.md".to_string()));

    // Resolve by resetting the branch, then merge what it adds afterwards.
    assert_eq!(post("/branches/exp/reset").0, 200);
    {
        let mut s = mq_db::DocumentStore::open(&branch).unwrap();
        s.upsert_document(std::path::Path::new("from-branch.md"), "# b\n")
            .unwrap();
    }
    let (code, body) = post("/branches/exp/merge");
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["added"], serde_json::json!(["from-branch.md"]));
    let now = paths_in(&main.addr);
    assert!(now.contains(&"from-branch.md".to_string()));
    assert!(now.contains(&"from-main.md".to_string()));

    assert_eq!(post("/branches/exp/reset?to_fork=true").0, 200);
    assert_eq!(post("/branches/nope/merge").0, 404);
    assert_eq!(post("/branches/a.b/merge").0, 400);
}

#[test]
fn a_read_only_server_does_not_merge_or_reset_branches() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]);
    });
    for path in ["/branches/exp/merge", "/branches/exp/reset"] {
        assert_eq!(send(&srv.addr, "POST", path, None).0, 403, "{path}");
    }
}

#[test]
fn a_write_key_cannot_read_through_a_subquery_in_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (writer, e_writer) = new_key("writer", "write");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&e_writer]);
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable", "--api-key", "root"])
            .arg("--keys-file")
            .arg(&keys);
    });
    let sql = |key: &str, q: &str| {
        let body = serde_json::json!({ "query": q });
        send_as(&srv.addr, Some(key), "POST", "/sql", Some(body))
    };
    assert_eq!(sql("root", "CREATE TABLE t (a TEXT)").0, 200);
    assert_eq!(sql(&writer, "INSERT INTO t VALUES ('x')").0, 200);

    let (code, body) = sql(
        &writer,
        "INSERT INTO t VALUES ((SELECT content FROM blocks LIMIT 1))",
    );
    assert_eq!(code, 403, "{body}");
    assert!(body["error"].as_str().unwrap().contains("\"read\""));
}

/// Both once brought the whole process down.
#[test]
fn input_the_store_cannot_hold_does_not_stop_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });

    let (code, body) = post_sql(
        &srv.addr,
        &format!("CREATE TABLE {} (a TEXT)", "n".repeat(70_000)),
    );
    assert_eq!(code, 400, "{body}");

    let nested = format!("---\nx:\n  {}1\n---\n# h\n", "- ".repeat(100_000));
    assert_eq!(put_doc(&srv.addr, "deep.md", &nested).0, 200);
    assert!(paths_in(&srv.addr).contains(&"deep.md".to_string()));
}

/// The store cannot record so many columns; writing them once stopped the server.
#[test]
fn too_many_columns_in_a_constraint_do_not_stop_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let columns = vec!["a"; 70_000].join(",");

    let sql = format!("CREATE TABLE t (a TEXT, UNIQUE ({columns}))");
    let (code, body) = post_sql(&srv.addr, &sql);
    assert_eq!(code, 400, "{body}");

    assert_eq!(post_sql(&srv.addr, "CREATE TABLE u (a TEXT)").0, 200);
    let (code, body) = post_sql(&srv.addr, &format!("CREATE INDEX i ON u ({columns})"));
    assert_eq!(code, 400, "{body}");
    assert_eq!(post_sql(&srv.addr, "INSERT INTO u VALUES ('x')").0, 200);
}

/// As after DNS rebinding, when the page's own name leads here.
#[rstest::rstest]
#[case::open(&[], "evil.example", 403)]
#[case::open_by_address(&[], "127.0.0.1", 200)]
#[case::named(&["--allow-host", "docs.internal"], "docs.internal", 200)]
#[case::not_named(&["--allow-host", "docs.internal"], "evil.example", 403)]
// The page has no credentials, so it gets no further than any stranger.
#[case::with_a_key(&["--api-key", "secret"], "proxy.example", 401)]
fn an_unknown_host_is_refused(#[case] args: &[&str], #[case] host: &str, #[case] expected: u16) {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0"]).args(args);
    });
    let status = |path: &str| -> u16 {
        let mut s = TcpStream::connect(&srv.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out[9..12].parse().unwrap()
    };

    assert_eq!(status("/version"), expected);
    assert_eq!(status("/health/live"), 200);
}

#[rstest::rstest]
#[case("--timeout")]
#[case("--header-read-timeout")]
#[case("--body-read-timeout")]
#[case("--shutdown-timeout")]
fn a_timeout_the_clock_cannot_hold_is_refused(#[case] flag: &str) {
    let out = Command::new(BIN)
        .args(["serve", flag, "18446744073709551615"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains(flag));
}

#[test]
fn a_page_of_another_site_cannot_merge_a_branch() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let name = Some(serde_json::json!({ "name": "exp" }));
    assert_eq!(send(&srv.addr, "POST", "/branches", name).0, 200);

    let merge = |site: &str| {
        let mut s = TcpStream::connect(&srv.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "POST /branches/exp/merge HTTP/1.1\r\nHost: localhost\r\nSec-Fetch-Site: {site}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out[9..12].to_owned()
    };
    assert_eq!(merge("cross-site"), "403");
    assert_eq!(merge("none"), "200");
}

#[rstest::rstest]
#[case(&["--api-key", ""], "--api-key must not be empty")]
#[case(&["--api-key", "root", "--read-api-key", ""], "--read-api-key must not be empty")]
#[case(&["--basic-auth", ""], "--basic-auth must be user:password")]
#[case(&["--basic-auth", "user:"], "--basic-auth must be user:password")]
fn an_empty_credential_stops_the_server_starting(#[case] args: &[&str], #[case] message: &str) {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let out = Command::new(BIN)
        .args(["serve", "--port", "0", "--db"])
        .arg(&db)
        .args(args)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(message), "{stderr}");
}

/// Sends a document request with `headers`; returns the status and `ETag`.
fn document(
    addr: &str,
    method: &str,
    path: &str,
    headers: &str,
    content: Option<&str>,
) -> (u16, Option<String>) {
    let (target, body) = match content {
        Some(c) => (
            "/documents".to_string(),
            serde_json::json!({ "path": path, "content": c }).to_string(),
        ),
        None => (format!("/documents?path={path}"), String::new()),
    };
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let etag = out
        .lines()
        .find_map(|l| l.strip_prefix("etag: "))
        .map(str::to_owned);
    (out[9..12].parse().unwrap(), etag)
}

#[test]
fn a_document_changed_meanwhile_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    let a = &srv.addr;

    let (code, first) = document(a, "GET", "a.md", "", None);
    assert_eq!(code, 200);
    let read = format!("If-Match: {}\r\n", first.clone().unwrap());

    let (code, second) = document(a, "PUT", "a.md", &read, Some("# mine\n"));
    assert_eq!(code, 200);
    assert_ne!(first, second);
    assert_eq!(document(a, "GET", "a.md", "", None), (200, second.clone()));

    // Both start from the version replaced above.
    assert_eq!(document(a, "PUT", "a.md", &read, Some("# theirs\n")).0, 412);
    assert_eq!(document(a, "DELETE", "a.md", &read, None).0, 412);
    assert_eq!(document(a, "GET", "a.md", "", None), (200, second.clone()));

    let create = "If-None-Match: *\r\n";
    assert_eq!(document(a, "PUT", "a.md", create, Some("# no\n")).0, 412);
    assert_eq!(document(a, "PUT", "b.md", create, Some("# b\n")).0, 200);
    assert_eq!(
        document(a, "PUT", "b.md", "If-Match: b\r\n", Some("")).0,
        400
    );

    let latest = format!("If-Match: {}\r\n", second.unwrap());
    assert_eq!(document(a, "DELETE", "a.md", &latest, None).0, 200);
    assert_eq!(document(a, "GET", "a.md", "", None), (404, None));
}

#[test]
fn a_recreated_document_is_another_version_even_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let serve = || {
        start(&db, |c| {
            c.args(["--port", "0", "--writable"]);
        })
    };
    let srv = serve();
    let (code, old) = document(&srv.addr, "PUT", "n.md", "", Some("# n\n"));
    assert_eq!(code, 200);
    let read = format!("If-Match: {}\r\n", old.clone().unwrap());
    assert_eq!(document(&srv.addr, "DELETE", "n.md", "", None).0, 200);
    drop(srv);

    let srv = serve();
    let a = &srv.addr;
    let (code, new) = document(a, "PUT", "n.md", "", Some("# n\n"));
    assert_eq!(code, 200);
    assert_ne!(old, new);
    assert_eq!(document(a, "DELETE", "n.md", &read, None).0, 412);
    assert_eq!(document(a, "PUT", "n.md", &read, Some("# m\n")).0, 412);
    assert_eq!(document(a, "GET", "n.md", "", None), (200, new));
}

#[test]
fn naming_a_document_version_needs_the_read_scope() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let (docs, e_docs) = new_key("docs", "documents");
    let (editor, e_editor) = new_key("editor", "read,documents");
    let keys = dir.path().join("keys.json");
    write_keys(&keys, &[&e_docs, &e_editor]);
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable", "--keys-file"])
            .arg(&keys);
    });
    let a = &srv.addr;
    let docs = format!("Authorization: Bearer {docs}\r\n");
    let editor = format!("Authorization: Bearer {editor}\r\n");
    let (code, tag) = document(a, "GET", "a.md", &editor, None);
    assert_eq!(code, 200);
    let tag = tag.unwrap();

    // The answer is the same whether the tag is right or wrong.
    for header in ["If-Match", "If-None-Match"] {
        for tag in [tag.as_str(), "\"0\""] {
            let headers = format!("{docs}{header}: {tag}\r\n");
            assert_eq!(document(a, "PUT", "a.md", &headers, Some("# b\n")).0, 403);
            assert_eq!(document(a, "DELETE", "a.md", &headers, None).0, 403);
        }
    }

    let create = format!("{docs}If-None-Match: *\r\n");
    assert_eq!(document(a, "PUT", "new.md", &create, Some("# n\n")).0, 200);
    let current = format!("{editor}If-Match: {tag}\r\n");
    assert_eq!(document(a, "PUT", "a.md", &current, Some("# b\n")).0, 200);
}

#[test]
fn a_transaction_is_undone_when_a_row_count_is_not_met() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let srv = start(&db, |c| {
        c.args(["--port", "0", "--writable"]);
    });
    post_sql(
        &srv.addr,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    );
    post_sql(&srv.addr, "INSERT INTO t VALUES (1, 10)");
    let update = |from: i64| {
        serde_json::json!({ "statements": [
            { "query": "INSERT INTO t VALUES ($1, 0)", "params": [from] },
            {
                "query": "UPDATE t SET v = v + 1 WHERE id = 1 AND v = $1",
                "params": [from],
                "expect_rows": 1
            }
        ]})
    };

    assert_eq!(post_json(&srv.addr, "/sql/transaction", &update(10)).0, 200);
    let (code, body) = post_json(&srv.addr, "/sql/transaction", &update(12));
    assert_eq!((code, body["statement"].as_u64()), (409, Some(2)), "{body}");
    let (_, rows) = post_sql(&srv.addr, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(
        rows,
        serde_json::json!([{"id": 1, "v": 11}, {"id": 10, "v": 0}])
    );
}
