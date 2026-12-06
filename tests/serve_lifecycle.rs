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
    cmd.env("MQ_DB_DB", db);
    let mut child = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).expect("first stdout line is JSON");
    assert_eq!(v["event"], "listening");
    assert_eq!(v["tls"], false);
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
        "GET {path} HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    (code, out.split("\r\n\r\n").nth(1).unwrap_or("").to_owned())
}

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
    s.write_all(b"GET /health/live HTTP/1.1\r\nHost: x\r\n")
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

#[test]
fn requests_that_outlast_the_grace_period_make_it_exit_with_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_store(dir.path());
    let mut srv = start(&db, |c| {
        c.args(["--port", "0", "--shutdown-timeout", "1"]);
    });
    let mut s = TcpStream::connect(&srv.addr).unwrap();
    s.write_all(b"GET /health/live HTTP/1.1\r\nHost: x\r\n")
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
