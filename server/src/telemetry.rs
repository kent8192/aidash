//! Process telemetry: `tracing` to stderr, plus OpenTelemetry traces, logs and
//! metrics over OTLP (#1428, ADR "Telemetry leaves through OTLP").
//!
//! A tracer provider is always installed, so every span has a W3C trace id that
//! outbound Runner calls send as `traceparent`, even when nothing is exported.
//! Export starts only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set; the endpoint,
//! service name, resource attributes and metric interval come from the standard
//! `OTEL_*` variables. Only the trace sampling ratio is read here, from
//! `OTEL_TRACES_SAMPLER_ARG` (parent-based, 1.0 by default).

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::{
	Resource,
	logs::SdkLoggerProvider,
	metrics::SdkMeterProvider,
	trace::{Sampler, SdkTracerProvider},
};
use std::sync::OnceLock;
use tracing_subscriber::{
	EnvFilter, Layer as _, layer::SubscriberExt as _, util::SubscriberInitExt as _,
};

/// Histogram bounds the former Prometheus recorder set explicitly.
const ADMISSION_WAIT_BOUNDS: &[f64] = &[0.01, 0.1, 0.5, 1.0, 3.0, 10.0, 30.0, 60.0, 300.0, 1800.0];
/// External Agent turns and waits run from sub-second replies to an hour-long
/// allowance wait (#1321).
const EXTERNAL_AGENT_BOUNDS: &[f64] = &[0.05, 0.25, 1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3600.0];
const EXTERNAL_AGENT_HISTOGRAMS: [&str; 4] = [
	"aidash_external_agent_allowance_wait_seconds",
	"aidash_external_agent_approval_wait_seconds",
	"aidash_external_agent_first_response_seconds",
	"aidash_external_agent_turn_seconds",
];

/// Targets whose events must not reach the OTLP log bridge: the exporter's own
/// HTTP client would otherwise log about every export it sends.
const EXPORTER_TARGETS: &[&str] = &["opentelemetry", "hyper", "h2", "reqwest", "tonic", "tower"];

struct Providers {
	tracer: SdkTracerProvider,
	meter: SdkMeterProvider,
	exports_metrics: bool,
	logger: Option<SdkLoggerProvider>,
}

static PROVIDERS: OnceLock<Providers> = OnceLock::new();
static SAMPLE_METRICS: OnceLock<bool> = OnceLock::new();

/// An embedding host may start services before initializing Aidash telemetry.
/// Only skip sampling when our own recorder has no reader.
pub(crate) fn should_sample_metrics() -> bool {
	SAMPLE_METRICS.get().copied().unwrap_or(true)
}

fn exporting() -> bool {
	std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok_and(|endpoint| !endpoint.trim().is_empty())
}

fn resource() -> Resource {
	// `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` override the default name.
	Resource::builder().with_service_name("aidash").build()
}

fn sampling_ratio() -> f64 {
	std::env::var("OTEL_TRACES_SAMPLER_ARG")
		.ok()
		.and_then(|ratio| ratio.trim().parse::<f64>().ok())
		.filter(|ratio| (0.0..=1.0).contains(ratio))
		.unwrap_or(1.0)
}

// The SDK asks its generator synchronously when starting a root span. An append
// can therefore supply the Card's trace ID while retaining normal SDK sampling.
thread_local! {
	static CARD_TRACE: std::cell::Cell<Option<opentelemetry::trace::TraceId>> = const { std::cell::Cell::new(None) };
}

#[derive(Debug, Default)]
struct CardTraceIds(opentelemetry_sdk::trace::RandomIdGenerator);

impl opentelemetry_sdk::trace::IdGenerator for CardTraceIds {
	fn new_trace_id(&self) -> opentelemetry::trace::TraceId {
		CARD_TRACE.take().unwrap_or_else(|| self.0.new_trace_id())
	}

	fn new_span_id(&self) -> opentelemetry::trace::SpanId {
		self.0.new_span_id()
	}
}

pub(crate) fn journal_append(card: uuid::Uuid, subnode: uuid::Uuid, sequence: i64) {
	use opentelemetry::trace::{Span as _, TraceId, Tracer as _};
	let tracer = opentelemetry::global::tracer("aidash.subnode");
	let prior = CARD_TRACE.replace(Some(TraceId::from_bytes(*card.as_bytes())));
	let mut span =
		tracer.start_with_context("subnode.journal.append", &opentelemetry::Context::new());
	CARD_TRACE.set(prior);
	span.set_attribute(opentelemetry::KeyValue::new(
		"subnode.id",
		subnode.to_string(),
	));
	span.set_attribute(opentelemetry::KeyValue::new("event.sequence", sequence));
	span.end();
}

fn build() -> Providers {
	let export = exporting();
	let mut tracer = SdkTracerProvider::builder()
		.with_id_generator(CardTraceIds::default())
		.with_resource(resource())
		.with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
			sampling_ratio(),
		))));
	let mut meter = SdkMeterProvider::builder().with_resource(resource());
	let mut exports_metrics = false;
	let mut logger = None;
	if export {
		match opentelemetry_otlp::SpanExporter::builder()
			.with_http()
			.build()
		{
			Ok(exporter) => tracer = tracer.with_batch_exporter(exporter),
			Err(error) => eprintln!("OTLP trace export disabled: {error}"),
		}
		match opentelemetry_otlp::MetricExporter::builder()
			.with_http()
			.build()
		{
			Ok(exporter) => {
				meter = meter.with_periodic_exporter(exporter);
				exports_metrics = true;
			}
			Err(error) => eprintln!("OTLP metric export disabled: {error}"),
		}
		match opentelemetry_otlp::LogExporter::builder()
			.with_http()
			.build()
		{
			Ok(exporter) => {
				logger = Some(
					SdkLoggerProvider::builder()
						.with_resource(resource())
						.with_batch_exporter(exporter)
						.build(),
				);
			}
			Err(error) => eprintln!("OTLP log export disabled: {error}"),
		}
	}
	Providers {
		tracer: tracer.build(),
		meter: meter.build(),
		exports_metrics,
		logger,
	}
}

/// Install the process's subscriber and metrics recorder once. An embedding
/// host that already installed a subscriber keeps it, as before.
pub(crate) fn initialize() {
	let providers = PROVIDERS.get_or_init(build);
	let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| "aidash=info".into());
	let stderr = tracing_subscriber::fmt::layer()
		.with_writer(std::io::stderr)
		.with_ansi(false)
		.with_filter(filter());
	let traces = tracing_opentelemetry::layer()
		.with_tracer(providers.tracer.tracer("aidash"))
		.with_filter(filter());
	let logs = providers.logger.as_ref().map(|logger| {
		opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(logger)
			.with_filter(filter())
			.with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
				!EXPORTER_TARGETS
					.iter()
					.any(|target| metadata.target().starts_with(target))
			}))
	});
	let _ = tracing_subscriber::registry()
		.with(stderr)
		.with(traces)
		.with(logs)
		.try_init();
	initialize_metrics(providers);
}

fn initialize_metrics(providers: &Providers) {
	use opentelemetry::metrics::MeterProvider as _;
	SAMPLE_METRICS.get_or_init(|| {
		let recorder = metrics_opentelemetry::OpenTelemetryRecorder::new(
			metrics_opentelemetry::OpenTelemetryMetrics::new(providers.meter.meter("aidash")),
		);
		recorder.set_histogram_bounds(
			std::iter::once("aidash_command_admission_wait_seconds"),
			ADMISSION_WAIT_BOUNDS,
		);
		recorder.set_histogram_bounds(EXTERNAL_AGENT_HISTOGRAMS.into_iter(), EXTERNAL_AGENT_BOUNDS);
		// A recorder installed earlier (an embedding host's, or a test's) wins.
		metrics::set_global_recorder(recorder).is_err() || providers.exports_metrics
	});
}

/// The caller's W3C trace context from `traceparent`, if it sent a valid one.
pub(crate) fn remote_parent(headers: &http::HeaderMap) -> Option<opentelemetry::Context> {
	use opentelemetry::propagation::TextMapPropagator as _;
	use opentelemetry::trace::TraceContextExt as _;
	struct Headers<'a>(&'a http::HeaderMap);
	impl opentelemetry::propagation::Extractor for Headers<'_> {
		fn get(&self, key: &str) -> Option<&str> {
			self.0.get(key).and_then(|value| value.to_str().ok())
		}
		fn keys(&self) -> Vec<&str> {
			self.0.keys().map(http::HeaderName::as_str).collect()
		}
	}
	let context =
		opentelemetry_sdk::propagation::TraceContextPropagator::new().extract(&Headers(headers));
	context.span().span_context().is_valid().then_some(context)
}

/// Flush and stop exporting. Called once at process shutdown; spans, logs and
/// metrics recorded after it are dropped.
pub(crate) fn shutdown() {
	if let Some(providers) = PROVIDERS.get() {
		let _ = providers.tracer.shutdown();
		let _ = providers.meter.shutdown();
		if let Some(logger) = &providers.logger {
			let _ = logger.shutdown();
		}
	}
}
