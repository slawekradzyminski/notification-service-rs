//! Per-user fixed-window limits of the webhook actions that make outbound requests on demand
//! (`POST .../test`, `POST .../redeliver`), the backend's semantics: a key may make `capacity`
//! calls per `window`; the next one is 429 until the window that began with its first call has
//! passed. Off unless `SECURITY_RATE_LIMIT_ENABLED=true`. Counters live in memory per instance.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::StatusCode;

use crate::clock::Clock;
use crate::config::{RateLimitConfig, RatePolicy};
use crate::error::ApiError;
use crate::metrics::Metrics;

pub const RATE_LIMIT_MESSAGE: &str = "Too many requests. Please try again later.";
pub const TEST_ENDPOINT: &str = "/api/v1/webhooks/test";
pub const REDELIVER_ENDPOINT: &str = "/api/v1/webhooks/redeliver";

#[derive(Clone, Copy, Debug)]
struct Window {
    started_ms: i64,
    count: u32,
    last_access_ms: i64,
}

pub struct RateLimiter {
    config: RateLimitConfig,
    clock: Clock,
    metrics: Arc<Metrics>,
    windows: Mutex<HashMap<String, Window>>,
}

impl RateLimiter {
    pub fn new(config: RateLimitConfig, clock: Clock, metrics: Arc<Metrics>) -> Self {
        Self {
            config,
            clock,
            metrics,
            windows: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_test(&self, username: &str) -> Result<(), ApiError> {
        self.check(
            TEST_ENDPOINT,
            "username",
            username,
            self.config.webhook_test_user,
        )
    }

    pub fn check_redeliver(&self, username: &str) -> Result<(), ApiError> {
        self.check(
            REDELIVER_ENDPOINT,
            "username",
            username,
            self.config.webhook_redeliver_user,
        )
    }

    pub fn check(
        &self,
        endpoint: &str,
        key_type: &str,
        key: &str,
        policy: RatePolicy,
    ) -> Result<(), ApiError> {
        if !self.config.enabled || !policy.is_active() || key.trim().is_empty() {
            return Ok(());
        }
        let now = self.clock.now().timestamp_millis();
        let window_ms = i64::try_from(policy.window.as_millis()).unwrap_or(i64::MAX);
        let cache_key = format!("{endpoint}|{key_type}|{}", key.trim().to_lowercase());
        let state = {
            let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
            self.evict_if_full(&mut windows, now);
            let next = next_state(windows.get(&cache_key).copied(), now, window_ms);
            windows.insert(cache_key, next);
            next
        };
        let tags = vec![
            ("endpoint", endpoint.to_string()),
            ("key_type", key_type.to_string()),
        ];
        if state.count > policy.capacity {
            self.metrics
                .increment("security_rate_limit_blocked_total", tags);
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                RATE_LIMIT_MESSAGE,
            ));
        }
        self.metrics
            .increment("security_rate_limit_allowed_total", tags);
        Ok(())
    }

    /// Drops windows unused for `expire-after-access`, and everything when still too many.
    fn evict_if_full(&self, windows: &mut HashMap<String, Window>, now: i64) {
        if windows.len() < self.config.cache_maximum_size {
            return;
        }
        let idle =
            i64::try_from(self.config.cache_expire_after_access.as_millis()).unwrap_or(i64::MAX);
        windows.retain(|_, window| window.last_access_ms.saturating_add(idle) > now);
        if windows.len() >= self.config.cache_maximum_size {
            windows.clear();
        }
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

fn next_state(current: Option<Window>, now: i64, window_ms: i64) -> Window {
    match current {
        Some(window) if window.started_ms.saturating_add(window_ms) > now => Window {
            started_ms: window.started_ms,
            count: window.count + 1,
            last_access_ms: now,
        },
        _ => Window {
            started_ms: now,
            count: 1,
            last_access_ms: now,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use std::time::Duration;

    fn limiter(enabled: bool, maximum: usize) -> (RateLimiter, Clock) {
        let clock = Clock::fixed(Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap());
        let config = RateLimitConfig {
            enabled,
            cache_maximum_size: maximum,
            cache_expire_after_access: Duration::from_secs(3_600),
            webhook_test_user: RatePolicy {
                capacity: 2,
                window: Duration::from_secs(60),
            },
            webhook_redeliver_user: RatePolicy {
                capacity: 20,
                window: Duration::from_mins(15),
            },
        };
        (
            RateLimiter::new(config, clock.clone(), Arc::new(Metrics::new())),
            clock,
        )
    }

    #[test]
    fn allows_capacity_calls_per_window_and_key() {
        let (limiter, clock) = limiter(true, 100);
        assert!(limiter.check_test("Alice").is_ok());
        assert!(limiter.check_test("alice ").is_ok());
        assert!(limiter.check_test("ALICE").is_err());
        assert!(limiter.check_test("bob").is_ok());
        clock.advance(chrono::Duration::seconds(60));
        assert!(limiter.check_test("alice").is_ok());
        let blocked = limiter.metrics.counter(
            "security_rate_limit_blocked_total",
            &[
                ("endpoint", TEST_ENDPOINT.to_string()),
                ("key_type", "username".to_string()),
            ],
        );
        assert!((blocked - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn does_nothing_when_disabled_inactive_or_without_key() {
        let (disabled, _) = limiter(false, 100);
        for _ in 0..5 {
            assert!(disabled.check_test("alice").is_ok());
        }
        let (enabled, _) = limiter(true, 100);
        let inactive = RatePolicy {
            capacity: 0,
            window: Duration::from_secs(60),
        };
        for _ in 0..5 {
            assert!(enabled.check("/x", "username", "alice", inactive).is_ok());
            assert!(enabled.check_test(" ").is_ok());
        }
    }

    #[test]
    fn a_full_window_map_is_cleared() {
        let (limiter, _) = limiter(true, 2);
        limiter.check_test("a").unwrap();
        limiter.check_test("b").unwrap();
        limiter.check_test("c").unwrap();
        assert_eq!(limiter.tracked(), 1);
    }

    #[test]
    fn the_window_is_fixed_from_the_first_call() {
        let (limiter, clock) = limiter(true, 100);
        limiter.check_test("alice").unwrap();
        clock.advance(chrono::Duration::seconds(30));
        limiter.check_test("alice").unwrap();
        clock.advance(chrono::Duration::milliseconds(29_999));
        assert!(
            limiter.check_test("alice").is_err(),
            "59.999 s after the first call"
        );
        clock.advance(chrono::Duration::milliseconds(1));
        assert!(limiter.check_test("alice").is_ok(), "a new window");
        assert!(limiter.check_test("alice").is_ok());
        assert!(limiter.check_test("alice").is_err());
    }

    #[test]
    fn blocked_calls_answer_429_with_the_backends_message() {
        let (limiter, _) = limiter(true, 100);
        limiter.check_test("alice").unwrap();
        limiter.check_test("alice").unwrap();
        for _ in 0..3 {
            assert!(matches!(
                limiter.check_test("alice").unwrap_err(),
                ApiError::Message(StatusCode::TOO_MANY_REQUESTS, message)
                    if message == RATE_LIMIT_MESSAGE
            ));
        }
    }

    #[test]
    fn test_and_redeliver_have_separate_counters() {
        let (limiter, _) = limiter(true, 100);
        limiter.check_test("alice").unwrap();
        limiter.check_test("alice").unwrap();
        assert!(limiter.check_test("alice").is_err());
        for _ in 0..20 {
            assert!(limiter.check_redeliver("alice").is_ok());
        }
        assert!(limiter.check_redeliver("alice").is_err());
    }

    #[test]
    fn allowed_and_blocked_calls_are_counted() {
        let (limiter, _) = limiter(true, 100);
        for _ in 0..4 {
            let _ = limiter.check_redeliver("bob");
        }
        let tags = [
            ("endpoint", REDELIVER_ENDPOINT.to_string()),
            ("key_type", "username".to_string()),
        ];
        let allowed = limiter
            .metrics
            .counter("security_rate_limit_allowed_total", &tags);
        assert!((allowed - 4.0).abs() < f64::EPSILON);
        let blocked = limiter
            .metrics
            .counter("security_rate_limit_blocked_total", &tags);
        assert!(blocked.abs() < f64::EPSILON);
    }

    #[test]
    fn a_full_map_drops_only_idle_windows_first() {
        let (limiter, clock) = limiter(true, 2);
        limiter.check_test("a").unwrap();
        clock.advance(chrono::Duration::hours(2));
        limiter.check_test("b").unwrap();
        limiter.check_test("c").unwrap();
        assert_eq!(limiter.tracked(), 2, "idle a dropped, b and c kept");
    }

    #[test]
    fn disabled_limiters_track_nothing() {
        let (limiter, _) = limiter(false, 100);
        limiter.check_test("alice").unwrap();
        assert_eq!(limiter.tracked(), 0);
    }
}
