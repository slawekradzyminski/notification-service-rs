# notification-service-rs

A Rust port of [notification-service](https://github.com/slawekradzyminski/notification-service)
1.1.1: user webhooks (signed deliveries, delivery log, retries, built-in inboxes) and commerce
emails for the Awesome Testing shop. It reads the backend's commerce events from the HTTP feed or
an Artemis queue and is a drop-in replacement for the Java image (same port 4005, environment
variables, API, database schema and broker messages). See [PORTING.md](PORTING.md) for the
contract, the deliberate differences and the parity results.

```bash
cargo run                     # next to a local backend (:4001) and PostgreSQL (:5432, schema notification)
cargo test --locked           # needs Docker (disposable PostgreSQL)
docker build -t notification-service-rs:local .
scripts/container-smoke.sh notification-service-rs:local
python3 scripts/parity/run.py # Java and Rust side by side (JAVA_IMAGE, RUST_IMAGE)
```

## Operations notes

- A panic is logged as one ERROR line (logger `panic`, in the configured plain or ECS format) with
  its location; `RUST_BACKTRACE=1` adds the backtrace. A request whose handler panics answers 500
  with Spring Boot's default error body.
- The webhook and email dispatch workers and the broker consumers restart after a panic (1 s
  backoff, doubling up to 60 s; logged as `<worker> panicked (...); restarting it in <n> ms`). A
  delivery or email the panicking attempt had claimed is retried by the retry job once its lease
  has passed.
- A webhook attempt's DNS lookup, connect, request and response head share `WEBHOOKS_TIMEOUT`;
  every lookup gives up after 5 s.
- A delivery whose stored signing secret does not decrypt is logged at ERROR (check
  `WEBHOOKS_SECRET_ENCRYPTION_PASSWORD` and `_SALT`) and backs off like any failed attempt.
- `Debug` output of the configuration never contains passwords, keys or tokens.
