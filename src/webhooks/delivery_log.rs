//! Durable state of webhook deliveries: creating them, claiming one for an attempt and recording
//! the outcome (retry backoff, final status, the subscription's failure counter and automatic
//! disabling). Event deliveries are recorded in the feed handler's transaction, so they commit
//! with the event's `processed_events` row; claiming and recording run in their own transactions.
//! A new delivery stores the request id and traceparent of the work that queued it.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::backend::FeedEvent;
use crate::bugs::Bug;
use crate::correlation;
use crate::webhooks::Webhooks;
use crate::webhooks::event_types::PING;
use crate::webhooks::model::{DELIVERED, Delivery, FAILED, PENDING, Subscription};
use crate::webhooks::payloads;

pub const MAX_ERROR: usize = 1000;
/// `last_error` of an attempt whose subscription secret does not decrypt (nothing was sent).
pub const UNDECRYPTABLE_SECRET: &str = "Signing secret cannot be decrypted; nothing was sent";

/// Everything one attempt needs, read in the claiming transaction. `Debug` leaves out the
/// decrypted signing secret.
#[derive(Clone)]
pub struct Attempt {
    pub delivery_id: Uuid,
    pub subscription_id: i64,
    pub username: String,
    pub url: String,
    pub secret: String,
    pub event_type: String,
    pub payload: String,
    pub request_id: Option<String>,
    pub traceparent: Option<String>,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("delivery_id", &self.delivery_id)
            .field("subscription_id", &self.subscription_id)
            .field("username", &self.username)
            .field("url", &self.url)
            .field("secret", &"<redacted>")
            .field("event_type", &self.event_type)
            .field("payload", &self.payload)
            .field("request_id", &self.request_id)
            .field("traceparent", &self.traceparent)
            .finish()
    }
}

/// Result of one attempt. Non-retryable failures (a target the SSRF guard blocks, a missing
/// inbox) end the delivery at once; others are retried with backoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub success: bool,
    pub status_code: Option<i32>,
    pub error: Option<String>,
    pub response_snippet: Option<String>,
    pub duration_ms: i64,
    pub retryable: bool,
}

pub const MAX_SNIPPET: usize = 500;

impl Outcome {
    pub fn delivered(status: u16, body: &str, duration_ms: i64) -> Self {
        Self {
            success: true,
            status_code: Some(i32::from(status)),
            error: None,
            response_snippet: snippet(body),
            duration_ms,
            retryable: false,
        }
    }

    pub fn failed(
        status: Option<u16>,
        error: String,
        body: Option<&str>,
        duration_ms: i64,
    ) -> Self {
        Self {
            success: false,
            status_code: status.map(i32::from),
            error: Some(error),
            response_snippet: body.and_then(snippet),
            duration_ms,
            retryable: true,
        }
    }

    pub fn rejected(error: String, duration_ms: i64) -> Self {
        Self {
            success: false,
            status_code: None,
            error: Some(error),
            response_snippet: None,
            duration_ms,
            retryable: false,
        }
    }
}

/// The first 500 UTF-16 code units, or `None` for an empty body.
pub fn snippet(body: &str) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    Some(truncate_chars(body, MAX_SNIPPET))
}

/// At most `max` UTF-16 code units, never splitting a character.
pub fn truncate_chars(value: &str, max: usize) -> String {
    let mut units = 0;
    let mut end = value.len();
    for (index, c) in value.char_indices() {
        if units + c.len_utf16() > max {
            end = index;
            break;
        }
        units += c.len_utf16();
    }
    value[..end].to_string()
}

/// 1, 2, 4, ... times the initial backoff after the 1st, 2nd, 3rd ... failed attempt.
pub fn backoff(attempts: i32, initial: Duration) -> Duration {
    let exponent = u32::try_from((attempts - 1).clamp(0, 20)).unwrap_or(0);
    initial.saturating_mul(1u32 << exponent)
}

fn chrono_duration(duration: Duration) -> chrono::Duration {
    chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::MAX)
}

pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<Delivery>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM webhook_deliveries WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

impl Webhooks {
    async fn insert(
        &self,
        conn: &mut PgConnection,
        subscription_id: i64,
        event_id: Uuid,
        event_type: &str,
        payload: &str,
    ) -> Result<Delivery, sqlx::Error> {
        let now = self.clock.now();
        let context = correlation::current();
        sqlx::query_as("INSERT INTO webhook_deliveries (id, subscription_id, event_id, event_type, payload, status, \
             attempts, next_attempt_at, created_at, request_id, traceparent) \
             VALUES ($1, $2, $3, $4, $5, 'PENDING', 0, $6, $6, $7, $8) RETURNING *")
        .bind(Uuid::new_v4())
        .bind(subscription_id)
        .bind(event_id)
        .bind(event_type)
        .bind(payload)
        .bind(now)
        .bind(context.request_id.clone())
        .bind(context.traceparent())
        .fetch_one(conn)
        .await
    }

    /// One PENDING delivery per active subscription of the event's owner that lists its type,
    /// in the caller's transaction.
    ///
    /// # Errors
    ///
    /// A database failure, or `Err(Ok(message))`-style poison: see [`RecordError`].
    pub async fn record_event(
        &self,
        conn: &mut PgConnection,
        event: &FeedEvent,
    ) -> Result<Vec<Uuid>, RecordError> {
        let Some(username) = &event.username else {
            return Ok(Vec::new());
        };
        let subscriptions: Vec<Subscription> = sqlx::query_as(
            "SELECT * FROM webhook_subscriptions WHERE username = $1 AND active ORDER BY id",
        )
        .bind(username)
        .fetch_all(&mut *conn)
        .await?;
        let mut payload: Option<String> = None;
        let mut created = Vec::new();
        for subscription in subscriptions {
            if !subscribed(&subscription, event.type_name()) {
                continue;
            }
            if payload.is_none() {
                payload = Some(payloads::for_event(event).map_err(RecordError::Malformed)?);
            }
            let event_id = event
                .id
                .ok_or_else(|| RecordError::Malformed("Feed event lacks id".into()))?;
            let delivery = self
                .insert(
                    conn,
                    subscription.id,
                    event_id,
                    event.type_name(),
                    payload.as_deref().unwrap_or_default(),
                )
                .await?;
            created.push(delivery.id);
        }
        Ok(created)
    }

    pub async fn record_ping(&self, subscription: &Subscription) -> Result<Delivery, sqlx::Error> {
        let event_id = Uuid::new_v4();
        let payload = payloads::ping(&event_id, &self.clock.now(), subscription.id);
        let mut conn = self.pool.acquire().await?;
        self.insert(&mut conn, subscription.id, event_id, PING, &payload)
            .await
    }

    /// A new delivery of the same event with the same body; the original stays as it was.
    pub async fn record_redelivery(&self, original: &Delivery) -> Result<Delivery, sqlx::Error> {
        let mut conn = self.pool.acquire().await?;
        self.insert(
            &mut conn,
            original.subscription_id,
            original.event_id,
            &original.event_type,
            &original.payload,
        )
        .await
    }

    fn lease(&self) -> Duration {
        self.config.timeout.saturating_mul(2) + Duration::from_secs(30)
    }

    /// Claims a due PENDING delivery for one attempt. `None` when another sender holds it, it is
    /// not due, its subscription is gone or disabled (the delivery then ends FAILED), or the
    /// subscription's secret does not decrypt (recorded as a failed attempt).
    pub async fn claim(&self, delivery_id: Uuid) -> Result<Option<Attempt>, sqlx::Error> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE webhook_deliveries SET next_attempt_at = $4 \
             WHERE id = $1 AND status = $2 AND next_attempt_at <= $3",
        )
        .bind(delivery_id)
        .bind(PENDING)
        .bind(now)
        .bind(now + chrono_duration(self.lease()))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if claimed != 1 {
            tx.commit().await?;
            return Ok(None);
        }
        let delivery: Delivery = sqlx::query_as("SELECT * FROM webhook_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&mut *tx)
            .await?;
        let subscription: Option<Subscription> =
            sqlx::query_as("SELECT * FROM webhook_subscriptions WHERE id = $1")
                .bind(delivery.subscription_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(owner) = subscription.filter(|s| s.active) else {
            sqlx::query(
                "UPDATE webhook_deliveries SET status = $2, next_attempt_at = NULL, \
                 last_error = 'Subscription is disabled' WHERE id = $1",
            )
            .bind(delivery_id)
            .bind(FAILED)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            self.metrics.given_up("webhook");
            return Ok(None);
        };
        let secret = match self.secrets.reveal(&owner.secret) {
            Ok(secret) => secret,
            Err(reason) => {
                // A failed attempt (backoff, FAILED after the last one) rather than a rollback,
                // which would keep the delivery due and at the head of every retry run, starving
                // the others. The subscription's failure counter is left alone.
                tracing::error!(
                    "Webhook delivery {delivery_id}: the signing secret of subscription {} cannot \
                     be decrypted ({reason}); check WEBHOOKS_SECRET_ENCRYPTION_PASSWORD and \
                     WEBHOOKS_SECRET_ENCRYPTION_SALT",
                    owner.id
                );
                let attempts = delivery.attempts + 1;
                let (status, next_attempt) = if attempts >= self.config.max_attempts {
                    (FAILED, None)
                } else {
                    let delay = backoff(attempts, self.config.initial_backoff);
                    (PENDING, Some(now + chrono_duration(delay)))
                };
                sqlx::query(
                    "UPDATE webhook_deliveries SET attempts = $2, status = $3, \
                     next_attempt_at = $4, last_error = $5 WHERE id = $1",
                )
                .bind(delivery_id)
                .bind(attempts)
                .bind(status)
                .bind(next_attempt)
                .bind(UNDECRYPTABLE_SECRET)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                if status == FAILED {
                    self.metrics.given_up("webhook");
                }
                return Ok(None);
            }
        };
        tx.commit().await?;
        Ok(Some(Attempt {
            delivery_id: delivery.id,
            subscription_id: owner.id,
            username: owner.username,
            url: owner.url,
            secret,
            event_type: delivery.event_type,
            payload: delivery.payload,
            request_id: delivery.request_id,
            traceparent: delivery.traceparent,
        }))
    }

    /// Records an attempt and returns the updated delivery.
    pub async fn record(
        &self,
        delivery_id: Uuid,
        outcome: &Outcome,
    ) -> Result<Delivery, sqlx::Error> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        let delivery: Delivery =
            sqlx::query_as("SELECT * FROM webhook_deliveries WHERE id = $1 FOR UPDATE")
                .bind(delivery_id)
                .fetch_one(&mut *tx)
                .await?;
        let attempts = delivery.attempts + 1;
        let subscription: Option<Subscription> =
            sqlx::query_as("SELECT * FROM webhook_subscriptions WHERE id = $1 FOR UPDATE")
                .bind(delivery.subscription_id)
                .fetch_optional(&mut *tx)
                .await?;
        let error = outcome
            .error
            .as_deref()
            .map(|e| truncate_chars(e, MAX_ERROR));
        let (status, next_attempt, delivered_at): (
            &str,
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
        ) = if outcome.success {
            (DELIVERED, None, Some(now))
        } else if !outcome.retryable || attempts >= self.config.max_attempts {
            (FAILED, None, None)
        } else {
            let delay = backoff(attempts, self.config.initial_backoff);
            (PENDING, Some(now + chrono_duration(delay)), None)
        };
        let updated: Delivery = sqlx::query_as(
            "UPDATE webhook_deliveries SET attempts = $2, last_status_code = $3, last_error = $4, \
             response_snippet = $5, duration_ms = $6, status = $7, next_attempt_at = $8, \
             delivered_at = COALESCE($9, delivered_at) WHERE id = $1 RETURNING *",
        )
        .bind(delivery_id)
        .bind(attempts)
        .bind(outcome.status_code)
        .bind(error)
        .bind(outcome.response_snippet.clone())
        .bind(outcome.duration_ms)
        .bind(status)
        .bind(next_attempt)
        .bind(delivered_at)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(owner) = subscription {
            if outcome.success {
                sqlx::query(
                    "UPDATE webhook_subscriptions SET consecutive_failures = 0 WHERE id = $1",
                )
                .bind(owner.id)
                .execute(&mut *tx)
                .await?;
            } else {
                let failures = owner.consecutive_failures + 1;
                if owner.active && failures >= self.config.auto_disable_after {
                    let reason = truncate_chars(
                        &format!(
                            "Disabled after {failures} consecutive failed deliveries; last error: {}",
                            outcome.error.as_deref().unwrap_or("null")
                        ),
                        500,
                    );
                    sqlx::query(
                        "UPDATE webhook_subscriptions SET consecutive_failures = $2, active = false, \
                         disabled_reason = $3, updated_at = $4 WHERE id = $1",
                    )
                    .bind(owner.id)
                    .bind(failures)
                    .bind(reason)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                } else {
                    sqlx::query(
                        "UPDATE webhook_subscriptions SET consecutive_failures = $2 WHERE id = $1",
                    )
                    .bind(owner.id)
                    .bind(failures)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        if status == FAILED {
            self.metrics.given_up("webhook");
        }
        Ok(updated)
    }

    pub async fn due_ids(&self, limit: i64) -> Result<Vec<Uuid>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT id FROM webhook_deliveries WHERE status = $1 AND next_attempt_at <= $2 \
             ORDER BY next_attempt_at, created_at LIMIT $3",
        )
        .bind(PENDING)
        .bind(self.clock.now())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }
}

/// Why recording an event's deliveries failed: the database, or the event itself.
#[derive(Debug)]
pub enum RecordError {
    Database(sqlx::Error),
    Malformed(String),
}

impl From<sqlx::Error> for RecordError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

fn subscribed(subscription: &Subscription, event_type: &str) -> bool {
    // Bug mode B42.
    if crate::bugs::on(Bug::B42) {
        let family = |name: &str| name.split('.').next().unwrap_or_default().to_string();
        return subscription
            .event_list()
            .iter()
            .any(|name| family(name) == family(event_type));
    }
    subscription.subscribes_to(event_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscription(events: &str) -> Subscription {
        let at = chrono::Utc::now();
        Subscription {
            id: 1,
            username: "client".into(),
            url: "inbox://x".into(),
            description: None,
            events: events.into(),
            secret: String::new(),
            active: true,
            consecutive_failures: 0,
            disabled_reason: None,
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn events_match_subscribed_types_exactly() {
        let paid = subscription("order.paid");
        assert!(subscribed(&paid, "order.paid"));
        assert!(!subscribed(&paid, "order.created"));
        assert!(!subscribed(&paid, "order.cancelled"));
    }

    #[test]
    fn bug_mode_b42_event_matching() {
        let paid = subscription("order.paid");
        crate::bugs::with_mode(true, || {
            assert!(subscribed(&paid, "order.paid"));
            assert!(subscribed(&paid, "order.created"));
            assert!(subscribed(&paid, "order.cancelled"));
            assert!(!subscribed(&paid, "return.updated"));
        });
    }

    #[test]
    fn backoff_starts_at_one_minute_and_doubles() {
        let minute = Duration::from_secs(60);
        assert_eq!(backoff(1, minute), minute);
        assert_eq!(backoff(2, minute), minute * 2);
        assert_eq!(backoff(3, minute), minute * 4);
        assert_eq!(backoff(7, minute), minute * 64);
        assert_eq!(backoff(0, minute), minute);
    }

    #[test]
    fn errors_and_snippets_are_cut_at_their_limits() {
        assert_eq!(truncate_chars(&"x".repeat(1_200), MAX_ERROR).len(), 1_000);
        assert_eq!(truncate_chars("ab", 5), "ab");
        assert_eq!(truncate_chars("aé😀b", 3), "aé");
        assert_eq!(snippet(""), None);
        assert_eq!(snippet(&"y".repeat(600)).unwrap().len(), 500);
    }

    #[test]
    fn delivered_outcomes_keep_the_status_and_a_snippet() {
        let outcome = Outcome::delivered(204, "", 12);
        assert!(outcome.success && !outcome.retryable);
        assert_eq!(outcome.status_code, Some(204));
        assert_eq!(outcome.response_snippet, None);
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.duration_ms, 12);
        assert_eq!(
            Outcome::delivered(200, "ok", 1).response_snippet.as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn failed_outcomes_are_retryable_and_rejected_ones_are_not() {
        let failed = Outcome::failed(Some(503), "HTTP 503".into(), Some("busy"), 7);
        assert!(!failed.success && failed.retryable);
        assert_eq!(failed.status_code, Some(503));
        assert_eq!(failed.response_snippet.as_deref(), Some("busy"));
        let timeout = Outcome::failed(None, "timeout".into(), None, 5_000);
        assert_eq!(
            (timeout.status_code, timeout.response_snippet),
            (None, None)
        );
        assert_eq!(
            Outcome::failed(Some(500), "e".into(), Some(""), 1).response_snippet,
            None
        );
        let rejected = Outcome::rejected("blocked".into(), 0);
        assert!(!rejected.success && !rejected.retryable);
        assert_eq!(rejected.error.as_deref(), Some("blocked"));
    }

    #[test]
    fn snippets_count_utf16_units_and_keep_surrogate_pairs_whole() {
        let emoji = "😀".repeat(300);
        let cut = snippet(&emoji).unwrap();
        assert_eq!(cut.chars().count(), 250);
        let odd = format!("a{emoji}");
        assert_eq!(snippet(&odd).unwrap().encode_utf16().count(), 499);
        assert_eq!(snippet(&"é".repeat(500)).unwrap(), "é".repeat(500));
    }

    #[test]
    fn truncation_to_zero_is_empty() {
        assert_eq!(truncate_chars("abc", 0), "");
        assert_eq!(truncate_chars("", 3), "");
        assert_eq!(truncate_chars("abc", 3), "abc");
    }

    #[test]
    fn backoff_saturates_for_huge_attempt_counts() {
        let minute = Duration::from_secs(60);
        assert_eq!(backoff(21, minute), minute * (1 << 20));
        assert_eq!(backoff(i32::MAX, minute), minute * (1 << 20));
        assert_eq!(backoff(5, Duration::MAX), Duration::MAX);
        assert_eq!(chrono_duration(Duration::MAX), chrono::Duration::MAX);
    }

    #[test]
    fn attempt_debug_output_hides_the_secret() {
        let attempt = Attempt {
            delivery_id: Uuid::nil(),
            subscription_id: 1,
            username: "client".into(),
            url: "https://hooks.example.com/".into(),
            secret: "whsec_top_secret".into(),
            event_type: "order.paid".into(),
            payload: "{}".into(),
            request_id: None,
            traceparent: None,
        };
        let debug = format!("{attempt:?}");
        assert!(!debug.contains("whsec_top_secret"));
        assert!(debug.contains("<redacted>") && debug.contains("order.paid"));
    }
}
