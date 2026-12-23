//! Current worker authority retains the inherited source scope through dependency commit.
use crate::{
	Error, Result as NativeResult,
	apps::identity::services::execution::AuthoritySlot,
	domain::{Run, Task},
	federation::Federation,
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
use std::sync::Arc;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};
pub(crate) struct ContextRepository<'a> {
	pub(crate) store: &'a Store,
	pub(crate) remote: Option<&'a Federation>,
	pub(crate) access: &'a Arc<RwLock<AuthoritySlot>>,
	pub(crate) run: &'a Run,
	pub(crate) agent: &'a AgentConfig,
}
struct Scope<'a> {
	store: &'a Store,
	access: OwnedRwLockWriteGuard<AuthoritySlot>,
	run: &'a Run,
	agent: &'a AgentConfig,
}
#[async_trait]
impl RunSemanticRepository for ContextRepository<'_> {
	fn remote(&self) -> bool {
		self.remote.is_some()
	}
	async fn remote_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: &Task,
		inputs: &[(InputRead, String)],
		query: &str,
		budget: usize,
	) -> Result<Option<Value>> {
		let federation = self.remote.ok_or_else(|| {
			Error::Internal("remote semantic context was asked for a Run that is not remote".into())
		})?;
		let tenancy = {
			let mut slot = self.access.write().await;
			let tenancy = slot.tenancy()?;
			slot.release().await?;
			tenancy
		};
		crate::apps::identity::services::peer::semantic::context(
			outside, federation, self.run, &tenancy, task, inputs, query, budget,
		)
		.await
		.map_err(Into::into)
	}
	async fn refresh_remote(&self) -> Result<()> {
		aidash_application::authorization::tools::refresh(&crate::bootstrap::agent_tool_repository(
			self.remote,
			self.access,
			self.run,
		))
		.await
	}
	async fn local_scope(&self) -> Result<Box<dyn RunSemanticScope + '_>> {
		Ok(Box::new(Scope {
			store: self.store,
			access: self.access.clone().write_owned().await,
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
		let was_active = self.access.release().await?;
		let result: NativeResult<_> = async {
			let run_metadata = self.run.metadata();
			let access = crate::apps::identity::services::execution::required_access_for_run(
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
		if was_active {
			crate::apps::identity::services::execution::restore_outer(
				&mut self.access,
				self.store,
				self.run,
				result,
			)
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
		if !self.access.is_active() {
			return run_context::record_dependencies(
				outside,
				self.store,
				&self.access.tenancy()?,
				self.run.id,
				entries,
			)
			.await;
		}
		// The step already holds a transaction, so the journal goes into that one
		// instead of a second connection beside it (ADR 0219). Its commit has to
		// come before the model reads the entries, so the authority starts over.
		let journaled: NativeResult<()> = async {
			let access = self.access.active_mut()?;
			run_context::journal(access.tx.native_mut(), self.run.id, entries).await
		}
		.await;
		let journaled = match journaled {
			Ok(()) => self.access.release().await.map(|_| ()),
			Err(error) => {
				self.access.discard().await;
				Err(error)
			}
		};
		crate::apps::identity::services::execution::restore_outer(
			&mut self.access,
			self.store,
			self.run,
			journaled,
		)
		.await
		.map_err(Into::into)
	}
}
