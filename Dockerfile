# syntax=docker/dockerfile:1
# Keep the Rust version in step with rust-toolchain.toml, and the Debian release
# (trixie = 13) in step with the distroless runtime image below.
FROM rust:1.100-trixie AS build
WORKDIR /app
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
# Dependencies first, so source changes reuse this layer.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked && rm -rf src
COPY migrations ./migrations
COPY openapi ./openapi
COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /app/target/release/notification-service-rs /notification-service-rs
EXPOSE 4005
# No shell in the image: Compose healthchecks run ["CMD", "/notification-service-rs", "healthcheck"].
HEALTHCHECK --interval=10s --timeout=5s --start-period=10s --retries=6 \
    CMD ["/notification-service-rs", "healthcheck"]
ENTRYPOINT ["/notification-service-rs"]
