//! Delivery, inbox, email, feed and import flows.

mod common;

use axum::http::StatusCode;
use common::{Receiver, TestApp, feed_event, feed_event_with, signature_valid, token};
use notification_service_rs::webhooks::importer::ImportResult;
use serde_json::{Value, json};

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const SPAN: &str = "00f067aa0ba902b7";

async fn http_subscription(app: &TestApp, user: &str, port: u16, events: &[&str]) -> (i64, String) {
    let (status, created) = app
        .post(
            "/api/v1/webhooks",
            &token(user, "ROLE_CLIENT"),
            json!({"url": format!("http://hooks.example.com:{port}/hook?x=1"), "events": events}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    (
        created["id"].as_i64().unwrap(),
        created["secret"].as_str().unwrap().to_string(),
    )
}

async fn deliveries(app: &TestApp, user: &str, id: i64) -> Vec<Value> {
    let (_, page) = app
        .get(
            &format!("/api/v1/webhooks/{id}/deliveries"),
            &token(user, "ROLE_CLIENT"),
        )
        .await;
    page["content"].as_array().unwrap().clone()
}

#[tokio::test]
async fn feed_events_fan_out_to_subscribers_of_their_types_signed_and_correlated() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let receiver = Receiver::start().await;
    let (id, secret) = http_subscription(&app, "client", receiver.port, &["order.created"]).await;
    http_subscription(&app, "client", receiver.port, &["order.paid"]).await;
    let event_id = uuid::Uuid::new_v4().to_string();
    app.backend.publish(&feed_event_with(
        1,
        &event_id,
        "order.created",
        "client",
        r#"{"totalAmount":40.00,"orderId":101,"status":"PENDING"}"#,
        Some("order-request-1"),
        Some(TRACE),
        Some(SPAN),
    ));
    app.backend
        .publish(&feed_event(2, "order.created", "someone-else", "{}"));
    assert_eq!(app.app.events.poll().await, 2);
    let arrived = receiver.received();
    assert_eq!(arrived.len(), 1);
    let (target, headers, body) = &arrived[0];
    assert_eq!(target, "/hook?x=1");
    assert_eq!(
        headers["host"],
        format!("hooks.example.com:{}", receiver.port)
    );
    assert_eq!(
        body,
        &format!(
            r#"{{"id":"{event_id}","type":"order.created","createdAt":"2026-11-10T12:00:00.120Z","data":{{"orderId":101,"status":"PENDING","totalAmount":40.00}}}}"#
        )
    );
    assert!(signature_valid(
        &secret,
        &headers["x-webhook-signature"],
        body
    ));
    assert_eq!(headers["x-webhook-event"], "order.created");
    assert_eq!(headers["user-agent"], "AwesomeTesting-Webhooks/1.0");
    assert_eq!(headers["x-request-id"], "order-request-1");
    let traceparent = &headers["traceparent"];
    assert!(traceparent.starts_with(&format!("00-{TRACE}-")) && !traceparent.contains(SPAN));
    let stored = deliveries(&app, "client", id).await;
    assert_eq!(stored[0]["status"], json!("DELIVERED"));
    assert_eq!(stored[0]["eventId"], json!(event_id));
}

#[tokio::test]
async fn a_redelivered_feed_event_creates_no_second_delivery() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let receiver = Receiver::start().await;
    let (id, _) = http_subscription(
        &app,
        "client",
        receiver.port,
        &["order.reservation-expired"],
    )
    .await;
    let event_id = uuid::Uuid::new_v4().to_string();
    let raw = feed_event_with(
        1,
        &event_id,
        "order.reservation-expired",
        "client",
        "{}",
        None,
        None,
        None,
    );
    app.backend.publish(&raw);
    app.app.events.poll().await;
    // The same event again under a later sequence (a replay): skipped by its id.
    app.backend
        .publish(&raw.replacen(r#""sequence":1"#, r#""sequence":2"#, 1));
    app.app.events.poll().await;
    assert_eq!(deliveries(&app, "client", id).await.len(), 1);
    assert_eq!(app.app.events.cursor().await.unwrap(), 2);
}

#[tokio::test]
async fn failed_deliveries_back_off_then_fail_for_good_after_eight_attempts() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let receiver = Receiver::start().await;
    receiver.set_status(500);
    let (id, _) = http_subscription(&app, "client", receiver.port, &["order.created"]).await;
    app.backend
        .publish(&feed_event(1, "order.created", "client", "{}"));
    app.app.events.poll().await;
    let first = &deliveries(&app, "client", id).await[0];
    assert_eq!(first["status"], json!("PENDING"));
    assert_eq!(first["lastError"], json!("HTTP 500"));
    assert_eq!(first["nextAttemptAt"], json!("2026-11-10T12:01:00Z"));
    assert_eq!(app.app.state.webhooks.retry_due().await, 0, "not due yet");
    for attempt in 2..=8 {
        app.clock.advance(chrono::Duration::hours(3));
        assert_eq!(
            app.app.state.webhooks.retry_due().await,
            1,
            "attempt {attempt}"
        );
    }
    let last = &deliveries(&app, "client", id).await[0];
    assert_eq!(
        (last["status"].clone(), last["attempts"].clone()),
        (json!("FAILED"), json!(8))
    );
    assert_eq!(last["nextAttemptAt"], Value::Null);
    receiver.set_status(204);
    app.clock.advance(chrono::Duration::hours(3));
    assert_eq!(app.app.state.webhooks.retry_due().await, 0);
}

#[tokio::test]
async fn a_retry_that_arrives_resets_the_failure_counter() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let receiver = Receiver::start().await;
    receiver.set_status(503);
    let (id, _) = http_subscription(&app, "client", receiver.port, &["order.paid"]).await;
    app.backend
        .publish(&feed_event(1, "order.paid", "client", "{}"));
    app.app.events.poll().await;
    receiver.set_status(200);
    app.clock.advance(chrono::Duration::minutes(1));
    assert_eq!(app.app.state.webhooks.retry_due().await, 1);
    let delivery = &deliveries(&app, "client", id).await[0];
    assert_eq!(
        (delivery["status"].clone(), delivery["attempts"].clone()),
        (json!("DELIVERED"), json!(2))
    );
    let (_, subscription) = app
        .get(
            &format!("/api/v1/webhooks/{id}"),
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(subscription["consecutiveFailures"], json!(0));
}

#[tokio::test]
async fn a_secret_that_does_not_decrypt_backs_off_instead_of_blocking_the_retry_queue() {
    let Some(app) = TestApp::start_with(&[("WEBHOOKS_RETRY_BATCH_SIZE", "1")]).await else {
        return;
    };
    let receiver = Receiver::start().await;
    let (broken, _) = http_subscription(&app, "client", receiver.port, &["order.created"]).await;
    sqlx::query("UPDATE webhook_subscriptions SET secret = $2 WHERE id = $1")
        .bind(broken)
        .bind("00".repeat(40))
        .execute(app.pool())
        .await
        .unwrap();
    app.backend
        .publish(&feed_event(1, "order.created", "client", "{}"));
    app.app.events.poll().await;
    let first = &deliveries(&app, "client", broken).await[0];
    assert_eq!(first["status"], json!("PENDING"));
    assert_eq!(first["attempts"], json!(1));
    assert_eq!(
        first["lastError"],
        json!("Signing secret cannot be decrypted; nothing was sent")
    );
    assert_eq!(first["nextAttemptAt"], json!("2026-11-10T12:01:00Z"));
    assert_eq!(receiver.received().len(), 0);

    // A healthy delivery that is due gets the one retry slot instead of the broken one.
    let (healthy, _) = http_subscription(&app, "other", receiver.port, &["order.created"]).await;
    receiver.set_status(500);
    app.backend
        .publish(&feed_event(2, "order.created", "other", "{}"));
    app.app.events.poll().await;
    receiver.set_status(204);
    app.clock.advance(chrono::Duration::seconds(30));
    sqlx::query("UPDATE webhook_deliveries SET next_attempt_at = $1 WHERE status = 'PENDING' AND subscription_id = $2")
        .bind(app.clock.now())
        .bind(healthy)
        .execute(app.pool())
        .await
        .unwrap();
    assert_eq!(app.app.state.webhooks.retry_due().await, 1);
    assert_eq!(
        deliveries(&app, "other", healthy).await[0]["status"],
        json!("DELIVERED")
    );

    for _ in 2..=8 {
        app.clock.advance(chrono::Duration::hours(3));
        app.app.state.webhooks.retry_due().await;
    }
    let last = &deliveries(&app, "client", broken).await[0];
    assert_eq!(
        (last["status"].clone(), last["attempts"].clone()),
        (json!("FAILED"), json!(8))
    );
    assert_eq!(last["nextAttemptAt"], Value::Null);
    let (_, subscription) = app
        .get(
            &format!("/api/v1/webhooks/{broken}"),
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(
        subscription["consecutiveFailures"],
        json!(0),
        "{subscription}"
    );
    assert_eq!(
        receiver.received().len(),
        2,
        "only the healthy delivery was sent"
    );
}

#[tokio::test]
async fn a_dns_lookup_that_hangs_counts_against_the_attempt_timeout_and_is_retried() {
    let Some(app) = TestApp::start_with(&[("WEBHOOKS_TIMEOUT", "300ms")]).await else {
        return;
    };
    let receiver = Receiver::start().await;
    let (id, _) = http_subscription(&app, "client", receiver.port, &["order.created"]).await;
    app.dns.hang("hooks.example.com");
    app.backend
        .publish(&feed_event(1, "order.created", "client", "{}"));
    let started = std::time::Instant::now();
    app.app.events.poll().await;
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    let first = &deliveries(&app, "client", id).await[0];
    assert_eq!(
        (first["status"].clone(), first["lastError"].clone()),
        (json!("PENDING"), json!("Timed out after 300 ms"))
    );
    app.dns.register("hooks.example.com", &["127.0.0.1"]);
    app.clock.advance(chrono::Duration::minutes(2));
    assert_eq!(app.app.state.webhooks.retry_due().await, 1);
    assert_eq!(
        deliveries(&app, "client", id).await[0]["status"],
        json!("DELIVERED")
    );
    assert_eq!(receiver.received().len(), 1);
}

#[tokio::test]
async fn twenty_consecutive_failures_disable_the_subscription() {
    let Some(app) = TestApp::start_with(&[("WEBHOOKS_MAX_ATTEMPTS", "1")]).await else {
        return;
    };
    let receiver = Receiver::start().await;
    receiver.set_status(500);
    let (id, _) = http_subscription(&app, "client", receiver.port, &["order.created"]).await;
    for sequence in 1..=20 {
        app.backend
            .publish(&feed_event(sequence, "order.created", "client", "{}"));
    }
    app.app.events.poll().await;
    let (_, subscription) = app
        .get(
            &format!("/api/v1/webhooks/{id}"),
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(subscription["active"], json!(false));
    assert_eq!(
        subscription["disabledReason"],
        json!("Disabled after 20 consecutive failed deliveries; last error: HTTP 500")
    );
}

#[tokio::test]
async fn dns_rebinding_and_redirects_are_recorded_and_never_followed() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let receiver = Receiver::start().await;
    let client = token("client", "ROLE_CLIENT");
    let (status, created) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": "https://rebind.example.com/hook", "events": ["webhook.ping"]}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unresolvable at first: {created}"
    );
    app.dns
        .register("rebind.example.com", &["93.184.215.14", "169.254.169.254"]);
    let (_, created) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": "https://rebind.example.com/hook", "events": ["webhook.ping"]}),
        )
        .await;
    let (_, ping) = app
        .post(
            &format!("/api/v1/webhooks/{}/test", created["id"]),
            &client,
            json!({}),
        )
        .await;
    assert_eq!(ping["status"], json!("FAILED"));
    assert_eq!(
        ping["lastError"],
        json!(
            "Blocked: Host rebind.example.com resolves to a link-local address; webhooks can only call public addresses"
        )
    );
    *receiver.location.lock().unwrap() = Some("http://10.0.0.1/".into());
    receiver.set_status(302);
    let (id, _) = http_subscription(&app, "client", receiver.port, &["webhook.ping"]).await;
    let (_, redirected) = app
        .post(&format!("/api/v1/webhooks/{id}/test"), &client, json!({}))
        .await;
    assert_eq!(redirected["status"], json!("PENDING"));
    assert_eq!(redirected["lastStatusCode"], json!(302));
    assert_eq!(
        redirected["lastError"],
        json!("HTTP 302 (redirects are not followed)")
    );
    assert_eq!(receiver.received().len(), 1);
}

#[tokio::test]
async fn redelivery_sends_the_same_event_as_a_new_delivery() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (id, secret, inbox) = app.inbox_subscription(&client, &["webhook.ping"]).await;
    let (_, ping) = app
        .post(&format!("/api/v1/webhooks/{id}/test"), &client, json!({}))
        .await;
    let (status, again) = app
        .post(
            &format!(
                "/api/v1/webhooks/{id}/deliveries/{}/redeliver",
                ping["id"].as_str().unwrap()
            ),
            &client,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_ne!(again["id"], ping["id"]);
    assert_eq!(
        (again["eventId"].clone(), again["payload"].clone()),
        (ping["eventId"].clone(), ping["payload"].clone())
    );
    let (_, requests) = app
        .get(
            &format!("/api/v1/webhook-inboxes/{inbox}/requests"),
            &client,
        )
        .await;
    let requests = requests.as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let headers: Vec<&str> = requests[0]["headers"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        headers,
        [
            "Content-Type",
            "User-Agent",
            "X-Webhook-Id",
            "X-Webhook-Event",
            "X-Webhook-Signature",
            "X-Request-Id",
            "traceparent"
        ]
    );
    let body = requests[0]["body"].as_str().unwrap();
    assert!(signature_valid(
        &secret,
        requests[0]["headers"]["X-Webhook-Signature"]
            .as_str()
            .unwrap(),
        body
    ));
}

#[tokio::test]
async fn inboxes_are_private_limited_keep_fifty_requests_and_fail_once_deleted() {
    let Some(app) = TestApp::start_with(&[("WEBHOOKS_INBOX_REQUEST_LIMIT", "3")]).await else {
        return;
    };
    let client = token("client", "ROLE_CLIENT");
    let (id, _, inbox) = app.inbox_subscription(&client, &["webhook.ping"]).await;
    let (status, _) = app
        .get(
            &format!("/api/v1/webhook-inboxes/{inbox}/requests"),
            &token("other", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for _ in 0..5 {
        app.post(&format!("/api/v1/webhooks/{id}/test"), &client, json!({}))
            .await;
    }
    let (_, kept) = app
        .get(
            &format!("/api/v1/webhook-inboxes/{inbox}/requests"),
            &client,
        )
        .await;
    let ids: Vec<i64> = kept
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    assert!(ids.windows(2).all(|w| w[0] > w[1]), "newest first: {ids:?}");
    for _ in 0..2 {
        app.call("POST", "/api/v1/webhook-inboxes", Some(&client), None)
            .await;
    }
    let (status, _, body) = app
        .call("POST", "/api/v1/webhook-inboxes", Some(&client), None)
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::CONFLICT,
            json!({"message": "You can have at most 3 webhook inboxes"})
        )
    );
    let (status, _, _) = app
        .call(
            "DELETE",
            &format!("/api/v1/webhook-inboxes/{inbox}"),
            Some(&client),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, ping) = app
        .post(&format!("/api/v1/webhooks/{id}/test"), &client, json!({}))
        .await;
    assert_eq!(
        (ping["status"].clone(), ping["lastError"].clone()),
        (json!("FAILED"), json!("Webhook inbox not found"))
    );
}

fn email_event(sequence: i64, request_id: &str, template: &str, properties: &str) -> String {
    feed_event_with(
        sequence,
        &uuid::Uuid::new_v4().to_string(),
        "notification.requested",
        "client",
        &format!(
            r#"{{"requestId":"{request_id}","template":"{template}","recipientEmail":"jane.doe@example.com","recipientName":"Jane Doe","properties":{properties}}}"#
        ),
        Some("pay-request-1"),
        Some(TRACE),
        Some(SPAN),
    )
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end story: render, send once, list, then the JMS transport"
)]
async fn requested_emails_are_rendered_sent_once_and_listed() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let request_id = "00000000-0000-0000-0000-00000000a001";
    app.backend.publish(&email_event(
        1,
        request_id,
        "PAYMENT_RECEIVED",
        r#"{"orderId":"101","amount":40.00}"#,
    ));
    app.backend.publish(&email_event(
        2,
        request_id,
        "PAYMENT_RECEIVED",
        r#"{"orderId":"101","amount":"40.00"}"#,
    ));
    app.backend.publish(&email_event(
        3,
        "00000000-0000-0000-0000-00000000a002",
        "NO_SUCH_TEMPLATE",
        "{}",
    ));
    app.backend.publish(&email_event(
        4,
        "00000000-0000-0000-0000-00000000a003",
        "ORDER_DELIVERED",
        r#"{"orderId":"101"}"#,
    ));
    assert_eq!(
        app.app.events.poll().await,
        4,
        "the malformed event is parked, not blocking"
    );
    let parked: (i64, String, String) =
        sqlx::query_as("SELECT sequence, type, reason FROM parked_events")
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(parked.0, 3);
    assert_eq!(parked.1, "notification.requested");
    assert!(parked.2.contains("NO_SUCH_TEMPLATE"), "{}", parked.2);
    let admin = token("admin", "ROLE_ADMIN");
    let (_, outbox) = app.get("/api/v1/local/notifications/outbox", &admin).await;
    let outbox = outbox.as_array().unwrap();
    assert_eq!(outbox.len(), 2);
    assert_eq!(outbox[0]["destination"], json!("email"));
    assert_eq!(
        outbox[0]["payload"]["subject"],
        json!("Payment received for order #101")
    );
    assert_eq!(
        outbox[0]["payload"]["message"],
        json!(
            "Hi client,\n\nWe received your payment of 40.00 USD for order #101. We will let you know when it ships."
        )
    );
    assert_eq!(
        outbox[0]["payload"]["properties"],
        json!({"orderId": "101", "amount": "40.00", "username": "client"})
    );
    let (_, emails) = app
        .get(
            "/api/v1/notifications/emails",
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(emails["totalElements"], json!(2));
    let first = &emails["content"][1];
    assert_eq!(
        first.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "id",
            "template",
            "subject",
            "status",
            "recipientMasked",
            "attempts",
            "createdAt",
            "updatedAt",
            "sentAt",
            "failureReason"
        ]
    );
    assert_eq!(
        (first["status"].clone(), first["recipientMasked"].clone()),
        (json!("SENT"), json!("j***@example.com"))
    );
    let correlation: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT correlation_request_id, traceparent FROM notification_emails WHERE request_id = $1",
    )
    .bind(uuid::Uuid::parse_str(request_id).unwrap())
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(correlation.0.as_deref(), Some("pay-request-1"));
    assert!(correlation.1.unwrap().starts_with(&format!("00-{TRACE}-")));
    let (status, _) = app
        .get(
            "/api/v1/notifications/emails?username=client",
            &token("other", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, by_admin) = app
        .get(
            "/api/v1/notifications/emails?username=client&size=1",
            &admin,
        )
        .await;
    assert_eq!(by_admin["content"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_local_outbox_is_for_administrators_with_the_configured_key() {
    let Some(app) = TestApp::start_with(&[("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "s3cret")]).await
    else {
        return;
    };
    let (status, _) = app
        .get(
            "/api/v1/local/notifications/outbox",
            &token("client", "ROLE_CLIENT"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let admin = token("admin", "ROLE_ADMIN");
    let (status, _) = app.get("/api/v1/local/notifications/outbox", &admin).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let request = axum::http::Request::builder()
        .uri("/api/v1/local/notifications/outbox")
        .header("authorization", format!("Bearer {admin}"))
        .header("x-local-outbox-key", "s3cret")
        .body(axum::body::Body::empty())
        .unwrap();
    let (status, _, body) = app.send(request).await;
    assert_eq!((status, body), (StatusCode::OK, json!([])));
    let Some(jms) = TestApp::start_with(&[("NOTIFICATION_EMAIL_TRANSPORT", "jms")]).await else {
        return;
    };
    let (status, body) = jms.get("/api/v1/local/notifications/outbox", &admin).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::NOT_FOUND,
            json!({"message": "Resource not found"})
        )
    );
}

#[tokio::test]
async fn the_feed_keeps_its_cursor_through_outages_and_moves_past_filtered_events() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    *app.backend.state.feed_status.lock().unwrap() = Some(503);
    assert_eq!(app.app.events.poll().await, 0);
    assert_eq!(app.app.events.cursor().await.unwrap(), 0);
    *app.backend.state.feed_status.lock().unwrap() = None;
    app.backend
        .publish(&feed_event(1, "card-refund.requested", "client", "{}"));
    app.backend
        .publish(&feed_event(5, "order.created", "client", "{}"));
    app.backend
        .publish(&feed_event(9, "stock.restore-requested", "client", "{}"));
    assert_eq!(app.app.events.poll().await, 1);
    assert_eq!(app.app.events.cursor().await.unwrap(), 9);
    let (path, headers) = app
        .backend
        .requests()
        .into_iter()
        .rev()
        .find(|(p, _)| p.contains("/events"))
        .unwrap();
    assert!(
        path.contains(
            "after=0&limit=100&types=notification.requested,order.cancelled,order.created,"
        )
    );
    assert_eq!(headers["x-service-token"], "test-service-token");
    assert!(headers.contains_key("x-request-id") && headers.contains_key("traceparent"));
}

#[tokio::test]
async fn a_poll_stops_after_twenty_pages() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    for sequence in 1..=2_100 {
        app.backend
            .publish(&feed_event(sequence, "order.paid", "nobody", "{}"));
    }
    assert_eq!(app.app.events.poll().await, 2_000);
    assert_eq!(app.app.events.cursor().await.unwrap(), 2_000);
    assert_eq!(app.app.events.poll().await, 100);
}

#[tokio::test]
async fn subscriptions_and_inboxes_are_imported_once_with_ids_tokens_and_secrets() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    let backend = &app.app.backend;
    assert_eq!(
        app.app.state.webhooks.import_once(backend).await,
        ImportResult::NotFound
    );
    *app.backend.state.export.lock().unwrap() = Some(
        r#"{"subscriptions":[{"id":41,"username":"client","url":"inbox://imported-token","events":["order.created","webhook.ping"],
            "secret":"whsec_imported","active":true,"description":null,"createdAt":"2026-11-01T10:00:00Z","updatedAt":null,"consecutiveFailures":null}],
           "inboxes":[{"token":"imported-token","username":"client","createdAt":"2026-11-01T10:00:00Z"}]}"#
            .into(),
    );
    assert_eq!(
        app.app.state.webhooks.import_once(backend).await,
        ImportResult::Imported
    );
    assert_eq!(
        app.app.state.webhooks.import_once(backend).await,
        ImportResult::Skipped
    );
    let client = token("client", "ROLE_CLIENT");
    let (_, list) = app.get("/api/v1/webhooks", &client).await;
    assert_eq!(list[0]["id"], json!(41));
    assert_eq!(list[0]["updatedAt"], json!("2026-11-01T10:00:00Z"));
    let (_, ping) = app
        .post("/api/v1/webhooks/41/test", &client, json!({}))
        .await;
    assert_eq!(ping["status"], json!("DELIVERED"));
    let (_, requests) = app
        .get("/api/v1/webhook-inboxes/imported-token/requests", &client)
        .await;
    let request = &requests[0];
    assert!(signature_valid(
        "whsec_imported",
        request["headers"]["X-Webhook-Signature"].as_str().unwrap(),
        request["body"].as_str().unwrap()
    ));
    let (_, next) = app
        .post(
            "/api/v1/webhooks",
            &client,
            json!({"url": "inbox://imported-token", "events": ["webhook.ping"]}),
        )
        .await;
    assert_eq!(
        next["id"],
        json!(42),
        "ids continue after the imported ones"
    );
}

#[tokio::test]
async fn an_order_cancellation_email_names_the_card_refund() {
    let Some(app) = TestApp::start().await else {
        return;
    };
    app.backend.publish(&email_event(
        1,
        "00000000-0000-0000-0000-00000000c001",
        "ORDER_CANCELLED",
        r#"{"currency":"USD","orderId":"77","reason":"CUSTOMER","refundAmount":"34.00"}"#,
    ));
    assert_eq!(app.app.events.poll().await, 1);
    let admin = token("admin", "ROLE_ADMIN");
    let (_, outbox) = app.get("/api/v1/local/notifications/outbox", &admin).await;
    let outbox = outbox.as_array().unwrap();
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert_eq!(outbox[0]["payload"]["template"], json!("ORDER_CANCELLED"));
    assert_eq!(
        outbox[0]["payload"]["subject"],
        json!("Order #77 was cancelled")
    );
    assert_eq!(
        outbox[0]["payload"]["message"],
        json!(
            "Hi client,\n\nYour order #77 was cancelled at your request. We are refunding 34.00 USD to your card; it may take a few days to appear."
        )
    );
}
