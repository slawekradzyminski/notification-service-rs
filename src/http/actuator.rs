//! Spring Boot Actuator's endpoints as the stack uses them: `/actuator/health` (with the
//! `liveness` and `readiness` probe groups; the database decides the overall status), the
//! Prometheus scrape and the discovery page.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};

use crate::http::AppState;

const ACTUATOR_JSON: &str = "application/vnd.spring-boot.actuator.v3+json";

fn actuator_json(status: StatusCode, body: &Value) -> Response {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(ACTUATOR_JSON),
    );
    response
}

async fn database_up(state: &AppState) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sqlx::query("SELECT 1").execute(&state.pool),
    )
    .await
    .is_ok_and(|result| result.is_ok())
}

/// `None` for the whole health, `Some(group)` for a probe group.
pub async fn health(state: &AppState, group: Option<&str>) -> Response {
    match group {
        None => {
            let up = database_up(state).await;
            let status = if up { "UP" } else { "DOWN" };
            actuator_json(
                if up {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                &json!({ "groups": ["liveness", "readiness"], "status": status }),
            )
        }
        Some("liveness" | "readiness") => actuator_json(StatusCode::OK, &json!({ "status": "UP" })),
        // Actuator answers an unknown group with an empty 404.
        Some(_) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_FOUND;
            response
        }
    }
}

pub async fn prometheus(state: &AppState) -> Response {
    let pending: Result<i64, sqlx::Error> = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM webhook_deliveries WHERE status = 'PENDING') + \
         (SELECT count(*) FROM notification_emails WHERE status = 'QUEUED')",
    )
    .fetch_one(&state.pool)
    .await;
    #[expect(clippy::cast_precision_loss, reason = "a gauge of row counts")]
    let pending = match pending {
        Ok(count) => count as f64,
        Err(error) => {
            tracing::warn!("Could not count pending outbox rows: {error}");
            f64::NAN
        }
    };
    let mut response = Response::new(Body::from(state.metrics.render(pending)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain;version=0.0.4;charset=utf-8"),
    );
    response
}

/// The discovery page with a link per exposed endpoint.
pub fn index(state: &AppState, headers: &HeaderMap) -> Response {
    let base = format!("{}/actuator", crate::http::openapi::base_url(headers));
    let mut links = serde_json::Map::new();
    links.insert("self".into(), json!({"href": base, "templated": false}));
    // Actuator's order: prometheus, then health with its path template (no info contributors,
    // so no info endpoint, as in the Java service).
    for endpoint in ["prometheus", "health"] {
        if state.config.exposes(endpoint) {
            links.insert(
                endpoint.into(),
                json!({"href": format!("{base}/{endpoint}"), "templated": false}),
            );
            if endpoint == "health" {
                links.insert(
                    "health-path".into(),
                    json!({"href": format!("{base}/health/{{*path}}"), "templated": true}),
                );
            }
        }
    }
    actuator_json(StatusCode::OK, &json!({ "_links": links }))
}
