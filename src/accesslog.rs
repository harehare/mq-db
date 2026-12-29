//! Structured request logs for `mq-db serve`: one JSON object per line, with
//! the caller's W3C trace id so a request can be followed across services.
//!
//! The SQL text and the client address are never logged.

use std::time::Duration;

use crate::metrics::AuthFailure;
use crate::platform::{SystemTime, UNIX_EPOCH};

/// The ids of a W3C `traceparent` header (`00-<trace-id>-<parent-id>-<flags>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub parent_id: String,
}

/// Parses a `traceparent` value; `None` if malformed.
pub fn parse_traceparent(value: &str) -> Option<TraceContext> {
    let mut parts = value.trim().split('-');
    let (version, trace, parent, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let hex = |s: &str, n: usize| {
        s.len() == n && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if !hex(version, 2) || version == "ff" || !hex(flags, 2) || !hex(trace, 32) || !hex(parent, 16)
    {
        return None;
    }
    // Version 00 has exactly four fields; later versions may append more.
    if version == "00" && parts.next().is_some() {
        return None;
    }

    if trace.bytes().all(|b| b == b'0') || parent.bytes().all(|b| b == b'0') {
        return None;
    }

    Some(TraceContext {
        trace_id: trace.to_string(),
        parent_id: parent.to_string(),
    })
}

/// `2026-12-06T09:05:03.042Z` for a Unix time.
pub fn format_timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// What is known about one finished request.
pub struct Entry<'a> {
    pub route: &'a str,
    pub status: u16,
    pub took: Duration,
    pub trace: Option<&'a TraceContext>,
    /// The id of the API key the request used, if it was authenticated.
    pub key_id: Option<&'a str>,
    pub auth_failure: Option<AuthFailure>,
}

/// One log line without newline; `slow` logs at `warn`.
pub fn render(at: SystemTime, e: &Entry<'_>, slow: bool) -> String {
    let mut v = serde_json::json!({
        "ts": format_timestamp(at),
        "level": if slow || e.status >= 500 { "warn" } else { "info" },
        "msg": if slow { "slow query" } else { "request" },
        "route": e.route,
        "status": e.status,
        "duration_ms": (e.took.as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0,
    });
    if let Some(t) = e.trace {
        v["trace_id"] = t.trace_id.clone().into();
        v["parent_span_id"] = t.parent_id.clone().into();
    }

    if let Some(k) = e.key_id {
        v["key_id"] = k.into();
    }

    if let Some(f) = e.auth_failure {
        v["reason"] = f.reason().into();

        if let AuthFailure::InsufficientScope(scope) = f {
            v["missing_scope"] = scope.into();
        }
    }

    v.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PARENT: &str = "00f067aa0ba902b7";

    #[test]
    fn a_valid_traceparent_is_read() {
        let t = parse_traceparent(&format!("00-{TRACE}-{PARENT}-01")).unwrap();
        assert_eq!((t.trace_id.as_str(), t.parent_id.as_str()), (TRACE, PARENT));
        // Unknown future versions may carry extra fields.
        assert!(parse_traceparent(&format!("01-{TRACE}-{PARENT}-01-extra")).is_some());
    }

    #[test]
    fn a_malformed_traceparent_is_ignored() {
        for bad in [
            "",
            "garbage",
            &format!("00-{TRACE}-{PARENT}"),
            &format!("00-{}-{PARENT}-01", &TRACE[..31]),
            &format!("00-{TRACE}-{}-01", &PARENT[..15]),
            &format!("00-{}-{PARENT}-01", TRACE.to_uppercase()),
            &format!("00-{}-{PARENT}-01", "z".repeat(32)),
            &format!("00-{}-{PARENT}-01", "0".repeat(32)),
            &format!("00-{TRACE}-{}-01", "0".repeat(16)),
            &format!("ff-{TRACE}-{PARENT}-01"),
            &format!("00-{TRACE}-{PARENT}-01-extra"),
        ] {
            assert!(parse_traceparent(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        let at = |s: u64, ms: u32| UNIX_EPOCH + Duration::new(s, ms * 1_000_000);
        assert_eq!(format_timestamp(at(0, 0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_timestamp(at(951_782_400, 5)),
            "2000-02-29T00:00:00.005Z"
        );
        assert_eq!(
            format_timestamp(at(1_798_765_503, 42)),
            "2027-01-01T01:05:03.042Z"
        );
        assert_eq!(
            format_timestamp(at(4_102_444_799, 999)),
            "2099-12-31T23:59:59.999Z"
        );
    }

    #[test]
    fn a_line_has_the_documented_fields_and_nothing_else() {
        let ctx = parse_traceparent(&format!("00-{TRACE}-{PARENT}-01")).unwrap();
        let line = render(
            UNIX_EPOCH,
            &Entry {
                route: "sql",
                status: 200,
                took: Duration::from_micros(12_345),
                trace: Some(&ctx),
                key_id: Some("gateway"),
                auth_failure: None,
            },
            false,
        );
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["level"], "info");
        assert_eq!(v["msg"], "request");
        assert_eq!(v["route"], "sql");
        assert_eq!(v["status"], 200);
        assert_eq!(v["duration_ms"], 12.345);
        assert_eq!(v["trace_id"], TRACE);
        assert_eq!(v["parent_span_id"], PARENT);
        assert_eq!(v["key_id"], "gateway");
        assert_eq!(v.as_object().unwrap().len(), 9);
        assert!(!line.contains('\n'));
    }

    #[test]
    fn slow_queries_and_server_errors_are_warnings_and_no_trace_means_no_field() {
        let e = Entry {
            route: "sql",
            status: 200,
            took: Duration::from_secs(2),
            trace: None,
            key_id: None,
            auth_failure: None,
        };
        let v: serde_json::Value = serde_json::from_str(&render(UNIX_EPOCH, &e, true)).unwrap();
        assert_eq!(
            (v["level"].as_str(), v["msg"].as_str()),
            (Some("warn"), Some("slow query"))
        );
        assert!(v.get("trace_id").is_none() && v.get("key_id").is_none());
        let e = Entry {
            route: "mq",
            status: 500,
            took: Duration::ZERO,
            trace: None,
            key_id: None,
            auth_failure: None,
        };
        let v: serde_json::Value = serde_json::from_str(&render(UNIX_EPOCH, &e, false)).unwrap();
        assert_eq!(v["level"], "warn");
    }
}
