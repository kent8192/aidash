//! Ports describe atomic business operations, not database query syntax.
use crate::tenancy::TenancyScope;
use crate::{Result, authorization::Snapshot};
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle};
use async_trait::async_trait;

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

/// An owned transaction can replace policy and commit; borrowed scopes cannot.
#[async_trait]
pub trait AuthorizationTransaction: AuthorizationScope {
	async fn replace(
		&mut self,
		tenant: &str,
		expected_revision: i64,
		bundle: &PolicyBundle,
		actor: &str,
	) -> Result<i64>;
	async fn commit(self: Box<Self>) -> Result<()>;
}

#[async_trait]
pub trait AuthorizationStore: Send + Sync {
	async fn begin(&self, scope: &TenancyScope) -> Result<Box<dyn AuthorizationTransaction>>;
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

/// Receives sanitized Inference Progress while an adapter streams. `offer`
/// never blocks inference; implementations coalesce or drop under pressure.
pub trait InferenceProgressSink: Send + Sync {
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

/// Pre-dispatch admission permit returned by [`ModelProvider::admit`].
/// Holds any dependency-outage lease acquired before durable dispatch state is
/// written; callers that abort before [`Self::infer`] must invoke
/// [`Self::release`].
#[async_trait]
pub trait AdmittedInference: Send {
	async fn infer(
		self: Box<Self>,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<aidash_domain::provider::ModelResponse>;

	/// Release any held pre-dispatch admission lease when the caller aborts
	/// before calling [`Self::infer`].
	async fn release(self: Box<Self>) {}
}

struct DirectInference<'a, P: ?Sized>(&'a P);

#[async_trait]
impl<P: ModelProvider + ?Sized> AdmittedInference for DirectInference<'_, P> {
	async fn infer(
		self: Box<Self>,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<aidash_domain::provider::ModelResponse> {
		self.0.infer(request, progress).await
	}
}

/// One inference includes validation and the complete response body deadline.
/// Streaming adapters assemble and validate the complete response themselves and
/// offer only display data to `progress`; partial output never leaves the adapter
/// as a `ModelResponse`.
#[async_trait]
pub trait ModelProvider: Send + Sync {
	/// Acquire any pre-dispatch admission permit (such as a shared dependency
	/// outage gate lease) before recording durable dispatch state or contacting
	/// the provider.
	async fn admit(&self) -> Result<Box<dyn AdmittedInference + '_>> {
		Ok(Box::new(DirectInference(self)))
	}

	async fn infer(
		&self,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<aidash_domain::provider::ModelResponse>;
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
		config: &aidash_domain::semantic::VectorConfig,
		collection: &str,
		vector: &[f32],
		filter: aidash_domain::semantic::VectorFilter<'_>,
		limit: usize,
	) -> Result<Vec<aidash_domain::semantic::Point>>;
	/// Whether every point in `ids` has a vector in `tenant`'s `collection`.
	async fn present(
		&self,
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
		_run: &aidash_domain::Run,
	) -> Result<Option<crate::connection_wait::Policy>> {
		Ok(None)
	}
	async fn connection_request(
		&self,
		_run: &aidash_domain::Run,
		_prompt: &str,
		_key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		Err(crate::Error::Forbidden)
	}
	async fn leased_run(&self, token: uuid::Uuid) -> Result<Option<aidash_domain::Run>>;
	async fn save(&self, run: &aidash_domain::Run, token: uuid::Uuid, event: &str) -> Result<()>;
	async fn pause(
		&self,
		run: &aidash_domain::Run,
		token: uuid::Uuid,
		reason: &str,
		event: &str,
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

pub mod graph;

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
