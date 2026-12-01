//! One-time import of the backend's webhook subscriptions and inboxes
//! (`GET /internal/v1/webhooks/export`) when the service starts with both tables empty.
//! Subscription ids and inbox tokens are kept, plain secrets are encrypted with this service's
//! key, and the identity of `webhook_subscriptions` restarts after the highest imported id. A 404
//! or an empty export ends the import; an unavailable backend is retried until one attempt ends.

use crate::backend::{BackendClient, ExportedInbox, ExportedSubscription};
use crate::webhooks::Webhooks;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportResult {
    Skipped,
    NotFound,
    Empty,
    Imported,
    Unavailable,
}

impl ImportResult {
    /// Every result but `Unavailable` ends the import.
    pub fn is_final(self) -> bool {
        self != Self::Unavailable
    }
}

impl Webhooks {
    async fn has_webhooks(&self) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM webhook_subscriptions) OR EXISTS (SELECT 1 FROM webhook_inboxes)",
        )
        .fetch_one(&self.pool)
        .await
    }

    /// Imports when both tables are empty.
    pub async fn import_once(&self, backend: &BackendClient) -> ImportResult {
        match self.has_webhooks().await {
            Ok(true) => {
                tracing::info!(
                    "Webhook import skipped: the notification-service already has webhooks"
                );
                return ImportResult::Skipped;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!("Webhook import unavailable ({error}); retrying later");
                return ImportResult::Unavailable;
            }
        }
        let export = match backend.export_webhooks().await {
            Ok(Some(export)) => export,
            Ok(None) => {
                tracing::info!(
                    "Webhook import: the backend has no webhook export (404); nothing to import"
                );
                return ImportResult::NotFound;
            }
            Err(error) => {
                tracing::warn!(
                    "Webhook export unavailable ({}); retrying later",
                    error.message
                );
                return ImportResult::Unavailable;
            }
        };
        if export.is_empty() {
            tracing::info!("Webhook import: the backend exported no subscriptions or inboxes");
            return ImportResult::Empty;
        }
        match self
            .insert_export(&export.subscriptions, &export.inboxes)
            .await
        {
            Ok(ImportResult::Imported) => {
                tracing::info!(
                    "Webhook import: {} subscription(s) and {} inbox(es) imported from the backend",
                    export.subscriptions.len(),
                    export.inboxes.len()
                );
                ImportResult::Imported
            }
            Ok(other) => other,
            Err(error) => {
                tracing::warn!("Webhook import failed ({error}); retrying later");
                ImportResult::Unavailable
            }
        }
    }

    async fn insert_export(
        &self,
        subscriptions: &[ExportedSubscription],
        inboxes: &[ExportedInbox],
    ) -> Result<ImportResult, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM webhook_subscriptions) OR EXISTS (SELECT 1 FROM webhook_inboxes)",
        )
        .fetch_one(&mut *tx)
        .await?;
        if busy {
            return Ok(ImportResult::Skipped);
        }
        let now = self.clock.now();
        for inbox in inboxes {
            sqlx::query(
                "INSERT INTO webhook_inboxes (token, username, created_at) VALUES ($1, $2, $3)",
            )
            .bind(&inbox.token)
            .bind(&inbox.username)
            .bind(inbox.created_at.unwrap_or(now))
            .execute(&mut *tx)
            .await?;
        }
        for subscription in subscriptions {
            let created = subscription.created_at.unwrap_or(now);
            let updated = subscription.updated_at.unwrap_or(created);
            let events = subscription.events.clone().unwrap_or_default().join(",");
            let secret = subscription
                .secret
                .as_deref()
                .map(|secret| self.secrets.protect(secret));
            sqlx::query(
                "INSERT INTO webhook_subscriptions (id, username, url, description, events, secret, active, \
                 consecutive_failures, created_at, updated_at) \
                 VALUES (COALESCE($1, nextval(pg_get_serial_sequence('webhook_subscriptions', 'id'))), \
                 $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(subscription.id)
            .bind(&subscription.username)
            .bind(&subscription.url)
            .bind(&subscription.description)
            .bind(events)
            .bind(secret)
            .bind(subscription.active.unwrap_or(true))
            .bind(subscription.consecutive_failures.unwrap_or(0).max(0))
            .bind(created)
            .bind(updated)
            .execute(&mut *tx)
            .await?;
        }
        let max: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM webhook_subscriptions")
            .fetch_one(&mut *tx)
            .await?;
        // The value is a number computed here, not input.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE webhook_subscriptions ALTER COLUMN id RESTART WITH {}",
            max + 1
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ImportResult::Imported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unavailable_backend_is_retried() {
        for result in [
            ImportResult::Skipped,
            ImportResult::NotFound,
            ImportResult::Empty,
            ImportResult::Imported,
        ] {
            assert!(result.is_final(), "{result:?}");
        }
        assert!(!ImportResult::Unavailable.is_final());
    }
}
