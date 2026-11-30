//! Test support: a disposable PostgreSQL container (one per machine, a fresh database per test),
//! an in-process fake backend (JWKS, event feed, webhook export), a stub webhook receiver, token
//! minting and a [`TestApp`] that drives the router in-process, as the Java flow tests did with
//! `FakeBackend`, a `MutableClock`, stub DNS and a local receiver.
//!
//! PostgreSQL: `TEST_DATABASE_URL` (a `postgres://user:pass@host:port` server URL; the older
//! `NOTIFICATION_TEST_DATABASE_URL` still works), or else a throwaway container of the production
//! image on a random 127.0.0.1 port, removed when the test process exits. Without Docker the
//! database tests fail when `CI` is set and are skipped (with a `SKIPPED:` line) locally.

// `allow`, not `expect`: whether an item is dead differs between the test binaries that include
// this module, so an expectation would go unfulfilled in some of them.
#![allow(
    dead_code,
    reason = "each test binary uses a different part of the support code"
)]

use std::collections::HashMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use chrono::{TimeZone, Utc};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use notification_service_rs::app::{App, Options};
use notification_service_rs::clock::Clock;
use notification_service_rs::config::{Config, Settings};
use notification_service_rs::db;
use notification_service_rs::webhooks::url_policy::StubResolver;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

pub const KID: &str = "test-key";
const IMAGE: &str = "postgres:16.14-bookworm@sha256:92620daddcd947f8d5ab5ba66e848702fe443d87fed30c4cea8e389fd78dfc55";

/// The PostgreSQL server URL, or `None` when the database tests are skipped.
fn server_url() -> Option<&'static str> {
    static URL: OnceLock<Option<String>> = OnceLock::new();
    URL.get_or_init(|| {
        for variable in ["TEST_DATABASE_URL", "NOTIFICATION_TEST_DATABASE_URL"] {
            if let Ok(url) = std::env::var(variable) {
                return Some(url);
            }
        }
        let docker = Command::new("docker")
            .args(["info", "--format", "{{.ServerVersion}}"])
            .output()
            .is_ok_and(|out| out.status.success());
        if !docker {
            assert!(
                std::env::var_os("CI").is_none(),
                "Docker is not available and TEST_DATABASE_URL is not set: \
                 the integration tests need PostgreSQL in CI"
            );
            // Written to the real stderr: the test harness would swallow `eprintln!`.
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED: database tests (Docker is not available and TEST_DATABASE_URL is not set)"
            );
            return None;
        }
        Some(start_container())
    })
    .as_deref()
}

/// A PostgreSQL container on a random local port, removed once this test process is gone.
fn start_container() -> String {
    let name = format!(
        "notification-rs-test-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let started = Command::new("docker")
        .args([
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-p",
            "127.0.0.1::5432",
        ])
        .args(["-e", "POSTGRES_PASSWORD=postgres"])
        .args(["--tmpfs", "/var/lib/postgresql/data", IMAGE])
        .args(["-c", "max_connections=500", "-c", "fsync=off"])
        .output()
        .expect("docker run");
    assert!(
        started.status.success(),
        "cannot start {name}: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    // Removes the container once this process is gone, however the tests end.
    #[expect(
        clippy::zombie_processes,
        reason = "the watcher outlives this process on purpose"
    )]
    Command::new("sh")
        .arg("-c")
        .arg(format!(
            "while kill -0 {} 2>/dev/null; do sleep 1; done; docker rm -f {name} >/dev/null 2>&1",
            std::process::id()
        ))
        .spawn()
        .expect("container watcher");
    let mapping = Command::new("docker")
        .args(["port", &name, "5432/tcp"])
        .output()
        .expect("docker port");
    let mapping = String::from_utf8_lossy(&mapping.stdout);
    let port: u16 = mapping
        .lines()
        .next()
        .and_then(|line| line.rsplit(':').next())
        .and_then(|port| port.trim().parse().ok())
        .unwrap_or_else(|| panic!("no port mapping for {name}: {mapping:?}"));
    format!("postgres://postgres:postgres@127.0.0.1:{port}")
}

/// A new, empty database on the test server, or `None` when the database tests are skipped.
pub async fn fresh_database() -> Option<(String, String)> {
    let server = server_url()?;
    let name = format!("t_{}", uuid::Uuid::new_v4().simple());
    let mut last = None;
    for _ in 0..120 {
        match sqlx::PgPool::connect(&format!("{server}/postgres")).await {
            Ok(pool) => {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                    .execute(&pool)
                    .await
                    .expect("create test database");
                pool.close().await;
                return Some((server.to_string(), name));
            }
            Err(error) => {
                last = Some(error);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    panic!("PostgreSQL did not come up: {last:?}");
}

/// The signing key of the fake backend.
pub struct Keys {
    pub encoding: EncodingKey,
    pub jwk: Value,
}

pub fn keys() -> &'static Keys {
    static KEYS: OnceLock<Keys> = OnceLock::new();
    KEYS.get_or_init(|| {
        let private = rsa::PrivateKey::new(&mut rand::rng(), 2048).expect("RSA key");
        let der = private.to_pkcs1_der().expect("DER");
        let public = private.to_public_key();
        let jwk = notification_service_rs::auth::rsa_jwk(
            KID,
            // Big-endian without leading zeros, as JWK `n` and `e` require.
            &public.n().to_be_bytes_trimmed_vartime(),
            &public.e().to_be_bytes_trimmed_vartime(),
        );
        Keys {
            encoding: EncodingKey::from_rsa_der(der.as_bytes()),
            jwk,
        }
    })
}

/// A backend access token: `sub` and `auth: [{authority}]`, valid for ten minutes.
pub fn token(username: &str, role: &str) -> String {
    token_with(
        json!({"sub": username, "auth": [{"authority": role}]}),
        KID,
        600,
    )
}

pub fn token_with(claims: Value, kid: &str, expires_in: i64) -> String {
    let now = Utc::now().timestamp();
    let mut claims = claims;
    claims["iat"] = json!(now);
    claims["exp"] = json!(now + expires_in);
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, &claims, &keys().encoding).expect("token")
}

/// What the fake backend serves and saw.
#[derive(Default)]
pub struct BackendState {
    /// Raw event JSON with its sequence and type (decimals kept).
    pub events: Mutex<Vec<(i64, String, String)>>,
    pub export: Mutex<Option<String>>,
    pub feed_status: Mutex<Option<u16>>,
    pub requests: Mutex<Vec<(String, HashMap<String, String>)>>,
    pub jwks: Mutex<Option<Value>>,
}

pub struct FakeBackend {
    pub url: String,
    pub state: Arc<BackendState>,
}

impl FakeBackend {
    pub async fn start() -> Self {
        let state = Arc::new(BackendState::default());
        let router = Router::new()
            .route("/internal/v1/jwks.json", get(jwks))
            .route("/internal/v1/events", get(events))
            .route("/internal/v1/webhooks/export", get(export))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            url: format!("http://{address}"),
            state,
        }
    }

    /// Adds an event (raw JSON, so decimals stay exact) to the feed.
    pub fn publish(&self, raw: &str) {
        let value: Value = serde_json::from_str(raw).expect("event JSON");
        let sequence = value["sequence"].as_i64().expect("sequence");
        let event_type = value["type"].as_str().expect("type").to_string();
        self.state
            .events
            .lock()
            .unwrap()
            .push((sequence, event_type, raw.to_string()));
    }

    pub fn requests(&self) -> Vec<(String, HashMap<String, String>)> {
        self.state.requests.lock().unwrap().clone()
    }
}

fn record(state: &BackendState, path: String, headers: &HeaderMap) {
    let map = headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                v.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    state.requests.lock().unwrap().push((path, map));
}

async fn jwks(State(state): State<Arc<BackendState>>, headers: HeaderMap) -> Response {
    record(&state, "/internal/v1/jwks.json".into(), &headers);
    let body = state
        .jwks
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| json!({"keys": [keys().jwk.clone()]}));
    axum::Json(body).into_response()
}

async fn export(State(state): State<Arc<BackendState>>, headers: HeaderMap) -> Response {
    record(&state, "/internal/v1/webhooks/export".into(), &headers);
    match state.export.lock().unwrap().clone() {
        Some(body) => ([("content-type", "application/json")], body).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"message": "Not found"})),
        )
            .into_response(),
    }
}

async fn events(
    State(state): State<Arc<BackendState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let path = format!(
        "/internal/v1/events?after={}&limit={}&types={}",
        query.get("after").cloned().unwrap_or_default(),
        query.get("limit").cloned().unwrap_or_default(),
        query.get("types").cloned().unwrap_or_default()
    );
    record(&state, path, &headers);
    if let Some(status) = *state.feed_status.lock().unwrap() {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    let after: i64 = query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    let limit: usize = query
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(100);
    let types: Vec<String> = query
        .get("types")
        .map_or_else(Vec::new, |t| t.split(',').map(str::to_string).collect());
    let events = state.events.lock().unwrap().clone();
    let later: Vec<_> = events.iter().filter(|(seq, _, _)| *seq > after).collect();
    let matching: Vec<_> = later.iter().filter(|(_, t, _)| types.contains(t)).collect();
    let page: Vec<_> = matching.iter().take(limit).collect();
    let next = if page.len() == limit {
        page.last().map_or(after, |e| e.0)
    } else {
        later.last().map_or(after, |e| e.0)
    };
    let body = format!(
        r#"{{"events":[{}],"nextCursor":{next},"hasMore":{}}}"#,
        page.iter()
            .map(|e| e.2.as_str())
            .collect::<Vec<_>>()
            .join(","),
        matching.len() > limit
    );
    ([("content-type", "application/json")], body).into_response()
}

/// One request a [`Receiver`] got: target, headers, body.
pub type Received = (String, HashMap<String, String>, String);

/// A local webhook receiver that records every request and answers with a configurable status.
pub struct Receiver {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Received>>>,
    pub status: Arc<Mutex<u16>>,
    pub delay: Arc<Mutex<Duration>>,
    pub location: Arc<Mutex<Option<String>>>,
}

impl Receiver {
    pub async fn start() -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let status = Arc::new(Mutex::new(200u16));
        let delay = Arc::new(Mutex::new(Duration::ZERO));
        let location: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let shared = (
            requests.clone(),
            status.clone(),
            delay.clone(),
            location.clone(),
        );
        let router = Router::new().fallback(any(
            move |headers: HeaderMap, uri: axum::http::Uri, body: Bytes| {
                let (requests, status, delay, location) = shared.clone();
                async move {
                    let map = headers
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().to_string(),
                                v.to_str().unwrap_or_default().to_string(),
                            )
                        })
                        .collect();
                    requests.lock().unwrap().push((
                        uri.to_string(),
                        map,
                        String::from_utf8_lossy(&body).into_owned(),
                    ));
                    let wait = *delay.lock().unwrap();
                    tokio::time::sleep(wait).await;
                    let code = *status.lock().unwrap();
                    let mut response = (StatusCode::from_u16(code).unwrap(), "ok").into_response();
                    if let Some(target) = location.lock().unwrap().clone() {
                        response
                            .headers_mut()
                            .insert("location", target.parse().unwrap());
                    }
                    response
                }
            },
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            port,
            requests,
            status,
            delay,
            location,
        }
    }

    pub fn received(&self) -> Vec<(String, HashMap<String, String>, String)> {
        self.requests.lock().unwrap().clone()
    }

    pub fn set_status(&self, status: u16) {
        *self.status.lock().unwrap() = status;
    }
}

pub struct TestApp {
    pub app: App,
    pub router: Router,
    pub backend: FakeBackend,
    pub clock: Clock,
    pub dns: Arc<StubResolver>,
    pub database: String,
}

/// The settings of a flow test: inline dispatch, no schedules, no import (tests call the jobs).
pub fn base_settings(backend: &str, server: &str, database: &str) -> HashMap<String, String> {
    let without_scheme = server.trim_start_matches("postgres://");
    let (credentials, host) = without_scheme.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    [
        (
            "SPRING_DATASOURCE_URL",
            format!("jdbc:postgresql://{host}/{database}?currentSchema=notification"),
        ),
        ("SPRING_DATASOURCE_USERNAME", user.to_string()),
        ("SPRING_DATASOURCE_PASSWORD", password.to_string()),
        ("BACKEND_BASE_URL", backend.to_string()),
        ("NOTIFICATION_SERVICE_TOKEN", "test-service-token".into()),
        ("WEBHOOKS_ASYNC_DISPATCH", "false".into()),
        ("NOTIFICATION_EMAIL_ASYNC_DISPATCH", "false".into()),
        ("WEBHOOKS_RETRY_ENABLED", "false".into()),
        ("NOTIFICATION_EMAIL_RETRY_ENABLED", "false".into()),
        ("NOTIFICATION_EVENTS_ENABLED", "false".into()),
        ("WEBHOOKS_IMPORT_ENABLED", "false".into()),
        ("JWT_JWKS_REFRESH_INTERVAL", "0s".into()),
        ("WEBHOOKS_TIMEOUT", "PT2S".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

impl TestApp {
    /// `None` when the database tests are skipped (no Docker outside CI).
    pub async fn start() -> Option<Self> {
        Self::start_with(&[]).await
    }

    /// A migrated service on a fresh database; `overrides` replace settings.
    pub async fn start_with(overrides: &[(&str, &str)]) -> Option<Self> {
        let (server, database) = fresh_database().await?;
        let backend = FakeBackend::start().await;
        let mut settings = base_settings(&backend.url, &server, &database);
        for (key, value) in overrides {
            settings.insert((*key).to_string(), (*value).to_string());
        }
        let config = Config::load(&Settings::from_map(settings)).expect("config");
        db::migrate(&config.database).await.expect("migrate");
        let clock = Clock::fixed(Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap());
        let dns = Arc::new(StubResolver::default());
        dns.register("hooks.example.com", &["127.0.0.1"]);
        dns.register("public.example.com", &["93.184.215.14"]);
        let options = Options {
            clock: clock.clone(),
            resolver: dns.clone(),
            allow_loopback: true,
            sender: None,
            key_source: None,
        };
        let app = App::build(
            config,
            options,
            notification_service_rs::telemetry::Spans::default(),
        )
        .expect("app");
        let router = app.router();
        Some(Self {
            app,
            router,
            backend,
            clock,
            dns,
            database,
        })
    }

    pub fn pool(&self) -> &sqlx::PgPool {
        &self.app.state.pool
    }

    pub async fn call(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        self.send(builder.body(body).unwrap()).await
    }

    pub async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, headers, value)
    }

    pub async fn get(&self, path: &str, token: &str) -> (StatusCode, Value) {
        let (status, _, body) = self.call("GET", path, Some(token), None).await;
        (status, body)
    }

    pub async fn post(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let (status, _, body) = self.call("POST", path, Some(token), Some(body)).await;
        (status, body)
    }

    /// Creates an inbox and a subscription to it; returns (subscription id, secret, inbox token).
    pub async fn inbox_subscription(&self, token: &str, events: &[&str]) -> (i64, String, String) {
        let (status, inbox) = self
            .call("POST", "/api/v1/webhook-inboxes", Some(token), None)
            .await
            .clone_pair();
        assert_eq!(status, StatusCode::CREATED, "{inbox}");
        let inbox_token = inbox["token"].as_str().unwrap().to_string();
        let (status, subscription) = self
            .post(
                "/api/v1/webhooks",
                token,
                json!({"url": format!("inbox://{inbox_token}"), "events": events}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{subscription}");
        (
            subscription["id"].as_i64().unwrap(),
            subscription["secret"].as_str().unwrap().to_string(),
            inbox_token,
        )
    }
}

pub trait Pair {
    fn clone_pair(self) -> (StatusCode, Value);
}

impl Pair for (StatusCode, HeaderMap, Value) {
    fn clone_pair(self) -> (StatusCode, Value) {
        (self.0, self.2)
    }
}

/// A feed event as the backend writes it (raw text, decimals kept).
pub fn feed_event(sequence: i64, event_type: &str, username: &str, data: &str) -> String {
    feed_event_with(
        sequence,
        &uuid::Uuid::new_v4().to_string(),
        event_type,
        username,
        data,
        None,
        None,
        None,
    )
}

#[expect(clippy::too_many_arguments, reason = "every field of a feed event")]
pub fn feed_event_with(
    sequence: i64,
    id: &str,
    event_type: &str,
    username: &str,
    data: &str,
    request_id: Option<&str>,
    trace_id: Option<&str>,
    span_id: Option<&str>,
) -> String {
    format!(
        r#"{{"sequence":{sequence},"id":"{id}","type":"{event_type}","occurredAt":"2026-11-10T12:00:00.120Z","orderId":101,"username":{},"data":{data},"requestId":{},"traceId":{},"spanId":{}}}"#,
        json!(username),
        json!(request_id),
        json!(trace_id),
        json!(span_id)
    )
}

/// Verifies `t=<seconds>,v1=<hex>` with the secret.
pub fn signature_valid(secret: &str, header: &str, body: &str) -> bool {
    let Some((t, v1)) = header
        .strip_prefix("t=")
        .and_then(|rest| rest.split_once(",v1="))
    else {
        return false;
    };
    let seconds: i64 = t.parse().unwrap_or_default();
    notification_service_rs::webhooks::signer::signature(secret, seconds, body) == v1
}

pub fn address(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}
