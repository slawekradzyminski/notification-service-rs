# notification-service-rs contributor guide

Rust port of `notification-service` (Java). Use English for everything in this repository.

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
Parity with the Java image: `scripts/parity/run.py` (see PORTING.md).

## Behaviour contract

- Match the Java notification-service 1.1.1 as consumers observe it; record every intentional
  difference in PORTING.md and, when it changes a response, in `ALLOWED` of `scripts/parity/run.py`.
- After changing the Dockerfile or runtime behaviour, build the image and run
  `scripts/container-smoke.sh` and the parity check.
