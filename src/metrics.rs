//! Request metrics for `mq-db serve`, rendered in the Prometheus text format.
//!
//! Deliberately dependency-free and low-cardinality: labels come from a fixed
//! set (route, status), never from SQL text, paths or client addresses.

use std::collections::BTreeMap;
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

#[derive(Default)]
struct Inner {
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
        o
    }
}

/// Maps a request path to a fixed label, so unknown paths cannot create
/// unbounded label values.
pub fn route_label(path: &str) -> &'static str {
    match path {
        "/sql" => "sql",
        "/documents" => "documents",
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
    fn unknown_paths_share_one_label() {
        assert_eq!(route_label("/sql"), "sql");
        assert_eq!(route_label("/health/ready"), "health");
        assert_eq!(route_label("/../../etc/passwd"), "other");
        assert_eq!(route_label("/sql/1234"), "other");
    }
}
