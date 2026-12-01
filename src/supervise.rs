//! Background workers that survive their own panics. A supervised worker runs in a task of its
//! own; when that task panics the supervisor logs it and starts the worker again after a backoff
//! (1 s, doubling up to 60 s, back to 1 s once a run lasted a minute). A worker that returns has
//! lost its work source (its queue closed), so it is not restarted.
//!
//! Work a panicking run held is not lost: a webhook delivery (PENDING) or email (QUEUED) it had
//! claimed keeps its lease as `next_attempt_at`, so the retry job attempts it again once the lease
//! has passed; a broker message it had not settled is redelivered by the broker.

use std::any::Any;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_mins(1);
/// A run that lasted this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_mins(1);
/// The log target (the `logger` of ECS lines) from before the module was renamed from
/// `supervisor`, so log lines and `RUST_LOG` directives stay the same.
const TARGET: &str = "notification_service_rs::supervisor";

/// Runs `worker()` in a task and starts it again whenever it panics.
pub fn supervise<F, Fut>(name: String, worker: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    supervise_with(name, INITIAL_BACKOFF, MAX_BACKOFF, worker)
}

fn supervise_with<F, Fut>(
    name: String,
    initial: Duration,
    max: Duration,
    worker: F,
) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut backoff = initial;
        loop {
            let started = Instant::now();
            match tokio::spawn(worker()).await {
                Ok(()) => {
                    tracing::info!(target: TARGET, "{name} stopped: its work source is closed");
                    return;
                }
                Err(error) if error.is_cancelled() => return,
                Err(error) => {
                    if started.elapsed() >= STABLE_AFTER {
                        backoff = initial;
                    }
                    tracing::error!(
                        target: TARGET,
                        "{name} panicked ({}); restarting it in {} ms",
                        panic_message(&error.into_panic()),
                        backoff.as_millis()
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = backoff.saturating_mul(2).min(max);
                }
            }
        }
    })
}

/// The `&str` or `String` a panic carried.
pub fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn restarts_a_panicking_worker_until_it_returns() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let handle = supervise_with(
            "test worker".into(),
            Duration::from_millis(1),
            Duration::from_millis(4),
            move || {
                let counter = Arc::clone(&counter);
                async move {
                    let run = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(run >= 3, "worker run {run} fails");
                }
            },
        );
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("the supervisor ends once the worker returns")
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn reads_string_panic_payloads() {
        assert_eq!(panic_message(&"static"), "static");
        assert_eq!(panic_message(&String::from("owned")), "owned");
        assert_eq!(panic_message(&42), "non-string panic payload");
    }

    #[test]
    fn formatted_panics_carry_their_message() {
        let payload = std::panic::catch_unwind(|| {
            let n = 7;
            panic!("worker {n} failed");
        })
        .unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "worker 7 failed");
        let literal = std::panic::catch_unwind(|| panic!("plain")).unwrap_err();
        assert_eq!(panic_message(literal.as_ref()), "plain");
    }

    #[tokio::test]
    async fn a_worker_that_returns_is_not_restarted() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let handle = supervise_with(
            "once".into(),
            Duration::from_millis(1),
            Duration::from_millis(1),
            move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        handle.await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
