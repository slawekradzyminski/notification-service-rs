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
