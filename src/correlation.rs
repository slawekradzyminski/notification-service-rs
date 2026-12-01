//! Correlation ids shared by every hop: `X-Request-Id` (1-128 characters of `[A-Za-z0-9._-]`) and
//! the W3C `traceparent` (`00-<32 hex>-<16 hex>-<2 hex>`, neither id all zeros). While a request, a
//! delivery attempt or a feed event is handled, a task-local [`Context`] holds the request id, the
//! trace id and this hop's span id; every log line carries them (the Java service's MDC).

use rand::RngExt;

pub const REQUEST_ID_HEADER: &str = "X-Request-Id";
pub const TRACEPARENT_HEADER: &str = "traceparent";

/// The correlation of the work in progress.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    /// The OpenTelemetry context of the current span, while tracing is on.
    pub otel: Option<opentelemetry::Context>,
}

impl Context {
    /// `request_id` and `trace_id` with a new span id (none without a trace id).
    pub fn open(request_id: Option<String>, trace_id: Option<String>) -> Self {
        let span_id = trace_id.as_ref().map(|_| new_span_id());
        Self {
            request_id,
            trace_id,
            span_id,
            otel: None,
        }
    }

    /// The `traceparent` of the current span, or `None` outside a traced context.
    pub fn traceparent(&self) -> Option<String> {
        match (&self.trace_id, &self.span_id) {
            (Some(trace), Some(span)) => Some(traceparent(trace, span)),
            _ => None,
        }
    }
}

tokio::task_local! {
    static CURRENT: Context;
}

/// Runs `future` with `context` as the current correlation.
pub async fn scope<F: Future>(context: Context, future: F) -> F::Output {
    CURRENT.scope(context, future).await
}

/// The current correlation (empty outside any scope).
pub fn current() -> Context {
    CURRENT.try_with(Clone::clone).unwrap_or_default()
}

/// A parsed, valid `traceparent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceParent {
    pub trace_id: String,
    pub parent_id: String,
    pub flags: String,
}

/// `candidate` when it is a valid request id.
pub fn valid_request_id(candidate: Option<&str>) -> Option<String> {
    candidate
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
        .map(str::to_string)
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn all_zeros(value: &str) -> bool {
    value.bytes().all(|b| b == b'0')
}

/// `candidate` when it is a valid trace id (32 lower-case hex, not all zeros).
pub fn valid_trace_id(candidate: Option<&str>) -> Option<String> {
    candidate
        .filter(|value| is_lower_hex(value, 32) && !all_zeros(value))
        .map(str::to_string)
}

/// `candidate` when it is a valid span id (16 lower-case hex, not all zeros).
pub fn valid_span_id(candidate: Option<&str>) -> Option<String> {
    candidate
        .filter(|value| is_lower_hex(value, 16) && !all_zeros(value))
        .map(str::to_string)
}

/// The parsed header, or `None` when it is missing or invalid.
pub fn parse_traceparent(header: Option<&str>) -> Option<TraceParent> {
    let parts: Vec<&str> = header?.split('-').collect();
    let [version, trace, parent, flags] = parts.as_slice() else {
        return None;
    };
    if *version != "00"
        || !is_lower_hex(trace, 32)
        || !is_lower_hex(parent, 16)
        || !is_lower_hex(flags, 2)
        || all_zeros(trace)
        || all_zeros(parent)
    {
        return None;
    }
    Some(TraceParent {
        trace_id: (*trace).to_string(),
        parent_id: (*parent).to_string(),
        flags: (*flags).to_string(),
    })
}

pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn new_trace_id() -> String {
    random_hex::<16>()
}

pub fn new_span_id() -> String {
    random_hex::<8>()
}

/// `00-<traceId>-<spanId>-01`.
pub fn traceparent(trace_id: &str, span_id: &str) -> String {
    format!("00-{trace_id}-{span_id}-01")
}

fn random_hex<const N: usize>() -> String {
    let mut rng = rand::rng();
    loop {
        let bytes: [u8; N] = rng.random();
        if bytes.iter().any(|b| *b != 0) {
            return hex::encode(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_request_ids_are_kept_and_invalid_ones_rejected() {
        assert_eq!(
            valid_request_id(Some("abc-1.2_3")),
            Some("abc-1.2_3".into())
        );
        assert_eq!(
            valid_request_id(Some(&"a".repeat(128))),
            Some("a".repeat(128))
        );
        for bad in ["", "has space", "ünïcode", "a/b"] {
            assert_eq!(valid_request_id(Some(bad)), None, "{bad}");
        }
        assert_eq!(valid_request_id(Some(&"a".repeat(129))), None);
        assert_eq!(valid_request_id(None), None);
    }

    #[test]
    fn a_valid_traceparent_is_parsed_and_invalid_ones_rejected() {
        let parsed = parse_traceparent(Some(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ))
        .unwrap();
        assert_eq!(parsed.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(parsed.parent_id, "00f067aa0ba902b7");
        for bad in [
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "garbage",
        ] {
            assert_eq!(parse_traceparent(Some(bad)), None, "{bad}");
        }
    }

    #[test]
    fn generated_ids_are_valid_and_distinct() {
        let (a, b) = (new_trace_id(), new_trace_id());
        assert!(valid_trace_id(Some(&a)).is_some() && a != b);
        assert!(valid_span_id(Some(&new_span_id())).is_some());
        assert!(valid_request_id(Some(&new_request_id())).is_some());
    }

    #[tokio::test]
    async fn a_scope_sets_the_ids_with_a_new_span_and_restores_the_previous_ones() {
        assert!(current().request_id.is_none());
        let outer = Context::open(Some("outer".into()), Some(new_trace_id()));
        scope(outer.clone(), async {
            assert_eq!(current().request_id.as_deref(), Some("outer"));
            let inner = Context::open(Some("inner".into()), None);
            scope(inner, async {
                assert_eq!(current().request_id.as_deref(), Some("inner"));
                assert!(current().traceparent().is_none());
            })
            .await;
            assert_eq!(current().span_id, outer.span_id);
        })
        .await;
        assert!(current().request_id.is_none());
    }

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const SPAN: &str = "00f067aa0ba902b7";

    #[test]
    fn trace_and_span_ids_need_exact_lower_hex() {
        assert_eq!(valid_trace_id(Some(TRACE)), Some(TRACE.into()));
        assert_eq!(valid_span_id(Some(SPAN)), Some(SPAN.into()));
        for bad in [
            "",
            &TRACE[..31],
            &format!("{TRACE}0"),
            &TRACE.to_uppercase(),
            &"0".repeat(32),
            &format!("{}g", &TRACE[..31]),
        ] {
            assert_eq!(valid_trace_id(Some(bad)), None, "{bad}");
        }
        for bad in ["", &SPAN[..15], &"0".repeat(16), "00F067AA0BA902B7", TRACE] {
            assert_eq!(valid_span_id(Some(bad)), None, "{bad}");
        }
        assert_eq!(valid_trace_id(None), None);
        assert_eq!(valid_span_id(None), None);
    }

    #[test]
    fn traceparents_need_four_valid_parts() {
        assert_eq!(parse_traceparent(None), None);
        let valid = format!("00-{TRACE}-{SPAN}-00");
        assert_eq!(
            parse_traceparent(Some(&valid)),
            Some(TraceParent {
                trace_id: TRACE.into(),
                parent_id: SPAN.into(),
                flags: "00".into(),
            })
        );
        for bad in [
            format!("00-{TRACE}-{SPAN}-01-extra"),
            format!("00-{TRACE}-{SPAN}-0A"),
            format!("00-{TRACE}-{SPAN}-1"),
            format!("00-{TRACE}-{SPAN}-zz"),
            format!("ff-{TRACE}-{SPAN}-01"),
            format!(" 00-{TRACE}-{SPAN}-01"),
            format!("00_{TRACE}_{SPAN}_01"),
            String::new(),
        ] {
            assert_eq!(parse_traceparent(Some(&bad)), None, "{bad}");
        }
    }

    #[test]
    fn a_written_traceparent_parses_back() {
        let header = traceparent(TRACE, SPAN);
        assert_eq!(header, format!("00-{TRACE}-{SPAN}-01"));
        let parsed = parse_traceparent(Some(&header)).unwrap();
        assert_eq!(
            (parsed.trace_id.as_str(), parsed.parent_id.as_str()),
            (TRACE, SPAN)
        );
        assert_eq!(parsed.flags, "01");
    }

    #[test]
    fn contexts_get_a_span_only_with_a_trace() {
        let untraced = Context::open(Some("r".into()), None);
        assert!(untraced.span_id.is_none() && untraced.traceparent().is_none());
        let traced = Context::open(None, Some(TRACE.into()));
        let span = traced.span_id.clone().unwrap();
        assert!(valid_span_id(Some(&span)).is_some());
        assert_eq!(traced.traceparent(), Some(traceparent(TRACE, &span)));
        assert_ne!(
            Context::open(None, Some(TRACE.into())).span_id,
            traced.span_id
        );
        assert!(Context::default().traceparent().is_none());
    }

    #[test]
    fn request_ids_allow_only_the_safe_alphabet() {
        for bad in ["a\nb", "a\u{0}", "a,b", "a;b", "é", "a\tb", "a:b", "😀"] {
            assert_eq!(valid_request_id(Some(bad)), None, "{bad:?}");
        }
        for good in ["a", "A-Z", "1.2", "_", "-", "."] {
            assert_eq!(valid_request_id(Some(good)), Some(good.into()));
        }
    }

    #[test]
    fn new_request_ids_are_uuids() {
        let id = new_request_id();
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        assert_eq!(id.len(), 36);
    }
}
