//! Collect optional evidence for auxiliary calls admitted outside the worker.
//! Preserve every callback the caller uses for progress or authorized replay.
use super::{super::model_calls::Attempt, Chain};
use crate::store::Store;
use aidash_application::{
	ports::{
		InferenceProgressSink,
		cache::{CacheProbe, previous_or_gap, write_diagnostic},
	},
	tenancy::TenancyScope,
};
use aidash_domain::{
	memory::closing::ReplayRequest,
	model::WireApi,
	projection::{CacheScope, rollout::Pin},
	provider::{
		ModelRequest,
		cache::MemoryRole,
		progress::InferenceProgress,
		usage::{ReportedUsage, UsagePurpose},
	},
};
use uuid::Uuid;

impl Store {
	pub(crate) fn native_cache_scope(
		&self,
		pin: Option<Pin>,
		tenant: String,
	) -> aidash_application::Result<CacheScope> {
		let keys = self.cache_salt.as_ref().ok_or_else(|| {
			aidash_application::Error::Invalid(
				"this node has no Cache Salt Key for Native Runs".into(),
			)
		})?;
		keys.scope(tenant, pin.map(|p| p.salt_version))
	}
}

pub(crate) fn model_call_scope(
	store: &Store,
	pin: Option<Pin>,
	tenant: &str,
) -> aidash_application::Result<Option<CacheScope>> {
	pin.filter(|p| p.features.model_calls)
		.map(|p| store.native_cache_scope(Some(p), tenant.to_owned()))
		.transpose()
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
			let previous = previous_or_gap(
				attempt.id,
				store.previous_request(
					scope,
					chain,
					attempt.id,
					UsagePurpose::Auxiliary,
					Some(attempt.purpose),
					memory_role,
				),
			)
			.await;
			observation.probe = Some(CacheProbe::new(cache, previous));
		}
		observation
	}

	pub(crate) async fn infer(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		scope: &TenancyScope,
		attempt: &mut Attempt,
		provider: &dyn aidash_application::ports::ModelProvider,
		mut request: ModelRequest,
	) -> aidash_application::Result<aidash_domain::provider::ModelResponse> {
		let mut retry = aidash_application::model_calls::PlanRetry::default();
		loop {
			let result = provider
				.infer_attempt(outside, request, self, &mut retry)
				.await;
			let Some(again) = retry.take() else {
				return result;
			};
			self.record(store, scope, None).await;
			attempt.retry(outside, store, scope).await?;
			*self = Self::new(store, scope, self.inner, attempt, &again, self.memory_role).await;
			request = again;
		}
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
		write_diagnostic(
			self.attempt,
			store.record_attempt_diagnostic(scope, self.chain, self.attempt, &diagnostic),
		)
		.await;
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
