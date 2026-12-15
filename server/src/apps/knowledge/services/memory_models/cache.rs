//! Memory roles have independent instructions. A role never broadens the
//! evidence supplied by its caller to increase cache reuse.
use crate::store::Store;
use aidash_application::{
	ports::{InferenceProgressSink, cache::CacheProbe},
	tenancy::TenancyScope,
};
use aidash_domain::{
	memory::closing::ReplayRequest,
	model::WireApi,
	model_call::Purpose,
	projection::CacheScope,
	provider::{cache::Previous, progress::InferenceProgress, usage::UsagePurpose},
};
use std::time::Duration;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct Observation<'a> {
	inner: &'a dyn InferenceProgressSink,
	probe: Option<CacheProbe>,
	run: Option<Uuid>,
	attempt: Uuid,
}

impl<'a> Observation<'a> {
	pub(super) async fn new(
		store: &Store,
		scope: &TenancyScope,
		inner: &'a dyn InferenceProgressSink,
		run: Option<Uuid>,
		attempt: Uuid,
		cache: Option<CacheScope>,
	) -> Self {
		let mut observation = Self {
			inner,
			probe: None,
			run,
			attempt,
		};
		if let (Some(run), Some(cache)) = (run, cache) {
			let previous = tokio::time::timeout(
				TIMEOUT,
				store.previous_cache_request(
					scope,
					run,
					attempt,
					UsagePurpose::Auxiliary,
					Some(Purpose::MemoryRole),
				),
			)
			.await
			.ok()
			.and_then(Result::ok)
			.unwrap_or(Previous::Gap);
			observation.probe = Some(CacheProbe::new(cache, previous));
		}
		observation
	}
	pub(super) async fn record(
		&self,
		store: &Store,
		scope: &TenancyScope,
		usage: Option<&aidash_domain::provider::usage::ReportedUsage>,
	) {
		if let (Some(run), Some(mut diagnostic)) =
			(self.run, self.probe.as_ref().and_then(CacheProbe::take))
		{
			if let Some(usage) = usage {
				diagnostic
					.evidence
					.with_usage(usage.input_tokens, usage.cache_read_tokens);
			}
			let _ = tokio::time::timeout(
				TIMEOUT,
				store.record_cache_diagnostic(scope, run, self.attempt, &diagnostic),
			)
			.await;
		}
	}
}

impl InferenceProgressSink for Observation<'_> {
	fn cache_probe(&self) -> Option<&CacheProbe> {
		self.probe.as_ref()
	}
	fn offer(&self, value: InferenceProgress) {
		self.inner.offer(value);
	}
	fn offer_request(
		&self,
		wire: WireApi,
		provider: &str,
		body: &serde_json::Value,
		session: Option<&str>,
	) {
		self.inner.offer_request(wire, provider, body, session);
	}
	fn replay_request(
		&self,
		wire: WireApi,
		provider: &str,
		model: &str,
	) -> aidash_application::Result<Option<ReplayRequest>> {
		self.inner.replay_request(wire, provider, model)
	}
	fn rebuilt_request(
		&self,
		wire: WireApi,
		provider: &str,
		model: &str,
	) -> aidash_application::Result<Option<ReplayRequest>> {
		self.inner.rebuilt_request(wire, provider, model)
	}
}
