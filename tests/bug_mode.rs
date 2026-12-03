//! Bug mode on (`APP_BUG_MODE=true`): the planted defects that live in SQL or HTTP handling.
//! Its own test binary, so the process-wide switch never reaches the other suites.

mod common;

use axum::http::StatusCode;
use common::{TestApp, feed_event, feed_event_with, token};
use serde_json::{Value, json};

async fn start() -> Option<TestApp> {
    notification_service_rs::bugs::init(true);
    let app = TestApp::start_with(&[("APP_BUG_MODE", "true")]).await?;
    assert!(app.app.config.bug_mode);
    Some(app)
}

#[tokio::test]
async fn bug_mode_b41_reenabled_webhook() {
    let Some(app) = start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (id, _, inbox) = app.inbox_subscription(&client, &["webhook.ping"]).await;
    sqlx::query(
        "UPDATE webhook_subscriptions SET active = false, consecutive_failures = 3, \
         disabled_reason = 'Too many failures' WHERE id = $1",
    )
    .bind(id)
    .execute(app.pool())
    .await
    .unwrap();
    let body =
        json!({"url": format!("inbox://{inbox}"), "events": ["webhook.ping"], "active": true});
    let (status, _, updated) = app
        .call(
            "PUT",
            &format!("/api/v1/webhooks/{id}"),
            Some(&client),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        (
            updated["active"].clone(),
            updated["consecutiveFailures"].clone(),
            updated["disabledReason"].clone()
        ),
        (json!(true), json!(3), json!("Too many failures"))
    );
}

#[tokio::test]
async fn bug_mode_b42_event_type_matching() {
    let Some(app) = start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (id, _, _) = app.inbox_subscription(&client, &["order.paid"]).await;
    app.backend
        .publish(&feed_event(1, "order.created", "client", "{}"));
    app.backend
        .publish(&feed_event(2, "order.cancelled", "client", "{}"));
    assert_eq!(app.app.events.poll().await, 2);
    let (_, page) = app
        .get(&format!("/api/v1/webhooks/{id}/deliveries"), &client)
        .await;
    let mut types: Vec<&str> = page["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|delivery| delivery["eventType"].as_str().unwrap())
        .collect();
    types.sort_unstable();
    assert_eq!(types, ["order.cancelled", "order.created"]);
}

#[tokio::test]
async fn bug_mode_b44_email_list_order() {
    let Some(app) = start().await else {
        return;
    };
    for (sequence, order) in [(1, "101"), (2, "102")] {
        app.backend.publish(&feed_event_with(
            sequence,
            &uuid::Uuid::new_v4().to_string(),
            "notification.requested",
            "client",
            &format!(
                r#"{{"requestId":"{}","template":"ORDER_DELIVERED","recipientEmail":"jane.doe@example.com","recipientName":"Jane Doe","properties":{{"orderId":"{order}"}}}}"#,
                uuid::Uuid::new_v4()
            ),
            None,
            None,
            None,
        ));
        assert_eq!(app.app.events.poll().await, 1);
        app.clock.advance(chrono::Duration::seconds(5));
    }
    let (_, emails) = app
        .get(
            "/api/v1/notifications/emails",
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    let subjects: Vec<&Value> = emails["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|email| &email["subject"])
        .collect();
    assert_eq!(
        subjects,
        [
            &json!("Order #101 was delivered"),
            &json!("Order #102 was delivered")
        ]
    );
}
