//! Settings read from the environment. Variable names (including the `SPRING_*` ones) and the
//! profile list are kept for compatibility with existing deployments: `SPRING_PROFILES_ACTIVE=docker`
//! switches the defaults to the Compose network and makes `NOTIFICATION_SERVICE_TOKEN` mandatory.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use crate::durations;

/// Where commerce emails go (`NOTIFICATION_EMAIL_TRANSPORT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailTransport {
    /// Artemis queue `email` (transport name `jms`).
    Jms,
    /// In memory, read with `GET /api/v1/local/notifications/outbox`.
    LocalOutbox,
}

impl EmailTransport {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "jms" => Ok(Self::Jms),
            "local-outbox" => Ok(Self::LocalOutbox),
            _ => Err(format!(
                "notification.email.transport must be 'jms' or 'local-outbox' but was '{value}'"
            )),
        }
    }

    /// The name the logs use (`JMS`, `LOCAL_OUTBOX`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Jms => "JMS",
            Self::LocalOutbox => "LOCAL_OUTBOX",
        }
    }
}

/// How the backend's commerce events arrive (`EVENTS_TRANSPORT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventTransport {
    Feed,
    Broker,
}

impl EventTransport {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "feed" => Ok(Self::Feed),
            "broker" => Ok(Self::Broker),
            _ => Err(format!(
                "notification.events.transport must be 'feed' or 'broker' but was '{value}'"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Plain,
    Ecs,
}

#[derive(Clone)]
pub struct DatabaseConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub schema: String,
    pub username: String,
    pub password: String,
    pub max_connections: u32,
}

#[derive(Clone)]
pub struct BrokerConfig {
    /// `host:port` of the Artemis acceptor (from `SPRING_ARTEMIS_BROKER_URL`).
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

#[derive(Clone, Debug)]
pub struct EventsConfig {
    pub enabled: bool,
    pub transport: EventTransport,
    pub poll_interval: Duration,
    pub broker_address: String,
    pub broker_concurrency: usize,
}

#[derive(Clone, Debug)]
pub struct RetryConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub initial_delay: Duration,
    pub batch_size: i64,
}

#[derive(Clone)]
pub struct EmailConfig {
    pub transport: EmailTransport,
    pub destination: String,
    pub max_attempts: i32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub async_dispatch: bool,
    pub retry: RetryConfig,
    pub local_outbox_capacity: usize,
    pub local_outbox_access_key: String,
}

#[derive(Clone)]
pub struct WebhookConfig {
    pub allow_http: bool,
    pub allowed_ports: Vec<u16>,
    pub timeout: Duration,
    pub max_attempts: i32,
    pub initial_backoff: Duration,
    pub auto_disable_after: i32,
    pub max_subscriptions_per_user: i64,
    pub max_inboxes_per_user: i64,
    pub inbox_request_limit: i64,
    pub async_dispatch: bool,
    pub retry: RetryConfig,
    pub secret_encryption_password: String,
    pub secret_encryption_salt: String,
    pub import_enabled: bool,
    pub import_initial_delay: Duration,
    pub import_retry_interval: Duration,
}

#[derive(Clone, Copy, Debug)]
pub struct RatePolicy {
    pub capacity: u32,
    pub window: Duration,
}

impl RatePolicy {
    pub fn is_active(self) -> bool {
        self.capacity > 0 && !self.window.is_zero()
    }
}

#[derive(Clone, Debug)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub cache_maximum_size: usize,
    pub cache_expire_after_access: Duration,
    pub webhook_test_user: RatePolicy,
    pub webhook_redeliver_user: RatePolicy,
}

#[derive(Clone, Debug)]
pub struct TracingConfig {
    pub enabled: bool,
    pub otlp_endpoint: String,
    pub sampling_probability: f64,
}

#[derive(Clone)]
pub struct Config {
    pub port: u16,
    pub database: DatabaseConfig,
    pub backend_base_url: String,
    pub backend_connect_timeout: Duration,
    pub backend_read_timeout: Duration,
    pub service_token: String,
    pub events: EventsConfig,
    pub broker: BrokerConfig,
    pub email: EmailConfig,
    pub webhooks: WebhookConfig,
    pub rate_limit: RateLimitConfig,
    pub tracing: TracingConfig,
    pub jwks_refresh_interval: Duration,
    pub exposed_endpoints: Vec<String>,
    pub log_format: LogFormat,
    /// `APP_BUG_MODE`: planted training defects (`crate::bugs`). Never on in production.
    pub bug_mode: bool,
}

/// Shows whether a secret setting is set, never its value.
struct Redacted<'a>(&'a str);

impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() {
            "\"\""
        } else {
            "\"<redacted>\""
        })
    }
}

// Debug by hand, so a logged or panicking configuration never prints a password, key or token.

impl fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("schema", &self.schema)
            .field("username", &self.username)
            .field("password", &Redacted(&self.password))
            .field("max_connections", &self.max_connections)
            .finish()
    }
}

impl fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &Redacted(&self.password))
            .finish()
    }
}

impl fmt::Debug for EmailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailConfig")
            .field("transport", &self.transport)
            .field("destination", &self.destination)
            .field("max_attempts", &self.max_attempts)
            .field("initial_backoff", &self.initial_backoff)
            .field("max_backoff", &self.max_backoff)
            .field("async_dispatch", &self.async_dispatch)
            .field("retry", &self.retry)
            .field("local_outbox_capacity", &self.local_outbox_capacity)
            .field(
                "local_outbox_access_key",
                &Redacted(&self.local_outbox_access_key),
            )
            .finish()
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("allow_http", &self.allow_http)
            .field("allowed_ports", &self.allowed_ports)
            .field("timeout", &self.timeout)
            .field("max_attempts", &self.max_attempts)
            .field("initial_backoff", &self.initial_backoff)
            .field("auto_disable_after", &self.auto_disable_after)
            .field(
                "max_subscriptions_per_user",
                &self.max_subscriptions_per_user,
            )
            .field("max_inboxes_per_user", &self.max_inboxes_per_user)
            .field("inbox_request_limit", &self.inbox_request_limit)
            .field("async_dispatch", &self.async_dispatch)
            .field("retry", &self.retry)
            .field(
                "secret_encryption_password",
                &Redacted(&self.secret_encryption_password),
            )
            .field(
                "secret_encryption_salt",
                &Redacted(&self.secret_encryption_salt),
            )
            .field("import_enabled", &self.import_enabled)
            .field("import_initial_delay", &self.import_initial_delay)
            .field("import_retry_interval", &self.import_retry_interval)
            .finish()
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("port", &self.port)
            .field("database", &self.database)
            .field("backend_base_url", &self.backend_base_url)
            .field("backend_connect_timeout", &self.backend_connect_timeout)
            .field("backend_read_timeout", &self.backend_read_timeout)
            .field("service_token", &Redacted(&self.service_token))
            .field("events", &self.events)
            .field("broker", &self.broker)
            .field("email", &self.email)
            .field("webhooks", &self.webhooks)
            .field("rate_limit", &self.rate_limit)
            .field("tracing", &self.tracing)
            .field("jwks_refresh_interval", &self.jwks_refresh_interval)
            .field("exposed_endpoints", &self.exposed_endpoints)
            .field("log_format", &self.log_format)
            .field("bug_mode", &self.bug_mode)
            .finish()
    }
}

/// A source of settings: the process environment, or a map in tests.
pub struct Settings {
    values: HashMap<String, String>,
    docker: bool,
}

impl Settings {
    pub fn from_env() -> Self {
        Self::from_map(std::env::vars().collect())
    }

    pub fn from_map(values: HashMap<String, String>) -> Self {
        let docker = values
            .get("SPRING_PROFILES_ACTIVE")
            .is_some_and(|profiles| {
                profiles
                    .split(',')
                    .any(|profile| profile.trim().eq_ignore_ascii_case("docker"))
            });
        Self { values, docker }
    }

    fn raw(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    fn string(&self, name: &str, default: &str) -> String {
        self.raw(name).unwrap_or(default).to_string()
    }

    fn first(&self, names: &[&str], default: &str) -> String {
        names
            .iter()
            .find_map(|name| self.raw(name))
            .unwrap_or(default)
            .to_string()
    }

    fn duration(&self, name: &str, default: Duration) -> Result<Duration, String> {
        self.raw(name).map_or(Ok(default), |value| {
            durations::parse(value).map_err(|e| format!("{name}: {e}"))
        })
    }

    fn boolean(&self, name: &str, default: bool) -> Result<bool, String> {
        self.raw(name).map_or(Ok(default), |value| {
            durations::parse_bool(value).map_err(|e| format!("{name}: {e}"))
        })
    }

    fn number<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, String> {
        self.raw(name).map_or(Ok(default), |value| {
            value
                .trim()
                .parse()
                .map_err(|_| format!("{name}: '{value}' is not a number"))
        })
    }
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::load(&Settings::from_env())
    }

    /// Reads every setting; an invalid value is a start-up error.
    pub fn load(s: &Settings) -> Result<Self, String> {
        let default_db_host = if s.docker { "postgres" } else { "localhost" };
        let database = database(
            &s.string(
                "SPRING_DATASOURCE_URL",
                &format!(
                    "jdbc:postgresql://{default_db_host}:5432/testdb?currentSchema=notification"
                ),
            ),
            s.string("SPRING_DATASOURCE_USERNAME", "postgres"),
            s.string("SPRING_DATASOURCE_PASSWORD", "postgres"),
            s.number("SPRING_DATASOURCE_HIKARI_MAXIMUM_POOL_SIZE", 3)?,
        )?;
        let backend_default = if s.docker {
            "http://backend:4001"
        } else {
            "http://localhost:4001"
        };
        let service_token = match s.raw("NOTIFICATION_SERVICE_TOKEN") {
            Some(token) => token.to_string(),
            // The docker profile has no default token: refuse to start without one.
            None if s.docker => {
                return Err(
                    "NOTIFICATION_SERVICE_TOKEN is required with the docker profile".into(),
                );
            }
            None => "local-notification-token".into(),
        };
        let bug_mode = bug_mode(s)?;
        let broker_default = if s.docker {
            "tcp://activemq:61616"
        } else {
            "tcp://localhost:61616"
        };
        let (broker_host, broker_port) =
            broker_address(&s.string("SPRING_ARTEMIS_BROKER_URL", broker_default))?;
        Ok(Self {
            port: s.number("SERVER_PORT", 4005)?,
            database,
            backend_base_url: s
                .string("BACKEND_BASE_URL", backend_default)
                .trim_end_matches('/')
                .to_string(),
            backend_connect_timeout: s
                .duration("BACKEND_CONNECT_TIMEOUT", Duration::from_secs(2))?,
            backend_read_timeout: s.duration("BACKEND_READ_TIMEOUT", Duration::from_secs(10))?,
            service_token,
            events: EventsConfig {
                enabled: s.boolean("NOTIFICATION_EVENTS_ENABLED", true)?,
                transport: EventTransport::parse(&s.first(
                    &["EVENTS_TRANSPORT", "NOTIFICATION_EVENTS_TRANSPORT"],
                    "feed",
                ))?,
                poll_interval: s
                    .duration("NOTIFICATION_EVENTS_POLL_INTERVAL", Duration::from_secs(5))?,
                broker_address: s.first(
                    &[
                        "EVENTS_BROKER_ADDRESS",
                        "NOTIFICATION_EVENTS_BROKER_ADDRESS",
                    ],
                    "awesome.commerce.events",
                ),
                broker_concurrency: s.number::<usize>("EVENTS_BROKER_CONCURRENCY", 1)?.max(1),
            },
            broker: BrokerConfig {
                host: broker_host,
                port: broker_port,
                user: s.string("SPRING_ARTEMIS_USER", "admin"),
                password: s.string("SPRING_ARTEMIS_PASSWORD", "admin"),
            },
            email: email(s)?,
            webhooks: webhooks(s)?,
            rate_limit: rate_limit(s)?,
            tracing: TracingConfig {
                enabled: s.boolean("TRACING_ENABLED", false)?,
                otlp_endpoint: s.string("TRACING_OTLP_ENDPOINT", "http://jaeger:4318/v1/traces"),
                sampling_probability: s.number("TRACING_SAMPLING_PROBABILITY", 1.0)?,
            },
            jwks_refresh_interval: s
                .duration("JWT_JWKS_REFRESH_INTERVAL", Duration::from_secs(10))?,
            exposed_endpoints: s
                .string(
                    "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE",
                    "health,prometheus",
                )
                .split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect(),
            log_format: match s.raw("LOGGING_STRUCTURED_FORMAT_CONSOLE") {
                Some(format) if format.trim().eq_ignore_ascii_case("ecs") => LogFormat::Ecs,
                Some(format) if !format.trim().is_empty() => {
                    return Err(format!(
                        "LOGGING_STRUCTURED_FORMAT_CONSOLE: only 'ecs' is supported, not '{format}'"
                    ));
                }
                _ => LogFormat::Plain,
            },
            bug_mode,
        })
    }

    pub fn exposes(&self, endpoint: &str) -> bool {
        self.exposed_endpoints
            .iter()
            .any(|name| name == "*" || name == endpoint)
    }
}

/// `APP_BUG_MODE` (empty means off); refused with `APP_DEPLOYMENT=production`.
fn bug_mode(s: &Settings) -> Result<bool, String> {
    let bug_mode = match s.raw("APP_BUG_MODE") {
        Some(value) if !value.trim().is_empty() => s.boolean("APP_BUG_MODE", false)?,
        _ => false,
    };
    let production = s
        .raw("APP_DEPLOYMENT")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("production"));
    if bug_mode && production {
        return Err(
            "APP_BUG_MODE must be off in production: it plants defects for training".into(),
        );
    }
    Ok(bug_mode)
}

fn email(s: &Settings) -> Result<EmailConfig, String> {
    Ok(EmailConfig {
        transport: EmailTransport::parse(
            &s.string("NOTIFICATION_EMAIL_TRANSPORT", "local-outbox"),
        )?,
        destination: s.string("NOTIFICATION_EMAIL_DESTINATION", "email"),
        max_attempts: s.number("NOTIFICATION_EMAIL_MAX_ATTEMPTS", 10)?,
        initial_backoff: s.duration(
            "NOTIFICATION_EMAIL_INITIAL_BACKOFF",
            Duration::from_secs(30),
        )?,
        max_backoff: s.duration("NOTIFICATION_EMAIL_MAX_BACKOFF", Duration::from_mins(30))?,
        async_dispatch: s.boolean("NOTIFICATION_EMAIL_ASYNC_DISPATCH", true)?,
        retry: RetryConfig {
            enabled: s.boolean("NOTIFICATION_EMAIL_RETRY_ENABLED", true)?,
            interval: s.duration("NOTIFICATION_EMAIL_RETRY_INTERVAL", Duration::from_secs(30))?,
            initial_delay: s.duration(
                "NOTIFICATION_EMAIL_RETRY_INITIAL_DELAY",
                Duration::from_secs(30),
            )?,
            batch_size: s.number("NOTIFICATION_EMAIL_RETRY_BATCH_SIZE", 20)?,
        },
        local_outbox_capacity: s
            .number::<usize>("NOTIFICATION_EMAIL_LOCAL_OUTBOX_CAPACITY", 500)?
            .max(1),
        local_outbox_access_key: s.first(
            &[
                "LOCAL_EMAIL_OUTBOX_ACCESS_KEY",
                "NOTIFICATION_EMAIL_LOCAL_OUTBOX_ACCESS_KEY",
            ],
            "",
        ),
    })
}

fn webhooks(s: &Settings) -> Result<WebhookConfig, String> {
    let allowed_ports = s
        .string("WEBHOOKS_ALLOWED_PORTS", "")
        .split(',')
        .map(str::trim)
        .filter(|port| !port.is_empty())
        .map(|port| {
            port.parse::<u16>()
                .map_err(|_| format!("WEBHOOKS_ALLOWED_PORTS: '{port}' is not a port"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let salt = s.string(
        "WEBHOOKS_SECRET_ENCRYPTION_SALT",
        "5c0e2a7d9b13f4e8a6c1d0b2e3f49a7c",
    );
    Ok(WebhookConfig {
        allow_http: s.boolean("WEBHOOKS_ALLOW_HTTP", true)?,
        allowed_ports,
        timeout: s.duration("WEBHOOKS_TIMEOUT", Duration::from_secs(5))?,
        max_attempts: s.number("WEBHOOKS_MAX_ATTEMPTS", 8)?,
        initial_backoff: s.duration("WEBHOOKS_INITIAL_BACKOFF", Duration::from_secs(60))?,
        auto_disable_after: s.number("WEBHOOKS_AUTO_DISABLE_AFTER", 20)?,
        max_subscriptions_per_user: s.number("WEBHOOKS_MAX_SUBSCRIPTIONS_PER_USER", 5)?,
        max_inboxes_per_user: s.number("WEBHOOKS_MAX_INBOXES_PER_USER", 3)?,
        inbox_request_limit: s.number("WEBHOOKS_INBOX_REQUEST_LIMIT", 50)?,
        async_dispatch: s.boolean("WEBHOOKS_ASYNC_DISPATCH", true)?,
        retry: RetryConfig {
            enabled: s.boolean("WEBHOOKS_RETRY_ENABLED", true)?,
            interval: s.duration("WEBHOOKS_RETRY_INTERVAL", Duration::from_secs(30))?,
            initial_delay: s.duration("WEBHOOKS_RETRY_INITIAL_DELAY", Duration::from_secs(30))?,
            batch_size: s.number("WEBHOOKS_RETRY_BATCH_SIZE", 20)?,
        },
        secret_encryption_password: s.string(
            "WEBHOOKS_SECRET_ENCRYPTION_PASSWORD",
            "local-development-webhook-key-change-me",
        ),
        secret_encryption_salt: salt,
        import_enabled: s.boolean("WEBHOOKS_IMPORT_ENABLED", true)?,
        import_initial_delay: s
            .duration("WEBHOOKS_IMPORT_INITIAL_DELAY", Duration::from_secs(2))?,
        import_retry_interval: s
            .duration("WEBHOOKS_IMPORT_RETRY_INTERVAL", Duration::from_secs(60))?,
    })
}

fn rate_limit(s: &Settings) -> Result<RateLimitConfig, String> {
    let policy = |prefix: &str, capacity: u32| -> Result<RatePolicy, String> {
        Ok(RatePolicy {
            capacity: s.number(&format!("{prefix}_CAPACITY"), capacity)?,
            window: s.duration(&format!("{prefix}_WINDOW"), Duration::from_mins(15))?,
        })
    };
    Ok(RateLimitConfig {
        enabled: s.boolean("SECURITY_RATE_LIMIT_ENABLED", false)?,
        cache_maximum_size: s.number("SECURITY_RATE_LIMIT_CACHE_MAXIMUM_SIZE", 10_000)?,
        cache_expire_after_access: s.duration(
            "SECURITY_RATE_LIMIT_CACHE_EXPIRE_AFTER_ACCESS",
            Duration::from_secs(3_600),
        )?,
        webhook_test_user: policy("SECURITY_RATE_LIMIT_WEBHOOK_TEST_USER", 10)?,
        webhook_redeliver_user: policy("SECURITY_RATE_LIMIT_WEBHOOK_REDELIVER_USER", 20)?,
    })
}

/// Reads a JDBC-style URL (`jdbc:postgresql://host:port/db?currentSchema=...`, the form existing
/// deployments use) or a plain `postgres://` URL.
pub fn database(
    url: &str,
    username: String,
    password: String,
    max_connections: u32,
) -> Result<DatabaseConfig, String> {
    let invalid = || format!("SPRING_DATASOURCE_URL '{url}' is not a PostgreSQL JDBC URL");
    let rest = url
        .strip_prefix("jdbc:postgresql://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .or_else(|| url.strip_prefix("postgres://"))
        .ok_or_else(invalid)?;
    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = location.split_once('/').unwrap_or((location, ""));
    let (host, port) = if authority.starts_with('[') {
        // A bracketed IPv6 host: the port, if any, follows the closing bracket.
        let closing = authority.find(']').ok_or_else(invalid)?;
        match &authority[closing + 1..] {
            "" => (&authority[..=closing], 5432),
            after => {
                let port = after.strip_prefix(':').ok_or_else(invalid)?;
                (&authority[..=closing], port.parse().map_err(|_| invalid())?)
            }
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| invalid())?),
            None => (authority, 5432),
        }
    };
    if host.is_empty() {
        return Err(invalid());
    }
    let mut schema = "notification".to_string();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        if let Some((key, value)) = pair.split_once('=')
            && key.eq_ignore_ascii_case("currentSchema")
            && !value.is_empty()
        {
            schema = value.to_string();
        }
    }
    Ok(DatabaseConfig {
        host: host.trim_matches(['[', ']']).to_string(),
        port,
        database: if database.is_empty() {
            username.clone()
        } else {
            database.to_string()
        },
        schema,
        username,
        password,
        max_connections: max_connections.max(1),
    })
}

/// `tcp://host:port` (optionally with `?options`, or a `(tcp://a,tcp://b)` list, of which the
/// first entry is used) to host and port.
fn broker_address(url: &str) -> Result<(String, u16), String> {
    let first = url
        .trim()
        .trim_start_matches('(')
        .split([',', ')'])
        .next()
        .unwrap_or_default();
    let without_scheme = first.split_once("://").map_or(first, |(_, rest)| rest);
    let authority = without_scheme.split(['?', '/']).next().unwrap_or_default();
    let (host, port) = authority
        .rsplit_once(':')
        .map_or((authority, Ok(61616)), |(host, port)| {
            (host, port.parse::<u16>())
        });
    let port = port.map_err(|_| format!("SPRING_ARTEMIS_BROKER_URL '{url}' has no valid port"))?;
    if host.is_empty() {
        return Err(format!("SPRING_ARTEMIS_BROKER_URL '{url}' has no host"));
    }
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        Settings::from_map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        )
    }

    #[test]
    fn debug_output_never_shows_secrets() {
        let config = Config::load(&settings(&[
            ("SPRING_DATASOURCE_PASSWORD", "db-pass-1234"),
            ("SPRING_ARTEMIS_PASSWORD", "broker-pass-1234"),
            ("NOTIFICATION_SERVICE_TOKEN", "service-token-1234"),
            ("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "outbox-key-1234"),
            (
                "WEBHOOKS_SECRET_ENCRYPTION_PASSWORD",
                "encryption-pass-1234",
            ),
            ("WEBHOOKS_SECRET_ENCRYPTION_SALT", "0123456789abcdef1234"),
        ]))
        .unwrap();
        let debug = format!("{config:?} {config:#?}");
        for secret in [
            "db-pass-1234",
            "broker-pass-1234",
            "service-token-1234",
            "outbox-key-1234",
            "encryption-pass-1234",
            "0123456789abcdef1234",
        ] {
            assert!(!debug.contains(secret), "{secret} in {debug}");
        }
        assert!(debug.contains("password: \"<redacted>\""));
        assert!(
            debug.contains("host: \"localhost\""),
            "other fields stay visible"
        );
    }

    #[test]
    fn defaults_are_the_local_profile() {
        let config = Config::load(&settings(&[])).unwrap();
        assert_eq!(config.port, 4005);
        assert_eq!(config.database.host, "localhost");
        assert_eq!(config.database.schema, "notification");
        assert_eq!(config.backend_base_url, "http://localhost:4001");
        assert_eq!(config.service_token, "local-notification-token");
        assert_eq!(config.email.transport, EmailTransport::LocalOutbox);
        assert_eq!(config.events.transport, EventTransport::Feed);
        assert_eq!(config.webhooks.max_attempts, 8);
        assert_eq!(config.events.poll_interval, Duration::from_secs(5));
        assert!(
            config.exposes("health") && config.exposes("prometheus") && !config.exposes("info")
        );
    }

    #[test]
    fn the_docker_profile_needs_the_service_token_and_uses_compose_hosts() {
        assert!(Config::load(&settings(&[("SPRING_PROFILES_ACTIVE", "docker,demo")])).is_err());
        let config = Config::load(&settings(&[
            ("SPRING_PROFILES_ACTIVE", "docker,demo"),
            ("NOTIFICATION_SERVICE_TOKEN", "t"),
        ]))
        .unwrap();
        assert_eq!(config.database.host, "postgres");
        assert_eq!(config.backend_base_url, "http://backend:4001");
        assert_eq!(config.broker.host, "activemq");
    }

    #[test]
    fn jdbc_urls_are_read() {
        let db = database(
            "jdbc:postgresql://toxiproxy:45432/testdb?currentSchema=notification&ssl=false",
            "notification".into(),
            "secret".into(),
            3,
        )
        .unwrap();
        assert_eq!(
            (
                db.host.as_str(),
                db.port,
                db.database.as_str(),
                db.schema.as_str()
            ),
            ("toxiproxy", 45432, "testdb", "notification")
        );
        assert!(database("mysql://x/y", String::new(), String::new(), 3).is_err());
    }

    #[test]
    fn broker_urls_are_read() {
        assert_eq!(
            broker_address("tcp://activemq:61616").unwrap(),
            ("activemq".into(), 61616)
        );
        assert_eq!(
            broker_address("(tcp://toxiproxy:46161?ha=true,tcp://b:1)").unwrap(),
            ("toxiproxy".into(), 46161)
        );
    }

    #[test]
    fn invalid_transports_fail_the_start() {
        assert!(Config::load(&settings(&[("NOTIFICATION_EMAIL_TRANSPORT", "smtp")])).is_err());
        assert!(Config::load(&settings(&[("EVENTS_TRANSPORT", "kafka")])).is_err());
        assert!(Config::load(&settings(&[("WEBHOOKS_TIMEOUT", "soon")])).is_err());
    }

    #[test]
    fn numbers_durations_and_booleans_are_read_from_the_environment() {
        let config = Config::load(&settings(&[
            ("SERVER_PORT", " 8080 "),
            ("NOTIFICATION_EVENTS_POLL_INTERVAL", "PT0.5S"),
            ("WEBHOOKS_ALLOW_HTTP", "off"),
            ("WEBHOOKS_MAX_ATTEMPTS", "3"),
            ("WEBHOOKS_INITIAL_BACKOFF", "2m"),
            ("NOTIFICATION_EMAIL_MAX_BACKOFF", "1h"),
            ("TRACING_SAMPLING_PROBABILITY", "0.25"),
            ("TRACING_ENABLED", "yes"),
        ]))
        .unwrap();
        assert_eq!(config.port, 8080);
        assert_eq!(config.events.poll_interval, Duration::from_millis(500));
        assert!(!config.webhooks.allow_http);
        assert_eq!(config.webhooks.max_attempts, 3);
        assert_eq!(config.webhooks.initial_backoff, Duration::from_mins(2));
        assert_eq!(config.email.max_backoff, Duration::from_hours(1));
        assert!(config.tracing.enabled);
        assert!((config.tracing.sampling_probability - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn invalid_values_name_the_variable() {
        let error = |pairs: &[(&str, &str)]| Config::load(&settings(pairs)).unwrap_err();
        assert_eq!(
            error(&[("SERVER_PORT", "abc")]),
            "SERVER_PORT: 'abc' is not a number"
        );
        assert_eq!(
            error(&[("SERVER_PORT", "70000")]),
            "SERVER_PORT: '70000' is not a number"
        );
        assert!(error(&[("WEBHOOKS_TIMEOUT", "soon")]).starts_with("WEBHOOKS_TIMEOUT: "));
        assert_eq!(
            error(&[("WEBHOOKS_ASYNC_DISPATCH", "maybe")]),
            "WEBHOOKS_ASYNC_DISPATCH: 'maybe' is not a boolean"
        );
        assert_eq!(
            error(&[("NOTIFICATION_EMAIL_TRANSPORT", "smtp")]),
            "notification.email.transport must be 'jms' or 'local-outbox' but was 'smtp'"
        );
        assert_eq!(
            error(&[("WEBHOOKS_MAX_ATTEMPTS", "-1x")]),
            "WEBHOOKS_MAX_ATTEMPTS: '-1x' is not a number"
        );
    }

    #[test]
    fn backend_url_loses_its_trailing_slashes() {
        let config = Config::load(&settings(&[("BACKEND_BASE_URL", "http://b:4001//")])).unwrap();
        assert_eq!(config.backend_base_url, "http://b:4001");
    }

    #[test]
    fn the_short_event_variables_win_over_the_long_ones() {
        let config = Config::load(&settings(&[
            ("EVENTS_TRANSPORT", "broker"),
            ("NOTIFICATION_EVENTS_TRANSPORT", "feed"),
            ("EVENTS_BROKER_ADDRESS", "short"),
            ("NOTIFICATION_EVENTS_BROKER_ADDRESS", "long"),
        ]))
        .unwrap();
        assert_eq!(config.events.transport, EventTransport::Broker);
        assert_eq!(config.events.broker_address, "short");
        let config = Config::load(&settings(&[
            ("NOTIFICATION_EVENTS_TRANSPORT", " BROKER "),
            ("NOTIFICATION_EVENTS_BROKER_ADDRESS", "long"),
        ]))
        .unwrap();
        assert_eq!(config.events.transport, EventTransport::Broker);
        assert_eq!(config.events.broker_address, "long");
    }

    #[test]
    fn the_outbox_key_has_two_names() {
        let key = |pairs: &[(&str, &str)]| {
            Config::load(&settings(pairs))
                .unwrap()
                .email
                .local_outbox_access_key
        };
        assert_eq!(key(&[]), "");
        assert_eq!(
            key(&[("NOTIFICATION_EMAIL_LOCAL_OUTBOX_ACCESS_KEY", "b")]),
            "b"
        );
        assert_eq!(
            key(&[
                ("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "a"),
                ("NOTIFICATION_EMAIL_LOCAL_OUTBOX_ACCESS_KEY", "b"),
            ]),
            "a"
        );
    }

    #[test]
    fn zero_sizes_are_raised_to_one() {
        let config = Config::load(&settings(&[
            ("EVENTS_BROKER_CONCURRENCY", "0"),
            ("NOTIFICATION_EMAIL_LOCAL_OUTBOX_CAPACITY", "0"),
            ("SPRING_DATASOURCE_HIKARI_MAXIMUM_POOL_SIZE", "0"),
        ]))
        .unwrap();
        assert_eq!(config.events.broker_concurrency, 1);
        assert_eq!(config.email.local_outbox_capacity, 1);
        assert_eq!(config.database.max_connections, 1);
    }

    #[test]
    fn allowed_ports_are_a_trimmed_comma_list() {
        let ports = |value: &str| {
            Config::load(&settings(&[("WEBHOOKS_ALLOWED_PORTS", value)]))
                .map(|config| config.webhooks.allowed_ports)
        };
        assert_eq!(ports(""), Ok(vec![]));
        assert_eq!(ports(" 443, 8443,,"), Ok(vec![443, 8443]));
        assert_eq!(
            ports("443,99999"),
            Err("WEBHOOKS_ALLOWED_PORTS: '99999' is not a port".to_string())
        );
        assert!(ports("https").is_err());
    }

    #[test]
    fn exposure_lists_are_trimmed_and_star_exposes_everything() {
        let exposed = |value: &str| {
            Config::load(&settings(&[(
                "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE",
                value,
            )]))
            .unwrap()
        };
        let config = exposed(" health , info ,");
        assert_eq!(config.exposed_endpoints, ["health", "info"]);
        assert!(config.exposes("info") && !config.exposes("prometheus"));
        assert!(exposed("*").exposes("anything"));
        assert!(!exposed("").exposes("health"));
    }

    #[test]
    fn only_ecs_structured_logging_is_supported() {
        let format = |value: &str| {
            Config::load(&settings(&[("LOGGING_STRUCTURED_FORMAT_CONSOLE", value)]))
                .map(|config| config.log_format)
        };
        assert_eq!(format(" ECS ").unwrap(), LogFormat::Ecs);
        assert_eq!(format("").unwrap(), LogFormat::Plain);
        assert_eq!(format("  ").unwrap(), LogFormat::Plain);
        assert_eq!(
            format("logstash").unwrap_err(),
            "LOGGING_STRUCTURED_FORMAT_CONSOLE: only 'ecs' is supported, not 'logstash'"
        );
        assert_eq!(
            Config::load(&settings(&[])).unwrap().log_format,
            LogFormat::Plain
        );
    }

    #[test]
    fn bug_mode_is_off_by_default_and_read_like_other_booleans() {
        assert!(!Config::load(&settings(&[])).unwrap().bug_mode);
        assert!(
            !Config::load(&settings(&[("APP_BUG_MODE", " ")]))
                .unwrap()
                .bug_mode
        );
        for on in ["true", "ON", "yes", "1"] {
            assert!(
                Config::load(&settings(&[("APP_BUG_MODE", on)]))
                    .unwrap()
                    .bug_mode,
                "{on}"
            );
        }
        assert_eq!(
            Config::load(&settings(&[("APP_BUG_MODE", "maybe")])).err(),
            Some("APP_BUG_MODE: 'maybe' is not a boolean".into())
        );
    }

    #[test]
    fn bug_mode_is_refused_in_production() {
        for deployment in ["production", " Production "] {
            assert_eq!(
                Config::load(&settings(&[
                    ("APP_BUG_MODE", "true"),
                    ("APP_DEPLOYMENT", deployment),
                ]))
                .err(),
                Some(
                    "APP_BUG_MODE must be off in production: it plants defects for training".into()
                )
            );
        }
        let local = Config::load(&settings(&[
            ("APP_BUG_MODE", "true"),
            ("SPRING_PROFILES_ACTIVE", "docker,demo"),
            ("NOTIFICATION_SERVICE_TOKEN", "token"),
            ("APP_DEPLOYMENT", "local"),
        ]))
        .unwrap();
        assert!(local.bug_mode);
        let production_off = Config::load(&settings(&[
            ("APP_BUG_MODE", "false"),
            ("APP_DEPLOYMENT", "production"),
        ]))
        .unwrap();
        assert!(!production_off.bug_mode);
    }

    #[test]
    fn the_docker_profile_is_matched_by_name_in_any_case() {
        for profiles in ["Docker", " docker ", "demo, DOCKER"] {
            assert!(
                Config::load(&settings(&[("SPRING_PROFILES_ACTIVE", profiles)])).is_err(),
                "{profiles}"
            );
        }
        for profiles in ["dockerish", "", "local"] {
            assert!(
                Config::load(&settings(&[("SPRING_PROFILES_ACTIVE", profiles)])).is_ok(),
                "{profiles}"
            );
        }
    }

    #[test]
    fn rate_limits_are_off_with_backend_defaults() {
        let config = Config::load(&settings(&[])).unwrap();
        assert!(!config.rate_limit.enabled);
        assert_eq!(config.rate_limit.webhook_test_user.capacity, 10);
        assert_eq!(config.rate_limit.webhook_redeliver_user.capacity, 20);
        assert_eq!(
            config.rate_limit.webhook_test_user.window,
            Duration::from_mins(15)
        );
        let config = Config::load(&settings(&[
            ("SECURITY_RATE_LIMIT_ENABLED", "true"),
            ("SECURITY_RATE_LIMIT_WEBHOOK_TEST_USER_CAPACITY", "3"),
            ("SECURITY_RATE_LIMIT_WEBHOOK_TEST_USER_WINDOW", "30s"),
        ]))
        .unwrap();
        assert!(config.rate_limit.enabled);
        assert_eq!(config.rate_limit.webhook_test_user.capacity, 3);
        assert_eq!(
            config.rate_limit.webhook_test_user.window,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn rate_policies_need_capacity_and_a_window() {
        let policy = |capacity, secs| RatePolicy {
            capacity,
            window: Duration::from_secs(secs),
        };
        assert!(policy(1, 1).is_active());
        assert!(!policy(0, 1).is_active());
        assert!(!policy(1, 0).is_active());
    }

    #[test]
    fn transports_parse_trimmed_and_case_insensitive() {
        assert_eq!(EmailTransport::parse(" JMS "), Ok(EmailTransport::Jms));
        assert_eq!(
            EmailTransport::parse("Local-Outbox"),
            Ok(EmailTransport::LocalOutbox)
        );
        assert!(EmailTransport::parse("local_outbox").is_err());
        assert_eq!(EmailTransport::Jms.name(), "JMS");
        assert_eq!(EmailTransport::LocalOutbox.name(), "LOCAL_OUTBOX");
        assert_eq!(EventTransport::parse("Feed"), Ok(EventTransport::Feed));
        assert_eq!(
            EventTransport::parse("kafka"),
            Err("notification.events.transport must be 'feed' or 'broker' but was 'kafka'".into())
        );
    }

    #[test]
    fn empty_secrets_show_as_empty_in_debug_output() {
        let config = Config::load(&settings(&[("SPRING_DATASOURCE_PASSWORD", "")])).unwrap();
        assert!(format!("{:?}", config.database).contains("password: \"\""));
    }

    fn db(url: &str) -> Result<DatabaseConfig, String> {
        database(url, "user".into(), "pw".into(), 3)
    }

    #[test]
    fn plain_postgres_urls_and_defaults_are_read() {
        let config = db("postgres://db.example/shop").unwrap();
        assert_eq!(
            (config.host.as_str(), config.port, config.database.as_str()),
            ("db.example", 5432, "shop")
        );
        let config = db("postgresql://db:6543").unwrap();
        assert_eq!(config.port, 6543);
        assert_eq!(config.database, "user", "no database means the user name");
        assert_eq!(config.schema, "notification");
    }

    #[test]
    fn the_schema_comes_from_current_schema_in_any_case() {
        assert_eq!(db("postgres://h/d?currentschema=s1").unwrap().schema, "s1");
        assert_eq!(
            db("postgres://h/d?ssl=true&currentSchema=s2&x")
                .unwrap()
                .schema,
            "s2"
        );
        assert_eq!(
            db("postgres://h/d?currentSchema=").unwrap().schema,
            "notification"
        );
    }

    #[test]
    fn bracketed_ipv6_hosts_lose_their_brackets() {
        let config = db("jdbc:postgresql://[::1]:5433/d").unwrap();
        assert_eq!((config.host.as_str(), config.port), ("::1", 5433));
    }

    #[test]
    fn bracketed_ipv6_hosts_without_a_port_use_the_default() {
        let config = db("jdbc:postgresql://[::1]/d").unwrap();
        assert_eq!((config.host.as_str(), config.port), ("::1", 5432));
    }

    #[test]
    fn unusable_database_urls_are_errors() {
        for bad in [
            "jdbc:mysql://h/d",
            "postgres://",
            "postgres://:5432/d",
            "postgres://h:port/d",
            "postgres://h:70000/d",
            "h:5432/d",
        ] {
            let error = db(bad).unwrap_err();
            assert_eq!(
                error,
                format!("SPRING_DATASOURCE_URL '{bad}' is not a PostgreSQL JDBC URL")
            );
        }
    }

    #[test]
    fn broker_urls_default_the_port_and_drop_options() {
        assert_eq!(broker_address("tcp://b").unwrap(), ("b".into(), 61616));
        assert_eq!(broker_address(" b:1 ").unwrap(), ("b".into(), 1));
        assert_eq!(
            broker_address("tcp://b:2/path?x=1").unwrap(),
            ("b".into(), 2)
        );
        assert_eq!(broker_address("tcp://b?x=1").unwrap(), ("b".into(), 61616));
        assert_eq!(
            broker_address("tcp://b:x").unwrap_err(),
            "SPRING_ARTEMIS_BROKER_URL 'tcp://b:x' has no valid port"
        );
        assert_eq!(
            broker_address("tcp://:1").unwrap_err(),
            "SPRING_ARTEMIS_BROKER_URL 'tcp://:1' has no host"
        );
        assert!(broker_address("").is_err());
        assert!(Config::load(&settings(&[("SPRING_ARTEMIS_BROKER_URL", "tcp://:1")])).is_err());
    }
}
