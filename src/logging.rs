//! Console logs in the Java service's two shapes: plain lines carrying `[traceId,requestId]`, or
//! one ECS JSON object per line (`LOGGING_STRUCTURED_FORMAT_CONSOLE=ecs`) with `requestId`,
//! `traceId` and `spanId` as fields. The ids come from the task-local correlation context.

use std::fmt::{self, Write as _};

use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, fmt as tfmt, prelude::*};

use crate::config::LogFormat;
use crate::correlation;

const SERVICE: &str = "notification-service";

/// Installs the global subscriber; `RUST_LOG` overrides the default `info` level.
pub fn init(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,sqlx=warn,fe2o3_amqp=warn,hyper=warn,reqwest=warn,opentelemetry=warn")
    });
    let layer = tfmt::layer()
        .event_format(Formatter { format })
        .with_writer(std::io::stdout);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(layer)
        .try_init();
}

struct Formatter {
    format: LogFormat,
}

#[derive(Default)]
struct Fields {
    message: String,
    extra: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.extra
                .push((field.name().to_string(), value.to_string()));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.extra
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN",
        Level::INFO => "INFO",
        Level::DEBUG => "DEBUG",
        Level::TRACE => "TRACE",
    }
}

impl<S, N> FormatEvent<S, N> for Formatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut message = fields.message;
        for (name, value) in &fields.extra {
            let _ = write!(message, " {name}={value}");
        }
        let metadata = event.metadata();
        let context = correlation::current();
        let now = chrono::Utc::now();
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("worker");
        match self.format {
            // Spring Boot's console layout with the Java service's `[traceId,requestId] ` pattern.
            LogFormat::Plain => writeln!(
                writer,
                "{} {:>5} {} --- [{SERVICE}] [{thread_name:>15}] [{},{}] {:<40} : {message}",
                now.format("%Y-%m-%dT%H:%M:%S%.3fZ"),
                level_name(*metadata.level()),
                std::process::id(),
                context.trace_id.as_deref().unwrap_or_default(),
                context.request_id.as_deref().unwrap_or_default(),
                metadata.target(),
            ),
            LogFormat::Ecs => {
                // Spring Boot 4's nested ECS layout, field order included.
                let mut line = Map::new();
                line.insert("@timestamp".into(), json!(crate::json::instant(&now)));
                line.insert(
                    "log".into(),
                    json!({"level": level_name(*metadata.level()), "logger": metadata.target()}),
                );
                line.insert(
                    "process".into(),
                    json!({"pid": std::process::id(), "thread": {"name": thread_name}}),
                );
                line.insert("service".into(), json!({"name": SERVICE, "node": {}}));
                line.insert("message".into(), json!(message));
                for (key, value) in [
                    ("traceId", &context.trace_id),
                    ("spanId", &context.span_id),
                    ("requestId", &context.request_id),
                ] {
                    if let Some(value) = value {
                        line.insert(key.into(), json!(value));
                    }
                }
                line.insert("ecs".into(), json!({"version": "8.11"}));
                writeln!(writer, "{}", Value::Object(line))
            }
        }
    }
}
