# Porting notes: notification-service (Java) → notification-service-rs

Reference: `notification-service` **v1.1.1** (`239ad03`, = `origin/master` on 2026-11-29), the image
every awesome-localstack profile pins
(`slawekradzyminski/notification-service:1.1.1@sha256:7a63256f…`).

Goal: a drop-in replacement. Parity means what consumers observe: routes, status codes, JSON
shapes and field order, messages, headers, the database schema, broker messages, log fields and
metrics names, not Java internals.

## The Java service in one page

| Concern | Java 1.1.1 | Rust |
| --- | --- | --- |
| HTTP | Spring MVC on 4005 | axum on 4005, explicit route table with Spring's matching rules (`src/http`) |
| Auth | Backend RS256 tokens, JWKS `GET /internal/v1/jwks.json`, kid cache, refetch throttled by `JWT_JWKS_REFRESH_INTERVAL` | same (`src/auth.rs`) |
| Webhooks | `/api/v1/webhooks/**`, `/api/v1/webhook-inboxes/**`, `GET /api/v1/admin/webhooks` | same (`src/webhooks`) |
| Emails | `GET /api/v1/notifications/emails`, `GET/DELETE /api/v1/local/notifications/outbox` | same (`src/emails`) |
| Docs and ops | `/v3/api-docs` (+ `.yaml`), `/actuator`, `/actuator/health{,/liveness,/readiness}`, `/actuator/prometheus` | same; the OpenAPI document is the Java springdoc output (`openapi/api-docs.json`) |
| Events in | feed poller `GET /internal/v1/events?after&limit=100&types=…` every `NOTIFICATION_EVENTS_POLL_INTERVAL`, or (`EVENTS_TRANSPORT=broker`) Artemis queue `<address>::<address>.notification-service` | same; broker over AMQP 1.0 (see below) |
| Emails out | `jms` (queue `email`, `_awesome_` type id) or `local-outbox` | same; `jms` over AMQP 1.0 |
| Calls to backend | JWKS, feed, one-time `GET /internal/v1/webhooks/export`, all with `X-Service-Token`, `X-Request-Id`, child `traceparent` | same |
| Database | schema `notification`, Flyway `V1__notification_schema.sql` | the same script byte for byte, with Flyway's own `flyway_schema_history` bookkeeping (`src/db.rs`) |
| Secrets at rest | Spring Security `Encryptors.delux(password, salt)` | compatible AES-256-GCM / PBKDF2-HMAC-SHA1 implementation (`src/webhooks/secrets.rs`) |
| Config | `SPRING_PROFILES_ACTIVE`, `SPRING_DATASOURCE_*` (JDBC URL), `SPRING_ARTEMIS_*`, every documented `NOTIFICATION_*`, `EVENTS_*`, `WEBHOOKS_*`, `SECURITY_RATE_LIMIT_*`, `TRACING_*`, `JWT_*`, `MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE`, `LOGGING_STRUCTURED_FORMAT_CONSOLE` | the same names, defaults, profiles and duration/boolean syntax (`src/config.rs`, `src/durations.rs`); extra arguments such as Compose's `-Xmx64m` are ignored |
| Logs | plain `[traceId,requestId]` lines or nested ECS JSON | same layouts; logger names are Rust module paths |
| Tracing | off unless `TRACING_ENABLED`; OTLP HTTP; spans `process <type>`, `webhook <type>`, `email <template>`, server and backend-client spans | same (`src/telemetry.rs`) |

The full endpoint contract (paths, auth, status codes, JSON shapes, limits, retry policy, SSRF
rules, signature) is the one in the Java README and awesome-localstack
`docs/NOTIFICATION_SERVICE_CONTRACT.md`; the Rust code cites the Java class each part replaces.

## Decisions

- **Artemis over AMQP 1.0.** The Artemis core protocol has no Rust client. The image's default
  `artemis` acceptor on 61616 also speaks AMQP (`protocols=CORE,AMQP,STOMP,HORNETQ,MQTT,OPENWIRE`),
  so `SPRING_ARTEMIS_BROKER_URL=tcp://activemq:61616` and the same credentials are reused (crate
  `fe2o3-amqp`). Verified, see the broker parity run: a failed event is settled `modified
  {delivery-failed}` and Artemis redelivers it after 1, 2, 4 and 8 s and dead-letters it to
  `DLQ.<queue>` exactly as a rolled-back JMS session; emails arrive on queue `email` as durable JMS
  TextMessages with `_awesome_`, a JMSMessageID and a timestamp, and the stack's `consumer` image
  delivers them to Mailpit. Requires the AMQP protocol on the broker's acceptor, which every
  Artemis instance created by `artemis create` (all stacks, including production) has.
- **Schema and migrations.** The Java Flyway script is applied with Flyway's history row and
  checksum (1835388372), so either image starts on a database the other migrated.
- **Explicit route table** instead of axum routing, to get Spring's literal-beats-variable
  precedence, 405 with `Allow`, OPTIONS, HEAD and "authenticate before routing" (unknown paths are
  401 without a token, 404 with one).
- **Static OpenAPI document** captured from the Java image (same paths, schemas, descriptions);
  the server URL is computed from `X-Forwarded-*` at run time and the outbox path is dropped with
  `jms`, like the Java customizers.

## Deliberate differences

| Difference | Why |
| --- | --- |
| **Broker mode keeps exact decimals in webhook bodies.** Java 1.1.1's broker listener parses events with Spring's default mapper, so `"totalAmount":40.00` becomes `40.0` (`9.90`→`9.9`, `1.0E2`→`100.0`); its feed mode keeps `40.00`. Rust writes the backend's bytes in both modes. | Java's own contract (README, `WebhookPayloadsTest`) says bodies are byte for byte the backend's. This is a Java bug. **Production runs broker mode, so subscribers would see `40.00` where 1.1.1 sends `40.0`.** Decision for the maintainer: keep the fix (recommended), or reproduce the bug. |
| Image is `gcr.io/distroless/cc-debian13:nonroot` without bash; healthcheck is `["CMD", "/notification-service-rs", "healthcheck"]` | Required base image. **Compose files must change their healthcheck** when the image is swapped (the e2e stack below used exactly that override). |
| No JVM, Hikari, Tomcat, executor, Spring Data/Security metrics | No such runtime. Kept: `http_server_requests_seconds{_count,_sum,_max}` with Micrometer's tags, `notification_outbox_pending`, `notification_outbox_failed_total{kind}`, `security_rate_limit_{allowed,blocked}_total`, `process_start_time_seconds`, `process_uptime_seconds`. The `jvm.yml` alert rules simply have no series for this job. The `method` tag is one of the nine standard methods or `OTHER`, so made-up methods (accepted before authentication) cannot create new series. |
| `/v3/api-docs.yaml` layout | A small JSON-to-YAML writer; same content as the JSON document, different line folding. |
| Logger names (`notification_service_rs::events` instead of `c.a.n.events.EventFeedPoller`) and fewer start-up lines | Rust module paths; message texts kept (scripts grep for `from the broker`). |
| Failed email reason text `JMSException: <cause>` | The Java text named the Spring exception class. |
| Header names to the backend are lower case | HTTP/1.1 header names are case-insensitive. |
| A delivery's DNS lookup counts against `WEBHOOKS_TIMEOUT` (one deadline for lookup, connect, request and response head); a lookup that runs out of it is a retryable `Timed out after <n> ms`. Any lookup gives up after 5 s: creating or updating a subscription then answers 400 `Webhook URL rejected: Host <host> cannot be resolved (DNS lookup timed out)`. | The 1.0.0 lookup had no bound and ran before the request deadline started, so a slow resolver could hold an attempt past its claim's lease and let the retry job send the same delivery twice. |
| A delivery whose subscription secret does not decrypt (wrong `WEBHOOKS_SECRET_ENCRYPTION_PASSWORD`/`_SALT`) is a failed attempt: nothing is sent, `lastError` is `Signing secret cannot be decrypted; nothing was sent`, the normal backoff applies and it ends FAILED after the last attempt; the subscription's failure counter is untouched. Java rolled the claim back, leaving it due forever. | Java's rollback kept such deliveries at the head of every retry batch, starving the other deliveries. The backoff (instead of failing at once) leaves time to fix a misconfigured key. |

## Verification results (2026-11-29)

All on Docker Desktop (arm64), own Compose projects and ports 16000-16999 only.

| Check | Result |
| --- | --- |
| `cargo fmt --all --check`, `cargo clippy --all-targets --locked -- -D warnings` | clean (pedantic) |
| `cargo test --locked` | 91 unit + 26 integration tests pass (Postgres container `notification-rs-test-postgres`) |
| Parity, feed transport + local outbox (`scripts/parity/run.py`) | **114/115 steps identical, PARITY OK**; the one difference is the allowed YAML layout. Same `pg_dump --schema-only`, same Flyway history, same backend requests (paths, `types` filter, service token, correlation headers). Java image on the Rust database and Rust image on the Java database both migrate, decrypt the other's imported secret and sign a valid ping. |
| Parity, broker transport + jms (`MODE=broker`) | 108/112 identical on the first run; the 4 differences are the YAML layout and the decimal-scale bug above (3 steps). Same redelivery schedule and dead-lettering of a poison event, same queue and DLQ counts, same email messages (type, durability, `_awesome_`, body); all 4 emails reached Mailpit through the real `consumer`. Re-run with those 4 steps in `ALLOWED`: **PARITY OK**. |
| Java repo's contract script `scripts/native-smoke.sh`, unchanged (`scripts/container-smoke.sh`) | **passes** against the Rust image, also with `SMOKE_TRACING=true` (OTLP export of the consumer, delivery and email spans). Memory 3.7 MiB (local outbox) and 2.8 MiB (jms) of the 160 MiB limit. |
| e2e suite (`awesome-localstack-e2e-tests`), lightweight profile of awesome-localstack `2d8774d` (clean `git archive`), project `notification-rs-e2e`, gateway on 16081, only notification-service swapped | **827/827 passed** (full suite); 3.9 MiB memory afterwards, no WARN/ERROR log lines |
| Same stack plus `docker-compose.broker.yml` (events over Artemis) | `@webhooks|@notifications|@reservations`: **154/154 passed**, 104 events handled from the broker |

Reproduce:

```bash
JAVA_IMAGE=slawekradzyminski/notification-service:1.1.1@sha256:7a63256f65b9422981d72bd9d6885d9292f92c71b131780e545d2a4777750183 \
RUST_IMAGE=notification-service-rs:local python3 scripts/parity/run.py          # MODE=broker for the broker run
scripts/container-smoke.sh notification-service-rs:local
```

## Adoption checklist (not done here)

1. Publish the image and pin it by digest in every awesome-localstack profile.
2. Change the four notification-service healthchecks to the `healthcheck` subcommand.
3. Decide the broker decimal-scale difference (and fix Java 1.1.1 if it stays in use).
