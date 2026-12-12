//! End-to-end `POST /sql` latency against a real `mq-db serve` process.
//!
//! Prints and writes p50/p95/p99 per query as JSON (default
//! `target/bench-results/sql_latency.json`, override with
//! `MQ_DB_BENCH_OUT`). `scripts/check_bench.py` compares it to thresholds.
//! `cargo bench --no-run` only builds it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_mq-db");
const DOCS: usize = 1_000;
const WARMUP: usize = 20;
const SAMPLES: usize = 200;
const WORDS: [&str; 12] = [
    "error", "handling", "parser", "index", "query", "markdown", "section", "database", "vector",
    "search", "tokio", "lock",
];

const QUERIES: [(&str, &str); 5] = [
    ("count", "SELECT count(*) FROM blocks"),
    (
        "group_by",
        "SELECT block_type, count(*) FROM blocks GROUP BY block_type",
    ),
    (
        "join",
        "SELECT d.path, count(*) FROM blocks b JOIN documents d ON d.id = b.document_id \
         GROUP BY d.path LIMIT 3",
    ),
    (
        "bm25_top5",
        "SELECT content FROM blocks WHERE match(content, 'parser tokio') \
         ORDER BY bm25(content, 'parser tokio') DESC LIMIT 5",
    ),
    (
        "scan_filter",
        "SELECT content FROM blocks WHERE block_type = 'heading' LIMIT 50",
    ),
];

fn doc(i: usize) -> String {
    let mut seed = i as u64 + 1;
    let mut word = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        WORDS[(seed >> 33) as usize % WORDS.len()]
    };
    let mut out = format!("# Document {i}\n");
    for s in 0..5 {
        out.push_str(&format!("\n## Section {s} {}\n\n", word()));
        for _ in 0..3 {
            let para: Vec<&str> = (0..40).map(|_| word()).collect();
            out.push_str(&para.join(" "));
            out.push_str("\n\n");
        }
    }
    out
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

fn start(dir: &std::path::Path) -> Server {
    let docs = dir.join("docs");
    std::fs::create_dir(&docs).unwrap();
    for i in 0..DOCS {
        std::fs::write(docs.join(format!("{i}.md")), doc(i)).unwrap();
    }
    let db = dir.join("bench.mq-db");
    let st = Command::new(BIN)
        .args(["index", "-r"])
        .arg(&docs)
        .arg("--output")
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );

    let mut child = Command::new(BIN)
        .args(["serve", "--port", "0"])
        .env("MQ_DB_DB", &db)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).expect("listening line is JSON");
    Server {
        child,
        addr: v["addr"].as_str().unwrap().to_owned(),
    }
}

fn post_sql(addr: &str, sql: &str) -> Duration {
    let body = serde_json::json!({ "query": sql }).to_string();
    let t = Instant::now();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(
        s,
        "POST /sql HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let elapsed = t.elapsed();
    assert!(out.starts_with("HTTP/1.1 200"), "{sql}: {out}");
    elapsed
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1;
    sorted[idx].as_secs_f64() * 1e3
}

fn main() {
    // `cargo test` runs bench targets with `--bench`-less args; do nothing then.
    if !std::env::args().any(|a| a == "--bench") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let srv = start(dir.path());
    let mut results = serde_json::Map::new();
    for (name, sql) in QUERIES {
        for _ in 0..WARMUP {
            post_sql(&srv.addr, sql);
        }
        let mut samples: Vec<Duration> = (0..SAMPLES).map(|_| post_sql(&srv.addr, sql)).collect();
        samples.sort();
        let (p50, p95, p99) = (
            percentile(&samples, 0.50),
            percentile(&samples, 0.95),
            percentile(&samples, 0.99),
        );
        println!("sql_latency/{name:<12} p50 {p50:8.3} ms  p95 {p95:8.3} ms  p99 {p99:8.3} ms");
        results.insert(
            name.to_owned(),
            serde_json::json!({ "p50_ms": p50, "p95_ms": p95, "p99_ms": p99 }),
        );
    }
    let out = std::env::var("MQ_DB_BENCH_OUT")
        .unwrap_or_else(|_| "target/bench-results/sql_latency.json".into());
    if let Some(parent) = std::path::Path::new(&out).parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&out, serde_json::to_string_pretty(&results).unwrap()).unwrap();
}
