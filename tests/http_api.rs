//! HTTP behaviour around the endpoints: parameter conversion, paging, content negotiation, the
//! correlation and security headers, rate limits, the documentation and actuator endpoints.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{Pair, TestApp, token};
use serde_json::{Value, json};

const PUBLIC_URL: &str = "https://public.example.com/hooks/shop";

async fn subscription(app: &TestApp, user: &str) -> i64 {
    let (status, created) = app
        .post(
            "/api/v1/webhooks",
            user,
            json!({"url": PUBLIC_URL, "events": ["order.paid"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["id"].as_i64().unwrap()
}

#[tokio::test]
async fn path_and_query_parameters_that_do_not_convert_are_400() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let id = subscription(&app, &client).await;
    let cases = [
        (
            "/api/v1/webhooks/abc".to_string(),
            "Invalid id 'abc': must be a whole number",
        ),
        (
            format!("/api/v1/webhooks/{id}/deliveries/not-a-uuid"),
            "Invalid deliveryId 'not-a-uuid': must be a valid UUID",
        ),
        (
            format!("/api/v1/webhooks/{id}/deliveries?status=pending"),
            "Unknown status 'pending'. Allowed values: PENDING, DELIVERED, FAILED",
        ),
        (
            format!("/api/v1/webhooks/{id}/deliveries?page=x"),
            "Invalid page 'x': must be a whole number",
        ),
        (
            "/api/v1/notifications/emails?size=1.5".to_string(),
            "Invalid size '1.5': must be a whole number",
        ),
    ];
    for (path, message) in cases {
        assert_eq!(
            app.get(&path, &client).await,
            (StatusCode::BAD_REQUEST, json!({"error": message})),
            "{path}"
        );
    }
}

#[tokio::test]
async fn delivery_pages_are_clamped_and_filtered() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let id = subscription(&app, &client).await;
    let (status, page) = app
        .get(
            &format!("/api/v1/webhooks/{id}/deliveries?page=-4&size=500&status=+FAILED+"),
            &client,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page,
        json!({"content": [], "pageNumber": 0, "pageSize": 100, "totalElements": 0, "totalPages": 0})
    );
    let (_, page) = app
        .get(
            &format!("/api/v1/webhooks/{id}/deliveries?size=0&page="),
            &client,
        )
        .await;
    assert_eq!(
        (page["pageNumber"].clone(), page["pageSize"].clone()),
        (json!(0), json!(1))
    );
}

#[tokio::test]
async fn bodies_need_json_content() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let request = |content_type: Option<&str>, body: &'static str| {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/v1/webhooks")
            .header("authorization", format!("Bearer {client}"));
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        builder.body(Body::from(body)).unwrap()
    };
    let (status, _, body) = app.send(request(Some("text/plain"), "{}")).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({"message": "Content type text/plain is not supported"})
        )
    );
    let (status, _, body) = app.send(request(None, "")).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Request body is required"})
        )
    );
    let (status, _, body) = app
        .send(request(Some("application/json"), "{\"url\":"))
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Malformed JSON request body"})
        )
    );
}

#[tokio::test]
async fn options_lists_the_allowed_methods_and_head_has_no_body() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (status, headers, body) = app
        .call("OPTIONS", "/api/v1/webhooks", Some(&client), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["allow"], "GET,HEAD,POST,OPTIONS");
    assert_eq!(body, Value::Null);
    let (status, _, body) = app
        .call("HEAD", "/api/v1/webhooks", Some(&client), None)
        .await;
    assert_eq!((status, body), (StatusCode::OK, Value::Null));
}

#[tokio::test]
async fn request_ids_are_echoed_when_valid_and_replaced_otherwise() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let call = |request_id: &'static str| {
        Request::builder()
            .uri("/actuator/health")
            .header("x-request-id", request_id)
            .body(Body::empty())
            .unwrap()
    };
    let (_, headers, _) = app.send(call("abc-123")).await;
    assert_eq!(headers["x-request-id"], "abc-123");
    let (_, headers, _) = app.send(call("bad id")).await;
    let replaced = headers["x-request-id"].to_str().unwrap();
    assert!(uuid::Uuid::parse_str(replaced).is_ok(), "{replaced}");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["x-frame-options"], "DENY");
}

#[tokio::test]
async fn an_invalid_token_is_rejected_even_on_public_paths() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let (status, headers, body) = app
        .call("GET", "/actuator/health", Some("not-a-jwt"), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(headers["content-type"], "application/json;charset=UTF-8");
    assert_eq!(body, json!({"message": "Invalid or expired token"}));
    let (status, _, _) = app.call("GET", "/actuator/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn health_groups_and_the_actuator_index() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let (status, headers, body) = app.call("GET", "/actuator/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers["content-type"],
        "application/vnd.spring-boot.actuator.v3+json"
    );
    assert_eq!(
        body,
        json!({"groups": ["liveness", "readiness"], "status": "UP"})
    );
    let (status, _, body) = app
        .call("GET", "/actuator/health/readiness", None, None)
        .await;
    assert_eq!((status, body), (StatusCode::OK, json!({"status": "UP"})));
    let (status, _, body) = app
        .call("GET", "/actuator/health/unknown", None, None)
        .await;
    assert_eq!((status, body), (StatusCode::NOT_FOUND, Value::Null));
    let admin = token("admin", "ROLE_ADMIN");
    let (status, _, body) = app.call("GET", "/actuator", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    let links: Vec<&String> = body["_links"].as_object().unwrap().keys().collect();
    assert_eq!(links, ["self", "prometheus", "health", "health-path"]);
    assert_eq!(
        body["_links"]["health-path"],
        json!({"href": "http://localhost:4005/actuator/health/{*path}", "templated": true})
    );
}

#[tokio::test]
async fn the_api_documentation_names_the_callers_url() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let request = Request::builder()
        .uri("/v3/api-docs")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "shop.example")
        .header("x-forwarded-port", "443")
        .body(Body::empty())
        .unwrap();
    let (status, _, document) = app.send(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        document["servers"],
        json!([{"url": "https://shop.example", "description": "Generated server url"}])
    );
    assert!(
        document["paths"]
            .as_object()
            .unwrap()
            .contains_key("/api/v1/local/notifications/outbox")
    );
    let (status, headers, yaml) = app.call("GET", "/v3/api-docs.yaml", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/vnd.oai.openapi");
    assert!(yaml.as_str().unwrap().starts_with("\"openapi\": "));
}

#[tokio::test]
async fn the_documentation_leaves_out_the_outbox_with_jms() {
    let Some(app) = TestApp::start_with(&[("NOTIFICATION_EMAIL_TRANSPORT", "jms")]).await else {
        return;
    };
    let (status, document) = app
        .call("GET", "/v3/api-docs", None, None)
        .await
        .clone_pair();
    assert_eq!(status, StatusCode::OK);
    assert!(
        !document["paths"]
            .as_object()
            .unwrap()
            .contains_key("/api/v1/local/notifications/outbox")
    );
    let admin = token("admin", "ROLE_ADMIN");
    assert_eq!(
        app.get("/api/v1/local/notifications/outbox", &admin).await,
        (
            StatusCode::NOT_FOUND,
            json!({"message": "Resource not found"})
        )
    );
}

#[tokio::test]
async fn webhook_tests_are_rate_limited_per_user() {
    let Some(app) = TestApp::start_with(&[
        ("SECURITY_RATE_LIMIT_ENABLED", "true"),
        ("SECURITY_RATE_LIMIT_WEBHOOK_TEST_USER_CAPACITY", "1"),
    ])
    .await
    else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (id, _, _) = app.inbox_subscription(&client, &["webhook.ping"]).await;
    let path = format!("/api/v1/webhooks/{id}/test");
    let (status, body) = app.post(&path, &client, Value::Null).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        app.post(&path, &client, Value::Null).await,
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({"message": "Too many requests. Please try again later."})
        )
    );
    let other = token("other", "ROLE_CLIENT");
    let (other_id, _, _) = app.inbox_subscription(&other, &["webhook.ping"]).await;
    let (status, _) = app
        .post(
            &format!("/api/v1/webhooks/{other_id}/test"),
            &other,
            Value::Null,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "another user has its own window"
    );
}

#[tokio::test]
async fn an_empty_email_list_is_an_empty_page() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    assert_eq!(
        app.get("/api/v1/notifications/emails?page=2&size=5", &client)
            .await,
        (
            StatusCode::OK,
            json!({"content": [], "pageNumber": 2, "pageSize": 5, "totalElements": 0, "totalPages": 0})
        )
    );
}
