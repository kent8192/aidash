//! W3C Trace Context for outbound calls (#1428).
//!
//! The server installs an OpenTelemetry layer under `tracing`, so the current
//! span has a trace context even when nothing is exported. An outbound request
//! carries it as `traceparent`, and the receiver logs the same trace id.

use opentelemetry::trace::TraceContextExt as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// The `traceparent` header for the current span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceParent {
	pub header: String,
	pub trace_id: String,
}

/// The current span's context, or `None` when no OpenTelemetry layer is
/// installed (for example in unit tests).
#[must_use]
pub fn traceparent() -> Option<TraceParent> {
	let context = tracing::Span::current().context();
	let span = context.span();
	let span_context = span.span_context();
	span_context.is_valid().then(|| TraceParent {
		header: format!(
			"00-{}-{}-{:02x}",
			span_context.trace_id(),
			span_context.span_id(),
			span_context.trace_flags().to_u8()
		),
		trace_id: span_context.trace_id().to_string(),
	})
}
