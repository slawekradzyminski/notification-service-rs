//! `/actuator/prometheus` in Micrometer's text format for the metrics dashboards and alerts read:
//! `http_server_requests_seconds` (count, sum, max per route), the outbox gauge
//! `notification_outbox_pending` (read from the tables on every scrape), the counter
//! `notification_outbox_failed_total{kind}`, the rate-limit counters and process metrics.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct Timer {
    count: u64,
    sum: f64,
    max: f64,
}

type Tags = Vec<(&'static str, String)>;

#[derive(Default)]
pub struct Metrics {
    http: Mutex<BTreeMap<Vec<(&'static str, String)>, Timer>>,
    counters: Mutex<BTreeMap<(&'static str, Tags), f64>>,
    started: Option<SystemTime>,
}

const COUNTER_HELP: &[(&str, &str)] = &[
    (
        "notification_outbox_failed_total",
        "Outbox rows given up after their last attempt",
    ),
    ("security_rate_limit_allowed_total", ""),
    ("security_rate_limit_blocked_total", ""),
];

impl Metrics {
    pub fn new() -> Self {
        Self {
            started: Some(SystemTime::now()),
            ..Self::default()
        }
    }

    /// One finished HTTP request (Micrometer's `http.server.requests` tags). `uri` must be a
    /// route pattern or a fixed marker, never the raw path; `method` is normalised by
    /// [`method_label`], so neither label grows with what unauthenticated clients send.
    pub fn record_request(&self, method: &str, uri: &str, status: u16, elapsed: Duration) {
        let outcome = match status {
            100..=199 => "INFORMATIONAL",
            200..=299 => "SUCCESS",
            300..=399 => "REDIRECTION",
            400..=499 => "CLIENT_ERROR",
            500..=599 => "SERVER_ERROR",
            _ => "UNKNOWN",
        };
        let key = vec![
            ("error", "none".to_string()),
            ("exception", "none".to_string()),
            ("method", method_label(method).to_string()),
            ("outcome", outcome.to_string()),
            ("status", status.to_string()),
            ("uri", uri.to_string()),
        ];
        let seconds = elapsed.as_secs_f64();
        let mut http = self
            .http
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let timer = http.entry(key).or_default();
        timer.count += 1;
        timer.sum += seconds;
        timer.max = timer.max.max(seconds);
    }

    pub fn increment(&self, name: &'static str, tags: Vec<(&'static str, String)>) {
        let mut counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *counters.entry((name, tags)).or_default() += 1.0;
    }

    /// A webhook delivery or email given up after its last attempt.
    pub fn given_up(&self, kind: &str) {
        self.increment(
            "notification_outbox_failed_total",
            vec![("kind", kind.to_string())],
        );
    }

    pub fn counter(&self, name: &'static str, tags: &[(&'static str, String)]) -> f64 {
        let counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters
            .get(&(name, tags.to_vec()))
            .copied()
            .unwrap_or_default()
    }

    /// The scrape body; `pending` is the outbox gauge (NaN when the database cannot be read).
    pub fn render(&self, pending: f64) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# HELP notification_outbox_pending Webhook deliveries and emails waiting to be sent"
        );
        let _ = writeln!(out, "# TYPE notification_outbox_pending gauge");
        let _ = writeln!(out, "notification_outbox_pending {}", number(pending));
        {
            let counters = self
                .counters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (name, help) in COUNTER_HELP {
                let series: Vec<_> = counters.iter().filter(|((n, _), _)| n == name).collect();
                if series.is_empty() {
                    continue;
                }
                let _ = writeln!(out, "# HELP {name} {help}");
                let _ = writeln!(out, "# TYPE {name} counter");
                for ((_, tags), value) in series {
                    let _ = writeln!(out, "{name}{} {}", labels(tags), number(*value));
                }
            }
        }
        {
            let http = self
                .http
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !http.is_empty() {
                let _ = writeln!(out, "# HELP http_server_requests_seconds  ");
                let _ = writeln!(out, "# TYPE http_server_requests_seconds summary");
                for (tags, timer) in http.iter() {
                    let labels = labels(tags);
                    let _ = writeln!(
                        out,
                        "http_server_requests_seconds_count{labels} {}",
                        timer.count
                    );
                    let _ = writeln!(
                        out,
                        "http_server_requests_seconds_sum{labels} {}",
                        timer.sum
                    );
                }
                let _ = writeln!(out, "# HELP http_server_requests_seconds_max  ");
                let _ = writeln!(out, "# TYPE http_server_requests_seconds_max gauge");
                for (tags, timer) in http.iter() {
                    let _ = writeln!(
                        out,
                        "http_server_requests_seconds_max{} {}",
                        labels(tags),
                        timer.max
                    );
                }
            }
        }
        if let Some(started) = self.started {
            let start = started.duration_since(UNIX_EPOCH).unwrap_or_default();
            let _ = writeln!(
                out,
                "# HELP process_start_time_seconds Start time of the process since unix epoch."
            );
            let _ = writeln!(out, "# TYPE process_start_time_seconds gauge");
            let _ = writeln!(out, "process_start_time_seconds {}", start.as_secs_f64());
            let _ = writeln!(
                out,
                "# HELP process_uptime_seconds The uptime of the Java virtual machine"
            );
            let _ = writeln!(out, "# TYPE process_uptime_seconds gauge");
            let uptime = started.elapsed().unwrap_or_default();
            let _ = writeln!(out, "process_uptime_seconds {}", uptime.as_secs_f64());
        }
        out
    }
}

/// The standard HTTP methods as sent; any other (made-up) method is `OTHER`.
pub fn method_label(method: &str) -> &'static str {
    const STANDARD: &[&str] = &[
        "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
    ];
    STANDARD
        .iter()
        .find(|standard| **standard == method)
        .copied()
        .unwrap_or("OTHER")
}

/// Micrometer writes whole numbers as `1.0` and NaN as `NaN`.
fn number(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

fn labels(tags: &[(&'static str, String)]) -> String {
    if tags.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = tags
        .iter()
        .map(|(key, value)| {
            format!(
                "{key}=\"{}\"",
                value
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
            )
        })
        .collect();
    format!("{{{}}}", inner.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_is_a_gauge_and_given_up_rows_are_counted_per_kind() {
        let metrics = Metrics::new();
        metrics.given_up("webhook");
        metrics.given_up("webhook");
        metrics.given_up("email");
        let text = metrics.render(3.0);
        assert!(text.contains("\nnotification_outbox_pending 3.0\n"));
        assert!(text.contains("notification_outbox_failed_total{kind=\"webhook\"} 2.0"));
        assert!(text.contains("notification_outbox_failed_total{kind=\"email\"} 1.0"));
        assert!(
            metrics
                .render(f64::NAN)
                .contains("notification_outbox_pending NaN")
        );
    }

    #[test]
    fn requests_are_timed_per_route_and_status() {
        let metrics = Metrics::new();
        metrics.record_request("GET", "/api/v1/webhooks", 200, Duration::from_millis(20));
        metrics.record_request("GET", "/api/v1/webhooks", 200, Duration::from_millis(10));
        let text = metrics.render(0.0);
        assert!(text.contains(
            "http_server_requests_seconds_count{error=\"none\",exception=\"none\",method=\"GET\",outcome=\"SUCCESS\",status=\"200\",uri=\"/api/v1/webhooks\"} 2"
        ));
    }

    #[test]
    fn made_up_methods_share_one_series() {
        let metrics = Metrics::new();
        for method in ["FOO", "BAR", "get", "PROPFIND"] {
            metrics.record_request(method, "UNKNOWN", 401, Duration::from_millis(1));
        }
        metrics.record_request("PATCH", "UNKNOWN", 401, Duration::from_millis(1));
        let text = metrics.render(0.0);
        assert!(text.contains(
            "method=\"OTHER\",outcome=\"CLIENT_ERROR\",status=\"401\",uri=\"UNKNOWN\"} 4"
        ));
        assert!(text.contains("method=\"PATCH\""));
        assert!(!text.contains("FOO"));
        assert_eq!(
            text.matches("http_server_requests_seconds_count").count(),
            2
        );
    }

    #[test]
    fn numbers_are_written_like_micrometer() {
        assert_eq!(number(0.0), "0.0");
        assert_eq!(number(3.0), "3.0");
        assert_eq!(number(-2.0), "-2.0");
        assert_eq!(number(0.25), "0.25");
        assert_eq!(number(f64::NAN), "NaN");
        assert_eq!(number(1e15), "1000000000000000");
    }

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(labels(&[]), "");
        assert_eq!(
            labels(&[("a", "x\"y".into()), ("b", "back\\slash\nline".into())]),
            r#"{a="x\"y",b="back\\slash\nline"}"#
        );
    }

    #[test]
    fn every_status_class_has_its_outcome() {
        let metrics = Metrics::default();
        for status in [101, 204, 302, 404, 503, 999] {
            metrics.record_request("GET", "/x", status, Duration::ZERO);
        }
        let text = metrics.render(0.0);
        for outcome in [
            "INFORMATIONAL",
            "SUCCESS",
            "REDIRECTION",
            "CLIENT_ERROR",
            "SERVER_ERROR",
            "UNKNOWN",
        ] {
            assert!(
                text.contains(&format!("outcome=\"{outcome}\"")),
                "{outcome}"
            );
        }
    }

    #[test]
    fn timers_keep_count_sum_and_max() {
        let metrics = Metrics::default();
        metrics.record_request("POST", "/r", 201, Duration::from_millis(250));
        metrics.record_request("POST", "/r", 201, Duration::from_millis(500));
        metrics.record_request("POST", "/r", 201, Duration::from_millis(250));
        let text = metrics.render(0.0);
        let labels = r#"{error="none",exception="none",method="POST",outcome="SUCCESS",status="201",uri="/r"}"#;
        assert!(text.contains(&format!("http_server_requests_seconds_count{labels} 3\n")));
        assert!(text.contains(&format!("http_server_requests_seconds_sum{labels} 1\n")));
        assert!(text.contains(&format!("http_server_requests_seconds_max{labels} 0.5\n")));
    }

    #[test]
    fn a_fresh_registry_has_only_the_gauge_and_process_metrics() {
        let text = Metrics::new().render(0.0);
        assert!(text.starts_with(
            "# HELP notification_outbox_pending Webhook deliveries and emails waiting to be sent\n\
             # TYPE notification_outbox_pending gauge\nnotification_outbox_pending 0.0\n"
        ));
        assert!(!text.contains("http_server_requests"));
        assert!(!text.contains("_total"));
        assert!(text.contains("\nprocess_start_time_seconds "));
        assert!(text.contains("\nprocess_uptime_seconds "));
        assert!(!Metrics::default().render(0.0).contains("process_"));
    }

    #[test]
    fn counters_are_read_back_by_name_and_exact_tags() {
        let metrics = Metrics::default();
        let tags = vec![("endpoint", "/a".to_string())];
        metrics.increment("security_rate_limit_allowed_total", tags.clone());
        metrics.increment("security_rate_limit_allowed_total", tags.clone());
        assert!(
            (metrics.counter("security_rate_limit_allowed_total", &tags) - 2.0).abs()
                < f64::EPSILON
        );
        assert!(
            metrics
                .counter("security_rate_limit_allowed_total", &[])
                .abs()
                < f64::EPSILON
        );
        assert!(
            metrics
                .counter("security_rate_limit_blocked_total", &tags)
                .abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn counters_are_rendered_in_a_fixed_order_with_help_and_type() {
        let metrics = Metrics::default();
        metrics.increment(
            "security_rate_limit_blocked_total",
            vec![("endpoint", "/b".into())],
        );
        metrics.given_up("email");
        let text = metrics.render(1.0);
        let failed = text
            .find("# TYPE notification_outbox_failed_total counter")
            .unwrap();
        let blocked = text
            .find("# TYPE security_rate_limit_blocked_total counter")
            .unwrap();
        assert!(failed < blocked);
        assert!(text.contains("# HELP security_rate_limit_blocked_total \n"));
        assert!(!text.contains("security_rate_limit_allowed_total"));
    }

    #[test]
    fn unlisted_counters_are_kept_but_not_rendered() {
        let metrics = Metrics::default();
        metrics.increment("something_else_total", Vec::new());
        assert!((metrics.counter("something_else_total", &[]) - 1.0).abs() < f64::EPSILON);
        assert!(!metrics.render(0.0).contains("something_else_total"));
    }

    #[test]
    fn method_labels_are_exact_and_upper_case() {
        for method in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
        ] {
            assert_eq!(method_label(method), method);
        }
        for method in ["get", "Get", "", " GET", "QUERY"] {
            assert_eq!(method_label(method), "OTHER", "{method:?}");
        }
    }
}
