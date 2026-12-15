//! Optional evidence never shares the settlement transaction or changes admission.
use super::*;
use aidash_application::ports::{InferenceProgressSink, cache::CacheProbe};
use aidash_domain::{model_call::Purpose, projection::CacheScope, provider::cache::Previous};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(250);

/// Receives only cache evidence. Independent judgments never stream text to
/// the working Agent or the Run progress feed.
pub(super) struct Silent(pub Option<CacheProbe>);

impl InferenceProgressSink for Silent {
	fn offer(&self, _: aidash_domain::provider::progress::InferenceProgress) {}
	fn cache_probe(&self) -> Option<&CacheProbe> {
		self.0.as_ref()
	}
}

pub(super) async fn prepare(
	store: &dyn ExecutionStore,
	run: &Run,
	attempt: Uuid,
	scope: Option<CacheScope>,
	purpose: UsagePurpose,
	role: Option<Purpose>,
) -> Option<CacheProbe> {
	let scope = scope?;
	let previous = tokio::time::timeout(
		TIMEOUT,
		store.previous_cache_request(run, attempt, purpose, role),
	)
	.await
	.ok()
	.and_then(Result::ok)
	.unwrap_or(Previous::Gap);
	let mut probe = CacheProbe::new(scope, previous);
	if purpose == UsagePurpose::Main {
		probe.compactions = u64::from(run.context.compactions);
		probe.generation = u64::from(run.context.exposure.head_generation);
		probe.fallback = run.context.exposure.fallback;
	}
	Some(probe)
}

pub(super) async fn record(
	store: &dyn ExecutionStore,
	run: &Run,
	attempt: Uuid,
	probe: Option<&CacheProbe>,
	usage: &UsageOutcome,
) {
	let Some(mut diagnostic) = probe.and_then(CacheProbe::take) else {
		return;
	};
	if let UsageOutcome::Completed(report) = usage {
		diagnostic
			.evidence
			.with_usage(report.input_tokens, report.cache_read_tokens);
	}
	if !matches!(
		tokio::time::timeout(
			TIMEOUT,
			store.record_cache_diagnostic(run, attempt, &diagnostic)
		)
		.await,
		Ok(Ok(()))
	) {
		// Do not include database errors, input, or HMACs in logs.
		tracing::warn!(%attempt, "cache diagnostic unavailable");
	}
}
