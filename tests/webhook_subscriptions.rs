//! The subscription endpoints (Java `WebhookSubscriptionEndpointsTest`): CRUD, validation, the SSRF
//! guard, limits, ownership and the admin list.

mod common;

use axum::http::StatusCode;
use common::{TestApp, token};
use serde_json::json;

const PUBLIC_URL: &str = "https://public.example.com/hooks/shop";

#[tokio::test]
async fn create_returns_the_secret_once_and_stores_it_encrypted() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (status, created) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": PUBLIC_URL, "events": ["order.created", "order.paid"], "description": "shop"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let secret = created["secret"].as_str().unwrap();
    assert!(secret.starts_with("whsec_"));
    let keys: Vec<&str> = created
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "id",
            "username",
            "url",
            "description",
            "events",
            "active",
            "consecutiveFailures",
            "disabledReason",
            "secret",
            "createdAt",
            "updatedAt"
        ]
    );
    assert_eq!(created["createdAt"], json!("2026-11-10T12:00:00Z"));
    let stored: String =
        sqlx::query_scalar("SELECT secret FROM webhook_subscriptions WHERE id = $1")
            .bind(created["id"].as_i64().unwrap())
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_ne!(stored, secret);
    assert_eq!(
        app.app.state.webhooks.secrets.reveal(&stored).unwrap(),
        secret
    );
    let (_, fetched) = app
        .get(&format!("/api/v1/webhooks/{}", created["id"]), &client)
        .await;
    assert!(fetched.get("secret").is_none());
}

#[tokio::test]
async fn endpoints_require_authentication() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    for (method, path) in [
        ("GET", "/api/v1/webhooks"),
        ("POST", "/api/v1/webhooks"),
        ("GET", "/api/v1/webhooks/event-types"),
        ("GET", "/api/v1/nothing-here"),
    ] {
        let (status, headers, body) = app.call(method, path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(body, json!({"message": "Unauthorized"}));
        assert!(headers.contains_key("x-request-id"));
    }
    let (status, _, body) = app
        .call("GET", "/actuator/health", Some("not-a-token"), None)
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::UNAUTHORIZED,
            json!({"message": "Invalid or expired token"})
        )
    );
}

#[tokio::test]
async fn lists_event_types() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let (status, types) = app
        .get(
            "/api/v1/webhooks/event-types",
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(types.as_array().unwrap().len(), 9);
    assert_eq!(
        types[8],
        json!({"name": "webhook.ping", "description": "Sent by POST /api/v1/webhooks/{id}/test"})
    );
}

#[tokio::test]
async fn rejects_invalid_bodies() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (status, blank) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": " ", "events": []}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        blank,
        json!({"events": "At least one event type is required", "url": "URL is required"})
    );
    let (status, unknown) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": PUBLIC_URL, "events": ["order.exploded"]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        unknown["message"]
            .as_str()
            .unwrap()
            .starts_with("Unknown event type 'order.exploded'. Allowed:")
    );
}

#[tokio::test]
async fn rejects_unsafe_targets_with_a_clear_message() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    for (url, message) in [
        (
            "http://169.254.169.254/latest/meta-data/",
            "Webhook URL rejected: Host 169.254.169.254 resolves to a link-local address; webhooks can only call public addresses",
        ),
        (
            "https://localhost/hook",
            "Webhook URL rejected: Host localhost is internal; webhooks can only call public hosts",
        ),
        (
            "http://backend:4001/",
            "Webhook URL rejected: Host backend is not a fully qualified domain name; webhooks can only call public hosts",
        ),
        (
            "ftp://public.example.com/",
            "Webhook URL rejected: URL must use http or https",
        ),
        (
            "inbox://unknown",
            "Webhook URL rejected: unknown inbox; create one with POST /api/v1/webhook-inboxes",
        ),
    ] {
        let (status, body) = app
            .post(
                "/api/v1/webhooks",
                &client,
                json!({"url": url, "events": ["order.created"]}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
        assert_eq!(body, json!({"message": message}));
    }
}

#[tokio::test]
async fn limits_subscriptions_per_user() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    for _ in 0..5 {
        let (status, _) = app
            .post(
                "/api/v1/webhooks",
                &client,
                json!({"url": PUBLIC_URL, "events": ["order.created"]}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, body) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": PUBLIC_URL, "events": ["order.created"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({"message": "You can have at most 5 webhook subscriptions"})
    );
}

#[tokio::test]
async fn owners_update_rotate_and_delete() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (_, created) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": PUBLIC_URL, "events": ["order.created"]}),
        )
        .await;
    let path = format!("/api/v1/webhooks/{}", created["id"]);
    app.clock.advance(chrono::Duration::seconds(5));
    let (status, _, updated) = app
        .call(
            "PUT",
            &path,
            Some(&client),
            Some(json!({"url": PUBLIC_URL, "events": ["order.paid"], "description": "new", "active": false})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["events"], json!(["order.paid"]));
    assert_eq!(updated["active"], json!(false));
    assert_eq!(updated["updatedAt"], json!("2026-11-10T12:00:05Z"));
    let (status, rotated) = app
        .post(&format!("{path}/rotate-secret"), &client, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(rotated["secret"], created["secret"]);
    let (status, _, _) = app.call("DELETE", &path, Some(&client), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = app.get(&path, &client).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::NOT_FOUND,
            json!({"message": "Webhook subscription not found"})
        )
    );
}

#[tokio::test]
async fn updates_are_validated_like_creates() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (_, created) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": PUBLIC_URL, "events": ["order.created"]}),
        )
        .await;
    let (status, _, rejected) = app
        .call(
            "PUT",
            &format!("/api/v1/webhooks/{}", created["id"]),
            Some(&client),
            Some(json!({"url": "https://10.20.30.40/", "events": ["order.created"]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .contains("a private address")
    );
    let (_, unchanged) = app
        .get(&format!("/api/v1/webhooks/{}", created["id"]), &client)
        .await;
    assert_eq!(unchanged["url"], json!(PUBLIC_URL));
}

#[tokio::test]
async fn other_users_get_forbidden_and_unknown_ids_not_found() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let (_, created) = app
        .post(
            "/api/v1/webhooks",
            &token("client", "ROLE_CLIENT"),
            json!({"url": PUBLIC_URL, "events": ["order.created"]}),
        )
        .await;
    let other = token("other", "ROLE_CLIENT");
    let (status, body) = app
        .get(&format!("/api/v1/webhooks/{}", created["id"]), &other)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        json!({"message": "You cannot access someone else's webhook subscription"})
    );
    let (status, _) = app.get("/api/v1/webhooks/999", &other).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = app.get("/api/v1/webhooks/abc", &other).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({"error": "Invalid id 'abc': must be a whole number"})
    );
}

#[tokio::test]
async fn disabled_subscriptions_cannot_be_pinged_until_reenabled() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (id, _, inbox) = app.inbox_subscription(&client, &["webhook.ping"]).await;
    let path = format!("/api/v1/webhooks/{id}");
    let body =
        json!({"url": format!("inbox://{inbox}"), "events": ["webhook.ping"], "active": false});
    app.call("PUT", &path, Some(&client), Some(body)).await;
    let (status, refused) = app.post(&format!("{path}/test"), &client, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        refused,
        json!({"message": "Webhook subscription is disabled; enable it with PUT first"})
    );
    let body =
        json!({"url": format!("inbox://{inbox}"), "events": ["webhook.ping"], "active": true});
    app.call("PUT", &path, Some(&client), Some(body)).await;
    let (status, delivery) = app.post(&format!("{path}/test"), &client, json!({})).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(delivery["status"], json!("DELIVERED"));
}

#[tokio::test]
async fn admins_list_every_subscription_and_clients_are_forbidden() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    for user in ["alice", "bob"] {
        app.post(
            "/api/v1/webhooks",
            &token(user, "ROLE_CLIENT"),
            json!({"url": PUBLIC_URL, "events": ["order.created"]}),
        )
        .await;
    }
    let (status, body) = app
        .get("/api/v1/admin/webhooks", &token("alice", "ROLE_CLIENT"))
        .await;
    assert_eq!(
        (status, body),
        (StatusCode::FORBIDDEN, json!({"message": "Access denied"}))
    );
    let admin = token("admin", "ROLE_ADMIN");
    let (status, page) = app.get("/api/v1/admin/webhooks", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["totalElements"], json!(2));
    assert_eq!(
        page.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "content",
            "pageNumber",
            "pageSize",
            "totalElements",
            "totalPages"
        ]
    );
    let (_, bob) = app
        .get("/api/v1/admin/webhooks?username=bob&size=500", &admin)
        .await;
    assert_eq!(bob["content"][0]["username"], json!("bob"));
    assert_eq!(bob["pageSize"], json!(100));
}

#[tokio::test]
async fn lists_show_only_own_subscriptions_and_new_ones_have_no_deliveries() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let alice = token("alice", "ROLE_CLIENT");
    let (_, created) = app
        .post(
            "/api/v1/webhooks",
            &alice,
            json!({"url": PUBLIC_URL, "events": ["order.created"]}),
        )
        .await;
    app.post(
        "/api/v1/webhooks",
        &token("bob", "ROLE_CLIENT"),
        json!({"url": PUBLIC_URL, "events": ["order.created"]}),
    )
    .await;
    let (_, list) = app.get("/api/v1/webhooks", &alice).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    let (status, deliveries) = app
        .get(
            &format!("/api/v1/webhooks/{}/deliveries", created["id"]),
            &alice,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deliveries["content"], json!([]));
    assert_eq!(deliveries["totalPages"], json!(0));
}

#[tokio::test]
async fn unknown_routes_and_methods_answer_in_the_api_shape() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (status, _, body) = app
        .call("GET", "/api/v1/nothing", Some(&client), None)
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::NOT_FOUND,
            json!({"message": "Resource not found"})
        )
    );
    let (status, headers, body) = app
        .call("PATCH", "/api/v1/webhooks", Some(&client), None)
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers["allow"], "GET,POST");
    assert_eq!(
        body,
        json!({"message": "Method PATCH is not supported for this endpoint"})
    );
}

#[tokio::test]
async fn request_metrics_label_routes_and_standard_methods_only() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    for method in ["FOO", "BREW", "PROPFIND"] {
        app.call(method, "/api/v1/webhooks/12/random-path-abc", None, None)
            .await;
    }
    app.call("GET", "/api/v1/random-path-xyz", Some(&client), None)
        .await;
    app.call("GET", "/api/v1/webhooks/42", Some(&client), None)
        .await;
    let (status, _, body) = app.call("GET", "/actuator/prometheus", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let text = body.as_str().unwrap();
    assert!(
        text.contains(
            "method=\"OTHER\",outcome=\"CLIENT_ERROR\",status=\"401\",uri=\"UNKNOWN\"} 3"
        ),
        "{text}"
    );
    assert!(text.contains("uri=\"NOT_FOUND\""), "{text}");
    assert!(text.contains("uri=\"/api/v1/webhooks/{id}\""), "{text}");
    for raw in [
        "FOO",
        "BREW",
        "PROPFIND",
        "random-path",
        "/api/v1/webhooks/42",
    ] {
        assert!(!text.contains(raw), "{raw} leaked into {text}");
    }
}
