//! OpenTelemetry tracing (distributed-lab contract section 4): off unless `TRACING_ENABLED=true`,
//! then OTLP over HTTP (protobuf) to `TRACING_OTLP_ENDPOINT`, W3C propagation, parent-based sampling
//! with `TRACING_SAMPLING_PROBABILITY` for new traces, service name `notification-service`.
//!
//! [`Spans::start`] opens the correlation context of work outside a request (a feed event, a
//! webhook attempt, an email send). The context always gets the origin's request id and trace id;
//! with tracing on a span is started whose parent is the origin's trace and span, and the context's
//! span id is that span's.

use opentelemetry::trace::{
    SpanContext, SpanKind, Status, TraceContextExt, TraceFlags, TraceId, TraceState, Tracer as _,
    TracerProvider as _,
};
use opentelemetry::{KeyValue, SpanId};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};

use crate::config::TracingConfig;
use crate::correlation::{self, Context};

pub const SERVICE_NAME: &str = "notification-service";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Server,
    Client,
    Consumer,
    Producer,
}

impl From<Kind> for SpanKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Server => Self::Server,
            Kind::Client => Self::Client,
            Kind::Consumer => Self::Consumer,
            Kind::Producer => Self::Producer,
        }
    }
}

/// Starts spans when tracing is on; a no-op otherwise.
#[derive(Clone, Default)]
pub struct Spans {
    tracer: Option<SdkTracer>,
}

/// Owns the provider so pending spans are flushed on shutdown.
pub struct Telemetry {
    provider: Option<SdkTracerProvider>,
    pub spans: Spans,
}

impl Telemetry {
    /// Builds the exporter. Must run outside the Tokio runtime: the OTLP exporter's blocking HTTP
    /// client cannot be created inside it.
    pub fn init(config: &TracingConfig) -> Result<Self, String> {
        if !config.enabled {
            return Ok(Self {
                provider: None,
                spans: Spans::default(),
            });
        }
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(config.otlp_endpoint.clone())
            .build()
            .map_err(|e| format!("cannot build the OTLP exporter: {e}"))?;
        let provider = SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                config.sampling_probability,
            ))))
            .with_resource(Resource::builder().with_service_name(SERVICE_NAME).build())
            .build();
        let tracer = provider.tracer(SERVICE_NAME);
        Ok(Self {
            provider: Some(provider),
            spans: Spans {
                tracer: Some(tracer),
            },
        })
    }

    pub fn shutdown(&self) {
        if let Some(provider) = &self.provider {
            let _ = provider.shutdown();
        }
    }
}

/// An open span (or none); ends when dropped.
pub struct SpanHandle {
    span: Option<opentelemetry::Context>,
}

impl SpanHandle {
    pub fn none() -> Self {
        Self { span: None }
    }

    /// Records a failure on the span.
    pub fn error(&self, message: &str) {
        if let Some(context) = &self.span {
            let span = context.span();
            span.set_status(Status::error(message.to_string()));
            span.add_event(
                "exception",
                vec![KeyValue::new("exception.message", message.to_string())],
            );
        }
    }

    pub fn set_attribute(&self, key: &'static str, value: String) {
        if let Some(context) = &self.span {
            context.span().set_attribute(KeyValue::new(key, value));
        }
    }
}

impl Drop for SpanHandle {
    fn drop(&mut self) {
        if let Some(context) = &self.span {
            context.span().end();
        }
    }
}

impl Spans {
    pub fn is_enabled(&self) -> bool {
        self.tracer.is_some()
    }

    /// Starts `name` as a child of `trace_id`/`span_id` (either may be missing or invalid: a missing
    /// span id keeps the trace id with a synthetic parent, a missing trace id starts a new trace)
    /// and returns the correlation context to run the work in.
    pub fn start(
        &self,
        name: &str,
        kind: Kind,
        request_id: Option<String>,
        trace_id: Option<&str>,
        span_id: Option<&str>,
    ) -> (Context, SpanHandle) {
        let valid_trace = correlation::valid_trace_id(trace_id);
        let Some(tracer) = &self.tracer else {
            return (Context::open(request_id, valid_trace), SpanHandle::none());
        };
        let parent = match &valid_trace {
            Some(trace) => {
                let parent_span =
                    correlation::valid_span_id(span_id).unwrap_or_else(correlation::new_span_id);
                remote_parent(trace, &parent_span, true)
            }
            None => opentelemetry::Context::new(),
        };
        let mut builder = tracer.span_builder(name.to_string()).with_kind(kind.into());
        if let Some(request_id) = &request_id {
            builder =
                builder.with_attributes(vec![KeyValue::new("request.id", request_id.clone())]);
        }
        let span = tracer.build_with_context(builder, &parent);
        let otel = parent.with_span(span);
        let context = context_of(request_id, &otel);
        (context, SpanHandle { span: Some(otel) })
    }

    /// A server span for an incoming request, parented by its valid `traceparent` (if any).
    pub fn start_server(
        &self,
        name: String,
        request_id: String,
        incoming: Option<&correlation::TraceParent>,
    ) -> (Context, SpanHandle) {
        let Some(tracer) = &self.tracer else {
            let trace = incoming.map_or_else(correlation::new_trace_id, |p| p.trace_id.clone());
            return (
                Context::open(Some(request_id), Some(trace)),
                SpanHandle::none(),
            );
        };
        let parent = incoming.map_or_else(opentelemetry::Context::new, |p| {
            remote_parent(&p.trace_id, &p.parent_id, p.flags.ends_with('1'))
        });
        let builder = tracer.span_builder(name).with_kind(SpanKind::Server);
        let span = tracer.build_with_context(builder, &parent);
        let otel = parent.with_span(span);
        let context = context_of(Some(request_id), &otel);
        (context, SpanHandle { span: Some(otel) })
    }

    /// A client span for a call to the backend, child of the current span; `None` when the current
    /// work is not traced (the caller then writes its own child `traceparent`).
    pub fn start_client(&self, name: &str) -> Option<(String, SpanHandle)> {
        let tracer = self.tracer.as_ref()?;
        let parent = correlation::current().otel?;
        if !parent.span().span_context().is_sampled() {
            return None;
        }
        let builder = tracer
            .span_builder(name.to_string())
            .with_kind(SpanKind::Client);
        let span = tracer.build_with_context(builder, &parent);
        let otel = parent.with_span(span);
        let span_context = otel.span().span_context().clone();
        let traceparent = format!(
            "00-{}-{}-{:02x}",
            span_context.trace_id(),
            span_context.span_id(),
            span_context.trace_flags().to_u8()
        );
        Some((traceparent, SpanHandle { span: Some(otel) }))
    }
}

fn remote_parent(trace_id: &str, span_id: &str, sampled: bool) -> opentelemetry::Context {
    let (Ok(trace), Ok(span)) = (TraceId::from_hex(trace_id), SpanId::from_hex(span_id)) else {
        return opentelemetry::Context::new();
    };
    let flags = if sampled {
        TraceFlags::SAMPLED
    } else {
        TraceFlags::default()
    };
    let span_context = SpanContext::new(trace, span, flags, true, TraceState::default());
    opentelemetry::Context::new().with_remote_span_context(span_context)
}

fn context_of(request_id: Option<String>, otel: &opentelemetry::Context) -> Context {
    let span_context = otel.span().span_context().clone();
    Context {
        request_id,
        trace_id: Some(span_context.trace_id().to_string()),
        span_id: Some(span_context.span_id().to_string()),
        otel: Some(otel.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_tracing_off_only_the_correlation_is_set() {
        let spans = Spans::default();
        let (context, _span) = spans.start(
            "process order.created",
            Kind::Consumer,
            Some("req-1".into()),
            Some("4bf92f3577b34da6a3ce929d0e0e4736"),
            Some("00f067aa0ba902b7"),
        );
        assert_eq!(context.request_id.as_deref(), Some("req-1"));
        assert_eq!(
            context.trace_id.as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        assert_ne!(context.span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert!(context.otel.is_none());
    }

    #[test]
    fn an_invalid_trace_id_leaves_the_trace_out() {
        let (context, _span) =
            Spans::default().start("x", Kind::Producer, None, Some("not-a-trace"), None);
        assert!(context.trace_id.is_none() && context.span_id.is_none());
    }
}
