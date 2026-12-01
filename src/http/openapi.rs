//! The `OpenAPI` document (`/v3/api-docs`, gateway `/notification/v3/api-docs`). The paths,
//! schemas and descriptions are the Java service's springdoc output (`openapi/api-docs.json`);
//! at run time the server URL is built from the gateway's `X-Forwarded-*` headers and the local
//! outbox is left out with the JMS transport, as the Java customizers did.

use std::fmt::Write as _;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use serde_json::{Value, json};

use crate::config::EmailTransport;
use crate::http::AppState;

pub const DOCUMENT: &str = include_str!("../../openapi/api-docs.json");
pub const OUTBOX_PATH: &str = "/api/v1/local/notifications/outbox";

/// The document for this configuration, without the server URL.
pub fn load(transport: EmailTransport) -> Value {
    let mut document: Value =
        serde_json::from_str(DOCUMENT).expect("openapi/api-docs.json is valid JSON");
    if transport != EmailTransport::LocalOutbox
        && let Some(Value::Object(paths)) = document.get_mut("paths")
    {
        paths.shift_remove(OUTBOX_PATH);
    }
    document
}

fn first<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or_default().trim())
        .filter(|value| !value.is_empty())
}

/// The URL the caller used: `X-Forwarded-Proto` and `X-Forwarded-Host` (a port in the host wins
/// over `X-Forwarded-Port`, because the local gateway publishes 8081 but forwards its container
/// port 80), else `Host`; default ports are dropped.
pub fn base_url(headers: &HeaderMap) -> String {
    let scheme = first(headers, "x-forwarded-proto").unwrap_or("http");
    let Some(host_with_port) =
        first(headers, "x-forwarded-host").or_else(|| first(headers, "host"))
    else {
        return "http://localhost:4005".into();
    };
    let (host, mut port) = if host_with_port.starts_with('[') {
        match host_with_port.find(']') {
            Some(end) => (
                &host_with_port[..=end],
                host_with_port[end + 1..]
                    .strip_prefix(':')
                    .filter(|p| !p.is_empty()),
            ),
            None => (host_with_port, None),
        }
    } else {
        match host_with_port.split_once(':') {
            Some((host, port)) => (host, Some(port).filter(|p| !p.is_empty())),
            None => (host_with_port, None),
        }
    };
    if port.is_none() {
        port = first(headers, "x-forwarded-port");
    }
    let default = (scheme.eq_ignore_ascii_case("http") && port == Some("80"))
        || (scheme.eq_ignore_ascii_case("https") && port == Some("443"));
    match port {
        Some(port) if !default => format!("{scheme}://{host}:{port}"),
        _ => format!("{scheme}://{host}"),
    }
}

fn document(state: &AppState, headers: &HeaderMap) -> Value {
    let mut document = (*state.openapi).clone();
    if let Value::Object(map) = &mut document {
        map.insert(
            "servers".into(),
            json!([{ "url": base_url(headers), "description": "Generated server url" }]),
        );
    }
    document
}

pub fn json_response(state: &AppState, headers: &HeaderMap) -> Response {
    let mut response = Response::new(Body::from(document(state, headers).to_string()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

pub fn yaml_response(state: &AppState, headers: &HeaderMap) -> Response {
    let mut out = String::new();
    yaml(&document(state, headers), 0, &mut out);
    let mut response = Response::new(Body::from(out));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.oai.openapi"),
    );
    response
}

/// A small YAML writer: block mappings and sequences, scalars as JSON (valid YAML).
fn yaml(value: &Value, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, item) in map {
                let _ = write!(out, "{pad}{}:", Value::String(key.clone()));
                write_child(item, indent, out);
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                let _ = write!(out, "{pad}-");
                write_child(item, indent, out);
            }
        }
        other => {
            let _ = writeln!(out, "{pad}{other}");
        }
    }
}

fn write_child(item: &Value, indent: usize, out: &mut String) {
    match item {
        Value::Object(map) if !map.is_empty() => {
            out.push('\n');
            yaml(item, indent + 2, out);
        }
        Value::Array(items) if !items.is_empty() => {
            out.push('\n');
            yaml(item, indent + 2, out);
        }
        other => {
            let _ = writeln!(out, " {other}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_production_gateway_advertises_https_without_the_default_port() {
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "awesome.byst.re"),
                ("x-forwarded-port", "443"),
                ("host", "notification-service:4005"),
            ])),
            "https://awesome.byst.re"
        );
    }

    #[test]
    fn the_local_gateway_keeps_the_published_port_although_it_forwards_its_container_port() {
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-proto", "http"),
                ("x-forwarded-host", "localhost:8081"),
                ("x-forwarded-port", "80"),
            ])),
            "http://localhost:8081"
        );
    }

    #[test]
    fn direct_calls_fall_back_to_the_host_header() {
        assert_eq!(
            base_url(&headers(&[("host", "localhost:4005")])),
            "http://localhost:4005"
        );
        assert_eq!(
            base_url(&headers(&[("host", "[::1]:4005")])),
            "http://[::1]:4005"
        );
    }

    #[test]
    fn the_document_lists_every_route_and_drops_the_outbox_with_jms() {
        let local = load(EmailTransport::LocalOutbox);
        let paths = local["paths"].as_object().unwrap();
        for path in [
            "/api/v1/webhooks",
            "/api/v1/webhooks/event-types",
            "/api/v1/webhooks/{id}",
            "/api/v1/webhooks/{id}/rotate-secret",
            "/api/v1/webhooks/{id}/test",
            "/api/v1/webhooks/{id}/deliveries",
            "/api/v1/webhooks/{id}/deliveries/{deliveryId}",
            "/api/v1/webhooks/{id}/deliveries/{deliveryId}/redeliver",
            "/api/v1/webhook-inboxes",
            "/api/v1/webhook-inboxes/{token}",
            "/api/v1/webhook-inboxes/{token}/requests",
            "/api/v1/admin/webhooks",
            "/api/v1/notifications/emails",
            OUTBOX_PATH,
        ] {
            assert!(paths.contains_key(path), "{path}");
        }
        assert!(!paths.keys().any(|path| path.starts_with("/internal")));
        let jms = load(EmailTransport::Jms);
        assert!(!jms["paths"].as_object().unwrap().contains_key(OUTBOX_PATH));
    }

    #[test]
    fn without_any_host_the_service_address_is_used() {
        assert_eq!(base_url(&HeaderMap::new()), "http://localhost:4005");
        assert_eq!(
            base_url(&headers(&[("x-forwarded-proto", "https")])),
            "http://localhost:4005"
        );
    }

    #[test]
    fn the_first_of_several_forwarded_values_is_used() {
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-proto", "https, http"),
                ("x-forwarded-host", " shop.example , proxy.internal"),
            ])),
            "https://shop.example"
        );
    }

    #[test]
    fn the_forwarded_port_is_used_when_the_host_has_none() {
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-host", "shop.example"),
                ("x-forwarded-port", "8080"),
            ])),
            "http://shop.example:8080"
        );
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "shop.example:"),
                ("x-forwarded-port", "8443"),
            ])),
            "https://shop.example:8443"
        );
    }

    #[test]
    fn default_ports_are_dropped_whatever_the_scheme_case() {
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-proto", "HTTPS"),
                ("host", "a.example:443")
            ])),
            "HTTPS://a.example"
        );
        assert_eq!(
            base_url(&headers(&[("host", "a.example:80")])),
            "http://a.example"
        );
        assert_eq!(
            base_url(&headers(&[("host", "a.example:443")])),
            "http://a.example:443"
        );
        assert_eq!(base_url(&headers(&[("host", "[::1]")])), "http://[::1]");
    }

    #[test]
    fn empty_forwarded_values_fall_back() {
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-host", " "),
                ("host", "h.example:4005")
            ])),
            "http://h.example:4005"
        );
        assert_eq!(
            base_url(&headers(&[
                ("x-forwarded-proto", ""),
                ("host", "h.example")
            ])),
            "http://h.example"
        );
    }

    fn to_yaml(value: &Value) -> String {
        let mut out = String::new();
        yaml(value, 0, &mut out);
        out
    }

    #[test]
    fn yaml_nests_mappings_and_sequences() {
        assert_eq!(
            to_yaml(&json!({"a": {"b": [1, {"c": "x"}]}, "d": true})),
            "\"a\":\n  \"b\":\n    - 1\n    -\n      \"c\": \"x\"\n\"d\": true\n"
        );
    }

    #[test]
    fn yaml_writes_scalars_and_empty_containers_as_json() {
        assert_eq!(
            to_yaml(&json!({"e": {}, "l": [], "n": null, "s": "a: b\n"})),
            "\"e\": {}\n\"l\": []\n\"n\": null\n\"s\": \"a: b\\n\"\n"
        );
        assert_eq!(to_yaml(&json!("top")), "\"top\"\n");
        assert_eq!(to_yaml(&json!({})), "{}\n");
    }

    #[test]
    fn the_document_is_openapi_3_with_its_schemas() {
        let document = load(EmailTransport::LocalOutbox);
        assert!(document["openapi"].as_str().unwrap().starts_with("3."));
        assert!(document["components"]["schemas"].as_object().is_some());
        assert!(document.get("servers").is_none_or(Value::is_array));
    }
}
