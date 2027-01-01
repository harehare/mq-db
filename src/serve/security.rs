//! API key / basic auth, rate limiting and the request timeout.

use std::{
    collections::{HashMap, VecDeque},
    hash::{BuildHasher, RandomState},
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use mq_db::metrics::AuthFailure;

use super::hosts::AllowedHosts;
use super::keys::{Access, KeySet, hash_secret, same_hash};

const RATE_WINDOW: Duration = Duration::from_secs(1);
const RATE_SHARDS: usize = 16;

pub(crate) struct ServeSecurity {
    /// The keys accepted now; replaced as a whole when the keys file is reloaded.
    pub(crate) keys: RwLock<Arc<KeySet>>,
    pub(crate) basic_auth: Option<String>,
    /// The hosts a request may name; `None` accepts any.
    pub(crate) hosts: Option<AllowedHosts>,
    pub(crate) rate_limiter: Option<RateLimiter>,
    pub(crate) timeout: Option<Duration>,
    /// Longest a client may take to send a request body.
    pub(crate) body_read_timeout: Duration,
    pub(crate) max_body_bytes: usize,
    /// Set once the store is loaded; until then only probes are answered.
    pub(crate) ready: Arc<AtomicBool>,
}

impl ServeSecurity {
    fn keys(&self) -> Arc<KeySet> {
        self.keys.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The request timeout, for handlers that apply it themselves.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestTimeout(pub(crate) Option<Duration>);

/// The id of the key a request used, put on the response so the request log can name it.
#[derive(Clone, Debug)]
pub(crate) struct KeyId(pub(crate) Arc<str>);

/// Sliding-window per-IP rate limiter: no 1-second span admits more than the limit.
pub(crate) struct RateLimiter {
    shards: [Mutex<RateShard>; RATE_SHARDS],
    hasher: RandomState,
    limit_per_second: u32,
}

#[derive(Default)]
struct RateShard {
    /// Times of the requests admitted within the window, oldest first.
    clients: HashMap<IpAddr, VecDeque<Instant>>,
    swept: Option<Instant>,
}

impl RateShard {
    fn allow(&mut self, ip: IpAddr, now: Instant, limit: u32) -> bool {
        let live = |t: &Instant| now.duration_since(*t) < RATE_WINDOW;

        // Drop idle clients once per window so the table does not grow without bound.
        if self.swept.is_none_or(|t| !live(&t)) {
            self.clients.retain(|_, hits| hits.back().is_some_and(live));
            self.swept = Some(now);
        }

        let hits = self.clients.entry(ip).or_default();

        while hits.front().is_some_and(|t| !live(t)) {
            hits.pop_front();
        }

        let allowed = hits.len() < limit as usize;

        if allowed {
            hits.push_back(now);
        }

        allowed
    }
}

/// The address a client is counted by: an IPv6 client can pick any address in
/// its /64, so the whole /64 counts as one.
fn client_prefix(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (!0 << 64))),
        v4 => v4,
    }
}

impl RateLimiter {
    pub(crate) fn new(limit_per_second: u32) -> Self {
        Self {
            shards: Default::default(),
            hasher: RandomState::new(),
            limit_per_second,
        }
    }

    pub(crate) fn allow(&self, ip: IpAddr) -> bool {
        let ip = client_prefix(ip);
        let mut shard = self.shard(ip);
        // Read the clock under the lock so each log stays in time order.
        shard.allow(ip, Instant::now(), self.limit_per_second)
    }

    fn shard(&self, ip: IpAddr) -> MutexGuard<'_, RateShard> {
        let index = self.hasher.hash_one(ip) as usize % RATE_SHARDS;
        self.shards[index].lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Whether a web page of another site could have sent this change without the
/// browser asking first. Such a request carries cached Basic credentials, a
/// client certificate, or needs none; one with a JSON body is always asked for.
fn is_forged_by_a_page(request: &Request) -> bool {
    let headers = request.headers();
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("application/json"));

    !json
        && !request.method().is_safe()
        && headers
            .get("sec-fetch-site")
            .is_some_and(|site| site != "same-origin" && site != "none")
}

pub(crate) async fn serve_security(
    State(security): State<Arc<ServeSecurity>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let probe = matches!(
        request.uri().path(),
        "/health/live" | "/health/ready" | "/healthz" | "/readyz"
    );
    // A 429 on a probe would get a busy but healthy server restarted or unrouted.
    if !probe
        && let Some(limiter) = &security.rate_limiter
        && !limiter.allow(addr.ip())
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, HeaderValue::from_static("1"))],
            "Too Many Requests",
        )
            .into_response();
    }
    if !probe && !security.ready.load(Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, "Starting").into_response();
    }

    if !probe && security.hosts.as_ref().is_some_and(|h| !h.allows(&request)) {
        return (
            StatusCode::FORBIDDEN,
            "Unknown host; name it with --allow-host",
        )
            .into_response();
    }

    if is_forged_by_a_page(&request) {
        return (StatusCode::FORBIDDEN, "Cross-site request refused").into_response();
    }

    let access = if probe {
        Access::full("probe") // answers nothing but liveness
    } else {
        match authenticate(&security, &request) {
            Ok(access) => access,
            Err(failure) => {
                let mut response = auth_error_response(&security);
                response.extensions_mut().insert(failure);
                return response;
            }
        }
    };
    let key_id = KeyId(access.key_id.clone());
    let denied = access.denied.clone();
    let mut request = request;
    request.extensions_mut().insert(access);

    let started = Instant::now();
    // A write can't be abandoned (we'd answer 408 while it still commits), so read
    // the body under a deadline first; handlers apply the time left themselves.
    let may_write = !request.method().is_safe();

    if may_write {
        let limit = security.body_read_timeout;
        let d = security.timeout.map_or(limit, |t| t.min(limit));
        let (parts, body) = request.into_parts();
        let read = axum::body::to_bytes(body, security.max_body_bytes);

        match tokio::time::timeout(d, read).await {
            Ok(Ok(bytes)) => request = Request::from_parts(parts, axum::body::Body::from(bytes)),
            Ok(Err(_)) => {
                return (StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large").into_response();
            }
            Err(_) => return (StatusCode::REQUEST_TIMEOUT, "Request timed out").into_response(),
        }
    }

    let remaining = security
        .timeout
        .map(|d| d.saturating_sub(started.elapsed()));
    request.extensions_mut().insert(RequestTimeout(remaining));

    let mut response = match security.timeout.filter(|_| !may_write) {
        Some(d) => match tokio::time::timeout(d, next.run(request)).await {
            Ok(resp) => resp,
            Err(_) => (StatusCode::REQUEST_TIMEOUT, "Request timed out").into_response(),
        },
        None => next.run(request).await,
    };
    response.extensions_mut().insert(key_id);

    if let Some(scope) = denied.get() {
        response
            .extensions_mut()
            .insert(AuthFailure::InsufficientScope(scope.name()));
    }

    response
}

/// Compares secrets by hash, so the time taken tells neither where they differ
/// nor how long the expected one is.
fn same(a: &str, b: &str) -> bool {
    same_hash(&hash_secret(a), &hash_secret(b))
}

/// What the request is allowed to do, or why it is not authenticated.
pub(crate) fn authenticate(
    security: &ServeSecurity,
    request: &Request,
) -> Result<Access, AuthFailure> {
    let keys = security.keys();

    if keys.is_empty() && security.basic_auth.is_none() {
        return Ok(Access::full("anonymous")); // no authentication configured
    }

    let headers = request.headers();
    let mut failure =
        if headers.contains_key("api-key") || headers.contains_key(header::AUTHORIZATION) {
            AuthFailure::InvalidCredentials
        } else {
            AuthFailure::MissingCredentials
        };

    if !keys.is_empty() {
        let provided = [
            headers.get("api-key").and_then(|v| v.to_str().ok()),
            credentials(request, "Bearer"),
        ];
        for key in provided.iter().flatten() {
            match keys.authenticate(key) {
                Ok(access) => return Ok(access),
                Err(AuthFailure::ExpiredKey) => failure = AuthFailure::ExpiredKey,
                Err(_) => {}
            }
        }
    }

    // Not a key; basic auth may still grant access.
    let Some(expected) = security.basic_auth.as_ref() else {
        return Err(failure);
    };
    let provided = credentials(request, "Basic")
        .and_then(|encoded| STANDARD.decode(encoded).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    provided
        .as_deref()
        .is_some_and(|p| same(p, expected))
        .then(|| Access::full("basic"))
        .ok_or(failure)
}

/// What follows `scheme` in the `Authorization` header. Scheme names are
/// case-insensitive.
fn credentials<'r>(request: &'r Request, scheme: &str) -> Option<&'r str> {
    let value = request
        .headers()
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (given, rest) = value.split_once(' ')?;

    given
        .eq_ignore_ascii_case(scheme)
        .then(|| rest.trim_start_matches(' '))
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
    use crate::serve::keys::{Scope, Scopes};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use rstest::rstest;

    fn security(api_key: Option<&str>, basic_auth: Option<&str>) -> ServeSecurity {
        let mut keys = KeySet::default();
        if let Some(k) = api_key {
            keys = keys.with_key("api-key", k, Scopes::all());
        }
        ServeSecurity {
            ready: Arc::new(AtomicBool::new(true)),
            keys: RwLock::new(Arc::new(keys)),
            basic_auth: basic_auth.map(str::to_owned),
            hosts: None,
            rate_limiter: None,
            timeout: None,
            body_read_timeout: Duration::from_secs(30),
            max_body_bytes: 1024,
        }
    }

    fn check_auth(security: &ServeSecurity, request: &Request) -> bool {
        authenticate(security, request).is_ok()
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

    fn ip(addr: &str) -> IpAddr {
        addr.parse().unwrap()
    }

    #[rstest]
    #[case(5, 5, 0)]
    #[case(5, 10, 5)]
    #[case(1, 3, 2)]
    #[case(10, 3, 0)]
    #[case(0, 3, 3)]
    fn rate_limiter_same_window(
        #[case] limit: u32,
        #[case] requests: u32,
        #[case] expected_rejections: u32,
    ) {
        let limiter = RateLimiter::new(limit);
        let rejections = (0..requests)
            .filter(|_| !limiter.allow(ip("127.0.0.1")))
            .count() as u32;
        assert_eq!(rejections, expected_rejections);
    }

    #[rstest]
    #[case("1.2.3.4", "5.6.7.8")]
    #[case("::1", "2001:db8::1")]
    fn rate_limiter_different_ips_are_independent(#[case] first: &str, #[case] second: &str) {
        let limiter = RateLimiter::new(2);
        for addr in [first, second] {
            assert!(limiter.allow(ip(addr)));
            assert!(limiter.allow(ip(addr)));
            assert!(!limiter.allow(ip(addr)));
        }
    }

    #[rstest]
    #[case::burst_across_boundary(&[(900, true), (950, true), (1000, false), (1100, false)])]
    #[case::frees_one_slot_at_a_time(&[(0, true), (500, true), (999, false), (1000, true), (1001, false), (1500, true)])]
    #[case::rejections_do_not_count(&[(0, true), (0, true), (500, false), (900, false), (1000, true), (1000, true)])]
    fn rate_limiter_sliding_window(#[case] requests: &[(u64, bool)]) {
        let mut shard = RateShard::default();
        let start = Instant::now();
        for &(millis, expected) in requests {
            let now = start + Duration::from_millis(millis);
            assert_eq!(
                shard.allow(ip("127.0.0.1"), now, 2),
                expected,
                "at {millis}ms"
            );
        }
    }

    #[test]
    fn rate_limiter_drops_idle_clients() {
        let mut shard = RateShard::default();
        let start = Instant::now();
        shard.allow(ip("1.2.3.4"), start, 1);
        shard.allow(ip("5.6.7.8"), start + RATE_WINDOW, 1);
        assert_eq!(shard.clients.len(), 1);
    }

    #[test]
    fn a_key_authenticates_with_its_own_scopes_only() {
        let keys = KeySet::default()
            .with_key("full", "full", Scopes::all())
            .with_key("look", "look", Scopes::of(&[Scope::Read, Scope::Metrics]));
        let mut sec = security(None, None);
        sec.keys = RwLock::new(Arc::new(keys));
        let with = |header: &str, value: &str| {
            HttpRequest::builder()
                .header(header, value)
                .body(Body::empty())
                .unwrap()
        };
        let id = |r: &Request| authenticate(&sec, r).ok().map(|a| a.key_id.to_string());
        assert_eq!(id(&with("api-key", "full")).as_deref(), Some("full"));
        assert_eq!(
            id(&with("authorization", "Bearer full")).as_deref(),
            Some("full")
        );
        assert_eq!(id(&with("api-key", "look")).as_deref(), Some("look"));
        let look = authenticate(&sec, &with("authorization", "Bearer look")).unwrap();
        assert!(look.has(Scope::Read) && look.has(Scope::Metrics));
        assert!(!look.has(Scope::Write) && !look.has(Scope::Schema) && !look.has(Scope::Documents));
        assert_eq!(id(&with("api-key", "other")), None);
        assert_eq!(id(&with("api-key", "loo")), None);
        assert_eq!(id(&with("api-key", "")), None);
        let none = HttpRequest::builder().body(Body::empty()).unwrap();
        assert_eq!(id(&none), None);
    }

    #[test]
    fn without_any_authentication_everything_is_allowed() {
        let sec = security(None, None);
        let req = HttpRequest::builder().body(Body::empty()).unwrap();
        let access = authenticate(&sec, &req).unwrap();
        assert!(access.has(Scope::Schema) && access.has(Scope::Metrics));
    }

    #[rstest]
    #[case::same_64("2001:db8::1", "2001:db8::2:3", false)]
    #[case::other_64("2001:db8::1", "2001:db8:0:1::1", true)]
    #[case::mapped_v4("::ffff:1.2.3.4", "1.2.3.4", false)]
    #[case::two_mapped_v4("::ffff:1.2.3.4", "::ffff:1.2.3.5", true)]
    fn an_ipv6_client_is_counted_by_its_64(
        #[case] first: &str,
        #[case] second: &str,
        #[case] admitted: bool,
    ) {
        let limiter = RateLimiter::new(1);
        assert!(limiter.allow(ip(first)));
        assert_eq!(limiter.allow(ip(second)), admitted);
    }

    #[rstest]
    #[case("bearer secret", true)]
    #[case("BEARER  secret", true)]
    #[case("basic YWRtaW46cGFzcw==", true)]
    #[case("Bearersecret", false)]
    #[case("Digest secret", false)]
    fn authorization_schemes_ignore_case(#[case] value: &str, #[case] expected: bool) {
        let sec = security(Some("secret"), Some("admin:pass"));
        let req = HttpRequest::builder()
            .header("authorization", value)
            .body(Body::empty())
            .unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[rstest]
    #[case::other_site("POST", Some("cross-site"), None, true)]
    #[case::other_port("POST", Some("same-site"), Some("text/plain"), true)]
    #[case::asked_first("POST", Some("cross-site"), Some("application/json"), false)]
    #[case::own_page("POST", Some("same-origin"), None, false)]
    #[case::typed_in("POST", Some("none"), None, false)]
    #[case::not_a_browser("POST", None, None, false)]
    #[case::only_reads("GET", Some("cross-site"), None, false)]
    fn a_page_of_another_site_cannot_send_a_change(
        #[case] method: &str,
        #[case] site: Option<&str>,
        #[case] content_type: Option<&str>,
        #[case] forged: bool,
    ) {
        let mut req = HttpRequest::builder().method(method);
        for (name, value) in [("sec-fetch-site", site), ("content-type", content_type)] {
            if let Some(value) = value {
                req = req.header(name, value);
            }
        }
        assert_eq!(
            is_forged_by_a_page(&req.body(Body::empty()).unwrap()),
            forged
        );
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
