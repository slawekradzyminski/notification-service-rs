//! Settings read from the environment, with the Java service's variable names, defaults and
//! profiles (`SPRING_PROFILES_ACTIVE=docker` switches the defaults to the Compose network and
//! makes `NOTIFICATION_SERVICE_TOKEN` mandatory), so the image is a drop-in replacement.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use crate::durations;

/// Where commerce emails go (`NOTIFICATION_EMAIL_TRANSPORT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailTransport {
    /// Artemis queue `email` (the Java service's `jms` transport).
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

    /// The name the logs use (`JMS`, `LOCAL_OUTBOX`), as the Java enum printed it.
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

    /// Reads every setting; an invalid value is a start-up error, as in Spring.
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
            // Spring fails on the unresolvable ${NOTIFICATION_SERVICE_TOKEN} of the docker profile.
            None if s.docker => {
                return Err(
                    "NOTIFICATION_SERVICE_TOKEN is required with the docker profile".into(),
                );
            }
            None => "local-notification-token".into(),
        };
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
        })
    }

    pub fn exposes(&self, endpoint: &str) -> bool {
        self.exposed_endpoints
            .iter()
            .any(|name| name == "*" || name == endpoint)
    }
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

/// Reads the Java service's JDBC URL (`jdbc:postgresql://host:port/db?currentSchema=...`) or a
/// plain `postgres://` URL.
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
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => {
            (host, port.parse().map_err(|_| invalid())?)
        }
        _ => (authority, 5432),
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
}
