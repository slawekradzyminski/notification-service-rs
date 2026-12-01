//! The backend's commerce events, from the HTTP feed (`GET /internal/v1/events`, transport
//! `feed`) or from this service's Artemis queue (transport `broker`). Both run the same handlers:
//! webhook-eligible types become deliveries, `notification.requested` becomes an email.
//!
//! Feed: one transaction per event locks the cursor row (`event_cursors`, consumer
//! `notification-service`), skips known ids (`processed_events`), applies the handler, records the
//! id and advances the cursor. An unavailable backend, a database failure or an unexpected failure
//! ends the poll with the cursor unchanged; only a poison event (malformed content, a constraint
//! violation, a backend 4xx) is logged and skipped.
//!
//! Broker: the same handling in one transaction per message, deduplicated by event id only and
//! without the cursor; every failure is returned, so the message is redelivered and finally
//! dead-lettered by the broker.

pub mod broker;
pub mod handlers;

use std::sync::Arc;

use sqlx::{PgConnection, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::backend::{BackendClient, FeedEvent};
use crate::clock::Clock;
use crate::correlation;
use crate::emails::Emails;
use crate::telemetry::{Kind, Spans};
use crate::webhooks::Webhooks;

pub const CONSUMER: &str = "notification-service";
pub const PAGE_SIZE: u32 = 100;
/// Upper bound of pages read in one poll, so a long backlog does not monopolise the scheduler.
pub const MAX_PAGES_PER_POLL: usize = 20;

/// How a failure is treated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventError {
    /// The event's own content cannot be handled: the feed skips it.
    Poison(String),
    /// Database, transaction or backend failure: keep the cursor and retry on the next poll.
    Infrastructure(String),
    /// Neither (most likely a bug): keep the cursor and retry, logged at ERROR.
    Unexpected(String),
}

impl EventError {
    pub fn message(&self) -> &str {
        match self {
            Self::Poison(m) | Self::Infrastructure(m) | Self::Unexpected(m) => m,
        }
    }
}

impl From<sqlx::Error> for EventError {
    fn from(error: sqlx::Error) -> Self {
        if crate::db::is_data_violation(&error) {
            Self::Poison(error.to_string())
        } else {
            Self::Infrastructure(error.to_string())
        }
    }
}

/// Work registered by a handler to run after its transaction commits (never after a rollback).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AfterCommit {
    pub deliveries: Vec<Uuid>,
    pub emails: Vec<Uuid>,
}

pub struct Events {
    pub pool: PgPool,
    pub backend: BackendClient,
    pub webhooks: Arc<Webhooks>,
    pub emails: Arc<Emails>,
    pub clock: Clock,
    pub spans: Spans,
    poll_lock: Mutex<()>,
}

impl Events {
    pub fn new(
        pool: PgPool,
        backend: BackendClient,
        webhooks: Arc<Webhooks>,
        emails: Arc<Emails>,
        clock: Clock,
        spans: Spans,
    ) -> Self {
        Self {
            pool,
            backend,
            webhooks,
            emails,
            clock,
            spans,
            poll_lock: Mutex::new(()),
        }
    }

    /// The wire names asked from the feed, sorted.
    pub fn types() -> Vec<String> {
        let mut types = handlers::types();
        types.sort();
        types
    }

    async fn run_after_commit(&self, work: AfterCommit) {
        if !work.deliveries.is_empty() {
            Box::pin(self.webhooks.dispatch_all(work.deliveries)).await;
        }
        if !work.emails.is_empty() {
            Box::pin(self.emails.dispatch_all(work.emails)).await;
        }
    }

    /// The last handled sequence (0 before the first event).
    pub async fn cursor(&self) -> Result<i64, sqlx::Error> {
        let sequence: Option<i64> =
            sqlx::query_scalar("SELECT last_sequence FROM event_cursors WHERE consumer = $1")
                .bind(CONSUMER)
                .fetch_optional(&self.pool)
                .await?;
        Ok(sequence.unwrap_or(0))
    }

    async fn locked_cursor(&self, conn: &mut PgConnection) -> Result<i64, sqlx::Error> {
        let sequence: Option<i64> = sqlx::query_scalar(
            "SELECT last_sequence FROM event_cursors WHERE consumer = $1 FOR UPDATE",
        )
        .bind(CONSUMER)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(sequence) = sequence {
            return Ok(sequence);
        }
        sqlx::query(
            "INSERT INTO event_cursors (consumer, last_sequence, updated_at) VALUES ($1, 0, $2)",
        )
        .bind(CONSUMER)
        .bind(self.clock.local_now())
        .execute(&mut *conn)
        .await?;
        Ok(0)
    }

    async fn advance(
        &self,
        conn: &mut PgConnection,
        current: i64,
        sequence: i64,
    ) -> Result<(), sqlx::Error> {
        if sequence > current {
            sqlx::query(
                "UPDATE event_cursors SET last_sequence = $2, updated_at = $3 WHERE consumer = $1",
            )
            .bind(CONSUMER)
            .bind(sequence)
            .bind(self.clock.local_now())
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    async fn is_processed(&self, conn: &mut PgConnection, id: Uuid) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM processed_events WHERE event_id = $1)")
            .bind(id)
            .fetch_one(&mut *conn)
            .await
    }

    async fn mark_processed(&self, conn: &mut PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO processed_events (event_id, processed_at) VALUES ($1, $2)")
            .bind(id)
            .bind(self.clock.local_now())
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    /// Reads and handles everything available (up to [`MAX_PAGES_PER_POLL`] pages); returns how
    /// many events were handled.
    pub async fn poll(&self) -> usize {
        let _guard = self.poll_lock.lock().await;
        let types = Self::types();
        let mut handled = 0;
        for _ in 0..MAX_PAGES_PER_POLL {
            let after = match self.cursor().await {
                Ok(after) => after,
                Err(error) => {
                    tracing::warn!(
                        "Event feed cursor unavailable ({error}); retrying on the next poll"
                    );
                    return handled;
                }
            };
            let feed = match self.backend.events(after, PAGE_SIZE, &types).await {
                Ok(feed) => feed,
                Err(error) => {
                    tracing::warn!(
                        "Event feed unavailable after sequence {after} ({}); retrying on the next poll",
                        error.message
                    );
                    return handled;
                }
            };
            for event in &feed.events {
                if !self.process(event).await {
                    return handled;
                }
                handled += 1;
            }
            if let Err(error) = self.advance_to(feed.next_cursor).await {
                tracing::warn!(
                    "Event feed cursor could not be advanced ({error}); retrying on the next poll"
                );
                return handled;
            }
            if !feed.has_more {
                break;
            }
        }
        handled
    }

    async fn advance_to(&self, next_cursor: i64) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let current = self.locked_cursor(&mut tx).await?;
        self.advance(&mut tx, current, next_cursor).await?;
        tx.commit().await
    }

    fn span(&self, event: &FeedEvent) -> (correlation::Context, crate::telemetry::SpanHandle) {
        self.spans.start(
            &format!("process {}", event.type_name()),
            Kind::Consumer,
            correlation::valid_request_id(event.request_id.as_deref()),
            event.trace_id.as_deref(),
            event.span_id.as_deref(),
        )
    }

    /// Handles one feed event; `false` when it must be retried later.
    async fn process(&self, event: &FeedEvent) -> bool {
        let (context, _span) = self.span(event);
        correlation::scope(context, self.handle(event)).await
    }

    async fn handle(&self, event: &FeedEvent) -> bool {
        let id = event.id.map_or_default(|id| id.to_string());
        match self.handle_in_transaction(event).await {
            Ok(work) => {
                self.run_after_commit(work).await;
                true
            }
            Err(EventError::Poison(cause)) => self.skip(event, &cause).await,
            Err(EventError::Infrastructure(cause)) => {
                tracing::warn!(
                    "Event {id} (sequence {}, type {}) failed for a reason outside the event (database, \
                     transaction or backend); the cursor stays and the next poll retries it: {cause}",
                    event.sequence,
                    event.type_name()
                );
                false
            }
            Err(EventError::Unexpected(cause)) => {
                tracing::error!(
                    "Event {id} (sequence {}, type {}) failed unexpectedly; the cursor stays and the next \
                     poll retries it: {cause}",
                    event.sequence,
                    event.type_name()
                );
                false
            }
        }
    }

    async fn handle_in_transaction(&self, event: &FeedEvent) -> Result<AfterCommit, EventError> {
        let event_id = event
            .id
            .ok_or_else(|| EventError::Poison("Feed event has no id".into()))?;
        let mut tx = self.pool.begin().await?;
        let cursor = self.locked_cursor(&mut tx).await?;
        let mut work = AfterCommit::default();
        if event.sequence <= cursor || self.is_processed(&mut tx, event_id).await? {
            tracing::debug!(
                "Event {event_id} (sequence {}) was already processed",
                event.sequence
            );
        } else {
            if let Some(handler) = handlers::handler_for(event.type_name()) {
                work = Box::pin(handlers::handle(handler, self, &mut tx, event)).await?;
            } else {
                tracing::warn!(
                    "Event {event_id} has unrequested type {}; ignored",
                    event.type_name()
                );
            }
            self.mark_processed(&mut tx, event_id).await?;
        }
        self.advance(&mut tx, cursor, event.sequence).await?;
        tx.commit().await?;
        Ok(work)
    }

    /// Records a poison event as processed and moves past it; `false` (stop the poll, cursor
    /// unchanged) when even that fails.
    async fn skip(&self, event: &FeedEvent, cause: &str) -> bool {
        let id = event.id.map_or_default(|id| id.to_string());
        tracing::error!(
            "Event {id} (sequence {}, type {}) cannot be handled and is skipped: {cause}",
            event.sequence,
            event.type_name()
        );
        let result: Result<(), sqlx::Error> = async {
            let mut tx = self.pool.begin().await?;
            let cursor = self.locked_cursor(&mut tx).await?;
            if let Some(event_id) = event.id
                && !self.is_processed(&mut tx, event_id).await?
            {
                self.mark_processed(&mut tx, event_id).await?;
            }
            self.advance(&mut tx, cursor, event.sequence).await?;
            tx.commit().await
        }
        .await;
        match result {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    "Could not record skipped event {id}; the next poll retries it: {error}"
                );
                false
            }
        }
    }

    /// Handles one event delivered by the broker, in its own transaction: an event id already in
    /// `processed_events` is skipped, anything else goes to its handler and is recorded. Every
    /// failure is returned, so the broker redelivers the message and finally dead-letters it.
    ///
    /// # Errors
    ///
    /// Whatever failed, poison or not.
    pub async fn process_delivered(&self, event: &FeedEvent) -> Result<bool, EventError> {
        let (context, span) = self.span(event);
        correlation::scope(context, async {
            let result = self.handle_delivered(event).await;
            let id = event.id.map_or_default(|id| id.to_string());
            match &result {
                Ok(Some(work)) => {
                    tracing::info!(
                        "Handled event {id} ({} #{}) from the broker",
                        event.type_name(),
                        event.sequence
                    );
                    let _ = work;
                }
                Ok(None) => {}
                Err(error) => {
                    span.error(error.message());
                    tracing::warn!(
                        "Event {id} ({} #{}) failed; the broker will redeliver it: {}",
                        event.type_name(),
                        event.sequence,
                        error.message()
                    );
                }
            }
            match result {
                Ok(Some(work)) => {
                    self.run_after_commit(work).await;
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(error) => Err(error),
            }
        })
        .await
    }

    async fn handle_delivered(&self, event: &FeedEvent) -> Result<Option<AfterCommit>, EventError> {
        let event_id = event
            .id
            .ok_or_else(|| EventError::Poison("Event message has no id or type".into()))?;
        let mut tx = self.pool.begin().await?;
        if self.is_processed(&mut tx, event_id).await? {
            tracing::info!(
                "Event {event_id} ({} #{}) was already processed; duplicate delivery acknowledged",
                event.type_name(),
                event.sequence
            );
            return Ok(None);
        }
        let Some(handler) = handlers::handler_for(event.type_name()) else {
            tracing::warn!(
                "Event {event_id} has unhandled type {}; acknowledged without effect",
                event.type_name()
            );
            return Ok(None);
        };
        let work = Box::pin(handlers::handle(handler, self, &mut tx, event)).await?;
        self.mark_processed(&mut tx, event_id).await?;
        tx.commit().await?;
        Ok(Some(work))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::database_error;

    #[test]
    fn every_error_kind_has_its_message() {
        assert_eq!(EventError::Poison("p".into()).message(), "p");
        assert_eq!(EventError::Infrastructure("i".into()).message(), "i");
        assert_eq!(EventError::Unexpected("u".into()).message(), "u");
    }

    #[test]
    fn data_violations_are_poison_and_other_database_errors_infrastructure() {
        assert!(matches!(
            EventError::from(database_error(Some("23505"))),
            EventError::Poison(_)
        ));
        assert!(matches!(
            EventError::from(database_error(Some("22003"))),
            EventError::Poison(_)
        ));
        assert!(matches!(
            EventError::from(database_error(Some("40P01"))),
            EventError::Infrastructure(_)
        ));
        assert!(matches!(
            EventError::from(sqlx::Error::PoolTimedOut),
            EventError::Infrastructure(_)
        ));
    }

    #[test]
    fn the_feed_is_asked_for_the_sorted_handled_types() {
        let types = Events::types();
        assert_eq!(types.len(), 9);
        assert!(types.is_sorted());
        assert!(types.iter().any(|name| name == "notification.requested"));
        assert!(!types.iter().any(|name| name == "webhook.ping"));
    }

    #[test]
    fn after_commit_work_starts_empty() {
        assert_eq!(
            AfterCommit::default(),
            AfterCommit {
                deliveries: Vec::new(),
                emails: Vec::new()
            }
        );
    }
}
