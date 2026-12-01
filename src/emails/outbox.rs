//! Durable state of commerce emails: recording a rendered email in the event handler's
//! transaction (idempotent per `requestId`), claiming a due one for an attempt and recording the
//! outcome. Subject and body are rendered once and resent unchanged.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::correlation;
use crate::emails::Emails;
use crate::emails::renderer::{Email, Properties, properties_json};
use crate::webhooks::delivery_log::truncate_chars;

pub const QUEUED: &str = "QUEUED";
pub const SENT: &str = "SENT";
pub const FAILED: &str = "FAILED";
pub const MAX_ERROR: usize = 1000;
const LEASE: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct EmailRow {
    pub id: Uuid,
    pub request_id: Uuid,
    pub event_id: Uuid,
    pub username: String,
    pub recipient_email: String,
    pub template: String,
    pub subject: String,
    pub message: String,
    pub properties: String,
    pub status: String,
    pub attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub sent_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub correlation_request_id: Option<String>,
    pub traceparent: Option<String>,
}

/// Everything one attempt needs, read in the claiming transaction.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub id: Uuid,
    pub email: Email,
    pub request_id: Option<String>,
    pub traceparent: Option<String>,
}

/// `initial` after the 1st failed attempt, doubling with every further one, never above `max`.
pub fn backoff(attempts: i32, initial: Duration, max: Duration) -> Duration {
    let exponent = u32::try_from((attempts - 1).clamp(0, 20)).unwrap_or(0);
    initial.saturating_mul(1u32 << exponent).min(max)
}

fn chrono_duration(duration: Duration) -> chrono::Duration {
    chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::MAX)
}

fn read_properties(json: &str) -> Properties {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(entries)) => entries
            .into_iter()
            .map(|(key, value)| {
                let text = match value {
                    serde_json::Value::String(text) => text,
                    other => other.to_string(),
                };
                (key, text)
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl Emails {
    /// Records a QUEUED email, due now, in the caller's transaction; `None` when one with this
    /// `request_id` exists already.
    pub async fn record(
        &self,
        conn: &mut PgConnection,
        request_id: Uuid,
        event_id: Uuid,
        username: &str,
        email: &Email,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM notification_emails WHERE request_id = $1)",
        )
        .bind(request_id)
        .fetch_one(&mut *conn)
        .await?;
        if exists {
            return Ok(None);
        }
        let now = self.clock.now();
        let context = correlation::current();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO notification_emails (id, request_id, event_id, username, recipient_email, template, \
             subject, message, properties, status, attempts, next_attempt_at, created_at, updated_at, \
             correlation_request_id, traceparent) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'QUEUED', 0, $10, $10, $10, $11, $12)",
        )
        .bind(id)
        .bind(request_id)
        .bind(event_id)
        .bind(username)
        .bind(&email.to)
        .bind(&email.template)
        .bind(&email.subject)
        .bind(&email.message)
        .bind(properties_json(&email.properties).to_string())
        .bind(now)
        .bind(context.request_id.clone())
        .bind(context.traceparent())
        .execute(&mut *conn)
        .await?;
        Ok(Some(id))
    }

    /// Claims a due QUEUED email for one attempt; `None` when another sender holds it or it is
    /// not due.
    pub async fn claim(&self, id: Uuid) -> Result<Option<Attempt>, sqlx::Error> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE notification_emails SET next_attempt_at = $4 \
             WHERE id = $1 AND status = $2 AND next_attempt_at <= $3",
        )
        .bind(id)
        .bind(QUEUED)
        .bind(now)
        .bind(now + chrono_duration(LEASE))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if claimed != 1 {
            tx.commit().await?;
            return Ok(None);
        }
        let row: EmailRow = sqlx::query_as("SELECT * FROM notification_emails WHERE id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(Attempt {
            id: row.id,
            email: Email {
                to: row.recipient_email,
                subject: row.subject,
                message: row.message,
                template: row.template,
                properties: read_properties(&row.properties),
            },
            request_id: row.correlation_request_id,
            traceparent: row.traceparent,
        }))
    }

    /// SENT when `error` is `None`, otherwise QUEUED with backoff or FAILED at the limit.
    pub async fn record_attempt(
        &self,
        id: Uuid,
        error: Option<&str>,
    ) -> Result<EmailRow, sqlx::Error> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        let attempts: i32 =
            sqlx::query_scalar("SELECT attempts FROM notification_emails WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let attempts = attempts + 1;
        let row: EmailRow = if let Some(error) = error {
            let failed = attempts >= self.config.max_attempts;
            let next = (!failed).then(|| {
                now + chrono_duration(backoff(
                    attempts,
                    self.config.initial_backoff,
                    self.config.max_backoff,
                ))
            });
            sqlx::query_as(
                "UPDATE notification_emails SET attempts = $2, updated_at = $3, last_error = $4, \
                 status = $5, next_attempt_at = $6 WHERE id = $1 RETURNING *",
            )
            .bind(id)
            .bind(attempts)
            .bind(now)
            .bind(truncate_chars(error, MAX_ERROR))
            .bind(if failed { FAILED } else { QUEUED })
            .bind(next)
            .fetch_one(&mut *tx)
            .await?
        } else {
            sqlx::query_as(
                "UPDATE notification_emails SET attempts = $2, updated_at = $3, status = $4, sent_at = $3, \
                 next_attempt_at = NULL, last_error = NULL WHERE id = $1 RETURNING *",
            )
            .bind(id)
            .bind(attempts)
            .bind(now)
            .bind(SENT)
            .fetch_one(&mut *tx)
            .await?
        };
        tx.commit().await?;
        if row.status == FAILED {
            self.metrics.given_up("email");
        }
        Ok(row)
    }

    pub async fn due_ids(&self, limit: i64) -> Result<Vec<Uuid>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT id FROM notification_emails WHERE status = $1 AND next_attempt_at <= $2 \
             ORDER BY next_attempt_at, created_at LIMIT $3",
        )
        .bind(QUEUED)
        .bind(self.clock.now())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_starts_at_thirty_seconds_doubles_and_is_capped_at_thirty_minutes() {
        let (initial, max) = (Duration::from_secs(30), Duration::from_mins(30));
        assert_eq!(backoff(1, initial, max), Duration::from_secs(30));
        assert_eq!(backoff(2, initial, max), Duration::from_secs(60));
        assert_eq!(backoff(6, initial, max), Duration::from_mins(16));
        assert_eq!(backoff(7, initial, max), max);
        assert_eq!(backoff(40, initial, max), max);
    }

    #[test]
    fn stored_properties_are_read_back_in_order() {
        assert_eq!(
            read_properties(r#"{"orderId":"1","username":"c"}"#),
            vec![
                ("orderId".to_string(), "1".to_string()),
                ("username".to_string(), "c".to_string())
            ]
        );
    }

    #[test]
    fn backoff_starts_with_the_initial_delay_for_early_or_odd_attempt_counts() {
        let (initial, max) = (Duration::from_secs(30), Duration::from_mins(30));
        for attempts in [-5, 0, 1] {
            assert_eq!(backoff(attempts, initial, max), initial, "{attempts}");
        }
    }

    #[test]
    fn backoff_doubling_stops_at_two_to_the_twentieth() {
        let (initial, max) = (Duration::from_millis(1), Duration::from_hours(1_000));
        assert_eq!(backoff(21, initial, max), Duration::from_millis(1 << 20));
        assert_eq!(backoff(50, initial, max), Duration::from_millis(1 << 20));
        assert_eq!(
            backoff(i32::MAX, initial, max),
            Duration::from_millis(1 << 20)
        );
    }

    #[test]
    fn backoff_saturates_instead_of_overflowing() {
        assert_eq!(
            backoff(20, Duration::MAX, Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        assert_eq!(
            backoff(3, Duration::from_secs(1), Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn chrono_durations_saturate() {
        assert_eq!(
            chrono_duration(Duration::from_secs(30)),
            chrono::Duration::seconds(30)
        );
        assert_eq!(chrono_duration(Duration::MAX), chrono::Duration::MAX);
    }

    #[test]
    fn non_string_properties_are_read_as_json_text() {
        assert_eq!(
            read_properties(r#"{"n":1.50,"b":true,"z":null,"o":{"k":"v"},"s":"x"}"#),
            vec![
                ("n".to_string(), "1.50".to_string()),
                ("b".to_string(), "true".to_string()),
                ("z".to_string(), "null".to_string()),
                ("o".to_string(), r#"{"k":"v"}"#.to_string()),
                ("s".to_string(), "x".to_string()),
            ]
        );
    }

    #[test]
    fn unreadable_properties_are_empty() {
        for json in ["", "not json", "[1]", "\"s\"", "null", "{"] {
            assert_eq!(read_properties(json), Vec::new(), "{json}");
        }
    }

    #[test]
    fn properties_survive_a_round_trip() {
        let properties = vec![
            ("orderId".to_string(), "17".to_string()),
            ("note".to_string(), "Zażółć \"quoted\"\n".to_string()),
        ];
        assert_eq!(
            read_properties(&properties_json(&properties).to_string()),
            properties
        );
    }
}
