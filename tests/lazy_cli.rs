//! Read-only statements open the store lazily; results must not change.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use mq_db::DocumentStore;
use mq_db::internal::page::{PAGE_HEADER_SIZE, PAGE_SIZE, compute_checksum};

const BIN: &str = env!("CARGO_BIN_EXE_mq-db");

fn build(path: &Path, docs: usize) {
    let mut store = DocumentStore::new();

    for i in 0..docs {
        let lang = if i % 3 == 0 { "rust" } else { "python" };
        store
            .add_str(&format!(
                "# Doc {i}\n\nneedle{i}\n\n```{lang}\nx = {i}\n```\n"
            ))
            .unwrap();
    }

    store.save(path).unwrap();
}

fn cli_json(db: &Path, sql: &str) -> serde_json::Value {
    let o = Command::new(BIN)
        .args(["sql", sql, "--format", "json", "--db"])
        .arg(db)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

const QUERIES: [&str; 3] = [
    "SELECT id, content FROM blocks WHERE block_type = 'code' AND lang = 'rust' ORDER BY id",
    "SELECT document_id, count(*) AS n FROM blocks GROUP BY document_id ORDER BY document_id",
    "SELECT content FROM blocks WHERE match(content, 'needle4')",
];

#[test]
fn cli_sql_matches_the_eager_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    build(&db, 9);
    let eager = DocumentStore::load(&db).unwrap();

    for q in QUERIES {
        let want = mq_db::SqlEngine::new(&eager).unwrap().execute(q).unwrap();
        assert!(!want.rows.is_empty(), "{q}");
        let got = cli_json(&db, q);
        assert_eq!(
            got,
            serde_json::from_str::<serde_json::Value>(&want.to_json()).unwrap(),
            "{q}"
        );
    }
}

#[test]
fn cli_sql_reads_a_store_another_process_holds_open_for_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    build(&db, 4);
    let _writer = DocumentStore::open(&db).unwrap();
    assert_eq!(cli_json(&db, QUERIES[1]).as_array().unwrap().len(), 4);
}

#[test]
fn open_lazy_reads_an_older_file_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    build(&db, 5);
    DocumentStore::load(&db)
        .unwrap()
        .save_as_v9(dir.path().join("v9.mq-db"))
        .unwrap();
    let db = dir.path().join("v9.mq-db");
    let mut bytes = std::fs::read(&db).unwrap();
    let at = PAGE_HEADER_SIZE + 4;
    bytes[at..at + 4].copy_from_slice(&8u32.to_le_bytes());
    let mut page = [0u8; PAGE_SIZE];
    page.copy_from_slice(&bytes[..PAGE_SIZE]);
    bytes[4..8].copy_from_slice(&compute_checksum(&page).to_le_bytes());
    std::fs::write(&db, bytes).unwrap();
    // Library-level lazy open of a legacy file rebuilds indexes from blocks.
    let lazy = DocumentStore::open_lazy(&db).unwrap();
    let out = mq_db::SqlEngine::new(&lazy)
        .unwrap()
        .execute(QUERIES[0])
        .unwrap();
    assert_eq!(out.rows.len(), 2);
}

struct Server(Child, String);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(db: &Path, cache: &str) -> Server {
    let mut child = Command::new(BIN)
        .args(["serve", "--port", "0", "--doc-cache", cache, "--db"])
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
    Server(child, addr)
}

fn post_sql(addr: &str, q: &str) -> (u16, String) {
    let body = serde_json::json!({ "query": q }).to_string();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST /sql HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    (
        out[9..12].parse().unwrap(),
        out.split("\r\n\r\n").nth(1).unwrap_or("").to_owned(),
    )
}

#[test]
fn read_only_server_with_a_tiny_cache_answers_consistently_in_parallel() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    build(&db, 12);
    let server = serve(&db, "2");
    let addr = server.1.clone();
    let reference: Vec<(u16, String)> = QUERIES.iter().map(|q| post_sql(&addr, q)).collect();
    assert!(reference.iter().all(|(status, _)| *status == 200));
    std::thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(|| {
                for _ in 0..4 {
                    for (q, want) in QUERIES.iter().zip(&reference) {
                        assert_eq!(&post_sql(&addr, q), want);
                    }
                }
            });
        }
    });
}
