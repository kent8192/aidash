use axum::{
	http::{HeaderMap, Method},
	response::Response,
};
use opentelemetry::{
	metrics::MeterProvider,
	propagation::TextMapPropagator,
	trace::{TraceContextExt, TracerProvider},
};
use opentelemetry_sdk::{
	Resource, logs::SdkLoggerProvider, metrics::SdkMeterProvider,
	propagation::TraceContextPropagator, trace::SdkTracerProvider,
};
use std::{
	sync::{Mutex, OnceLock, PoisonError},
	time::Duration,
};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{EnvFilter, Layer, prelude::*};

struct Providers {
	traces: SdkTracerProvider,
	logs: Option<SdkLoggerProvider>,
	metrics: SdkMeterProvider,
	duration: opentelemetry::metrics::Histogram<f64>,
}
static PROVIDERS: OnceLock<Providers> = OnceLock::new();
static INITIALIZING: Mutex<()> = Mutex::new(());

pub fn initialize() -> anyhow::Result<()> {
	let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
	let _one = INITIALIZING.lock().unwrap_or_else(PoisonError::into_inner);
	if PROVIDERS.get().is_some() {
		return Ok(());
	}
	let resource = Resource::builder()
		.with_service_name("aidash-runner")
		.build();
	let mut traces = SdkTracerProvider::builder().with_resource(resource.clone());
	let mut metrics = SdkMeterProvider::builder().with_resource(resource.clone());
	let mut logs = None;
	if std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok_and(|s| !s.trim().is_empty()) {
		use opentelemetry_otlp::*;
		traces = traces.with_batch_exporter(SpanExporter::builder().with_http().build()?);
		metrics = metrics.with_periodic_exporter(MetricExporter::builder().with_http().build()?);
		logs = Some(
			SdkLoggerProvider::builder()
				.with_resource(resource)
				.with_batch_exporter(LogExporter::builder().with_http().build()?)
				.build(),
		);
	}
	let metrics = metrics.build();
	let duration = metrics
		.meter("aidash-runner")
		.f64_histogram("runner.http.duration")
		.with_unit("s")
		.build();
	let providers = Providers {
		traces: traces.build(),
		metrics,
		duration,
		logs,
	};
	let filter =
		|| EnvFilter::try_from_default_env().unwrap_or_else(|_| "aidash_runner=info".into());
	let bridge = providers.logs.as_ref().map(|logger| {
		opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(logger)
			.with_filter(tracing_subscriber::filter::filter_fn(|m| {
				m.target().starts_with("aidash_runner")
			}))
			.with_filter(filter())
	});
	tracing_subscriber::registry()
		.with(
			tracing_subscriber::fmt::layer()
				.json()
				.with_writer(std::io::stderr)
				.with_filter(filter()),
		)
		.with(tracing_opentelemetry::layer().with_tracer(providers.traces.tracer("aidash-runner")))
		.with(bridge)
		.try_init()?;
	let _ = PROVIDERS.set(providers);
	Ok(())
}
pub fn shutdown() {
	if let Some(p) = PROVIDERS.get() {
		let _ = p.traces.shutdown();
		let _ = p.metrics.shutdown();
		if let Some(logs) = &p.logs {
			let _ = logs.shutdown();
		}
	}
}

pub(crate) fn request_span(headers: &HeaderMap) -> tracing::Span {
	let request_id = headers
		.get("x-request-id")
		.and_then(|v| v.to_str().ok())
		.unwrap_or("");
	let span = tracing::info_span!(parent: None, "runner.http", request_id);
	let carrier = headers
		.iter()
		.filter(|(k, _)| matches!(k.as_str(), "traceparent" | "tracestate"))
		.filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
		.collect::<std::collections::HashMap<_, _>>();
	let parent = TraceContextPropagator::new().extract(&carrier);
	let _ = span.set_parent(parent);
	span
}

#[derive(Default, Clone)]
pub(crate) struct Fields {
	task: String,
	pod: String,
	generation: u64,
	task_generation: u64,
}
impl Fields {
	pub fn parse(body: &[u8]) -> Self {
		let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
			return Self::default();
		};
		let f = v.get("placement").unwrap_or(&v);
		let name = |key: &str| {
			f[key]
				.as_str()
				.unwrap_or_default()
				.chars()
				.take(256)
				.collect()
		};
		Self {
			task: name("task_id"),
			pod: name("pod_id"),
			generation: f["pod_generation"]
				.as_u64()
				.or_else(|| f["generation"].as_u64())
				.unwrap_or_default(),
			task_generation: f["task_generation"].as_u64().unwrap_or_default(),
		}
	}
}

pub(crate) fn record(method: &Method, path: &str, elapsed: Duration, r: &Response) {
	let trace_id = tracing::Span::current()
		.context()
		.span()
		.span_context()
		.trace_id();
	let status = r.status().as_u16();
	let code = r
		.extensions()
		.get::<super::refusal::Coded>()
		.map(|c| c.0.as_str())
		.unwrap_or_else(|| {
			if status >= 400 {
				r.status().canonical_reason().unwrap_or("unknown")
			} else {
				""
			}
		});
	let mut f = r.extensions().get::<Fields>().cloned().unwrap_or_default();
	if f.task.is_empty()
		&& let Some(task) = path
			.strip_prefix("/v3/tasks/")
			.and_then(|s| s.split('/').next())
	{
		f.task = task.into();
	}
	let request_id = r
		.headers()
		.get("x-request-id")
		.and_then(|v| v.to_str().ok())
		.unwrap_or("");
	if let Some(p) = PROVIDERS.get() {
		p.duration.record(
			elapsed.as_secs_f64(),
			&[opentelemetry::KeyValue::new(
				"http.response.status_code",
				i64::from(status),
			)],
		);
	}
	// Emit every request and refusal at INFO under a dedicated access target so
	// default verbosity (`aidash_runner=info`) preserves required request records
	// while keeping optional diagnostics independently filterable.
	tracing::event!(
		target: "aidash_runner::access",
		tracing::Level::INFO,
		%method,
		path,
		status,
		ms = elapsed.as_millis() as u64,
		task = f.task,
		pod = f.pod,
		generation = f.generation,
		task_generation = f.task_generation,
		code,
		%trace_id,
		request_id,
		"runner_request"
	);
}

#[cfg(test)]
mod tests {
	/// A listener whose initialization fails closes, and resets the
	/// connections already waiting on it.
	#[test]
	fn listeners_that_start_together_all_initialize() {
		let together = std::sync::Barrier::new(8);
		std::thread::scope(|scope| {
			let calls: Vec<_> = (0..8)
				.map(|_| {
					scope.spawn(|| {
						together.wait();
						super::initialize()
					})
				})
				.collect();
			for call in calls {
				call.join().unwrap().unwrap();
			}
		});
	}
}
