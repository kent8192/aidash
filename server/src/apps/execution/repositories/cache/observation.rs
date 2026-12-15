//! Collect optional evidence for auxiliary calls admitted outside the worker.
//! Preserve every callback the caller uses for progress or authorized replay.
use super::{super::model_calls::Attempt, Chain};
use crate::{Result, store::Store};
use aidash_application::{
	ports::{InferenceProgressSink, cache::CacheProbe},
	tenancy::TenancyScope,
};
use aidash_domain::{
	memory::closing::ReplayRequest,
	model::WireApi,
	projection::{CacheScope, rollout::Pin},
	provider::{
		ModelRequest,
		cache::{MemoryRole, Previous},
		progress::InferenceProgress,
		usage::{ReportedUsage, UsagePurpose},
	},
};
use std::time::Duration;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) fn model_call_scope(pin: Option<Pin>, tenant: &str) -> Option<CacheScope> {
	pin.filter(|p| p.features.model_calls).map(|p| CacheScope {
		tenant: tenant.to_owned(),
		key_version: p.salt_version,
	})
}

pub(crate) struct Observation<'a> {
	inner: &'a dyn InferenceProgressSink,
	probe: Option<CacheProbe>,
	chain: Chain,
	attempt: Uuid,
	memory_role: Option<MemoryRole>,
}

impl<'a> Observation<'a> {
	pub(crate) async fn new(
		store: &Store,
		scope: &TenancyScope,
		inner: &'a dyn InferenceProgressSink,
		attempt: &Attempt,
		request: &ModelRequest,
		memory_role: Option<MemoryRole>,
	) -> Self {
		let chain = attempt.run.map_or(Chain::Call(attempt.call), Chain::Run);
		let mut observation = Self {
			inner,
			probe: None,
			chain,
			attempt: attempt.id,
			memory_role,
		};
		// Legacy calls can use a Tenant-separated diagnostic MAC without
		// modifying the payload, routing or cache policy of the provider call.
		let cache = scope.tenant_name().and_then(|tenant| {
			let keys = store.cache_salt.as_ref()?;
			let key_version = match &request.cache_scope {
				Some(pinned) if pinned.tenant == tenant.as_ref() => pinned.key_version,
				Some(_) => return None,
				None => keys.current(),
			};
			Some(CacheScope {
				tenant: tenant.to_string(),
				key_version,
			})
		});
		if let Some(cache) = cache {
			let previous = tokio::time::timeout(
				TIMEOUT,
				store.previous_request(
					scope,
					chain,
					attempt.id,
					UsagePurpose::Auxiliary,
					Some(attempt.purpose),
					memory_role,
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

	pub(crate) async fn record(
		&self,
		store: &Store,
		scope: &TenancyScope,
		usage: Option<&ReportedUsage>,
	) {
		let Some(mut diagnostic) = self.probe.as_ref().and_then(CacheProbe::take) else {
			return;
		};
		diagnostic.snapshot.memory_role = self.memory_role;
		if let Some(usage) = usage {
			diagnostic
				.evidence
				.with_usage(usage.input_tokens, usage.cache_read_tokens);
		}
		if !matches!(
			tokio::time::timeout(
				TIMEOUT,
				store.record_attempt_diagnostic(scope, self.chain, self.attempt, &diagnostic),
			)
			.await,
			Ok(Ok(()))
		) {
			tracing::warn!(attempt = %self.attempt, "cache diagnostic unavailable");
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
