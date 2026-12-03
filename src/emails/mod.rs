//! Commerce emails from `notification.requested` feed events: rendered here, recorded in
//! `notification_emails` (idempotent per `requestId`), then sent to the Artemis queue `email` or
//! the in-memory local outbox. Outbox convention (ADR 3): QUEUED until the transport accepts it
//! (SENT); failures back off 30 s, doubling, capped at 30 minutes; after 10 attempts FAILED.

pub mod outbox;
pub mod renderer;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::amqp::{BrokerError, EmailProducer};
use crate::bugs::Bug;
use crate::clock::Clock;
use crate::config::{EmailConfig, EmailTransport};
use crate::correlation;
use crate::error::ApiError;
use crate::json::{ser_instant, ser_opt_instant};
use crate::metrics::Metrics;
use crate::telemetry::{Kind, Spans};
use crate::webhooks::model::{Page, paging};
use outbox::{Attempt, EmailRow};
use renderer::Email;

const QUEUE_CAPACITY: usize = 200;

/// An email captured by the local outbox instead of being sent to the queue.
#[derive(Clone, Debug, Serialize)]
pub struct StoredEmail {
    #[serde(serialize_with = "ser_instant")]
    pub timestamp: DateTime<Utc>,
    pub destination: String,
    #[serde(serialize_with = "ser_email")]
    pub payload: Email,
}

fn ser_email<S: serde::Serializer>(email: &Email, serializer: S) -> Result<S::Ok, S::Error> {
    email.to_json().serialize(serializer)
}

/// The in-memory sink of the `local-outbox` transport, newest `capacity` emails, oldest first.
pub struct LocalOutbox {
    emails: Mutex<VecDeque<StoredEmail>>,
    capacity: usize,
}

impl LocalOutbox {
    pub fn new(capacity: usize) -> Self {
        Self {
            emails: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
        }
    }

    pub fn store(&self, timestamp: DateTime<Utc>, destination: &str, email: Email) {
        let mut emails = self.emails.lock().unwrap_or_else(PoisonError::into_inner);
        emails.push_back(StoredEmail {
            timestamp,
            destination: destination.to_string(),
            payload: email,
        });
        while emails.len() > self.capacity {
            emails.pop_front();
        }
    }

    pub fn all(&self) -> Vec<StoredEmail> {
        self.emails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        self.emails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// `NotificationEmailDto`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEmailDto {
    pub id: Uuid,
    pub template: String,
    pub subject: String,
    pub status: String,
    pub recipient_masked: String,
    pub attempts: i32,
    #[serde(serialize_with = "ser_instant")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "ser_instant")]
    pub updated_at: DateTime<Utc>,
    #[serde(serialize_with = "ser_opt_instant")]
    pub sent_at: Option<DateTime<Utc>>,
    pub failure_reason: Option<String>,
}

impl From<&EmailRow> for NotificationEmailDto {
    fn from(row: &EmailRow) -> Self {
        Self {
            id: row.id,
            template: row.template.clone(),
            subject: row.subject.clone(),
            status: row.status.clone(),
            recipient_masked: mask_recipient(&row.recipient_email),
            attempts: row.attempts,
            created_at: row.created_at,
            updated_at: row.updated_at,
            sent_at: row.sent_at,
            failure_reason: row.last_error.clone(),
        }
    }
}

/// The backend's masking of email events: first character, `***`, then the domain.
pub fn mask_recipient(email: &str) -> String {
    match email.find('@') {
        Some(at) if at > 0 => {
            let first = email.chars().next().map_or_default(String::from);
            format!("{first}***{}", &email[at..])
        }
        _ => "***".into(),
    }
}

pub struct Emails {
    pub pool: PgPool,
    pub config: EmailConfig,
    pub clock: Clock,
    pub metrics: Arc<Metrics>,
    pub spans: Spans,
    pub local_outbox: LocalOutbox,
    producer: Option<EmailProducer>,
    queue: OnceLock<mpsc::Sender<Uuid>>,
}

impl Emails {
    pub fn new(
        pool: PgPool,
        config: EmailConfig,
        clock: Clock,
        metrics: Arc<Metrics>,
        spans: Spans,
        producer: Option<EmailProducer>,
    ) -> Self {
        let local_outbox = LocalOutbox::new(config.local_outbox_capacity);
        Self {
            pool,
            config,
            clock,
            metrics,
            spans,
            local_outbox,
            producer,
            queue: OnceLock::new(),
        }
    }

    /// Starts the one background sender of new emails (when async dispatch is on).
    pub fn start_worker(self: &Arc<Self>) {
        if !self.config.async_dispatch || self.queue.get().is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<Uuid>(QUEUE_CAPACITY);
        if self.queue.set(tx).is_err() {
            return;
        }
        let this = Arc::clone(self);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        // A panicking attempt restarts the worker; the email it had claimed is retried by the
        // retry job once its lease has passed.
        crate::supervise::supervise("Email dispatch worker".into(), move || {
            let this = Arc::clone(&this);
            let rx = Arc::clone(&rx);
            async move {
                loop {
                    let next = rx.lock().await.recv().await;
                    let Some(id) = next else { break };
                    this.dispatch(id).await;
                }
            }
        });
    }

    pub async fn dispatch_all(&self, ids: Vec<Uuid>) {
        for id in ids {
            match self.queue.get() {
                Some(queue) if self.config.async_dispatch => {
                    if queue.try_send(id).is_err() {
                        tracing::warn!(
                            "Email dispatch queue is full; email {id} waits for the retry job"
                        );
                    }
                }
                _ => {
                    Box::pin(self.dispatch(id)).await;
                }
            }
        }
    }

    /// One attempt of an email if it can be claimed; failures are recorded, never returned.
    pub async fn dispatch(&self, id: Uuid) -> Option<EmailRow> {
        let attempt = match self.claim(id).await {
            Ok(Some(attempt)) => attempt,
            Ok(None) => return None,
            Err(error) => {
                tracing::error!("Email {id} failed unexpectedly: {error}");
                return None;
            }
        };
        let request_id = correlation::valid_request_id(attempt.request_id.as_deref())
            .unwrap_or_else(correlation::new_request_id);
        let stored = correlation::parse_traceparent(attempt.traceparent.as_deref());
        let trace_id = stored
            .as_ref()
            .map_or_else(correlation::new_trace_id, |p| p.trace_id.clone());
        let (context, span) = self.spans.start(
            &format!("email {}", attempt.email.template),
            Kind::Producer,
            Some(request_id),
            Some(&trace_id),
            stored.as_ref().map(|p| p.parent_id.as_str()),
        );
        correlation::scope(context, async {
            let error = match self.send(&attempt.email).await {
                Ok(()) => {
                    tracing::info!(
                        "{} email {} sent with {}",
                        attempt.email.template,
                        attempt.id,
                        self.config.transport.name()
                    );
                    None
                }
                Err(reason) => {
                    span.error(&reason.to_string());
                    tracing::warn!(
                        "{} email {} could not be sent: {reason}",
                        attempt.email.template,
                        attempt.id
                    );
                    Some(format!("JMSException: {reason}"))
                }
            };
            match self.record_attempt(id, error.as_deref()).await {
                Ok(row) => Some(row),
                Err(error) => {
                    tracing::error!("Email {id} failed unexpectedly: {error}");
                    None
                }
            }
        })
        .await
    }

    /// Hands a rendered email to the configured transport.
    async fn send(&self, email: &Email) -> Result<(), BrokerError> {
        match (self.config.transport, &self.producer) {
            (EmailTransport::Jms, Some(producer)) => {
                producer.send(email.to_json().to_string()).await
            }
            (EmailTransport::Jms, None) => Err(BrokerError::NotConfigured),
            (EmailTransport::LocalOutbox, _) => {
                tracing::info!(
                    "Local email outbox - not sending {} email to {}",
                    email.template,
                    self.config.destination
                );
                self.local_outbox
                    .store(self.clock.now(), &self.config.destination, email.clone());
                Ok(())
            }
        }
    }

    /// Attempts every due email once; returns how many were attempted.
    pub async fn retry_due(&self) -> usize {
        let due = match self.due_ids(self.config.retry.batch_size).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!("Email retry skipped: {error}");
                return 0;
            }
        };
        if !due.is_empty() {
            tracing::info!("Retrying {} email(s)", due.len());
        }
        let mut attempted = 0;
        for id in due {
            if self.dispatch(id).await.is_some() {
                attempted += 1;
            }
        }
        attempted
    }

    /// The caller's emails, newest first; an administrator may name another `username`.
    pub async fn list(
        &self,
        caller: &crate::auth::Principal,
        username: Option<&str>,
        page: i32,
        size: i32,
    ) -> Result<Page<NotificationEmailDto>, ApiError> {
        let owner = username
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&caller.username)
            .to_string();
        if owner != caller.username && !caller.is_admin() {
            return Err(ApiError::forbidden(
                "Only administrators can read another user's emails",
            ));
        }
        let (page, size) = paging(page, size);
        let total: i64 =
            sqlx::query_scalar("SELECT count(*) FROM notification_emails WHERE username = $1")
                .bind(&owner)
                .fetch_one(&self.pool)
                .await?;
        // Bug mode B44.
        let sql = if crate::bugs::on(Bug::B44) {
            "SELECT * FROM notification_emails WHERE username = $1 \
             ORDER BY created_at ASC, id ASC LIMIT $2 OFFSET $3"
        } else {
            "SELECT * FROM notification_emails WHERE username = $1 \
             ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
        };
        let rows: Vec<EmailRow> = sqlx::query_as(sql)
            .bind(&owner)
            .bind(size)
            .bind(page.saturating_mul(size))
            .fetch_all(&self.pool)
            .await?;
        Ok(Page::new(
            rows.iter().map(NotificationEmailDto::from).collect(),
            page,
            size,
            total,
        ))
    }
}

/// What a dispatch needs, re-exported for the outbox module.
pub type ClaimedEmail = Attempt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipients_are_masked_like_the_backends_email_events() {
        assert_eq!(mask_recipient("john.doe@example.com"), "j***@example.com");
        assert_eq!(mask_recipient("@example.com"), "***");
        assert_eq!(mask_recipient("nobody"), "***");
        assert_eq!(mask_recipient("é@x.io"), "é***@x.io");
    }

    #[test]
    fn the_local_outbox_keeps_the_newest_emails_up_to_its_capacity() {
        let outbox = LocalOutbox::new(2);
        for n in 0..3 {
            outbox.store(
                Utc::now(),
                "email",
                Email {
                    to: format!("{n}@x.io"),
                    subject: String::new(),
                    message: String::new(),
                    template: "ORDER_DELIVERED".into(),
                    properties: Vec::new(),
                },
            );
        }
        let kept: Vec<String> = outbox.all().iter().map(|e| e.payload.to.clone()).collect();
        assert_eq!(kept, ["1@x.io", "2@x.io"]);
        outbox.clear();
        assert!(outbox.all().is_empty());
    }

    use chrono::TimeZone;

    #[test]
    fn masking_keeps_only_the_first_character_and_the_domain() {
        assert_eq!(mask_recipient("a@"), "a***@");
        assert_eq!(mask_recipient("ab@c@d"), "a***@c@d");
        assert_eq!(mask_recipient(""), "***");
        assert_eq!(mask_recipient("😀x@x.io"), "😀***@x.io");
    }

    #[test]
    fn a_zero_capacity_outbox_keeps_one_email() {
        let outbox = LocalOutbox::new(0);
        for n in 0..2 {
            outbox.store(Utc::now(), "email", email(&format!("{n}@x.io")));
        }
        assert_eq!(outbox.all().len(), 1);
        assert_eq!(outbox.all()[0].payload.to, "1@x.io");
    }

    fn email(to: &str) -> Email {
        Email {
            to: to.into(),
            subject: "S".into(),
            message: "M".into(),
            template: "ORDER_DELIVERED".into(),
            properties: vec![("orderId".into(), "1".into())],
        }
    }

    #[test]
    fn stored_emails_serialize_in_the_outbox_shape() {
        let outbox = LocalOutbox::new(5);
        let at = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        outbox.store(at, "email", email("a@x.io"));
        assert_eq!(
            serde_json::to_string(&outbox.all()).unwrap(),
            r#"[{"timestamp":"2026-11-10T12:00:00Z","destination":"email","payload":{"to":"a@x.io","subject":"S","message":"M","template":"ORDER_DELIVERED","properties":{"orderId":"1"}}}]"#
        );
    }

    #[test]
    fn email_rows_are_shown_with_a_masked_recipient() {
        let at = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        let row = EmailRow {
            id: Uuid::nil(),
            request_id: Uuid::nil(),
            event_id: Uuid::nil(),
            username: "client".into(),
            recipient_email: "client@example.com".into(),
            template: "ORDER_DELIVERED".into(),
            subject: "Order #1 was delivered".into(),
            message: "secret body".into(),
            properties: "{}".into(),
            status: "FAILED".into(),
            attempts: 10,
            next_attempt_at: None,
            sent_at: None,
            last_error: Some("broker down".into()),
            created_at: at,
            updated_at: at,
            correlation_request_id: None,
            traceparent: None,
        };
        let json = serde_json::to_string(&NotificationEmailDto::from(&row)).unwrap();
        assert_eq!(
            json,
            r#"{"id":"00000000-0000-0000-0000-000000000000","template":"ORDER_DELIVERED","subject":"Order #1 was delivered","status":"FAILED","recipientMasked":"c***@example.com","attempts":10,"createdAt":"2026-11-10T12:00:00Z","updatedAt":"2026-11-10T12:00:00Z","sentAt":null,"failureReason":"broker down"}"#
        );
        assert!(!json.contains("secret body"));
    }
}
