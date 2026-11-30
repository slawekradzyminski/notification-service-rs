//! Wires the service from its configuration and runs the background work: the feed poller (or
//! the broker consumers), the webhook and email retry jobs and the one-time webhook import.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;

use crate::amqp::EmailProducer;
use crate::auth::{KeySource, TokenValidator};
use crate::backend::BackendClient;
use crate::clock::Clock;
use crate::config::{Config, EmailTransport, EventTransport};
use crate::db;
use crate::emails::Emails;
use crate::events::{Events, broker};
use crate::http::{self, AppState};
use crate::metrics::Metrics;
use crate::ratelimit::RateLimiter;
use crate::telemetry::Spans;
use crate::webhooks::Webhooks;
use crate::webhooks::http_sender::HttpSender;
use crate::webhooks::secrets::{SecretError, Secrets};
use crate::webhooks::url_policy::{Resolver, SystemResolver, UrlPolicy};

/// What tests replace: the clock, DNS, the loopback exemption of the SSRF guard, TLS roots and
/// the source of the token verification keys.
pub struct Options {
    pub clock: Clock,
    pub resolver: Arc<dyn Resolver>,
    pub allow_loopback: bool,
    pub sender: Option<HttpSender>,
    pub key_source: Option<Arc<dyn KeySource>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            clock: Clock::system(),
            resolver: Arc::new(SystemResolver),
            allow_loopback: false,
            sender: None,
            key_source: None,
        }
    }
}

pub struct App {
    pub config: Arc<Config>,
    pub state: Arc<AppState>,
    pub events: Arc<Events>,
    pub backend: BackendClient,
}

impl App {
    /// # Errors
    ///
    /// An unusable secret encryption key.
    pub fn build(config: Config, options: Options, spans: Spans) -> Result<Self, SecretError> {
        let config = Arc::new(config);
        let pool = db::pool(&config.database);
        let metrics = Arc::new(Metrics::new());
        let backend = BackendClient::new(
            &config.backend_base_url,
            &config.service_token,
            config.backend_connect_timeout,
            config.backend_read_timeout,
            spans.clone(),
        );
        let secrets = Secrets::new(
            &config.webhooks.secret_encryption_password,
            &config.webhooks.secret_encryption_salt,
        )?;
        let policy = if options.allow_loopback {
            UrlPolicy::allowing_loopback_for_tests(
                config.webhooks.allow_http,
                config.webhooks.allowed_ports.clone(),
                options.resolver.clone(),
            )
        } else {
            UrlPolicy::new(
                config.webhooks.allow_http,
                config.webhooks.allowed_ports.clone(),
                options.resolver.clone(),
            )
        };
        let webhooks = Arc::new(Webhooks::new(
            pool.clone(),
            config.webhooks.clone(),
            secrets,
            policy,
            options.sender.unwrap_or_default(),
            options.clock.clone(),
            metrics.clone(),
            spans.clone(),
        ));
        let producer = (config.email.transport == EmailTransport::Jms)
            .then(|| EmailProducer::new(config.broker.clone(), config.email.destination.clone()));
        let emails = Arc::new(Emails::new(
            pool.clone(),
            config.email.clone(),
            options.clock.clone(),
            metrics.clone(),
            spans.clone(),
            producer,
        ));
        let events = Arc::new(Events::new(
            pool.clone(),
            backend.clone(),
            webhooks.clone(),
            emails.clone(),
            options.clock.clone(),
            spans.clone(),
        ));
        let key_source: Arc<dyn KeySource> = options
            .key_source
            .unwrap_or_else(|| Arc::new(backend.clone()));
        let validator = Arc::new(TokenValidator::new(
            key_source,
            config.jwks_refresh_interval,
        ));
        let rate_limiter = Arc::new(RateLimiter::new(
            config.rate_limit.clone(),
            options.clock.clone(),
            metrics.clone(),
        ));
        let openapi = Arc::new(http::openapi::load(config.email.transport));
        let state = Arc::new(AppState {
            config: config.clone(),
            pool,
            webhooks,
            emails,
            validator,
            rate_limiter,
            metrics,
            spans,
            openapi,
        });
        Ok(Self {
            config,
            state,
            events,
            backend,
        })
    }

    pub fn router(&self) -> Router {
        http::router(self.state.clone())
    }

    /// Starts the dispatch workers, the schedules and (with the broker transport) the consumers.
    pub fn start_background(&self) {
        self.state.webhooks.start_workers();
        self.state.emails.start_worker();
        let config = &self.config;
        match config.events.transport {
            EventTransport::Feed if config.events.enabled => {
                let events = self.events.clone();
                schedule(
                    config.events.poll_interval,
                    config.events.poll_interval,
                    move || {
                        let events = events.clone();
                        async move {
                            Box::pin(events.poll()).await;
                        }
                    },
                );
            }
            EventTransport::Feed => {}
            EventTransport::Broker => broker::start(
                &self.events,
                &config.broker,
                &config.events.broker_address,
                config.events.broker_concurrency,
            ),
        }
        if config.webhooks.retry.enabled {
            let webhooks = self.state.webhooks.clone();
            schedule(
                config.webhooks.retry.initial_delay,
                config.webhooks.retry.interval,
                move || {
                    let webhooks = webhooks.clone();
                    async move {
                        webhooks.retry_due().await;
                    }
                },
            );
        }
        if config.email.retry.enabled {
            let emails = self.state.emails.clone();
            schedule(
                config.email.retry.initial_delay,
                config.email.retry.interval,
                move || {
                    let emails = emails.clone();
                    async move {
                        emails.retry_due().await;
                    }
                },
            );
        }
        if config.webhooks.import_enabled {
            let webhooks = self.state.webhooks.clone();
            let backend = self.backend.clone();
            let (initial, retry) = (
                config.webhooks.import_initial_delay,
                config.webhooks.import_retry_interval,
            );
            tokio::spawn(async move {
                tokio::time::sleep(initial).await;
                loop {
                    if webhooks.import_once(&backend).await.is_final() {
                        break;
                    }
                    tokio::time::sleep(retry).await;
                }
            });
        }
    }
}

/// Runs `job` after `initial`, then again `interval` after each run ends (a fixed delay).
fn schedule<F, Fut>(initial: Duration, interval: Duration, job: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        tokio::time::sleep(initial).await;
        loop {
            // A panicking run must not end the schedule.
            if let Err(error) = tokio::spawn(job()).await {
                tracing::error!("Scheduled job failed: {error}");
            }
            tokio::time::sleep(interval).await;
        }
    });
}
