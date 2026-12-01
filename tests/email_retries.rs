//! Emails the broker does not take: QUEUED with a doubling backoff, then FAILED after the last
//! attempt. The broker URL points at a closed loopback port, so every send fails at once.

mod common;

use axum::http::StatusCode;
use common::{TestApp, feed_event_with, token};
use serde_json::{Value, json};

fn email_event(sequence: i64) -> String {
    feed_event_with(
        sequence,
        &uuid::Uuid::new_v4().to_string(),
        "notification.requested",
        "client",
        r#"{"requestId":"00000000-0000-0000-0000-00000000b001","template":"ORDER_DELIVERED","recipientEmail":"jane.doe@example.com","properties":{"orderId":"7"}}"#,
        None,
        None,
        None,
    )
}

async fn only_email(app: &TestApp) -> Value {
    let (status, emails) = app
        .get(
            "/api/v1/notifications/emails",
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{emails}");
    assert_eq!(emails["totalElements"], json!(1), "{emails}");
    emails["content"][0].clone()
}

#[tokio::test]
async fn unsent_emails_back_off_and_fail_after_the_last_attempt() {
    let Some(app) = TestApp::start_with(&[
        ("NOTIFICATION_EMAIL_TRANSPORT", "jms"),
        ("SPRING_ARTEMIS_BROKER_URL", "tcp://127.0.0.1:1"),
        ("NOTIFICATION_EMAIL_MAX_ATTEMPTS", "3"),
        ("NOTIFICATION_EMAIL_INITIAL_BACKOFF", "30s"),
    ])
    .await
    else {
        return;
    };
    app.backend.publish(&email_event(1));
    assert_eq!(app.app.events.poll().await, 1);
    let first = only_email(&app).await;
    assert_eq!(first["status"], json!("QUEUED"));
    assert_eq!(first["attempts"], json!(1));
    let reason = first["failureReason"].as_str().unwrap();
    assert!(
        reason.starts_with("JMSException: cannot connect to amqp://127.0.0.1:1"),
        "{reason}"
    );
    let emails = &app.app.state.emails;
    assert_eq!(emails.retry_due().await, 0, "not due before the backoff");
    app.clock.advance(chrono::Duration::seconds(30));
    assert_eq!(emails.retry_due().await, 1);
    assert_eq!(only_email(&app).await["attempts"], json!(2));
    app.clock.advance(chrono::Duration::seconds(59));
    assert_eq!(emails.retry_due().await, 0, "the second backoff is 60 s");
    app.clock.advance(chrono::Duration::seconds(1));
    assert_eq!(emails.retry_due().await, 1);
    let failed = only_email(&app).await;
    assert_eq!(failed["status"], json!("FAILED"));
    assert_eq!(failed["attempts"], json!(3));
    assert_eq!(failed["sentAt"], Value::Null);
    app.clock.advance(chrono::Duration::hours(1));
    assert_eq!(
        emails.retry_due().await,
        0,
        "a failed email is never retried"
    );
    let (_, _, metrics) = app.call("GET", "/actuator/prometheus", None, None).await;
    assert!(
        metrics
            .as_str()
            .unwrap()
            .contains("notification_outbox_failed_total{kind=\"email\"} 1.0")
    );
}
