//! Opaque authority scopes retain the adapter's transaction and RAII ownership.
use crate::{Result, authorization::execution::guard::AuthorizedRunTarget};
use aidash_domain::{
	Run, RunMetadata, external_agent::ExternalAgentSnapshot, registry::AgentConfig,
};
use async_trait::async_trait;
#[async_trait]
pub trait WorkerEntryRepository<S: Send>: Send + Sync {
	async fn receiver_lease(
		&self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
	) -> Result<Option<(S, AgentConfig)>>;
	async fn local_lease(
		&self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
		durable_audit: bool,
	) -> Result<Option<S>>;
	async fn authorize(
		&self,
		scope: &mut S,
		run: &RunMetadata,
		read_context: bool,
	) -> Result<AuthorizedRunTarget>;
	async fn scratch_space(&self, scope: &mut S, run: &Run) -> Result<uuid::Uuid>;
	async fn initialize(&self, scope: &S, run: &Run, agent: &AgentConfig) -> Result<()>;
	/// Initialize the Working Area of a direct External Agent seat Run (ADR 0252).
	async fn initialize_external(
		&self,
		_scope: &S,
		_run: &Run,
		_seat: &ExternalAgentSnapshot,
	) -> Result<()> {
		Ok(())
	}
	/// Initialize the receiving side of a Run executing for another Home (ADR 0139).
	async fn initialize_remote(&self, scope: &S, run: &Run, agent: &AgentConfig) -> Result<()>;
}
