//! The HTTP API. Requests pass, in order: correlation (`X-Request-Id`, trace context, the server
//! span), authentication (a present but invalid bearer token is rejected everywhere; a missing one
//! only outside the public paths), routing and the endpoint. Routing is an explicit table with
//! Spring MVC's rules: a literal segment beats a variable, a path that matches with another method
//! is 405 with `Allow`, anything else 404, all in the API's `{"message": ...}` shape.

pub mod actuator;
pub mod handlers;
pub mod openapi;
pub mod params;

use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower_http::catch_panic::CatchPanicLayer;

use crate::auth::{self, Principal, TokenValidator};
use crate::config::Config;
use crate::correlation;
use crate::emails::Emails;
use crate::error::{ApiError, InternalError};
use crate::metrics::Metrics;
use crate::ratelimit::RateLimiter;
use crate::telemetry::Spans;
use crate::webhooks::Webhooks;

/// Largest accepted request body.
const MAX_BODY: usize = 1024 * 1024;

pub struct AppState {
    pub config: Arc<Config>,
    pub pool: PgPool,
    pub webhooks: Arc<Webhooks>,
    pub emails: Arc<Emails>,
    pub validator: Arc<TokenValidator>,
    pub rate_limiter: Arc<RateLimiter>,
    pub metrics: Arc<Metrics>,
    pub spans: Spans,
    pub openapi: Arc<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    EventTypes,
    ListWebhooks,
    CreateWebhook,
    GetWebhook,
    UpdateWebhook,
    DeleteWebhook,
    RotateSecret,
    TestWebhook,
    Deliveries,
    Delivery,
    Redeliver,
    CreateInbox,
    ListInboxes,
    InboxRequests,
    DeleteInbox,
    AdminWebhooks,
    NotificationEmails,
    GetOutbox,
    ClearOutbox,
    ApiDocs,
    ApiDocsYaml,
    Health,
    HealthGroup,
    Prometheus,
    ActuatorIndex,
}

/// `(method, pattern, endpoint)`; `{x}` is a path variable.
const ROUTES: &[(Method, &str, Endpoint)] = &[
    (
        Method::GET,
        "/api/v1/webhooks/event-types",
        Endpoint::EventTypes,
    ),
    (Method::GET, "/api/v1/webhooks", Endpoint::ListWebhooks),
    (Method::POST, "/api/v1/webhooks", Endpoint::CreateWebhook),
    (Method::GET, "/api/v1/webhooks/{id}", Endpoint::GetWebhook),
    (
        Method::PUT,
        "/api/v1/webhooks/{id}",
        Endpoint::UpdateWebhook,
    ),
    (
        Method::DELETE,
        "/api/v1/webhooks/{id}",
        Endpoint::DeleteWebhook,
    ),
    (
        Method::POST,
        "/api/v1/webhooks/{id}/rotate-secret",
        Endpoint::RotateSecret,
    ),
    (
        Method::POST,
        "/api/v1/webhooks/{id}/test",
        Endpoint::TestWebhook,
    ),
    (
        Method::GET,
        "/api/v1/webhooks/{id}/deliveries",
        Endpoint::Deliveries,
    ),
    (
        Method::GET,
        "/api/v1/webhooks/{id}/deliveries/{deliveryId}",
        Endpoint::Delivery,
    ),
    (
        Method::POST,
        "/api/v1/webhooks/{id}/deliveries/{deliveryId}/redeliver",
        Endpoint::Redeliver,
    ),
    (
        Method::POST,
        "/api/v1/webhook-inboxes",
        Endpoint::CreateInbox,
    ),
    (
        Method::GET,
        "/api/v1/webhook-inboxes",
        Endpoint::ListInboxes,
    ),
    (
        Method::GET,
        "/api/v1/webhook-inboxes/{token}/requests",
        Endpoint::InboxRequests,
    ),
    (
        Method::DELETE,
        "/api/v1/webhook-inboxes/{token}",
        Endpoint::DeleteInbox,
    ),
    (
        Method::GET,
        "/api/v1/admin/webhooks",
        Endpoint::AdminWebhooks,
    ),
    (
        Method::GET,
        "/api/v1/notifications/emails",
        Endpoint::NotificationEmails,
    ),
    (
        Method::GET,
        "/api/v1/local/notifications/outbox",
        Endpoint::GetOutbox,
    ),
    (
        Method::DELETE,
        "/api/v1/local/notifications/outbox",
        Endpoint::ClearOutbox,
    ),
    (Method::GET, "/v3/api-docs", Endpoint::ApiDocs),
    (Method::GET, "/v3/api-docs.yaml", Endpoint::ApiDocsYaml),
    (Method::GET, "/actuator/health", Endpoint::Health),
    (
        Method::GET,
        "/actuator/health/{group}",
        Endpoint::HealthGroup,
    ),
    (Method::GET, "/actuator/prometheus", Endpoint::Prometheus),
    (Method::GET, "/actuator", Endpoint::ActuatorIndex),
];

pub struct Matched {
    pub endpoint: Endpoint,
    pub pattern: &'static str,
    pub params: Vec<(&'static str, String)>,
}

pub enum RouteMatch {
    Found(Matched),
    MethodNotAllowed(Vec<Method>),
    NotFound,
}

fn match_pattern(
    pattern: &'static str,
    path: &str,
) -> Option<(usize, Vec<(&'static str, String)>)> {
    let pattern_segments: Vec<&'static str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();
    if pattern_segments.len() != path_segments.len() {
        return None;
    }
    let mut params = Vec::new();
    for (expected, actual) in pattern_segments.iter().zip(&path_segments) {
        if let Some(name) = expected.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            if actual.is_empty() {
                return None;
            }
            params.push((name, params::decode(actual)));
        } else if expected != actual {
            return None;
        }
    }
    Some((params.len(), params))
}

/// Whether the endpoint exists in this configuration (actuator exposure, local outbox).
fn enabled(endpoint: Endpoint, config: &Config) -> bool {
    match endpoint {
        Endpoint::Health | Endpoint::HealthGroup => config.exposes("health"),
        Endpoint::Prometheus => config.exposes("prometheus"),
        _ => true,
    }
}

/// A matching route: its number of variables, the route and the variable values.
type Candidate = (
    usize,
    &'static (Method, &'static str, Endpoint),
    Vec<(&'static str, String)>,
);

pub fn route(method: &Method, path: &str, config: &Config) -> RouteMatch {
    let lookup = if method == Method::HEAD {
        Method::GET
    } else {
        method.clone()
    };
    let mut candidates: Vec<Candidate> = ROUTES
        .iter()
        .filter(|(_, _, endpoint)| enabled(*endpoint, config))
        .filter_map(|route| {
            match_pattern(route.1, path).map(|(vars, params)| (vars, route, params))
        })
        .collect();
    if candidates.is_empty() {
        return RouteMatch::NotFound;
    }
    candidates.sort_by_key(|(vars, _, _)| *vars);
    if let Some((_, (_, pattern, endpoint), params)) = candidates
        .iter()
        .find(|(_, (route_method, _, _), _)| *route_method == lookup)
    {
        return RouteMatch::Found(Matched {
            endpoint: *endpoint,
            pattern,
            params: params.clone(),
        });
    }
    let mut allowed: Vec<Method> = Vec::new();
    for (_, (route_method, _, _), _) in &candidates {
        if !allowed.contains(route_method) {
            allowed.push(route_method.clone());
        }
    }
    RouteMatch::MethodNotAllowed(allowed)
}

/// Paths open without a token (Spring Security's `permitAll` matchers).
fn is_public(path: &str) -> bool {
    path == "/v3/api-docs"
        || path.starts_with("/v3/api-docs/")
        || path == "/v3/api-docs.yaml"
        || path == "/actuator/health"
        || path.starts_with("/actuator/health/")
        || path == "/actuator/prometheus"
}

pub fn router(state: Arc<AppState>) -> Router {
    with_panic_guard(Router::new().fallback(serve).with_state(state))
}

/// A handler that panics answers 500 with Spring Boot's default error body instead of dropping
/// the connection; the panic hook has logged the panic and its location.
pub fn with_panic_guard(router: Router) -> Router {
    router.layer(CatchPanicLayer::custom(
        |_: Box<dyn std::any::Any + Send + 'static>| {
            let mut response = crate::error::json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "timestamp": crate::json::instant(&chrono::Utc::now()),
                    "status": 500,
                    "error": "Internal Server Error",
                }),
            );
            add_security_headers(response.headers_mut());
            response
        },
    ))
}

/// The filter-chain error body (`application/json;charset=UTF-8`).
fn filter_error(status: StatusCode, message: &str) -> Response {
    let mut response = (status, json!({ "message": message }).to_string()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=UTF-8"),
    );
    response
}

fn add_security_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-xss-protection", "0"),
        (
            "cache-control",
            "no-cache, no-store, max-age=0, must-revalidate",
        ),
        ("pragma", "no-cache"),
        ("expires", "0"),
        ("x-frame-options", "DENY"),
    ] {
        if !headers.contains_key(name) {
            headers.insert(name, HeaderValue::from_static(value));
        }
    }
}

async fn serve(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    let request_id = correlation::valid_request_id(
        parts
            .headers
            .get(correlation::REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok()),
    )
    .unwrap_or_else(correlation::new_request_id);
    let incoming = correlation::parse_traceparent(
        parts
            .headers
            .get(correlation::TRACEPARENT_HEADER)
            .and_then(|v| v.to_str().ok()),
    );
    let path = parts.uri.path().to_string();
    let matched = route(&parts.method, &path, &state.config);
    let pattern = match &matched {
        RouteMatch::Found(found) => Some(found.pattern),
        _ => None,
    };
    let method_name = parts.method.as_str().to_ascii_lowercase();
    let span_name = pattern.map_or_else(
        || format!("http {method_name}"),
        |pattern| format!("http {method_name} {pattern}"),
    );
    let (context, span) =
        state
            .spans
            .start_server(span_name, request_id.clone(), incoming.as_ref());
    let bytes = axum::body::to_bytes(body, MAX_BODY)
        .await
        .unwrap_or_default();
    let mut response = correlation::scope(
        context,
        Box::pin(handle(
            &state,
            &parts.method,
            &path,
            parts.uri.query(),
            &parts.headers,
            bytes,
            matched,
        )),
    )
    .await;
    let status = response.status();
    span.set_attribute("http.response.status_code", status.as_u16().to_string());
    if status.is_server_error() {
        span.error(status.canonical_reason().unwrap_or("error"));
    }
    if response.extensions().get::<InternalError>().is_some() {
        response = with_path(response, &path).await;
    }
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        headers.insert(correlation::REQUEST_ID_HEADER, value);
    }
    add_security_headers(headers);
    if parts.method == Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    let uri = match (pattern, status.as_u16()) {
        (Some("/actuator/health/{group}"), _) => "/actuator/health/**".to_string(),
        (Some(pattern), _) => pattern.to_string(),
        (None, 404) => "NOT_FOUND".to_string(),
        (None, _) => "UNKNOWN".to_string(),
    };
    state.metrics.record_request(
        parts.method.as_str(),
        &uri,
        status.as_u16(),
        started.elapsed(),
    );
    response
}

/// Adds `path` to Spring Boot's default error body of a 500.
async fn with_path(response: Response, path: &str) -> Response {
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BODY)
        .await
        .unwrap_or_default();
    let mut value: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    if let Value::Object(map) = &mut value {
        map.insert("path".into(), json!(path));
    }
    Response::from_parts(parts, Body::from(value.to_string()))
}

async fn handle(
    state: &AppState,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
    matched: RouteMatch,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let principal: Option<Principal> = match auth::extract_token(authorization) {
        Some(token) => match state.validator.authenticate(token).await {
            Ok(principal) => Some(principal),
            Err(error) => return filter_error(error.status, &error.message),
        },
        None => None,
    };
    if principal.is_none() && !is_public(path) {
        return filter_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    match matched {
        RouteMatch::NotFound => ApiError::not_found("Resource not found").into_response(),
        RouteMatch::MethodNotAllowed(allowed) => {
            if method == Method::OPTIONS {
                let mut methods = Vec::new();
                for method in &allowed {
                    methods.push(method.clone());
                    if *method == Method::GET {
                        methods.push(Method::HEAD);
                    }
                }
                methods.push(Method::OPTIONS);
                return allow_response(StatusCode::OK, &methods, Body::empty());
            }
            let body =
                json!({ "message": format!("Method {method} is not supported for this endpoint") });
            let mut response = allow_response(
                StatusCode::METHOD_NOT_ALLOWED,
                &allowed,
                Body::from(body.to_string()),
            );
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
        RouteMatch::Found(found) => {
            let query = params::query_pairs(query);
            let request = handlers::Call {
                state,
                principal: principal.as_ref(),
                params: &found.params,
                query: &query,
                headers,
                body: &body,
            };
            match handlers::dispatch(found.endpoint, request).await {
                Ok(response) => response,
                Err(error) => error.into_response(),
            }
        }
    }
}

fn allow_response(status: StatusCode, methods: &[Method], body: Body) -> Response {
    let allow = methods
        .iter()
        .map(Method::as_str)
        .collect::<Vec<_>>()
        .join(",");
    let mut response = Response::new(body);
    *response.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(&allow) {
        response.headers_mut().insert(header::ALLOW, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_handler_answers_500_in_the_spring_shape() {
        use tower::ServiceExt as _;
        async fn boom() -> &'static str {
            panic!("handler bug")
        }
        let router = with_panic_guard(Router::new().route("/boom", axum::routing::get(boom)));
        let request = Request::builder().uri("/boom").body(Body::empty()).unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], json!(500));
        assert_eq!(body["error"], json!("Internal Server Error"));
    }
    use crate::config::Settings;

    fn config() -> Config {
        Config::load(&Settings::from_map(std::collections::HashMap::new())).unwrap()
    }

    #[test]
    fn literal_segments_beat_variables_and_other_methods_are_405() {
        let config = config();
        let RouteMatch::Found(found) = route(&Method::GET, "/api/v1/webhooks/event-types", &config)
        else {
            panic!("no match");
        };
        assert_eq!(found.endpoint, Endpoint::EventTypes);
        let RouteMatch::Found(put) = route(&Method::PUT, "/api/v1/webhooks/event-types", &config)
        else {
            panic!("no match");
        };
        assert_eq!(put.endpoint, Endpoint::UpdateWebhook);
        assert_eq!(put.params, vec![("id", "event-types".to_string())]);
        let RouteMatch::MethodNotAllowed(allowed) =
            route(&Method::PATCH, "/api/v1/webhooks", &config)
        else {
            panic!("not 405");
        };
        assert_eq!(allowed, vec![Method::GET, Method::POST]);
        assert!(matches!(
            route(&Method::GET, "/api/v1/webhooks/", &config),
            RouteMatch::NotFound
        ));
        assert!(matches!(
            route(&Method::GET, "/actuator/info", &config),
            RouteMatch::NotFound
        ));
    }

    #[test]
    fn only_documentation_and_health_are_public() {
        assert!(is_public("/v3/api-docs") && is_public("/actuator/health/liveness"));
        assert!(is_public("/actuator/prometheus"));
        assert!(!is_public("/actuator/info") && !is_public("/api/v1/webhooks/event-types"));
    }

    fn found(method: &Method, path: &str, config: &Config) -> Matched {
        match route(method, path, config) {
            RouteMatch::Found(found) => found,
            RouteMatch::MethodNotAllowed(allowed) => panic!("{path}: 405 {allowed:?}"),
            RouteMatch::NotFound => panic!("{path}: 404"),
        }
    }

    fn allowed(method: &Method, path: &str) -> Vec<Method> {
        match route(method, path, &config()) {
            RouteMatch::MethodNotAllowed(allowed) => allowed,
            _ => panic!("{path}: not 405"),
        }
    }

    #[test]
    fn every_route_matches_its_own_pattern() {
        let config = config();
        for (method, pattern, endpoint) in ROUTES {
            let path = pattern
                .split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        "x1"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            let matched = found(method, &path, &config);
            assert_eq!(matched.endpoint, *endpoint, "{path}");
            assert_eq!(matched.pattern, *pattern);
        }
    }

    #[test]
    fn path_variables_are_named_and_percent_decoded() {
        let matched = found(
            &Method::POST,
            "/api/v1/webhooks/7/deliveries/a%2Db/redeliver",
            &config(),
        );
        assert_eq!(
            matched.params,
            vec![("id", "7".to_string()), ("deliveryId", "a-b".to_string())]
        );
        let inbox = found(
            &Method::GET,
            "/api/v1/webhook-inboxes/t%20k/requests",
            &config(),
        );
        assert_eq!(inbox.params, vec![("token", "t k".to_string())]);
    }

    #[test]
    fn empty_variables_and_extra_slashes_do_not_match() {
        let config = config();
        for path in [
            "/api/v1/webhooks//test",
            "/api/v1/webhooks/1/",
            "//api/v1/webhooks",
            "/api/v1/webhooks/1/deliveries/",
            "/v3/api-docs/",
            "",
            "/",
        ] {
            assert!(
                matches!(route(&Method::GET, path, &config), RouteMatch::NotFound),
                "{path}"
            );
        }
    }

    #[test]
    fn head_is_answered_by_the_get_route() {
        let matched = found(&Method::HEAD, "/api/v1/webhooks", &config());
        assert_eq!(matched.endpoint, Endpoint::ListWebhooks);
        assert_eq!(
            found(&Method::HEAD, "/actuator/health", &config()).endpoint,
            Endpoint::Health
        );
    }

    #[test]
    fn method_not_allowed_lists_the_methods_of_the_path() {
        assert_eq!(
            allowed(&Method::POST, "/api/v1/webhooks/5"),
            vec![Method::GET, Method::PUT, Method::DELETE]
        );
        assert_eq!(
            allowed(&Method::POST, "/api/v1/local/notifications/outbox"),
            vec![Method::GET, Method::DELETE]
        );
        assert_eq!(
            allowed(&Method::GET, "/api/v1/webhook-inboxes/tok"),
            vec![Method::DELETE]
        );
        assert_eq!(
            allowed(&Method::from_bytes(b"PROPFIND").unwrap(), "/actuator"),
            vec![Method::GET]
        );
        assert_eq!(
            found(&Method::DELETE, "/api/v1/webhooks/event-types", &config()).endpoint,
            Endpoint::DeleteWebhook,
            "a variable route answers the methods the literal one lacks"
        );
    }

    #[test]
    fn actuator_endpoints_follow_the_exposure_setting() {
        let only_health = Config::load(&Settings::from_map(
            [(
                "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE".to_string(),
                "health".to_string(),
            )]
            .into(),
        ))
        .unwrap();
        assert!(matches!(
            route(&Method::GET, "/actuator/prometheus", &only_health),
            RouteMatch::NotFound
        ));
        let group = found(&Method::GET, "/actuator/health/liveness", &only_health);
        assert_eq!(group.endpoint, Endpoint::HealthGroup);
        assert_eq!(group.params, vec![("group", "liveness".to_string())]);
        let nothing = Config::load(&Settings::from_map(
            [(
                "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE".to_string(),
                String::new(),
            )]
            .into(),
        ))
        .unwrap();
        assert!(matches!(
            route(&Method::GET, "/actuator/health", &nothing),
            RouteMatch::NotFound
        ));
        assert_eq!(
            found(&Method::GET, "/actuator", &nothing).endpoint,
            Endpoint::ActuatorIndex
        );
    }

    #[test]
    fn public_paths_are_matched_exactly_or_by_prefix() {
        for path in [
            "/v3/api-docs",
            "/v3/api-docs/swagger-config",
            "/v3/api-docs.yaml",
            "/actuator/health",
            "/actuator/health/",
            "/actuator/health/readiness",
        ] {
            assert!(is_public(path), "{path}");
        }
        for path in [
            "/v3/api-docsx",
            "/actuator/healthz",
            "/actuator/prometheus/x",
            "/actuator",
            "/api/v1/local/notifications/outbox",
            "",
        ] {
            assert!(!is_public(path), "{path}");
        }
    }

    #[test]
    fn security_headers_do_not_replace_existing_ones() {
        let mut headers = HeaderMap::new();
        headers.insert("cache-control", HeaderValue::from_static("max-age=60"));
        add_security_headers(&mut headers);
        assert_eq!(headers["cache-control"], "max-age=60");
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["x-xss-protection"], "0");
        assert_eq!(headers["pragma"], "no-cache");
        assert_eq!(headers["expires"], "0");
        assert_eq!(headers.len(), 6);
    }

    #[tokio::test]
    async fn filter_errors_use_the_spring_security_content_type() {
        let response = filter_error(StatusCode::UNAUTHORIZED, "Unauthorized");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/json;charset=UTF-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY)
            .await
            .unwrap();
        assert_eq!(&bytes[..], br#"{"message":"Unauthorized"}"#);
    }

    #[test]
    fn allow_headers_join_the_methods() {
        let response = allow_response(
            StatusCode::OK,
            &[Method::GET, Method::HEAD, Method::OPTIONS],
            Body::empty(),
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::ALLOW], "GET,HEAD,OPTIONS");
    }

    #[tokio::test]
    async fn internal_errors_get_the_request_path() {
        let response = ApiError::Internal("x".into()).into_response();
        let response = with_path(response, "/api/v1/webhooks/1").await;
        let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["path"], "/api/v1/webhooks/1");
        assert_eq!(body["status"], 500);
        let plain = with_path(Response::new(Body::from("not json")), "/p").await;
        let bytes = axum::body::to_bytes(plain.into_body(), MAX_BODY)
            .await
            .unwrap();
        assert_eq!(&bytes[..], br#"{"path":"/p"}"#);
    }
}
