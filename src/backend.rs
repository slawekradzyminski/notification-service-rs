//! The backend's internal API (`/internal/v1`) as this service uses it: the JWKS, the event feed
//! and the one-time webhook export. Every call carries `X-Service-Token`, the current
//! `X-Request-Id` and a child `traceparent` of the current trace. A 4xx keeps its status and the
//! backend's message; any unavailability becomes 503 "Backend unavailable".

use std::fmt::Write as _;
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::correlation;
use crate::telemetry::Spans;

pub const SERVICE_TOKEN_HEADER: &str = "X-Service-Token";
pub const BACKEND_UNAVAILABLE: &str = "Backend unavailable";

/// A failed backend call: `status` is what this service answers its own caller, `backend_status`
/// the backend's HTTP status (0 when no response arrived).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendError {
    pub message: String,
    pub status: StatusCode,
    pub backend_status: u16,
}

impl BackendError {
    pub fn unavailable(cause: &str) -> Self {
        tracing::error!("Backend internal API is unreachable: {cause}");
        Self {
            message: BACKEND_UNAVAILABLE.into(),
            status: StatusCode::SERVICE_UNAVAILABLE,
            backend_status: 0,
        }
    }

    /// No response or a 5xx: the call may succeed later.
    pub fn is_transient(&self) -> bool {
        self.backend_status == 0 || self.backend_status >= 500
    }

    /// The error for a backend answer with an error status.
    pub fn from_response(status: u16, body: &[u8]) -> Self {
        if status == 401 {
            // The caller's JWT is not forwarded, so a 401 means our service token was rejected.
            tracing::error!(
                "Backend rejected the notification service token; check NOTIFICATION_SERVICE_TOKEN"
            );
            return Self {
                message: BACKEND_UNAVAILABLE.into(),
                status: StatusCode::SERVICE_UNAVAILABLE,
                backend_status: status,
            };
        }
        if !(400..500).contains(&status) {
            tracing::error!("Backend internal API failed with status {status}");
            return Self {
                message: BACKEND_UNAVAILABLE.into(),
                status: StatusCode::SERVICE_UNAVAILABLE,
                backend_status: status,
            };
        }
        let resolved = StatusCode::from_u16(status)
            .ok()
            .filter(|code| code.canonical_reason().is_some())
            .unwrap_or(StatusCode::BAD_REQUEST);
        Self {
            message: message(body, resolved),
            status: resolved,
            backend_status: status,
        }
    }
}

fn message(body: &[u8], status: StatusCode) -> String {
    let reason = status
        .canonical_reason()
        .unwrap_or("Bad Request")
        .to_string();
    if body.is_empty() {
        return reason;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|json| {
            json.get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(reason)
}

/// Body of `GET /internal/v1/jwks.json`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct JwkSet {
    #[serde(default, deserialize_with = "crate::nullable::list")]
    pub keys: Vec<Jwk>,
}

/// An RSA public key as a JSON Web Key; `n` and `e` are base64url without padding.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Jwk {
    pub kty: Option<String>,
    pub kid: Option<String>,
    pub alg: Option<String>,
    #[serde(rename = "use")]
    pub use_: Option<String>,
    pub n: Option<String>,
    pub e: Option<String>,
}

/// One backend domain event. `data` keeps its exact JSON (decimals included), so a webhook body
/// built from it has the backend's bytes.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FeedEvent {
    #[serde(default)]
    pub sequence: i64,
    pub id: Option<uuid::Uuid>,
    #[serde(rename = "type")]
    pub event_type: Option<String>,
    pub occurred_at: Option<String>,
    pub order_id: Option<i64>,
    pub username: Option<String>,
    #[serde(default)]
    pub data: Option<Value>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
}

impl FeedEvent {
    pub fn type_name(&self) -> &str {
        self.event_type.as_deref().unwrap_or_default()
    }
}

/// Body of `GET /internal/v1/events`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventFeedPage {
    #[serde(default, deserialize_with = "crate::nullable::list")]
    pub events: Vec<FeedEvent>,
    #[serde(default)]
    pub next_cursor: i64,
    #[serde(default)]
    pub has_more: bool,
}

/// Body of `GET /internal/v1/webhooks/export`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct WebhookExport {
    #[serde(default, deserialize_with = "crate::nullable::list")]
    pub subscriptions: Vec<ExportedSubscription>,
    #[serde(default, deserialize_with = "crate::nullable::list")]
    pub inboxes: Vec<ExportedInbox>,
}

impl WebhookExport {
    pub fn is_empty(&self) -> bool {
        self.subscriptions.is_empty() && self.inboxes.is_empty()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExportedSubscription {
    pub id: Option<i64>,
    pub username: Option<String>,
    pub url: Option<String>,
    pub events: Option<Vec<String>>,
    pub secret: Option<String>,
    pub active: Option<bool>,
    pub description: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub consecutive_failures: Option<i32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExportedInbox {
    pub token: Option<String>,
    pub username: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
pub struct BackendClient {
    http: reqwest::Client,
    base_url: String,
    service_token: String,
    spans: Spans,
}

impl BackendClient {
    pub fn new(
        base_url: &str,
        service_token: &str,
        connect_timeout: Duration,
        read_timeout: Duration,
        spans: Spans,
    ) -> Self {
        if service_token.trim().is_empty() {
            tracing::warn!(
                "notification.service-token is blank: backend calls are sent without X-Service-Token"
            );
        }
        // reqwest is built without a bundled TLS provider; ring is the process-wide one.
        #[expect(
            deprecated,
            reason = "ring stays the TLS provider; moving to aws-lc-rs (post-quantum key exchange) is a separate change"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout)
            .http1_only()
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            service_token: service_token.to_string(),
            spans,
        }
    }

    pub async fn jwks(&self) -> Result<JwkSet, BackendError> {
        let body = self.get("/internal/v1/jwks.json").await?;
        parse(&body)
    }

    /// One page of the feed after `after`, at most `limit` events of the given wire names.
    pub async fn events(
        &self,
        after: i64,
        limit: u32,
        types: &[String],
    ) -> Result<EventFeedPage, BackendError> {
        // The commas of the types filter stay literal; each type is encoded on its own.
        let types: Vec<String> = types.iter().map(|t| encode_query(t)).collect();
        let path = format!(
            "/internal/v1/events?after={after}&limit={limit}&types={}",
            types.join(",")
        );
        let body = self.get(&path).await?;
        parse(&body)
    }

    /// The webhooks the backend still holds, or `None` when it answers 404.
    pub async fn export_webhooks(&self) -> Result<Option<WebhookExport>, BackendError> {
        match self.get("/internal/v1/webhooks/export").await {
            Ok(body) => parse(&body).map(Some),
            Err(error) if error.backend_status == 404 => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, BackendError> {
        let context = correlation::current();
        let request_id = context
            .request_id
            .clone()
            .unwrap_or_else(correlation::new_request_id);
        let mut request = self
            .http
            .get(format!("{}{path}", self.base_url))
            .header("Accept", "application/json")
            .header(correlation::REQUEST_ID_HEADER, request_id);
        let client_span = self.spans.start_client("http get");
        let traceparent = match &client_span {
            Some((traceparent, _)) => traceparent.clone(),
            None => correlation::traceparent(
                &context.trace_id.unwrap_or_else(correlation::new_trace_id),
                &correlation::new_span_id(),
            ),
        };
        request = request.header(correlation::TRACEPARENT_HEADER, traceparent);
        if !self.service_token.trim().is_empty() {
            request = request.header(SERVICE_TOKEN_HEADER, &self.service_token);
        }
        let response = request.send().await.map_err(|e| {
            if let Some((_, span)) = &client_span {
                span.error(&e.to_string());
            }
            BackendError::unavailable(&e.to_string())
        })?;
        let status = response.status().as_u16();
        if let Some((_, span)) = &client_span {
            span.set_attribute("http.status_code", status.to_string());
        }
        let body = response
            .bytes()
            .await
            .map_err(|e| BackendError::unavailable(&e.to_string()))?;
        if status >= 400 {
            return Err(BackendError::from_response(status, &body));
        }
        if body.is_empty() {
            return Err(BackendError::unavailable("Backend returned an empty body"));
        }
        Ok(body.to_vec())
    }
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, BackendError> {
    serde_json::from_slice(body).map_err(|e| BackendError::unavailable(&e.to_string()))
}

/// Percent-encodes what a query value must not contain (the wire names never need it).
fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_errors_keep_status_and_message() {
        let error = BackendError::from_response(400, br#"{"message":"Unknown type x"}"#);
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "Unknown type x");
        assert!(!error.is_transient());
        let not_found = BackendError::from_response(404, b"");
        assert_eq!(not_found.message, "Not Found");
    }

    #[test]
    fn unusable_bodies_fall_back_to_the_reason_phrase() {
        assert_eq!(
            BackendError::from_response(409, b"not json").message,
            "Conflict"
        );
        assert_eq!(
            BackendError::from_response(409, br#"{"message":"  "}"#).message,
            "Conflict"
        );
        assert_eq!(
            BackendError::from_response(409, br#"{"message":3}"#).message,
            "Conflict"
        );
    }

    #[test]
    fn non_standard_client_status_is_kept_as_bad_request() {
        let error = BackendError::from_response(499, b"");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.backend_status, 499);
    }

    #[test]
    fn server_errors_and_rejected_tokens_are_unavailable() {
        for status in [401, 500, 503] {
            let error = BackendError::from_response(status, b"{}");
            assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(error.message, BACKEND_UNAVAILABLE);
        }
        assert!(BackendError::from_response(500, b"").is_transient());
        assert!(!BackendError::from_response(401, b"").is_transient());
        assert!(BackendError::unavailable("refused").is_transient());
    }

    #[test]
    fn feed_events_keep_exact_decimals() {
        let page: EventFeedPage = serde_json::from_str(
            r#"{"events":[{"sequence":1,"id":"00000000-0000-0000-0000-0000000000e1","type":"order.created",
                "occurredAt":"2026-11-10T12:00:00.120Z","orderId":101,"username":"u",
                "data":{"totalAmount":40.00,"orderId":101}}],"nextCursor":1,"hasMore":false}"#,
        )
        .unwrap();
        let data = page.events[0].data.as_ref().unwrap();
        assert_eq!(data.to_string(), r#"{"totalAmount":40.00,"orderId":101}"#);
        assert!(page.events[0].request_id.is_none());
    }

    #[test]
    fn standard_client_statuses_keep_their_reason() {
        for (status, reason) in [
            (403, "Forbidden"),
            (418, "I'm a teapot"),
            (422, "Unprocessable Entity"),
            (429, "Too Many Requests"),
        ] {
            let error = BackendError::from_response(status, b"");
            assert_eq!(error.status.as_u16(), status);
            assert_eq!(error.message, reason);
            assert!(!error.is_transient());
        }
    }

    #[test]
    fn statuses_outside_4xx_are_unavailable() {
        for status in [100, 200, 302, 399, 599, 600] {
            let error = BackendError::from_response(status, br#"{"message":"m"}"#);
            assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE, "{status}");
            assert_eq!(error.backend_status, status);
        }
        assert!(!BackendError::from_response(302, b"").is_transient());
        assert!(BackendError::from_response(599, b"").is_transient());
    }

    #[test]
    fn only_a_top_level_string_message_is_used() {
        assert_eq!(
            BackendError::from_response(400, br#"{"error":{"message":"deep"}}"#).message,
            "Bad Request"
        );
        assert_eq!(
            BackendError::from_response(400, b"null").message,
            "Bad Request"
        );
        assert_eq!(
            BackendError::from_response(400, r#"{"message":"Zażółć"}"#.as_bytes()).message,
            "Zażółć"
        );
        assert_eq!(
            BackendError::from_response(400, br#"{"message":" padded "}"#).message,
            " padded "
        );
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(encode_query("order.created"), "order.created");
        assert_eq!(encode_query("a-b_c~d"), "a-b_c~d");
        assert_eq!(encode_query("a b,c&d=e"), "a%20b%2Cc%26d%3De");
        assert_eq!(encode_query("é"), "%C3%A9");
        assert_eq!(encode_query(""), "");
    }

    #[test]
    fn feed_pages_tolerate_nulls_and_missing_fields() {
        let page: EventFeedPage = serde_json::from_str(r#"{"events":null}"#).unwrap();
        assert_eq!(page.events, [] as [FeedEvent; 0]);
        assert_eq!(page.next_cursor, 0);
        assert!(!page.has_more);
        let event: FeedEvent = serde_json::from_str(r#"{"type":null}"#).unwrap();
        assert_eq!(event.type_name(), "");
        assert_eq!(event.sequence, 0);
        let event: FeedEvent = serde_json::from_str(r#"{"type":"order.paid","extra":1}"#).unwrap();
        assert_eq!(event.type_name(), "order.paid");
    }

    #[test]
    fn exports_with_null_lists_are_empty() {
        let export: WebhookExport =
            serde_json::from_str(r#"{"subscriptions":null,"inboxes":null}"#).unwrap();
        assert!(export.is_empty());
        let export: WebhookExport = serde_json::from_str(
            r#"{"inboxes":[{"token":"t","username":"u","createdAt":"2026-11-10T12:00:00Z"}]}"#,
        )
        .unwrap();
        assert!(!export.is_empty());
        assert_eq!(export.inboxes[0].token.as_deref(), Some("t"));
        assert!(export.inboxes[0].created_at.is_some());
    }

    #[test]
    fn exported_subscriptions_read_camel_case_fields() {
        let subscription: ExportedSubscription = serde_json::from_str(
            r#"{"id":5,"events":["order.paid"],"active":false,"consecutiveFailures":3,
                "updatedAt":"2026-11-10T12:00:00.5+01:00","secret":null}"#,
        )
        .unwrap();
        assert_eq!(subscription.id, Some(5));
        assert_eq!(subscription.active, Some(false));
        assert_eq!(subscription.consecutive_failures, Some(3));
        assert_eq!(
            subscription.updated_at.map(|at| crate::json::instant(&at)),
            Some("2026-11-10T11:00:00.500Z".to_string())
        );
        assert!(subscription.secret.is_none());
    }

    #[test]
    fn jwks_read_the_use_field_and_null_keys() {
        let set: JwkSet = serde_json::from_str(
            r#"{"keys":[{"kty":"RSA","kid":"k1","use":"sig","alg":"RS256","n":"AQ","e":"AQAB"}]}"#,
        )
        .unwrap();
        assert_eq!(set.keys[0].use_.as_deref(), Some("sig"));
        assert_eq!(set.keys[0].kid.as_deref(), Some("k1"));
        let empty: JwkSet = serde_json::from_str(r#"{"keys":null}"#).unwrap();
        assert!(empty.keys.is_empty());
    }
}
