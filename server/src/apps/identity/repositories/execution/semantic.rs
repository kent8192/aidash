//! Current worker authority retains the inherited source scope through dependency commit.
use crate::{
	Error, Result as NativeResult,
	apps::identity::services::execution::WorkerAuthority,
	domain::{Run, Task},
	registry::AgentConfig,
	store::Store,
};
use aidash_application::{
	Result,
	ports::semantic::run_context::{RunSemanticRepository, RunSemanticScope},
};
use aidash_domain::semantic::InputRead;
use async_trait::async_trait;
use serde_json::Value;
pub(crate) struct ContextRepository<'a> {
	pub(crate) store: &'a Store,
	pub(crate) authority: &'a WorkerAuthority,
	pub(crate) run: &'a Run,
	pub(crate) agent: &'a AgentConfig,
}
struct Scope<'a> {
	store: &'a Store,
	authority: &'a WorkerAuthority,
	run: &'a Run,
	agent: &'a AgentConfig,
}
#[async_trait]
impl RunSemanticRepository for ContextRepository<'_> {
	fn remote(&self) -> bool {
		self.authority.remote().is_some()
	}
	async fn remote_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: &Task,
		inputs: &[(InputRead, String)],
		query: &str,
		budget: usize,
	) -> Result<Option<Value>> {
		let federation = self.authority.remote().ok_or_else(|| {
			Error::Internal("remote semantic context was asked for a Run that is not remote".into())
		})?;
		let tenancy = self.authority.tenancy().await?;
		self.authority.release().await?;
		crate::apps::identity::services::peer::semantic::context(
			outside, federation, self.run, &tenancy, task, inputs, query, budget,
		)
		.await
		.map_err(Into::into)
	}
	async fn refresh_remote(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.authority
			.refresh_remote(outside)
			.await
			.map_err(Into::into)
	}
	async fn local_scope(&self) -> Result<Box<dyn RunSemanticScope + '_>> {
		Ok(Box::new(Scope {
			store: self.store,
			authority: self.authority,
			run: self.run,
			agent: self.agent,
		}))
	}
}
#[async_trait]
impl RunSemanticScope for Scope<'_> {
	async fn retrieve(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		query: &str,
		budget: usize,
		partial: bool,
	) -> Result<aidash_application::semantic::retrieval::ThreadContext> {
		let held = self.authority.release().await?;
		let result: NativeResult<_> = async {
			let run_metadata = self.run.metadata();
			let access = crate::apps::identity::services::execution::required_access_for_run(
				outside,
				self.store,
				&run_metadata,
				true,
			)
			.await?;
			let saved = crate::semantic::native_memory::SavedLease::from_access(access).await?;
			crate::semantic::service::context_in(
				self.store, outside, &saved, self.run, query, budget, self.agent, partial,
			)
			.await
		}
		.await;
		if held {
			self.authority
				.restored(outside, held, result)
				.await
				.map_err(Into::into)
		} else {
			result.map_err(Into::into)
		}
	}
	async fn record_dependencies(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		entries: &[(uuid::Uuid, i64)],
	) -> Result<()> {
		use crate::apps::knowledge::repositories::run_context;
		if entries.is_empty() {
			return Ok(());
		}
		let mut lease = self.authority.exclusive().await;
		if !lease.is_held() {
			return run_context::record_dependencies(
				outside,
				self.store,
				&lease.identity().tenancy()?,
				self.run.id,
				entries,
			)
			.await;
		}
		// The step already holds a transaction, so the journal goes into that one
		// instead of a second connection beside it (ADR 0219). Its commit has to
		// come before the model reads the entries, so the authority starts over.
		let journaled: NativeResult<()> = async {
			let access = lease.access_mut()?;
			run_context::journal(access.tx.native_mut(), self.run.id, entries).await
		}
		.await;
		let journaled = match journaled {
			Ok(()) => lease.release().await.map(|_| ()),
			Err(error) => Err(lease.discard(error).await),
		};
		self.authority
			.restore(outside, &mut lease, journaled)
			.await
			.map_err(Into::into)
	}
}
