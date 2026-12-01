# notification-service-rs contributor guide

User webhooks and commerce emails for the Awesome Testing shop. Use English for everything in this
repository.

## Verification

Run all three before finishing any change and before every commit (rustup toolchain from
`rust-toolchain.toml`; Homebrew's `rust` ignores it: `PATH=/opt/homebrew/opt/rustup/bin:$PATH`):

```bash
cargo fmt --all
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Integration tests use `TEST_DATABASE_URL` (a `postgres://user:pass@host:port` server) when set;
otherwise they start a throwaway PostgreSQL container (random local port, removed when the tests
exit). Without Docker they fail when `CI` is set and print `SKIPPED:` and pass locally.

## Behaviour contract

- Routes, status codes, JSON shapes and field order, messages, headers, the database schema,
  broker messages, log fields and metric names are what consumers observe; change them only on
  purpose and document it (README design notes, awesome-localstack
  `docs/NOTIFICATION_SERVICE_CONTRACT.md`).
- Keep environment variable names (including `SPRING_*`) for existing deployments.
- After changing the Dockerfile or runtime behaviour, build the image and run
  `scripts/container-smoke.sh`.
