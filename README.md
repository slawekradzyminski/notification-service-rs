# notification-service-rs

User webhooks (signed deliveries, delivery log, retries, built-in inboxes) and commerce emails for
the Awesome Testing shop. It reads the backend's commerce events from the HTTP feed or an Artemis
queue, listens on port 4005 and uses the PostgreSQL schema `notification`.

```bash
cargo run                     # next to a local backend (:4001) and PostgreSQL (:5432, schema notification)
cargo test --locked           # needs Docker (disposable PostgreSQL) or TEST_DATABASE_URL
docker build -t notification-service-rs:local .
scripts/container-smoke.sh notification-service-rs:local
```

The endpoint contract (paths, auth, status codes, JSON shapes, limits, retry policy, SSRF rules,
signature) is documented in awesome-localstack `docs/NOTIFICATION_SERVICE_CONTRACT.md`.

## Design notes

- **Configuration names are part of the contract.** Deployments set `SPRING_PROFILES_ACTIVE`,
  `SPRING_DATASOURCE_*` (a JDBC-style URL), `SPRING_ARTEMIS_*` and the `NOTIFICATION_*`,
  `WEBHOOKS_*`, `SECURITY_RATE_LIMIT_*`, `TRACING_*`, `JWT_*` variables; the names,
  defaults and duration/boolean syntax stay as they are (`src/config.rs`, `src/durations.rs`).
  Extra arguments such as `-Xmx64m` are ignored.
- **Commerce events come from the backend's feed** (`GET /internal/v1/events`, every 5 s). A
  poison event (malformed content, a constraint violation, a backend 4xx) is written to
  `parked_events` with the reason, recorded as processed and passed; any other failure ends the
  poll with the cursor unchanged. To handle a parked event again after a fix, delete its
  `processed_events` row and move the cursor back before its `sequence`.
- **Emails go to Artemis over AMQP 1.0** (`fe2o3-amqp`, transport `jms`): queue `email` on the
  broker's default acceptor (61616), as durable JMS TextMessages with the `_awesome_` type id.
- **Migrations use Flyway's bookkeeping** (`flyway_schema_history`, CRC32 checksum 1835388372 for
  V1, -1673508854 for V2), so existing databases are used as they are. Never edit an applied migration.
- **Explicit route table** instead of axum routing: a literal segment beats a variable, 405 with
  `Allow`, OPTIONS and HEAD, and authentication before routing (unknown paths are 401 without a
  token, 404 with one).
- **Static OpenAPI document** (`openapi/api-docs.json`); the server URL comes from
  `X-Forwarded-*` at run time and the outbox path is dropped with the `jms` transport.
- **Webhook bodies are the backend's bytes**, decimals included (`40.00` stays `40.00`).
- **Signing secrets at rest** use AES-256-GCM with a PBKDF2-HMAC-SHA1 key (`src/webhooks/secrets.rs`);
  the format is fixed so stored rows keep decrypting.
- **Metrics** (`/actuator/prometheus`): `http_server_requests_seconds{_count,_sum,_max}`,
  `notification_outbox_pending`, `notification_outbox_failed_total{kind}`,
  `security_rate_limit_{allowed,blocked}_total`, `process_start_time_seconds`,
  `process_uptime_seconds`. The `method` tag is a standard method or `OTHER`.
- The image is `gcr.io/distroless/cc-debian13:nonroot` without a shell; its healthcheck is
  `["CMD", "/notification-service-rs", "healthcheck"]`.

## Operations notes

- A panic is logged as one ERROR line (logger `panic`, in the configured plain or ECS format) with
  its location; `RUST_BACKTRACE=1` adds the backtrace. A request whose handler panics answers 500
  with `{timestamp, status, error, path}`.
- The webhook and email dispatch workers restart after a panic (1 s
  backoff, doubling up to 60 s; logged as `<worker> panicked (...); restarting it in <n> ms`). A
  delivery or email the panicking attempt had claimed is retried by the retry job once its lease
  has passed.
- A webhook attempt's DNS lookup, connect, request and response head share `WEBHOOKS_TIMEOUT`;
  every lookup gives up after 5 s.
- A delivery whose stored signing secret does not decrypt is logged at ERROR (check
  `WEBHOOKS_SECRET_ENCRYPTION_PASSWORD` and `_SALT`) and backs off like any failed attempt.
- `Debug` output of the configuration never contains passwords, keys or tokens.
- `APP_BUG_MODE` (default `false`) switches on planted defects for manual-testing training
  (`src/bugs.rs`) and logs one WARN at start-up. The service refuses to start with it on and
  `APP_DEPLOYMENT=production`.
