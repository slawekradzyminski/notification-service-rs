//! notification-service in Rust: user webhooks and commerce emails for the Awesome Testing shop.
//! It never receives calls from the backend: it reads the backend's commerce events (HTTP feed or
//! Artemis queue) and calls the backend's internal API only for the JWKS, the feed and the
//! one-time webhook export. See `PORTING.md` for the contract and the differences from Java.

pub mod amqp;
pub mod app;
pub mod auth;
pub mod backend;
pub mod clock;
pub mod config;
pub mod correlation;
pub mod db;
pub mod durations;
pub mod emails;
pub mod error;
pub mod events;
pub mod http;
pub mod json;
pub mod logging;
pub mod metrics;
pub mod nullable;
pub mod ratelimit;
pub mod supervisor;
pub mod telemetry;
pub mod webhooks;
