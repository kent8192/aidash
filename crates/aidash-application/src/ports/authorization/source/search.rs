//! Home disclosure composes current authority, durable journal and admitted provider effects.
use crate::{
	Result,
	ports::{
		EmbeddingProvider, VectorIndex,
		generation::dispatch::{GenerationDispatchRepository, GenerationDispatchSettlement},
		semantic::remote_journal::JournalRepository,
	},
	semantic::retrieval::PreparedSearch,
};
use aidash_domain::{
	Message, Task,
	federation::execution::{Description, home::HomeBinding},
	generation::{
		dispatch::Input,
		remote::{Reserved, Usage},
	},
	registry::AgentConfig,
	semantic::{
		indexing::IndexingSpec,
		remote::{Operation, Receipt},
		results::SearchResult,
		retrieval::Search,
	},
};
use async_trait::async_trait;
use uuid::Uuid;
#[async_trait]
pub trait SemanticSearchScope: Send {
	async fn admission_binding(&mut self, grant: Uuid) -> Result<Option<HomeBinding>>;
	/// Select worker audit context and the grant for all inherited source reads.
	fn disclosure_mode(&mut self, grant: Uuid) -> Result<()>;
	async fn disclosure_task(&mut self, task: Uuid) -> Result<Task>;
	async fn input_message(&mut self, thread: Uuid, message: Uuid) -> Result<Message>;
	/// Retain the shared index lock, decoding native configuration defaults.
	async fn index_spec(&mut self, thread: Uuid) -> Result<IndexingSpec>;
	/// The current corpus digest of the Description's Thread and, with
	/// native memory, of the Home participant's banks, read through this
	/// scope's own lease transaction.
	async fn corpus_digest(&mut self, description: &Description) -> Result<String>;
	async fn prepare_search(
		&mut self,
		thread: Uuid,
		input: &Search,
		controls: &AgentConfig,
	) -> Result<PreparedSearch>;
	async fn reserve_home(&mut self, usage: &Usage) -> Result<Vec<Reserved>>;
	async fn finish_search(
		&mut self,
		prepared: PreparedSearch,
		vector: &[f32],
	) -> Result<SearchResult>;
	async fn native_stamp(
		&mut self,
		binding: &aidash_domain::semantic::remote::Binding,
	) -> Result<Option<String>> {
		if binding.native().is_some() {
			return Err(crate::Error::RemoteSemantic(
				aidash_domain::semantic::Failure::Configuration,
			));
		}
		Ok(None)
	}
	/// Finish the original credential transaction and durable audit before a fresh authority lease.
	async fn finish(self, result: Result<Receipt>) -> Result<Receipt>;
	/// Commit and release a short Read phase before external provider I/O (ADR 0234).
	async fn finish_phase<T: Send>(self, result: Result<T>) -> Result<T>;
}
#[async_trait]
pub trait SemanticSearchRepository: Send + Sync {
	type Scope<'a>: SemanticSearchScope + 'a
	where
		Self: 'a;
	fn home_node_id(&self) -> &str;
	/// The address of the Home Node the search arrived at.
	fn home_address(&self) -> &str;
	fn journal(&self) -> &dyn JournalRepository;
	fn dispatch(&self) -> &dyn GenerationDispatchRepository;
	fn settlement(&self) -> &dyn GenerationDispatchSettlement;
	/// The Home's embedding provider for `tenant`'s required-Home search. A
	/// Provider Credential source resolves through that Tenant's current binding
	/// as memory-retrieval maintenance; the Home makes the call (ADR 0006).
	fn embedding(&self, tenant: &str) -> Box<dyn EmbeddingProvider + '_>;
	fn vector(&self) -> &dyn VectorIndex;
	/// Reconstruct current original-credential authority and retain all source
	/// locks for the lifetime of the returned scope.
	async fn description<'a>(
		&'a self,
		outside: &'a mut crate::OutsideTx,
		node: &str,
		grant: Uuid,
	) -> Result<(Self::Scope<'a>, Description)>;
	/// Recall native Home memory outside any database transaction (ADR 0234).
	/// `cycle` is the claimed attempt's Retry Cycle (ADR 0057).
	#[allow(clippy::too_many_arguments)]
	async fn native_context(
		&self,
		_outside: &mut crate::OutsideTx,
		_node: &str,
		_grant: Uuid,
		binding: &aidash_domain::semantic::remote::Binding,
		_operation: &Operation,
		_cycle: i32,
		_budget: usize,
	) -> Result<Option<aidash_domain::semantic::remote::NativeContext>> {
		if binding.native().is_some() {
			return Err(crate::Error::RemoteSemantic(
				aidash_domain::semantic::Failure::Configuration,
			));
		}
		Ok(None)
	}
	/// Preserve the current peer check and typed bounded response under the same source lease.
	async fn verify_operation(&self, node: &str, operation: &Operation) -> Result<bool>;
	async fn receiver_reservations(&self, node: &str, input: &Input) -> Result<Vec<Reserved>>;
}
