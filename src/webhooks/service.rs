//! Webhook subscriptions of the calling user: CRUD, secrets, test pings and the delivery log.

use uuid::Uuid;

use crate::bugs::Bug;
use crate::error::ApiError;
use crate::webhooks::Webhooks;
use crate::webhooks::delivery_log;
use crate::webhooks::event_types;
use crate::webhooks::model::{
    Delivery, DeliveryDto, Page, Subscription, SubscriptionDto, inbox_token, paging,
};

/// A validated create (`POST`) or update (`PUT`) body.
#[derive(Clone, Debug, Default)]
pub struct SubscriptionRequest {
    pub url: String,
    pub events: Vec<Option<String>>,
    pub description: Option<String>,
    /// Update only: pause (`false`) or re-enable (`true`).
    pub active: Option<bool>,
}

impl Webhooks {
    pub async fn list(&self, username: &str) -> Result<Vec<SubscriptionDto>, ApiError> {
        let rows: Vec<Subscription> =
            sqlx::query_as("SELECT * FROM webhook_subscriptions WHERE username = $1 ORDER BY id")
                .bind(username)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .iter()
            .map(|s| SubscriptionDto::from(s, None))
            .collect())
    }

    pub async fn create(
        &self,
        username: &str,
        request: &SubscriptionRequest,
    ) -> Result<SubscriptionDto, ApiError> {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM webhook_subscriptions WHERE username = $1")
                .bind(username)
                .fetch_one(&self.pool)
                .await?;
        if count >= self.config.max_subscriptions_per_user {
            return Err(ApiError::conflict(format!(
                "You can have at most {} webhook subscriptions",
                self.config.max_subscriptions_per_user
            )));
        }
        let events = event_types::normalize(&request.events).map_err(ApiError::bad_request)?;
        let url = self.vetted_url(username, &request.url).await?;
        let secret = self.secrets.generate();
        let now = self.clock.now();
        let row: Subscription = sqlx::query_as(
            "INSERT INTO webhook_subscriptions (username, url, description, events, secret, active, \
             consecutive_failures, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, true, 0, $6, $6) \
             RETURNING *",
        )
        .bind(username)
        .bind(&url)
        .bind(request.description.clone())
        .bind(events.join(","))
        .bind(self.secrets.protect(&secret))
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(SubscriptionDto::from(&row, Some(secret)))
    }

    pub async fn get(&self, username: &str, id: i64) -> Result<SubscriptionDto, ApiError> {
        Ok(SubscriptionDto::from(
            &self.owned(username, id).await?,
            None,
        ))
    }

    pub async fn update(
        &self,
        username: &str,
        id: i64,
        request: &SubscriptionRequest,
    ) -> Result<SubscriptionDto, ApiError> {
        let mut subscription = self.owned(username, id).await?;
        let events = event_types::normalize(&request.events).map_err(ApiError::bad_request)?;
        subscription.url = self.vetted_url(username, &request.url).await?;
        subscription.events = events.join(",");
        subscription.description.clone_from(&request.description);
        match request.active {
            // Bug mode B41.
            Some(true) if !subscription.active && crate::bugs::on(Bug::B41) => {
                subscription.active = true;
            }
            Some(true) if !subscription.active => {
                subscription.active = true;
                subscription.consecutive_failures = 0;
                subscription.disabled_reason = None;
            }
            Some(false) => subscription.active = false,
            _ => {}
        }
        subscription.updated_at = self.clock.now();
        let row: Subscription = sqlx::query_as(
            "UPDATE webhook_subscriptions SET url = $2, events = $3, description = $4, active = $5, \
             consecutive_failures = $6, disabled_reason = $7, updated_at = $8 WHERE id = $1 RETURNING *",
        )
        .bind(subscription.id)
        .bind(&subscription.url)
        .bind(&subscription.events)
        .bind(&subscription.description)
        .bind(subscription.active)
        .bind(subscription.consecutive_failures)
        .bind(&subscription.disabled_reason)
        .bind(subscription.updated_at)
        .fetch_one(&self.pool)
        .await?;
        Ok(SubscriptionDto::from(&row, None))
    }

    pub async fn delete(&self, username: &str, id: i64) -> Result<(), ApiError> {
        let subscription = self.owned(username, id).await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM webhook_deliveries WHERE subscription_id = $1")
            .bind(subscription.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM webhook_subscriptions WHERE id = $1")
            .bind(subscription.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn rotate_secret(
        &self,
        username: &str,
        id: i64,
    ) -> Result<SubscriptionDto, ApiError> {
        let subscription = self.owned(username, id).await?;
        let secret = self.secrets.generate();
        let row: Subscription = sqlx::query_as(
            "UPDATE webhook_subscriptions SET secret = $2, updated_at = $3 WHERE id = $1 RETURNING *",
        )
        .bind(subscription.id)
        .bind(self.secrets.protect(&secret))
        .bind(self.clock.now())
        .fetch_one(&self.pool)
        .await?;
        Ok(SubscriptionDto::from(&row, Some(secret)))
    }

    /// Sends a `webhook.ping` now and returns the recorded delivery.
    pub async fn test(&self, username: &str, id: i64) -> Result<DeliveryDto, ApiError> {
        let subscription = self.active_owned(username, id).await?;
        let delivery = self.record_ping(&subscription).await?;
        self.send_now(&delivery).await
    }

    /// Sends the event of an earlier delivery again as a new delivery and returns it.
    pub async fn redeliver(
        &self,
        username: &str,
        id: i64,
        delivery_id: Uuid,
    ) -> Result<DeliveryDto, ApiError> {
        self.active_owned(username, id).await?;
        let original = self.owned_delivery(id, delivery_id).await?;
        let delivery = self.record_redelivery(&original).await?;
        self.send_now(&delivery).await
    }

    pub async fn deliveries(
        &self,
        username: &str,
        id: i64,
        status: Option<&str>,
        page: i32,
        size: i32,
    ) -> Result<Page<DeliveryDto>, ApiError> {
        self.owned(username, id).await?;
        let (page, size) = paging(page, size);
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_deliveries WHERE subscription_id = $1 \
             AND ($2::varchar IS NULL OR status = $2)",
        )
        .bind(id)
        .bind(status)
        .fetch_one(&self.pool)
        .await?;
        let rows: Vec<Delivery> = sqlx::query_as(
            "SELECT * FROM webhook_deliveries WHERE subscription_id = $1 \
             AND ($2::varchar IS NULL OR status = $2) ORDER BY created_at DESC, id DESC \
             LIMIT $3 OFFSET $4",
        )
        .bind(id)
        .bind(status)
        .bind(size)
        .bind(page.saturating_mul(size))
        .fetch_all(&self.pool)
        .await?;
        Ok(Page::new(
            rows.iter().map(DeliveryDto::from).collect(),
            page,
            size,
            total,
        ))
    }

    pub async fn delivery(
        &self,
        username: &str,
        id: i64,
        delivery_id: Uuid,
    ) -> Result<DeliveryDto, ApiError> {
        self.owned(username, id).await?;
        Ok(DeliveryDto::from(
            &self.owned_delivery(id, delivery_id).await?,
        ))
    }

    pub async fn admin_list(
        &self,
        username: Option<&str>,
        page: i32,
        size: i32,
    ) -> Result<Page<SubscriptionDto>, ApiError> {
        let (page, size) = paging(page, size);
        let owner = username.map(str::trim).filter(|name| !name.is_empty());
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_subscriptions WHERE ($1::varchar IS NULL OR username = $1)",
        )
        .bind(owner)
        .fetch_one(&self.pool)
        .await?;
        let rows: Vec<Subscription> = sqlx::query_as(
            "SELECT * FROM webhook_subscriptions WHERE ($1::varchar IS NULL OR username = $1) \
             ORDER BY id LIMIT $2 OFFSET $3",
        )
        .bind(owner)
        .bind(size)
        .bind(page.saturating_mul(size))
        .fetch_all(&self.pool)
        .await?;
        Ok(Page::new(
            rows.iter()
                .map(|s| SubscriptionDto::from(s, None))
                .collect(),
            page,
            size,
            total,
        ))
    }

    async fn send_now(&self, delivery: &Delivery) -> Result<DeliveryDto, ApiError> {
        if let Some(attempted) = self.dispatch(delivery.id).await {
            return Ok(DeliveryDto::from(&attempted));
        }
        let current = delivery_log::find(&self.pool, delivery.id)
            .await?
            .ok_or_else(|| ApiError::Internal("delivery vanished".into()))?;
        Ok(DeliveryDto::from(&current))
    }

    async fn owned(&self, username: &str, id: i64) -> Result<Subscription, ApiError> {
        let subscription: Option<Subscription> =
            sqlx::query_as("SELECT * FROM webhook_subscriptions WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        let subscription =
            subscription.ok_or_else(|| ApiError::not_found("Webhook subscription not found"))?;
        if subscription.username != username {
            return Err(ApiError::forbidden(
                "You cannot access someone else's webhook subscription",
            ));
        }
        Ok(subscription)
    }

    async fn active_owned(&self, username: &str, id: i64) -> Result<Subscription, ApiError> {
        let subscription = self.owned(username, id).await?;
        if !subscription.active {
            return Err(ApiError::conflict(
                "Webhook subscription is disabled; enable it with PUT first",
            ));
        }
        Ok(subscription)
    }

    async fn owned_delivery(
        &self,
        subscription_id: i64,
        delivery_id: Uuid,
    ) -> Result<Delivery, ApiError> {
        let delivery: Option<Delivery> = sqlx::query_as(
            "SELECT * FROM webhook_deliveries WHERE id = $1 AND subscription_id = $2",
        )
        .bind(delivery_id)
        .bind(subscription_id)
        .fetch_optional(&self.pool)
        .await?;
        delivery.ok_or_else(|| ApiError::not_found("Webhook delivery not found"))
    }

    async fn vetted_url(&self, username: &str, url: &str) -> Result<String, ApiError> {
        let trimmed = url.trim();
        if let Some(token) = inbox_token(trimmed) {
            if !self.inbox_owned_by(token, username).await? {
                return Err(ApiError::bad_request(
                    "Webhook URL rejected: unknown inbox; create one with POST /api/v1/webhook-inboxes",
                ));
            }
            return Ok(trimmed.to_string());
        }
        self.policy
            .check(trimmed)
            .await
            .map_err(|reason| ApiError::bad_request(format!("Webhook URL rejected: {reason}")))?;
        Ok(trimmed.to_string())
    }
}
