//! Which `Host` a request may name.

use axum::{
    extract::Request,
    http::{header, uri::Authority},
};
use std::net::IpAddr;

/// Refuses names an attacker's DNS could point at this server, so that a web page
/// cannot pass for the same origin. An address or `localhost` cannot be such a name.
#[derive(Debug, Default)]
pub(crate) struct AllowedHosts(Vec<String>);

impl AllowedHosts {
    /// Accepts `names` besides addresses and `localhost`.
    pub(crate) fn new(names: &[String]) -> Self {
        Self(names.iter().map(|n| normalized(n)).collect())
    }

    /// A request without a host passes: browsers always send one.
    pub(crate) fn allows(&self, request: &Request) -> bool {
        let given = request.headers().get_all(header::HOST).iter();

        given.map(|v| v.to_str().ok()).all(|v| self.allows_host(v))
            && request
                .uri()
                .authority()
                .is_none_or(|a| self.allows_host(Some(a.as_str())))
    }

    fn allows_host(&self, host: Option<&str>) -> bool {
        let Some(authority) = host.and_then(|h| h.parse::<Authority>().ok()) else {
            return false;
        };
        let name = normalized(authority.host());
        let address = name
            .strip_prefix('[')
            .and_then(|n| n.strip_suffix(']'))
            .unwrap_or(&name);

        address.parse::<IpAddr>().is_ok()
            || name == "localhost"
            || name.ends_with(".localhost")
            || self.0.contains(&name)
    }
}

fn normalized(name: &str) -> String {
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use rstest::rstest;

    fn allows(builder: axum::http::request::Builder) -> bool {
        AllowedHosts::new(&["Docs.internal".to_string()])
            .allows(&builder.body(Body::empty()).unwrap())
    }

    #[rstest]
    #[case("localhost", true)]
    #[case("LOCALHOST.:7878", true)]
    #[case("app.localhost", true)]
    #[case("127.0.0.1:7878", true)]
    #[case("[::1]:7878", true)]
    #[case("192.168.0.5", true)]
    #[case("docs.internal:80", true)]
    #[case("evil.example", false)]
    #[case("evil.example:7878", false)]
    #[case("127.0.0.1.evil.example", false)]
    #[case("localhost.evil.example", false)]
    #[case("notlocalhost", false)]
    #[case("", false)]
    fn only_known_hosts_pass(#[case] host: &str, #[case] expected: bool) {
        assert_eq!(allows(Request::builder().header("host", host)), expected);
    }

    #[test]
    fn a_name_in_the_target_or_a_second_header_is_checked_too() {
        assert!(allows(Request::builder()));
        assert!(!allows(
            Request::builder()
                .uri("http://evil.example/health")
                .header("host", "localhost")
        ));
        assert!(!allows(
            Request::builder()
                .header("host", "localhost")
                .header("host", "evil.example")
        ));
    }
}
