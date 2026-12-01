//! User webhooks: subscriptions, signed deliveries with a delivery log and retries, built-in
//! inboxes, and the one-time import of the backend's webhooks. The API keeps the backend's original
//! paths and shapes.

pub mod address_rules;
pub mod delivery_log;
pub mod event_types;
pub mod http_sender;
pub mod importer;
pub mod inbox;
pub mod model;
pub mod payloads;
pub mod secrets;
pub mod service;
pub mod signer;
pub mod url_policy;

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::clock::Clock;
use crate::config::WebhookConfig;
use crate::correlation;
use crate::metrics::Metrics;
use crate::supervise;
use crate::telemetry::{Kind, Spans};
use delivery_log::{Attempt, Outcome};
use http_sender::{HttpSender, SendError};
use model::{Delivery, inbox_token};
use secrets::Secrets;
use url_policy::{Rejection, UrlPolicy};

pub const USER_AGENT: &str = "AwesomeTesting-Webhooks/1.0";
const QUEUE_CAPACITY: usize = 200;
const WORKERS: usize = 4;

pub struct Webhooks {
    pub pool: PgPool,
    pub config: WebhookConfig,
    pub secrets: Secrets,
    pub policy: UrlPolicy,
    pub sender: HttpSender,
    pub clock: Clock,
    pub metrics: Arc<Metrics>,
    pub spans: Spans,
    queue: OnceLock<mpsc::Sender<Uuid>>,
}

impl Webhooks {
    #[expect(
        clippy::too_many_arguments,
        reason = "the service's collaborators, wired once at start-up"
    )]
    pub fn new(
        pool: PgPool,
        config: WebhookConfig,
        secrets: Secrets,
        policy: UrlPolicy,
        sender: HttpSender,
        clock: Clock,
        metrics: Arc<Metrics>,
        spans: Spans,
    ) -> Self {
        Self {
            pool,
            config,
            secrets,
            policy,
            sender,
            clock,
            metrics,
            spans,
            queue: OnceLock::new(),
        }
    }

    /// Starts the background senders of new event deliveries (when async dispatch is on).
    pub fn start_workers(self: &Arc<Self>) {
        if !self.config.async_dispatch || self.queue.get().is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<Uuid>(QUEUE_CAPACITY);
        if self.queue.set(tx).is_err() {
            return;
        }
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        for index in 0..WORKERS {
            let this = Arc::clone(self);
            let rx = Arc::clone(&rx);
            // A panicking attempt restarts its worker; the delivery it had claimed is retried by
            // the retry job once its lease has passed.
            supervise::supervise(format!("Webhook dispatch worker {index}"), move || {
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
    }

    /// Dispatches new event deliveries in the background (or inline when async dispatch is off);
    /// a full queue leaves them PENDING for the retry job.
    pub async fn dispatch_all(&self, ids: Vec<Uuid>) {
        for id in ids {
            match self.queue.get() {
                Some(queue) if self.config.async_dispatch => {
                    if queue.try_send(id).is_err() {
                        tracing::warn!(
                            "Webhook dispatch queue is full; delivery {id} waits for the retry job"
                        );
                    }
                }
                _ => {
                    Box::pin(self.dispatch(id)).await;
                }
            }
        }
    }

    /// One attempt of a delivery if it can be claimed; failures are recorded, never returned.
    pub async fn dispatch(&self, delivery_id: Uuid) -> Option<Delivery> {
        let attempt = match self.claim(delivery_id).await {
            Ok(Some(attempt)) => attempt,
            Ok(None) => return None,
            Err(error) => {
                tracing::error!("Webhook delivery {delivery_id} failed unexpectedly: {error}");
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
            &format!("webhook {}", attempt.event_type),
            Kind::Producer,
            Some(request_id),
            Some(&trace_id),
            stored.as_ref().map(|p| p.parent_id.as_str()),
        );
        correlation::scope(context, async {
            let outcome = self.send(&attempt).await;
            if !outcome.success {
                span.error(outcome.error.as_deref().unwrap_or_default());
            }
            match self.record(delivery_id, &outcome).await {
                Ok(delivery) => Some(delivery),
                Err(error) => {
                    tracing::error!("Webhook delivery {delivery_id} failed unexpectedly: {error}");
                    None
                }
            }
        })
        .await
    }

    fn headers(&self, attempt: &Attempt) -> Vec<(String, String)> {
        let timestamp = self.clock.now().timestamp();
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
            ("X-Webhook-Id".to_string(), attempt.delivery_id.to_string()),
            ("X-Webhook-Event".to_string(), attempt.event_type.clone()),
            (
                "X-Webhook-Signature".to_string(),
                signer::signature_header(&attempt.secret, timestamp, &attempt.payload),
            ),
        ];
        let context = correlation::current();
        if let (Some(request_id), Some(traceparent)) =
            (context.request_id.clone(), context.traceparent())
        {
            headers.push((correlation::REQUEST_ID_HEADER.to_string(), request_id));
            headers.push((correlation::TRACEPARENT_HEADER.to_string(), traceparent));
        }
        headers
    }

    /// Signs the stored body, checks the target again and posts it to the vetted address (or
    /// stores it in a built-in inbox). The DNS lookup, connect, request and response head share
    /// one deadline of `WEBHOOKS_TIMEOUT`, well inside the claim's lease (twice the timeout plus
    /// 30 s), so a lease never expires while its attempt can still send.
    pub async fn send(&self, attempt: &Attempt) -> Outcome {
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + self.config.timeout;
        let elapsed = || i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let timed_out = || {
            Outcome::failed(
                None,
                format!("Timed out after {} ms", self.config.timeout.as_millis()),
                None,
                elapsed(),
            )
        };
        let headers = self.headers(attempt);
        if let Some(token) = inbox_token(&attempt.url) {
            return match self
                .receive(token, &attempt.username, &headers, &attempt.payload)
                .await
            {
                Ok(true) => Outcome::delivered(200, "{\"received\":true}", elapsed()),
                Ok(false) => Outcome::rejected("Webhook inbox not found".into(), elapsed()),
                Err(error) => {
                    Outcome::failed(None, format!("Request failed: {error}"), None, elapsed())
                }
            };
        }
        let target = match tokio::time::timeout_at(deadline, self.policy.vet(&attempt.url)).await {
            Err(_) => return timed_out(),
            Ok(Ok(target)) => target,
            Ok(Err(Rejection::Blocked(reason))) => {
                return Outcome::rejected(format!("Blocked: {reason}"), elapsed());
            }
            Ok(Err(timeout @ Rejection::ResolveTimedOut(_))) => {
                return Outcome::failed(
                    None,
                    format!("Request failed: {timeout}"),
                    None,
                    elapsed(),
                );
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match self
            .sender
            .post(&target, &headers, &attempt.payload, remaining)
            .await
        {
            Ok(response) => {
                let duration = elapsed();
                if (200..300).contains(&response.status) {
                    Outcome::delivered(response.status, &response.body, duration)
                } else {
                    let error = if (300..400).contains(&response.status) {
                        format!("HTTP {} (redirects are not followed)", response.status)
                    } else {
                        format!("HTTP {}", response.status)
                    };
                    Outcome::failed(Some(response.status), error, Some(&response.body), duration)
                }
            }
            Err(SendError::Timeout) => timed_out(),
            Err(SendError::Failed(cause)) => {
                Outcome::failed(None, format!("Request failed: {cause}"), None, elapsed())
            }
        }
    }

    /// Attempts every due delivery once; returns how many were attempted.
    pub async fn retry_due(&self) -> usize {
        let due = match self.due_ids(self.config.retry.batch_size).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!("Webhook retry skipped: {error}");
                return 0;
            }
        };
        if !due.is_empty() {
            tracing::info!("Retrying {} webhook deliveries", due.len());
        }
        let mut attempted = 0;
        for id in due {
            if self.dispatch(id).await.is_some() {
                attempted += 1;
            }
        }
        attempted
    }
}
