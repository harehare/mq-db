//! API key / basic auth, rate limiting and the request timeout.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};

pub(crate) struct ServeSecurity {
    pub(crate) api_key: Option<String>,
    /// A key that authenticates but may not change data.
    pub(crate) read_api_key: Option<String>,
    pub(crate) basic_auth: Option<String>,
    pub(crate) rate_limiter: Option<RateLimiter>,
    pub(crate) timeout: Option<Duration>,
}

/// What an authenticated request may do. Handlers that change data check it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Full,
    ReadOnly,
}

/// Fixed-window per-IP rate limiter (1-second windows).
pub(crate) struct RateLimiter {
    pub(crate) windows: Mutex<HashMap<String, (u32, Instant)>>,
    pub(crate) limit_per_second: u32,
}

impl RateLimiter {
    pub(crate) fn new(limit_per_second: u32) -> Self {
        Self {
            windows: Mutex::new(HashMap::new()),
            limit_per_second,
        }
    }

    pub(crate) fn allow(&self, ip: &str) -> bool {
        let mut map = self.windows.lock().unwrap();
        let now = Instant::now();

        // Prune stale entries when the table grows large to prevent unbounded memory use.
        if map.len() > 10_000 {
            map.retain(|_, (_, ts)| now.duration_since(*ts) < Duration::from_secs(2));
        }

        let entry = map.entry(ip.to_string()).or_insert((0, now));

        if now.duration_since(entry.1) >= Duration::from_secs(1) {
            *entry = (1, now);
            true
        } else if entry.0 < self.limit_per_second {
            entry.0 += 1;
            true
        } else {
            false
        }
    }
}

pub(crate) async fn serve_security(
    State(security): State<Arc<ServeSecurity>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(limiter) = &security.rate_limiter
        && !limiter.allow(&addr.ip().to_string())
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, HeaderValue::from_static("1"))],
            "Too Many Requests",
        )
            .into_response();
    }

    let probe = matches!(request.uri().path(), "/health/live" | "/health/ready");
    let access = if probe {
        Access::Full // answers nothing but liveness
    } else {
        match authenticate(&security, &request) {
            Some(access) => access,
            None => return auth_error_response(&security),
        }
    };
    let mut request = request;
    request.extensions_mut().insert(access);

    match security.timeout {
        Some(d) => match tokio::time::timeout(d, next.run(request)).await {
            Ok(resp) => resp,
            Err(_) => (StatusCode::REQUEST_TIMEOUT, "Request timed out").into_response(),
        },
        None => next.run(request).await,
    }
}

/// Compares secrets without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// What the request is allowed to do, or `None` if it is not authenticated.
pub(crate) fn authenticate(security: &ServeSecurity, request: &Request) -> Option<Access> {
    if let Some(expected) = &security.api_key {
        let provided = [
            request
                .headers()
                .get("api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            bearer_token(request),
        ];
        let is = |key: &str| provided.iter().flatten().any(|p| same(p, key));
        if is(expected) {
            return Some(Access::Full);
        }
        if security.read_api_key.as_deref().is_some_and(is) {
            return Some(Access::ReadOnly);
        }

        // API key configured but not matched; only continue to basic-auth if it is also set.
        security.basic_auth.as_ref()?;
    }

    if let Some(expected) = &security.basic_auth {
        let provided = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Basic "))
            .and_then(|encoded| STANDARD.decode(encoded).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok());

        return provided
            .as_deref()
            .is_some_and(|p| same(p, expected))
            .then_some(Access::Full);
    }

    Some(Access::Full)
}

pub(crate) fn bearer_token(request: &Request) -> Option<String> {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
}

pub(crate) fn auth_error_response(security: &ServeSecurity) -> Response {
    if security.basic_auth.is_some() {
        (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(r#"Basic realm="mq-db""#),
            )],
            "Unauthorized",
        )
            .into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
    }
}

#[cfg(test)]
mod serve_security_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use rstest::rstest;

    fn security(api_key: Option<&str>, basic_auth: Option<&str>) -> ServeSecurity {
        ServeSecurity {
            api_key: api_key.map(str::to_owned),
            read_api_key: None,
            basic_auth: basic_auth.map(str::to_owned),
            rate_limiter: None,
            timeout: None,
        }
    }

    fn check_auth(security: &ServeSecurity, request: &Request) -> bool {
        authenticate(security, request).is_some()
    }

    fn basic_header(user: &str, pass: &str) -> String {
        format!("Basic {}", STANDARD.encode(format!("{user}:{pass}")))
    }

    #[test]
    fn auth_disabled_always_passes() {
        let sec = security(None, None);
        let req = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(check_auth(&sec, &req));
    }

    #[rstest]
    #[case(Some("api-key"), "secret", true)]
    #[case(Some("api-key"), "wrong", false)]
    #[case(None, "", false)]
    fn api_key_via_header(
        #[case] header_name: Option<&str>,
        #[case] header_value: &str,
        #[case] expected: bool,
    ) {
        let sec = security(Some("secret"), None);
        let mut builder = HttpRequest::builder();
        if let Some(name) = header_name {
            builder = builder.header(name, header_value);
        }
        let req = builder.body(Body::empty()).unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[rstest]
    #[case("secret", true)]
    #[case("wrong", false)]
    fn api_key_via_bearer(#[case] token: &str, #[case] expected: bool) {
        let sec = security(Some("secret"), None);
        let req = HttpRequest::builder()
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[rstest]
    #[case("admin", "pass", true)]
    #[case("admin", "wrong", false)]
    #[case("other", "pass", false)]
    fn basic_auth(#[case] user: &str, #[case] pass: &str, #[case] expected: bool) {
        let sec = security(None, Some("admin:pass"));
        let req = HttpRequest::builder()
            .header("authorization", basic_header(user, pass))
            .body(Body::empty())
            .unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[test]
    fn basic_auth_no_header_rejected() {
        let sec = security(None, Some("admin:pass"));
        let req = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(!check_auth(&sec, &req));
    }

    #[test]
    fn api_key_and_basic_auth_either_grants_access() {
        let sec = security(Some("secret"), Some("admin:pass"));

        let via_key = HttpRequest::builder()
            .header("api-key", "secret")
            .body(Body::empty())
            .unwrap();
        assert!(check_auth(&sec, &via_key));

        let via_basic = HttpRequest::builder()
            .header("authorization", basic_header("admin", "pass"))
            .body(Body::empty())
            .unwrap();
        assert!(check_auth(&sec, &via_basic));

        let neither = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(!check_auth(&sec, &neither));
    }

    #[rstest]
    #[case(5, 5, 0)]
    #[case(5, 10, 5)]
    #[case(1, 3, 2)]
    #[case(10, 3, 0)]
    fn rate_limiter_same_window(
        #[case] limit: u32,
        #[case] requests: u32,
        #[case] expected_rejections: u32,
    ) {
        let limiter = RateLimiter::new(limit);
        let rejections = (0..requests)
            .filter(|_| !limiter.allow("127.0.0.1"))
            .count() as u32;
        assert_eq!(rejections, expected_rejections);
    }

    #[test]
    fn rate_limiter_different_ips_are_independent() {
        let limiter = RateLimiter::new(2);
        assert!(limiter.allow("1.2.3.4"));
        assert!(limiter.allow("1.2.3.4"));
        assert!(!limiter.allow("1.2.3.4"));

        assert!(limiter.allow("5.6.7.8"));
        assert!(limiter.allow("5.6.7.8"));
        assert!(!limiter.allow("5.6.7.8"));
    }

    #[test]
    fn rate_limiter_window_resets_after_one_second() {
        let limiter = RateLimiter::new(1);
        assert!(limiter.allow("127.0.0.1"));
        assert!(!limiter.allow("127.0.0.1"));

        {
            let mut map = limiter.windows.lock().unwrap();
            if let Some(entry) = map.get_mut("127.0.0.1") {
                entry.1 = Instant::now() - Duration::from_secs(2);
            }
        }
        assert!(limiter.allow("127.0.0.1"));
    }

    #[test]
    fn a_read_key_authenticates_but_only_to_read() {
        let mut sec = security(Some("full"), None);
        sec.read_api_key = Some("look".into());
        let with = |header: &str, value: &str| {
            HttpRequest::builder()
                .header(header, value)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            authenticate(&sec, &with("api-key", "full")),
            Some(Access::Full)
        );
        assert_eq!(
            authenticate(&sec, &with("authorization", "Bearer full")),
            Some(Access::Full)
        );
        assert_eq!(
            authenticate(&sec, &with("api-key", "look")),
            Some(Access::ReadOnly)
        );
        assert_eq!(
            authenticate(&sec, &with("authorization", "Bearer look")),
            Some(Access::ReadOnly)
        );
        assert_eq!(authenticate(&sec, &with("api-key", "other")), None);
        assert_eq!(authenticate(&sec, &with("api-key", "loo")), None);
        assert_eq!(authenticate(&sec, &with("api-key", "")), None);
        let none = HttpRequest::builder().body(Body::empty()).unwrap();
        assert_eq!(authenticate(&sec, &none), None);
        // Without a read key configured, nothing is read-only.
        let sec = security(Some("full"), None);
        assert_eq!(authenticate(&sec, &with("api-key", "look")), None);
    }

    #[test]
    fn secrets_are_compared_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
        assert!(!same("", "a"));
        assert!(same("", ""));
    }
}
