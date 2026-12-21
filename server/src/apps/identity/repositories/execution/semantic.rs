//! Current worker authority retains the inherited source scope through dependency commit.
use crate::{
	Error, Result as NativeResult,
	apps::identity::services::access::Access,
	domain::{Run, Task},
	federation::Federation,
	registry::AgentConfig,
	store::Store,
};
use aidash_application::{
	Result,
	ports::semantic::run_context::{RunSemanticJournal, RunSemanticRepository, RunSemanticScope},
};
use aidash_domain::semantic::InputRead;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};
pub(crate) struct ContextRepository<'a> {
	pub(crate) store: &'a Store,
	pub(crate) remote: Option<&'a Federation>,
	pub(crate) access: &'a Arc<RwLock<Access>>,
	pub(crate) run: &'a Run,
	pub(crate) agent: &'a AgentConfig,
}
struct Scope<'a> {
	store: &'a Store,
	access: OwnedRwLockWriteGuard<Access>,
	run: &'a Run,
	agent: &'a AgentConfig,
}
#[async_trait]
impl RunSemanticRepository for ContextRepository<'_> {
	fn remote(&self) -> bool {
		self.remote.is_some()
	}
	async fn suspend(&self) -> Result<()> {
		let result: NativeResult<()> = async {
			let mut access = self.access.write().await;
			if access.tx.is_active() {
				access.suspend().await?;
			}
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn remote_context(
		&self,
		task: &Task,
		inputs: &[(InputRead, String)],
		query: &str,
		budget: usize,
	) -> Result<Option<Value>> {
		let federation = self.remote.ok_or(Error::Forbidden)?;
		let tenancy = self.access.read().await.tenancy()?;
		crate::apps::identity::services::peer::semantic::context(
			federation, self.run, &tenancy, task, inputs, query, budget,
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
		let was_active = self.access.tx.is_active();
		if was_active {
			self.access.suspend().await?;
		}
		let result: NativeResult<_> = async {
			let run_metadata = self.run.metadata();
			let access = crate::apps::identity::services::execution::access_for_run(
				self.store,
				&run_metadata,
				true,
			)
			.await?
			.ok_or(Error::Forbidden)?;
			let saved = crate::semantic::native_memory::SavedLease::from_lease(
				crate::semantic::service::Lease::Scoped(Box::new(access)),
			)
			.await?;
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
	async fn begin_dependencies(&mut self) -> Result<Box<dyn RunSemanticJournal + '_>> {
		Ok(Box::new(
			crate::apps::knowledge::repositories::run_context::Journal::begin(
				self.store,
				&self.access.tenancy()?,
				self.run.id,
			)
			.await?,
		))
	}
}
