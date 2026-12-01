//! SSRF guard for webhook targets, applied when a subscription is created or updated and again
//! right before every delivery; the delivery connects to exactly the addresses it vetted, so a DNS
//! answer that changes between the checks (rebinding) cannot reach the internal network.
//!
//! A URL is accepted only when it is http(s) (http can be switched off), has no user info, targets
//! port 80, 443 or a configured extra port, names a host with at least one dot that is not
//! `localhost`, `*.localhost`, `*.local` or `*.internal`, and every address it resolves to is
//! public. URLs are split the way `java.net.URI` splits them, so the messages are the Java ones.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::webhooks::address_rules;

pub const MAX_URL_LENGTH: usize = 2048;
/// Longest wait for a DNS answer; a delivery is also bounded by its own attempt deadline.
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const BLOCKED_SUFFIXES: &[&str] = &[".localhost", ".local", ".internal"];

/// A vetted target: connect to `addresses` and present `host` as Host and TLS SNI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
    /// The raw path and query (`/orders?x=1`), sent as the request target.
    pub request_target: String,
}

/// Resolves webhook host names (stubbed in tests, for example to simulate rebinding).
pub trait Resolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>>;
}

pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async move {
            let mut addresses: Vec<IpAddr> = Vec::new();
            if let Ok(found) = tokio::net::lookup_host((host, 0)).await {
                for address in found {
                    if !addresses.contains(&address.ip()) {
                        addresses.push(address.ip());
                    }
                }
            }
            addresses
        })
    }
}

/// A fixed DNS for tests: each registration is one answer; the last one repeats.
#[derive(Default)]
pub struct StubResolver {
    answers: Mutex<HashMap<String, Vec<Vec<IpAddr>>>>,
    hanging: Mutex<Vec<String>>,
}

impl StubResolver {
    /// `answers` are comma-separated address lists, returned in turn by successive lookups.
    pub fn register(&self, host: &str, answers: &[&str]) {
        let parsed = answers
            .iter()
            .map(|answer| {
                answer
                    .split(',')
                    .map(|address| address.trim().parse().expect("stub address"))
                    .collect()
            })
            .collect();
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(host.to_string(), parsed);
        self.hanging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|h| h != host);
    }

    /// Lookups of `host` never answer from now on (until it is registered again).
    pub fn hang(&self, host: &str) {
        self.hanging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(host.to_string());
    }
}

impl Resolver for StubResolver {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async move {
            if let Ok(literal) = host.parse::<IpAddr>() {
                return vec![literal];
            }
            let hangs = self
                .hanging
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|h| h == host);
            if hangs {
                return std::future::pending().await;
            }
            let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
            match answers.get_mut(host) {
                Some(list) if list.len() > 1 => list.remove(0),
                Some(list) => list.first().cloned().unwrap_or_default(),
                None => Vec::new(),
            }
        })
    }
}

pub struct UrlPolicy {
    allow_http: bool,
    allowed_ports: Vec<u16>,
    resolver: Arc<dyn Resolver>,
    allow_loopback: bool,
    resolve_timeout: Duration,
}

/// Why a URL must not be called.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
    /// A rule refuses the URL; the message is safe to show to its owner.
    #[error("{0}")]
    Blocked(String),
    /// The DNS lookup did not answer in time: transient, so a delivery is retried.
    #[error("Host {0} cannot be resolved (DNS lookup timed out)")]
    ResolveTimedOut(String),
}

impl From<String> for Rejection {
    fn from(reason: String) -> Self {
        Self::Blocked(reason)
    }
}

impl From<&str> for Rejection {
    fn from(reason: &str) -> Self {
        Self::Blocked(reason.to_string())
    }
}

/// The parts of a hierarchical URI, as `java.net.URI` reports them.
#[derive(Debug, PartialEq, Eq)]
struct Uri<'a> {
    scheme: &'a str,
    authority: &'a str,
    /// `None` when the authority is registry-based (Java's `getHost()` is null).
    host: Option<&'a str>,
    port: Option<u16>,
    path: &'a str,
    query: Option<&'a str>,
}

impl UrlPolicy {
    pub fn new(allow_http: bool, allowed_ports: Vec<u16>, resolver: Arc<dyn Resolver>) -> Self {
        Self {
            allow_http,
            allowed_ports,
            resolver,
            allow_loopback: false,
            resolve_timeout: RESOLVE_TIMEOUT,
        }
    }

    /// Replaces [`RESOLVE_TIMEOUT`] (tests).
    #[must_use]
    pub fn with_resolve_timeout(self, resolve_timeout: Duration) -> Self {
        Self {
            resolve_timeout,
            ..self
        }
    }

    /// Tests only: also accepts loopback addresses on any port, so a local receiver can act as
    /// the webhook target. Every other rule still applies.
    pub fn allowing_loopback_for_tests(
        allow_http: bool,
        allowed_ports: Vec<u16>,
        resolver: Arc<dyn Resolver>,
    ) -> Self {
        Self {
            allow_loopback: true,
            ..Self::new(allow_http, allowed_ports, resolver)
        }
    }

    /// # Errors
    ///
    /// Why the URL must not be called; the message is safe to show to its owner.
    pub async fn check(&self, url: &str) -> Result<Target, String> {
        self.vet(url)
            .await
            .map_err(|rejection| rejection.to_string())
    }

    /// [`check`](Self::check) that tells a refused URL from a DNS lookup that timed out. The
    /// host is resolved once, here; the returned [`Target`] pins the vetted addresses.
    ///
    /// # Errors
    ///
    /// [`Rejection::Blocked`] or [`Rejection::ResolveTimedOut`].
    pub async fn vet(&self, url: &str) -> Result<Target, Rejection> {
        if url.trim().is_empty() {
            return Err("URL is required".into());
        }
        if url.encode_utf16().count() > MAX_URL_LENGTH {
            return Err(format!("URL must be at most {MAX_URL_LENGTH} characters").into());
        }
        let uri = parse(url.trim())?;
        let scheme = uri.scheme.to_ascii_lowercase();
        if scheme != "https" && scheme != "http" {
            return Err("URL must use http or https".into());
        }
        if scheme == "http" && !self.allow_http {
            return Err("URL must use https".into());
        }
        if uri.authority.contains('@') {
            return Err("URL must not contain credentials".into());
        }
        let host = host(&uri)?;
        let https = scheme == "https";
        let port = uri.port.unwrap_or(if https { 443 } else { 80 });
        let Ok(addresses) =
            tokio::time::timeout(self.resolve_timeout, self.resolver.resolve(&host)).await
        else {
            return Err(Rejection::ResolveTimedOut(host));
        };
        if addresses.is_empty() {
            return Err(format!("Host {host} cannot be resolved").into());
        }
        let loopback_only = self.allow_loopback && addresses.iter().all(IpAddr::is_loopback);
        if !loopback_only && port != 80 && port != 443 && !self.allowed_ports.contains(&port) {
            return Err(format!("URL port {port} is not allowed; use 80 or 443").into());
        }
        for address in &addresses {
            if self.allow_loopback && address.is_loopback() {
                continue;
            }
            if let Some(reason) = address_rules::blocked_reason(*address) {
                return Err(format!(
                    "Host {host} resolves to {reason}; webhooks can only call public addresses"
                )
                .into());
            }
        }
        let request_target = format!(
            "{}{}",
            if uri.path.is_empty() { "/" } else { uri.path },
            uri.query.map_or_default(|q| format!("?{q}"))
        );
        Ok(Target {
            https,
            host,
            port,
            addresses,
            request_target,
        })
    }
}

fn host(uri: &Uri<'_>) -> Result<String, String> {
    let host = uri
        .host
        .filter(|host| !host.trim().is_empty())
        .ok_or_else(|| "URL must name a host".to_string())?
        .to_ascii_lowercase();
    if let Some(literal) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return Ok(literal.to_string());
    }
    let host = host.trim_end_matches('.').to_string();
    if host == "localhost" || BLOCKED_SUFFIXES.iter().any(|suffix| host.ends_with(suffix)) {
        return Err(format!(
            "Host {host} is internal; webhooks can only call public hosts"
        ));
    }
    if !host.contains('.') {
        return Err(format!(
            "Host {host} is not a fully qualified domain name; webhooks can only call public hosts"
        ));
    }
    Ok(host)
}

const ABSOLUTE: &str = "URL must be absolute, for example https://example.com/hook";
const INVALID: &str = "URL is not valid";

/// Characters `java.net.URI` accepts outside escapes: unreserved, punctuation, reserved, and any
/// non-ASCII character that is neither a control nor a space.
fn legal(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || "_-!.~'()*,;:$&+=?/[]@#%".contains(c)
    } else {
        !c.is_control() && !c.is_whitespace()
    }
}

fn parse(url: &str) -> Result<Uri<'_>, String> {
    if !url.chars().all(legal) {
        return Err(INVALID.into());
    }
    let bytes = url.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let valid = bytes.len() > i + 2
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit();
            if !valid {
                return Err(INVALID.into());
            }
        }
        i += 1;
    }
    let without_fragment = url.split_once('#').map_or(url, |(before, _)| before);
    let scheme_end = without_fragment.find(':');
    let scheme = match scheme_end {
        Some(end)
            if end > 0
                && without_fragment[..end]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && without_fragment[..end]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
        {
            &without_fragment[..end]
        }
        Some(end) if without_fragment[..end].contains(['/', '?']) => return Err(ABSOLUTE.into()),
        Some(_) => return Err(INVALID.into()),
        None => return Err(ABSOLUTE.into()),
    };
    let rest = &without_fragment[scheme.len() + 1..];
    let Some(hierarchical) = rest.strip_prefix("//") else {
        return Err(ABSOLUTE.into());
    };
    let authority_end = hierarchical.find(['/', '?']).unwrap_or(hierarchical.len());
    let authority = &hierarchical[..authority_end];
    if authority.is_empty() {
        return Err(ABSOLUTE.into());
    }
    let tail = &hierarchical[authority_end..];
    let (path, query) = match tail.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (tail, None),
    };
    let (host, port) = server_authority(authority);
    Ok(Uri {
        scheme,
        authority,
        host,
        port,
        path,
        query,
    })
}

/// Host and port of a server-based authority; `(None, None)` when Java would fall back to a
/// registry-based one (a host that is neither an IP literal nor a valid host name).
fn server_authority(authority: &str) -> (Option<&str>, Option<u16>) {
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let (host, port_text) = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => (&host_port[..=end], host_port[end + 1..].strip_prefix(':')),
            None => return (None, None),
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        }
    };
    let port = match port_text {
        None | Some("") => None,
        Some(text) => match text.parse::<u16>() {
            Ok(port) if text.chars().all(|c| c.is_ascii_digit()) => Some(port),
            _ => return (None, None),
        },
    };
    let valid = if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        inner.parse::<Ipv6Addr>().is_ok()
    } else {
        is_ipv4_literal(host) || is_host_name(host)
    };
    if valid {
        (Some(host), port)
    } else {
        (None, None)
    }
}

fn is_ipv4_literal(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 3
                && part.chars().all(|c| c.is_ascii_digit())
                && part.parse::<u16>().is_ok_and(|n| n <= 255)
        })
        && host.parse::<Ipv4Addr>().is_ok()
}

/// RFC 2396 host names: labels of letters, digits and inner hyphens; the last of several labels
/// starts with a letter; one trailing dot is allowed.
fn is_host_name(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    let labels: Vec<&str> = trimmed.split('.').collect();
    let label_ok = |label: &&str| {
        !label.is_empty()
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    // java.net.URI checks the first character of the last label only when there is more than one.
    labels.iter().all(label_ok)
        && (labels.len() == 1
            || labels
                .last()
                .and_then(|label| label.chars().next())
                .is_some_and(|c| c.is_ascii_alphabetic()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> (UrlPolicy, Arc<StubResolver>) {
        let dns = Arc::new(StubResolver::default());
        dns.register("hooks.example.com", &["93.184.215.14"]);
        (UrlPolicy::new(true, Vec::new(), dns.clone()), dns)
    }

    #[tokio::test]
    async fn a_dns_lookup_that_does_not_answer_times_out() {
        let (policy, dns) = policy();
        let policy = policy.with_resolve_timeout(Duration::from_millis(20));
        dns.hang("hooks.example.com");
        assert_eq!(
            policy.vet("https://hooks.example.com/").await,
            Err(Rejection::ResolveTimedOut("hooks.example.com".into()))
        );
        assert_eq!(
            policy
                .check("https://hooks.example.com/")
                .await
                .unwrap_err(),
            "Host hooks.example.com cannot be resolved (DNS lookup timed out)"
        );
        dns.register("hooks.example.com", &["93.184.215.14"]);
        assert!(policy.vet("https://hooks.example.com/").await.is_ok());
    }

    #[tokio::test]
    async fn accepts_public_https_and_http_targets_and_pins_the_resolved_address() {
        let (policy, _) = policy();
        let https = policy
            .check("https://Hooks.Example.com./orders?x=1")
            .await
            .unwrap();
        assert!(https.https);
        assert_eq!(https.host, "hooks.example.com");
        assert_eq!(https.port, 443);
        assert_eq!(
            https.addresses,
            vec!["93.184.215.14".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(https.request_target, "/orders?x=1");
        let http = policy.check("http://hooks.example.com:80/a").await.unwrap();
        assert!(!http.https);
        assert_eq!(http.port, 80);
        assert_eq!(
            policy
                .check("https://hooks.example.com")
                .await
                .unwrap()
                .request_target,
            "/"
        );
    }

    #[tokio::test]
    async fn accepts_public_ip_literals() {
        let (policy, _) = policy();
        assert_eq!(
            policy
                .check("https://8.8.8.8/hook")
                .await
                .unwrap()
                .addresses,
            vec!["8.8.8.8".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            policy
                .check("https://[2606:4700:4700::1111]/hook")
                .await
                .unwrap()
                .host,
            "2606:4700:4700::1111"
        );
    }

    #[tokio::test]
    async fn rejects_unsafe_url_shapes() {
        let (policy, _) = policy();
        let cases = [
            ("", "URL is required"),
            ("not a url", "URL is not valid"),
            ("/relative/path", "URL must be absolute"),
            ("mailto:someone@example.com", "URL must be absolute"),
            ("ftp://hooks.example.com/x", "URL must use http or https"),
            ("file:///etc/passwd", "URL must be absolute"),
            ("gopher://hooks.example.com/", "URL must use http or https"),
            (
                "https://user:pass@hooks.example.com/",
                "URL must not contain credentials",
            ),
            (
                "https://user@hooks.example.com/",
                "URL must not contain credentials",
            ),
            (
                "https://hooks.example.com:8080/",
                "URL port 8080 is not allowed",
            ),
            (
                "https://hooks.example.com:22/",
                "URL port 22 is not allowed",
            ),
            ("https://localhost/hook", "Host localhost is internal"),
            ("https://LOCALHOST./hook", "Host localhost is internal"),
            (
                "https://api.localhost/hook",
                "Host api.localhost is internal",
            ),
            (
                "https://printer.local/hook",
                "Host printer.local is internal",
            ),
            (
                "https://metadata.google.internal/",
                "Host metadata.google.internal is internal",
            ),
            (
                "http://backend:4001/",
                "Host backend is not a fully qualified domain name",
            ),
            (
                "http://postgres/",
                "Host postgres is not a fully qualified domain name",
            ),
            (
                "http://2130706433/",
                "Host 2130706433 is not a fully qualified domain name",
            ),
            ("http://127.1/", "URL must name a host"),
            (
                "https://unknown.example.com/",
                "Host unknown.example.com cannot be resolved",
            ),
        ];
        for (url, message) in cases {
            let error = policy.check(url).await.unwrap_err();
            assert!(error.starts_with(message), "{url}: {error}");
        }
    }

    #[tokio::test]
    async fn rejects_overlong_urls() {
        let (policy, _) = policy();
        let prefix = "https://hooks.example.com/";
        let longest = format!("{prefix}{}", "a".repeat(MAX_URL_LENGTH - prefix.len()));
        assert!(policy.check(&longest).await.is_ok());
        assert_eq!(
            policy.check(&format!("{longest}a")).await.unwrap_err(),
            "URL must be at most 2048 characters"
        );
    }

    #[tokio::test]
    async fn rejects_hosts_resolving_to_non_public_addresses() {
        let (policy, dns) = policy();
        dns.register("evil.example.com", &["10.0.0.1"]);
        assert_eq!(
            policy
                .check("https://evil.example.com/hook")
                .await
                .unwrap_err(),
            "Host evil.example.com resolves to a private address; webhooks can only call public addresses"
        );
        dns.register("mixed.example.com", &["93.184.215.14,10.0.0.7"]);
        assert!(
            policy
                .check("https://mixed.example.com/")
                .await
                .unwrap_err()
                .contains("a private address")
        );
    }

    #[tokio::test]
    async fn rejects_non_public_ip_literals_and_obfuscated_loopback_forms() {
        let (policy, _) = policy();
        for url in [
            "http://127.0.0.1/",
            "http://10.1.2.3/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fd00::1]/",
            "http://0.0.0.0/",
        ] {
            let error = policy.check(url).await.unwrap_err();
            assert!(
                error.contains("webhooks can only call public addresses"),
                "{url}: {error}"
            );
        }
        for url in [
            "http://2130706433/",
            "http://0x7f000001/",
            "http://127.1/",
            "http://017700000001/",
            "http://[::1%25lo0]/",
            "http://hooks.example.com@127.0.0.1/",
        ] {
            assert!(policy.check(url).await.is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn rejects_http_when_it_is_switched_off_and_allows_configured_extra_ports() {
        let dns = Arc::new(StubResolver::default());
        dns.register("hooks.example.com", &["93.184.215.14"]);
        let https_only = UrlPolicy::new(false, vec![8443], dns);
        assert_eq!(
            https_only
                .check("http://hooks.example.com/")
                .await
                .unwrap_err(),
            "URL must use https"
        );
        assert_eq!(
            https_only
                .check("https://hooks.example.com:8443/")
                .await
                .unwrap()
                .port,
            8443
        );
        assert!(
            https_only
                .check("https://hooks.example.com:8444/")
                .await
                .unwrap_err()
                .starts_with("URL port 8444 is not allowed")
        );
    }

    #[tokio::test]
    async fn re_checks_resolution_on_every_call_so_rebinding_is_caught() {
        let (policy, dns) = policy();
        dns.register("rebind.example.com", &["93.184.215.14", "169.254.169.254"]);
        assert!(policy.check("https://rebind.example.com/").await.is_ok());
        assert!(
            policy
                .check("https://rebind.example.com/")
                .await
                .unwrap_err()
                .contains("a link-local address")
        );
    }

    #[tokio::test]
    async fn the_loopback_exemption_for_tests_allows_only_loopback_on_any_port() {
        let dns = Arc::new(StubResolver::default());
        dns.register("hooks.example.com", &["93.184.215.14"]);
        let test_policy = UrlPolicy::allowing_loopback_for_tests(true, Vec::new(), dns);
        assert_eq!(
            test_policy
                .check("http://127.0.0.1:61234/hook")
                .await
                .unwrap()
                .port,
            61234
        );
        assert!(
            test_policy
                .check("http://10.0.0.1/")
                .await
                .unwrap_err()
                .contains("a private address")
        );
        assert!(
            test_policy
                .check("http://localhost:61234/")
                .await
                .unwrap_err()
                .contains("is internal")
        );
        assert!(
            test_policy
                .check("https://hooks.example.com:61234/")
                .await
                .unwrap_err()
                .starts_with("URL port 61234 is not allowed")
        );
    }

    async fn target(url: &str) -> Target {
        policy().0.check(url).await.unwrap()
    }

    async fn error(url: &str) -> String {
        policy().0.check(url).await.unwrap_err()
    }

    #[tokio::test]
    async fn fragments_are_dropped_and_queries_kept_raw() {
        assert_eq!(
            target("https://hooks.example.com/a/b?x=1&y=%20#frag")
                .await
                .request_target,
            "/a/b?x=1&y=%20"
        );
        assert_eq!(
            target("https://hooks.example.com?x=1").await.request_target,
            "/?x=1"
        );
        assert_eq!(
            target("https://hooks.example.com#top").await.request_target,
            "/"
        );
        assert_eq!(
            target("https://hooks.example.com/?").await.request_target,
            "/?"
        );
    }

    #[tokio::test]
    async fn schemes_are_case_insensitive_and_urls_are_trimmed() {
        let target = target("  HTTPS://hooks.example.com/x  ").await;
        assert!(target.https);
        assert_eq!(target.port, 443);
        assert!(!self::target("HtTp://hooks.example.com/").await.https);
    }

    #[tokio::test]
    async fn an_empty_port_is_the_default_and_bad_ports_have_no_host() {
        assert_eq!(target("https://hooks.example.com:/").await.port, 443);
        assert_eq!(target("http://hooks.example.com:443/").await.port, 443);
        assert_eq!(target("https://hooks.example.com:80/").await.port, 80);
        assert!(
            error("https://hooks.example.com:0/")
                .await
                .starts_with("URL port 0 is not allowed")
        );
        for url in [
            "https://hooks.example.com:65536/",
            "https://hooks.example.com:+443/",
            "https://hooks.example.com:x/",
        ] {
            assert_eq!(error(url).await, "URL must name a host", "{url}");
        }
    }

    #[tokio::test]
    async fn non_ascii_path_characters_are_legal_but_spaces_and_controls_are_not() {
        assert_eq!(
            target("https://hooks.example.com/zażółć")
                .await
                .request_target,
            "/zażółć"
        );
        for url in [
            "https://hooks.example.com/a b",
            "https://hooks.example.com/a\tb",
            "https://hooks.example.com/\u{7f}",
            "https://hooks.example.com/a\u{a0}b",
            "https://hooks.example.com/<x>",
            "https://hooks.example.com/a\"b",
            "https://hooks.example.com/{x}",
        ] {
            assert_eq!(error(url).await, "URL is not valid", "{url:?}");
        }
    }

    #[tokio::test]
    async fn percent_escapes_must_be_complete() {
        assert!(
            policy()
                .0
                .check("https://hooks.example.com/%41")
                .await
                .is_ok()
        );
        for url in [
            "https://hooks.example.com/%",
            "https://hooks.example.com/%4",
            "https://hooks.example.com/%zz",
            "https://hooks.example.com/a%",
        ] {
            assert_eq!(error(url).await, "URL is not valid", "{url}");
        }
    }

    #[tokio::test]
    async fn schemes_must_start_with_a_letter() {
        assert_eq!(
            error("1http://hooks.example.com/").await,
            "URL is not valid"
        );
        assert_eq!(error("://hooks.example.com/").await, "URL is not valid");
        assert!(error("a/b:c").await.starts_with("URL must be absolute"));
        assert!(
            error("https:hooks.example.com")
                .await
                .starts_with("URL must be absolute")
        );
        assert!(error("https://").await.starts_with("URL must be absolute"));
        assert!(
            error("https:///path")
                .await
                .starts_with("URL must be absolute")
        );
    }

    #[tokio::test]
    async fn blank_urls_are_required_and_length_counts_utf16_units() {
        assert_eq!(error("   ").await, "URL is required");
        let prefix = "https://hooks.example.com/";
        let emoji = "😀".repeat((MAX_URL_LENGTH - prefix.len()) / 2 + 1);
        assert_eq!(
            error(&format!("{prefix}{emoji}")).await,
            "URL must be at most 2048 characters"
        );
    }

    #[tokio::test]
    async fn host_names_follow_rfc_2396() {
        for url in [
            "https://-hooks.example.com/",
            "https://hooks-.example.com/",
            "https://hooks..example.com/",
            "https://hooks.example.1com/",
            "https://hooks_x.example.com/",
            "https://hooks.example.com../",
        ] {
            assert_eq!(error(url).await, "URL must name a host", "{url}");
        }
    }

    #[tokio::test]
    async fn internal_suffixes_are_matched_after_lower_casing_and_trailing_dots() {
        for (url, host) in [
            ("https://Printer.LOCAL./", "printer.local"),
            ("https://a.b.internal/", "a.b.internal"),
            ("https://x.localhost/", "x.localhost"),
        ] {
            assert_eq!(
                error(url).await,
                format!("Host {host} is internal; webhooks can only call public hosts")
            );
        }
        assert!(
            error("https://local.example.com/")
                .await
                .contains("cannot be resolved"),
            "a suffix only counts at the end"
        );
    }

    #[tokio::test]
    async fn ipv6_literals_are_lower_cased_and_judged_by_address() {
        assert_eq!(
            target("https://[2606:4700:4700::ABCD]:443/").await.host,
            "2606:4700:4700::abcd"
        );
        assert!(
            error("https://[::ffff:10.0.0.1]/")
                .await
                .contains("a private address")
        );
        assert_eq!(
            error("https://[2606:4700::1/").await,
            "URL must name a host"
        );
        assert_eq!(error("https://[not-ip]/").await, "URL must name a host");
    }

    #[tokio::test]
    async fn the_resolved_host_name_is_reported() {
        let (policy, dns) = policy();
        dns.register("multi.example.com", &["93.184.215.14,2606:4700::1111"]);
        let target = policy.check("https://multi.example.com/").await.unwrap();
        assert_eq!(target.addresses.len(), 2);
        assert_eq!(
            policy.vet("https://ftp.example.com/").await,
            Err(Rejection::Blocked(
                "Host ftp.example.com cannot be resolved".into()
            ))
        );
    }

    #[tokio::test]
    async fn rejections_display_their_reason() {
        assert_eq!(Rejection::from("x").to_string(), "x");
        assert_eq!(Rejection::from(String::from("y")).to_string(), "y");
        assert_eq!(
            Rejection::ResolveTimedOut("h.example.com".into()).to_string(),
            "Host h.example.com cannot be resolved (DNS lookup timed out)"
        );
    }

    #[tokio::test]
    async fn the_stub_resolver_answers_literals_and_repeats_its_last_answer() {
        let dns = StubResolver::default();
        assert_eq!(
            dns.resolve("10.0.0.1").await,
            vec!["10.0.0.1".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(dns.resolve("nobody.example.com").await, [] as [IpAddr; 0]);
        dns.register("a.example.com", &["1.1.1.1", "8.8.8.8"]);
        let first = dns.resolve("a.example.com").await;
        let second = dns.resolve("a.example.com").await;
        let third = dns.resolve("a.example.com").await;
        assert_eq!(first, vec!["1.1.1.1".parse::<IpAddr>().unwrap()]);
        assert_eq!(second, third);
    }
}
