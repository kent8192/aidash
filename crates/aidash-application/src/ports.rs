//! Ports describe atomic business operations, not database query syntax.
pub mod app_pods;
pub mod cache;
pub mod lineage;
pub mod reporting;
pub mod settlement;
use crate::tenancy::TenancyScope;
use crate::{OutsideTx, Result, authorization::Snapshot, outside_tx::Within};
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};

/// A repository callback returns only (). Take its typed value after the transaction commits.
struct ScopeValue<T> {
	value: Mutex<Option<T>>,
	poisoned: &'static str,
	missing: &'static str,
}

impl<T> ScopeValue<T> {
	fn new(poisoned: &'static str, missing: &'static str) -> Arc<Self> {
		Arc::new(Self {
			value: Mutex::new(None),
			poisoned,
			missing,
		})
	}

	fn store(&self, result: Result<T>) -> Result<()> {
		let value = result?;
		*self.value.lock().expect(self.poisoned) = Some(value);
		Ok(())
	}

	fn take(&self) -> Result<T> {
		self.value
			.lock()
			.expect(self.poisoned)
			.take()
			.ok_or_else(|| crate::Error::Internal(self.missing.into()))
	}
}

/// A transaction keeps policy locks until commit or rollback on drop.
/// Implementations must use the same transaction for the policy, its history,
/// and the decision audit. Cancellation must roll back uncommitted writes.
#[async_trait]
pub trait AuthorizationScope: Send {
	async fn load(&mut self, tenant: &str) -> Result<Snapshot>;
	async fn record_decision(
		&mut self,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()>;
}

/// A scoped transaction can replace policy; closure return commits or rolls back.
#[async_trait]
pub trait AuthorizationTransaction: AuthorizationScope {
	async fn replace(
		&mut self,
		tenant: &str,
		expected_revision: i64,
		bundle: &PolicyBundle,
		actor: &str,
	) -> Result<i64>;
}

/// Work that borrows one [`AuthorizationTransaction`] and leaves the transaction with its scope.
pub type AuthorizationTransactionWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn AuthorizationTransaction,
			Within<'s, 'o>,
		) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait AuthorizationStore: Send + Sync {
	fn with_transaction<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		scope: &'o TenancyScope,
		work: AuthorizationTransactionWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

#[async_trait]
pub trait ModelCatalog: Send + Sync {
	async fn models(&self) -> Result<Vec<aidash_domain::catalog::CatalogModel>>;
	/// What OpenRouter's ZDR list offers each model it names (#963). Empty
	/// when the list is unknown.
	async fn zero_data_retention(
		&self,
	) -> Result<std::collections::BTreeMap<String, aidash_domain::catalog::ZdrRoutes>> {
		Ok(Default::default())
	}
}

/// Sink receiving streamed request bytes for disk-backed Closing Extraction
/// capture (ADR 0246). Implementations never retain the request body in RAM.
pub trait RequestCaptureSink: Send {
	fn write_chunk(&mut self, bytes: &[u8]) -> Result<()>;
	fn finish(self: Box<Self>) -> Result<()>;
	fn abort(self: Box<Self>);
}

/// Receives sanitized Inference Progress while an adapter streams. `offer`
/// never blocks inference; implementations coalesce or drop under pressure.
pub trait InferenceProgressSink: Send + Sync {
	/// Present only for an instrumented Native inference.
	fn cache_probe(&self) -> Option<&cache::CacheProbe> {
		None
	}
	fn offer(&self, progress: aidash_domain::provider::progress::InferenceProgress);

	/// Optional capture of the body sent by the provider adapter. No transport
	/// headers other than the provider session identifier are included.
	fn offer_request(
		&self,
		_wire: aidash_domain::model::WireApi,
		_provider: &str,
		_body: &serde_json::Value,
		_session: Option<&str>,
	) {
	}
	/// Begin streaming a text-only Closing Extraction capture straight to disk
	/// (ADR 0246). Returns `None` when disabled or when the disk spool is full
	/// (spool exhaustion never fails ordinary inference).
	fn begin_request_capture(
		&self,
		_wire: aidash_domain::model::WireApi,
		_provider: &str,
		_session: Option<&str>,
		_content_length: u64,
	) -> Option<Box<dyn RequestCaptureSink>> {
		None
	}
	fn replay_request(
		&self,
		_wire: aidash_domain::model::WireApi,
		_provider: &str,
		_model: &str,
	) -> Result<Option<aidash_domain::memory::closing::ReplayRequest>> {
		Ok(None)
	}
	/// A complete request rebuilt from the retained Journal when the exact
	/// prefix record is gone. It is sent without a cache hit, so it carries no
	/// prompt-cache session.
	fn rebuilt_request(
		&self,
		_wire: aidash_domain::model::WireApi,
		_provider: &str,
		_model: &str,
	) -> Result<Option<aidash_domain::memory::closing::ReplayRequest>> {
		Ok(None)
	}
}

/// Sink for callers that do not display progress.
pub struct NoProgress;

impl InferenceProgressSink for NoProgress {
	fn offer(&self, _: aidash_domain::provider::progress::InferenceProgress) {}
}

/// One inference includes validation and the complete response body deadline.
/// Streaming adapters assemble and validate the complete response themselves and
/// offer only display data to `progress`; partial output never leaves the adapter
/// as a `ModelResponse`.
#[async_trait]
pub trait ModelProvider: Send + Sync {
	async fn infer(
		&self,
		outside: &mut crate::OutsideTx,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<aidash_domain::provider::ModelResponse>;

	/// Pass the provider's shared gate before anything about the call is
	/// recorded, so a refusal here leaves no Usage Record or Inference Attempt
	/// and spends no allowance (#1707). The grant waits in `retry` for
	/// [`Self::infer_attempt`]; dropping `retry` gives an unused grant back.
	async fn admit(
		&self,
		_outside: &mut crate::OutsideTx,
		_retry: &mut crate::model_calls::PlanRetry,
	) -> Result<()> {
		Ok(())
	}

	/// Issue at most one provider request for an admitted Inference Attempt.
	/// A refreshed Plan credential returns the unsatisfied request to the
	/// caller for a fresh admission after settling the refused attempt.
	async fn infer_attempt(
		&self,
		outside: &mut crate::OutsideTx,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
		_retry: &mut crate::model_calls::PlanRetry,
	) -> Result<aidash_domain::provider::ModelResponse> {
		self.infer(outside, request, progress).await
	}
}

/// Resolve a named credential at use time so rotation does not require a restart.
pub trait Credentials: Send + Sync {
	fn resolve(&self, reference: &str) -> Result<String>;
}

/// Return a complete observation; partial pages or partial resource lists fail.
#[async_trait]
pub trait DeploymentObserver: Send + Sync {
	async fn observe(&self) -> Result<aidash_domain::deployment::DeploymentInventory>;
}

/// Embedding output must match the approved model and vector dimensions.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
	async fn embed(
		&self,
		outside: &mut crate::OutsideTx,
		config: &aidash_domain::semantic::EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> Result<aidash_domain::semantic::Embedding>;
}

/// Physical vectors provide candidates, never authorization or source truth.
#[async_trait]
pub trait VectorIndex: Send + Sync {
	async fn ensure_collection(
		&self,
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
		dimensions: usize,
	) -> Result<()>;
	async fn upsert(
		&self,
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
		point: uuid::Uuid,
		vector: &[f32],
		payload: serde_json::Value,
	) -> Result<()>;
	async fn delete_point(
		&self,
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
		point: uuid::Uuid,
	) -> Result<()>;
	async fn delete_collection(
		&self,
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
	) -> Result<()>;
	async fn query(
		&self,
		outside: &mut crate::OutsideTx,
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
		vector: &[f32],
		filter: aidash_domain::semantic::VectorFilter<'_>,
		limit: usize,
	) -> Result<Vec<aidash_domain::semantic::Point>>;
	/// Whether every point in `ids` has a vector in `tenant`'s `collection`.
	async fn present(
		&self,
		outside: &mut crate::OutsideTx,
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
		tenant: &str,
		ids: &[uuid::Uuid],
	) -> Result<bool>;
}

/// Recovery updates must atomically retain the original worker lease fence,
/// revision check, typed state, audit event, and terminal-delivery outbox.
#[async_trait]
pub trait ExecutionRecoveryStore: Send + Sync {
	/// `None` excludes remote, service, maintenance, decision and Workbench Runs.
	async fn connection_wait_policy(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &aidash_domain::Run,
	) -> Result<Option<crate::connection_wait::Policy>> {
		Ok(None)
	}
	/// Whether the Run's Task belongs to the Task tree of a Work Queue item
	/// (#1403). Such a Run waits out a Throttle without spending an attempt.
	async fn work_queue_item(&self, _run: &aidash_domain::Run) -> Result<bool> {
		Ok(false)
	}
	async fn connection_request(
		&self,
		_outside: &mut crate::OutsideTx,
		_run: &aidash_domain::Run,
		_prompt: &str,
		_key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn leased_run(
		&self,
		outside: &mut crate::OutsideTx,
		token: uuid::Uuid,
	) -> Result<Option<aidash_domain::Run>>;
	async fn save(
		&self,
		run: &aidash_domain::Run,
		token: uuid::Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()>;
	/// Release the worker lease without changing the Run or emitting an event.
	async fn release_lease(&self, _run: &aidash_domain::Run, _token: uuid::Uuid) -> Result<()> {
		Ok(())
	}
	async fn pause(
		&self,
		run: &aidash_domain::Run,
		token: uuid::Uuid,
		reason: &str,
		event: crate::recovery::Pause,
		refusal: Option<&aidash_domain::tool::AuthorityRefusal>,
	) -> Result<()>;
	async fn pause_semantic(
		&self,
		run: &aidash_domain::Run,
		token: uuid::Uuid,
		reason: aidash_domain::semantic::Failure,
	) -> Result<()>;
	/// Pauses on a typed context-recovery failure and records it as the Run's
	/// `context_reason`, with the same visibility as any other execution pause.
	async fn pause_context(
		&self,
		run: &aidash_domain::Run,
		token: uuid::Uuid,
		reason: aidash_domain::context::recovery::Failure,
	) -> Result<()>;
}

pub mod execution;
pub mod journal_export;

pub mod events;

pub mod federation;
pub mod tools;

pub mod registry;

pub mod threads;

pub mod channels;

pub mod marketplace;

pub mod catalog;
pub mod catalog_mail;
pub mod catalog_review;
pub mod catalog_withdrawal;

pub mod generation;

pub mod memory;
pub mod nodes;
pub mod semantic;

pub mod authorization;

pub mod capabilities;

pub mod transactions;

pub mod activation;
pub mod bindings;
pub mod decision;
pub mod research;

pub mod accounts;
pub mod context_source;

pub mod blob_store;
pub mod oauth;
pub mod subnodes;
pub mod uploads;
