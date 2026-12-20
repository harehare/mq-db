//! Request metrics for `mq-db serve`, rendered in the Prometheus text format.
//!
//! Deliberately dependency-free and low-cardinality: labels come from a fixed
//! set (route, status, statement type), never from SQL text, paths or client addresses.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

/// Upper bounds, in seconds, of the latency histogram buckets.
pub const BUCKETS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Default)]
struct Latency {
    /// Non-cumulative counts per bucket, plus one for `+Inf`.
    buckets: [u64; BUCKETS.len() + 1],
    sum: f64,
    count: u64,
}

/// How many recent statements of each type the quantiles cover.
const QUERY_WINDOW: usize = 1024;

#[derive(Default)]
struct Queries {
    recent: VecDeque<f64>,
    sum: f64,
    count: u64,
}

/// Why a request was refused by authentication or authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthFailure {
    MissingCredentials,
    InvalidCredentials,
    ExpiredKey,
    /// The key lacks the named scope.
    InsufficientScope(&'static str),
}

const AUTH_REASONS: [&str; 4] = [
    "missing_credentials",
    "invalid_credentials",
    "expired_key",
    "insufficient_scope",
];

impl AuthFailure {
    fn index(self) -> usize {
        match self {
            Self::MissingCredentials => 0,
            Self::InvalidCredentials => 1,
            Self::ExpiredKey => 2,
            Self::InsufficientScope(_) => 3,
        }
    }

    pub fn reason(self) -> &'static str {
        AUTH_REASONS[self.index()]
    }
}

#[derive(Default)]
struct Inner {
    auth_failures: [u64; AUTH_REASONS.len()],
    queries: BTreeMap<&'static str, Queries>,
    requests: BTreeMap<(&'static str, u16), u64>,
    latency: BTreeMap<&'static str, Latency>,
}

/// Counters shared by every request of one server.
#[derive(Default)]
pub struct Metrics {
    inner: Mutex<Inner>,
    inflight: AtomicI64,
}

/// Point-in-time facts about the store, supplied when rendering.
pub struct StoreFacts {
    pub version: &'static str,
    pub store_format: u32,
    pub documents: usize,
    pub store_bytes: u64,
    pub writable: bool,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks a request as started; call [`finish`](Self::finish) when done.
    pub fn start(&self) {
        self.inflight.fetch_add(1, Ordering::SeqCst);
    }

    pub fn finish(&self, route: &'static str, status: u16, took: Duration) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        let secs = took.as_secs_f64();
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        *g.requests.entry((route, status)).or_default() += 1;
        let l = g.latency.entry(route).or_default();
        let i = BUCKETS
            .iter()
            .position(|b| secs <= *b)
            .unwrap_or(BUCKETS.len());
        l.buckets[i] += 1;
        l.sum += secs;
        l.count += 1;
    }

    pub fn auth_failure(&self, failure: AuthFailure) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.auth_failures[failure.index()] += 1;
    }

    /// Records the execution time of one SQL statement, failed ones included.
    pub fn observe_query(&self, kind: &'static str, took: Duration) {
        let secs = took.as_secs_f64();
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let q = g.queries.entry(kind).or_default();

        if q.recent.len() == QUERY_WINDOW {
            q.recent.pop_front();
        }

        q.recent.push_back(secs);
        q.sum += secs;
        q.count += 1;
    }

    pub fn inflight(&self) -> i64 {
        self.inflight.load(Ordering::SeqCst)
    }

    pub fn render(&self, facts: &StoreFacts) -> String {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut o = String::new();
        let _ = writeln!(
            o,
            "# HELP mqdb_build_info Server version and store file format."
        );
        let _ = writeln!(o, "# TYPE mqdb_build_info gauge");
        let _ = writeln!(
            o,
            "mqdb_build_info{{version=\"{}\",store_format=\"{}\"}} 1",
            facts.version, facts.store_format
        );
        let _ = writeln!(
            o,
            "# HELP mqdb_writable 1 if the server accepts changes (--writable)."
        );
        let _ = writeln!(o, "# TYPE mqdb_writable gauge");
        let _ = writeln!(o, "mqdb_writable {}", u8::from(facts.writable));
        let _ = writeln!(o, "# HELP mqdb_documents Documents in the store.");
        let _ = writeln!(o, "# TYPE mqdb_documents gauge");
        let _ = writeln!(o, "mqdb_documents {}", facts.documents);
        let _ = writeln!(o, "# HELP mqdb_store_bytes Size of the store file.");
        let _ = writeln!(o, "# TYPE mqdb_store_bytes gauge");
        let _ = writeln!(o, "mqdb_store_bytes {}", facts.store_bytes);
        let _ = writeln!(
            o,
            "# HELP mqdb_inflight_requests Requests being handled now."
        );
        let _ = writeln!(o, "# TYPE mqdb_inflight_requests gauge");
        let _ = writeln!(o, "mqdb_inflight_requests {}", self.inflight());

        let _ = writeln!(
            o,
            "# HELP mqdb_requests_total Requests by route and HTTP status."
        );
        let _ = writeln!(o, "# TYPE mqdb_requests_total counter");

        for ((route, status), n) in &g.requests {
            let _ = writeln!(
                o,
                "mqdb_requests_total{{route=\"{route}\",status=\"{status}\"}} {n}"
            );
        }

        let _ = writeln!(
            o,
            "# HELP mqdb_auth_failures_total Requests refused by authentication or for a missing scope."
        );
        let _ = writeln!(o, "# TYPE mqdb_auth_failures_total counter");

        for (reason, n) in AUTH_REASONS.iter().zip(g.auth_failures) {
            let _ = writeln!(o, "mqdb_auth_failures_total{{reason=\"{reason}\"}} {n}");
        }

        let _ = writeln!(
            o,
            "# HELP mqdb_request_duration_seconds Request latency by route."
        );
        let _ = writeln!(o, "# TYPE mqdb_request_duration_seconds histogram");

        for (route, l) in &g.latency {
            let mut cum = 0;

            for (i, b) in BUCKETS.iter().enumerate() {
                cum += l.buckets[i];
                let _ = writeln!(
                    o,
                    "mqdb_request_duration_seconds_bucket{{route=\"{route}\",le=\"{b}\"}} {cum}"
                );
            }

            let _ = writeln!(
                o,
                "mqdb_request_duration_seconds_bucket{{route=\"{route}\",le=\"+Inf\"}} {}",
                l.count
            );
            let _ = writeln!(
                o,
                "mqdb_request_duration_seconds_sum{{route=\"{route}\"}} {}",
                l.sum
            );
            let _ = writeln!(
                o,
                "mqdb_request_duration_seconds_count{{route=\"{route}\"}} {}",
                l.count
            );
        }

        render_queries(&mut o, &g.queries);
        render_stats(&mut o, &crate::stats::snapshot());
        o
    }
}

fn render_queries(o: &mut String, queries: &BTreeMap<&'static str, Queries>) {
    let _ = writeln!(
        o,
        "# HELP mqdb_query_duration_seconds SQL execution time by statement type; quantiles cover the last {QUERY_WINDOW}."
    );
    let _ = writeln!(o, "# TYPE mqdb_query_duration_seconds summary");

    for (kind, q) in queries {
        let mut sorted: Vec<f64> = q.recent.iter().copied().collect();
        sorted.sort_unstable_by(f64::total_cmp);

        for quantile in [0.5, 0.95] {
            // Nearest rank.
            let rank = (quantile * sorted.len() as f64).ceil() as usize;
            let _ = writeln!(
                o,
                "mqdb_query_duration_seconds{{type=\"{kind}\",quantile=\"{quantile}\"}} {}",
                sorted[rank.max(1) - 1]
            );
        }

        let _ = writeln!(
            o,
            "mqdb_query_duration_seconds_sum{{type=\"{kind}\"}} {}",
            q.sum
        );
        let _ = writeln!(
            o,
            "mqdb_query_duration_seconds_count{{type=\"{kind}\"}} {}",
            q.count
        );
    }
}

fn render_stats(o: &mut String, s: &crate::stats::Snapshot) {
    for (name, help, value) in [
        (
            "mqdb_zone_map_documents_checked_total",
            "Documents tested against zone maps by scans.",
            s.zone_map_checked,
        ),
        (
            "mqdb_zone_map_documents_pruned_total",
            "Documents skipped by zone maps.",
            s.zone_map_pruned,
        ),
        (
            "mqdb_doc_cache_hits_total",
            "Lazy document cache hits (read-only server).",
            s.doc_cache_hits,
        ),
        (
            "mqdb_doc_cache_misses_total",
            "Lazy document cache misses (read-only server).",
            s.doc_cache_misses,
        ),
    ] {
        let _ = writeln!(o, "# HELP {name} {help}");
        let _ = writeln!(o, "# TYPE {name} counter");
        let _ = writeln!(o, "{name} {value}");
    }
    for (name, help, t) in [
        (
            "mqdb_fsync_duration_seconds",
            "Time spent in fsync.",
            s.fsync,
        ),
        (
            "mqdb_wal_commit_duration_seconds",
            "Time writing and syncing write-ahead log commits.",
            s.wal_commit,
        ),
    ] {
        let _ = writeln!(o, "# HELP {name} {help}");
        let _ = writeln!(o, "# TYPE {name} summary");
        let _ = writeln!(o, "{name}_sum {}", t.total.as_secs_f64());
        let _ = writeln!(o, "{name}_count {}", t.count);
    }
}

/// Maps a request path to a fixed label, so unknown paths cannot create
/// unbounded label values.
pub fn route_label(path: &str) -> &'static str {
    match path {
        "/sql" => "sql",
        "/sql/transaction" => "sql_transaction",
        "/documents" => "documents",
        "/branches" => "branches",
        p if p.starts_with("/branches/") => "branches",
        "/health" | "/health/live" | "/health/ready" | "/healthz" | "/readyz" => "health",
        "/version" => "version",
        "/metrics" => "metrics",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> StoreFacts {
        StoreFacts {
            version: "9.9.9",
            store_format: 8,
            documents: 3,
            store_bytes: 4096,
            writable: true,
        }
    }

    fn value(text: &str, series: &str) -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
            .unwrap_or_else(|| panic!("no series {series}\n{text}"))
            .parse()
            .unwrap()
    }

    #[test]
    fn counts_requests_by_route_and_status() {
        let m = Metrics::new();
        for _ in 0..3 {
            m.start();
            m.finish("sql", 200, Duration::from_millis(2));
        }
        m.start();
        m.finish("sql", 400, Duration::from_millis(2));
        let t = m.render(&facts());
        assert_eq!(
            value(&t, "mqdb_requests_total{route=\"sql\",status=\"200\"}"),
            3.0
        );
        assert_eq!(
            value(&t, "mqdb_requests_total{route=\"sql\",status=\"400\"}"),
            1.0
        );
    }

    #[test]
    fn histogram_buckets_are_cumulative_and_consistent() {
        let m = Metrics::new();
        for ms in [0, 3, 3, 40, 20_000] {
            m.start();
            m.finish("mq", 200, Duration::from_millis(ms));
        }
        let t = m.render(&facts());
        let b = |le: &str| {
            value(
                &t,
                &format!("mqdb_request_duration_seconds_bucket{{route=\"mq\",le=\"{le}\"}}"),
            )
        };
        assert_eq!(b("0.001"), 1.0);
        assert_eq!(b("0.005"), 3.0);
        assert_eq!(b("0.05"), 4.0);
        assert_eq!(b("10"), 4.0);
        assert_eq!(b("+Inf"), 5.0);
        assert_eq!(
            value(&t, "mqdb_request_duration_seconds_count{route=\"mq\"}"),
            5.0
        );
        assert!(
            (value(&t, "mqdb_request_duration_seconds_sum{route=\"mq\"}") - 20.046).abs() < 1e-6
        );
    }

    #[test]
    fn inflight_goes_up_and_down() {
        let m = Metrics::new();
        m.start();
        m.start();
        assert_eq!(m.inflight(), 2);
        m.finish("sql", 200, Duration::ZERO);
        assert_eq!(m.inflight(), 1);
        assert_eq!(value(&m.render(&facts()), "mqdb_inflight_requests"), 1.0);
    }

    #[test]
    fn store_facts_and_build_info_are_exposed() {
        let t = Metrics::new().render(&facts());
        assert_eq!(value(&t, "mqdb_documents"), 3.0);
        assert_eq!(value(&t, "mqdb_store_bytes"), 4096.0);
        assert_eq!(value(&t, "mqdb_writable"), 1.0);
        assert_eq!(
            value(&t, "mqdb_build_info{version=\"9.9.9\",store_format=\"8\"}"),
            1.0
        );
    }

    #[test]
    fn query_quantiles_are_per_type_over_a_window() {
        let m = Metrics::new();
        for ms in 1..=100 {
            m.observe_query("select", Duration::from_millis(ms));
        }
        m.observe_query("insert", Duration::from_millis(7));
        let t = m.render(&facts());
        let q = |kind: &str, quantile: &str| {
            value(
                &t,
                &format!("mqdb_query_duration_seconds{{type=\"{kind}\",quantile=\"{quantile}\"}}"),
            )
        };
        assert_eq!(q("select", "0.5"), 0.05);
        assert_eq!(q("select", "0.95"), 0.095);
        assert_eq!(q("insert", "0.95"), 0.007);

        for _ in 0..QUERY_WINDOW {
            m.observe_query("select", Duration::from_secs(1));
        }
        let t = m.render(&facts());
        assert_eq!(
            value(
                &t,
                "mqdb_query_duration_seconds{type=\"select\",quantile=\"0.5\"}"
            ),
            1.0
        );
        assert_eq!(
            value(&t, "mqdb_query_duration_seconds_count{type=\"select\"}"),
            (100 + QUERY_WINDOW) as f64
        );
    }

    #[test]
    fn unknown_paths_share_one_label() {
        assert_eq!(route_label("/sql"), "sql");
        assert_eq!(route_label("/sql/transaction"), "sql_transaction");
        assert_eq!(route_label("/health/ready"), "health");
        assert_eq!(route_label("/../../etc/passwd"), "other");
        assert_eq!(route_label("/sql/1234"), "other");
    }
}
