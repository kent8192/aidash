//! Registered definitions and private contents retain their native read authority.
use crate::federation::Federation;
use aidash_application::{
	OutsideTx, Result,
	ports::execution::headroom::{Definitions, PromptSources},
	registry::DefinitionValidation,
};
use aidash_domain::{
	Run, RunMetadata,
	registry::{Entry, bindings::BindingSnapshot},
	standing_instructions::StandingInstructions,
	tenancy::TenantName,
};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

/// The Binding closure `run` was admitted with.
fn binding_snapshot(run: &Run) -> Result<BindingSnapshot> {
	run.context
		.binding_snapshot
		.as_deref()
		.cloned()
		.ok_or_else(|| aidash_application::Error::Invalid("Run has no Binding snapshot".into()))
}

/// The Tenant and Node Instructions `run` pinned at claim (#1010).
fn pinned_instructions(run: &Run) -> StandingInstructions {
	run.context
		.standing_instructions
		.clone()
		.unwrap_or_default()
}

/// The reads of an admitted Run, each in a transaction of its own.
pub(crate) struct Context<'a> {
	federation: &'a Federation,
	/// The port reads through `&self`. One message is sized at a time, so
	/// this lock is never contended.
	outside: Mutex<&'a mut OutsideTx>,
}

impl<'a> Context<'a> {
	pub(crate) fn new(federation: &'a Federation, outside: &'a mut OutsideTx) -> Self {
		Self {
			federation,
			outside: Mutex::new(outside),
		}
	}

	async fn execution(&self, outside: &mut OutsideTx, id: Uuid) -> Result<Run> {
		let scope = self.federation.store.run_tenancy(outside, id).await?;
		Ok(self.federation.store.run(outside, &scope, id).await?)
	}

	async fn tenant(&self, outside: &mut OutsideTx, id: Uuid) -> Result<TenantName> {
		Ok(self.federation.store.run_tenant(outside, id).await?)
	}
}

#[async_trait]
impl Definitions for Context<'_> {
	fn node(&self) -> &str {
		self.federation.config.deployment.as_str()
	}
	async fn definition(&self, run: &RunMetadata, id: &str, version: &str) -> Result<Entry> {
		let mut outside = self.outside.lock().await;
		let tenant = self.tenant(&mut outside, run.id).await?;
		self.federation
			.registry
			.get_for_run(&mut outside, &tenant, run.clone(), id, version)
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl PromptSources for Context<'_> {
	async fn external_agent_seat(&self, run: &RunMetadata) -> Result<bool> {
		let mut outside = self.outside.lock().await;
		Ok(self
			.execution(&mut outside, run.id)
			.await?
			.context
			.is_external_agent_seat())
	}
	async fn snapshot(&self, run: &RunMetadata) -> Result<BindingSnapshot> {
		let mut outside = self.outside.lock().await;
		binding_snapshot(&self.execution(&mut outside, run.id).await?)
	}
	async fn documents(
		&self,
		run: &RunMetadata,
		sources: &[Entry],
		budget: &aidash_domain::registry::knowledge::delivery::Budget,
	) -> Result<Value> {
		let mut outside = self.outside.lock().await;
		let tenant = self.tenant(&mut outside, run.id).await?;
		self.federation
			.registry
			.deliver_documents(&mut outside, &tenant, sources, budget)
			.await
			.map_err(Into::into)
	}
	fn validation(&self) -> DefinitionValidation {
		crate::bootstrap::registry_validation_for(&self.federation.store)
	}
	async fn standing_instructions(&self, run: &RunMetadata) -> Result<StandingInstructions> {
		let mut outside = self.outside.lock().await;
		Ok(pinned_instructions(
			&self.execution(&mut outside, run.id).await?,
		))
	}
	async fn pinned_headroom(&self, run: Uuid) -> Result<usize> {
		let mut outside = self.outside.lock().await;
		aidash_application::capabilities::skills::context_headroom_reserve(
			&mut crate::bootstrap::skill_headroom(&self.federation.store, &mut outside),
			run,
		)
		.await
	}
}

/// The same reads on a transaction the caller keeps open. The receiving Run
/// may exist only there, and a nested transaction is refused (ADR 0260,
/// #2015). None of them locks a row, so they fit before the inbox lock.
pub(crate) struct Borrowed<'a> {
	federation: &'a Federation,
	run: &'a Run,
	/// The port reads through `&self`. One message is sized at a time, so
	/// this lock is never contended.
	tx: Mutex<&'a mut dyn TransactionExecutor>,
}

impl<'a> Borrowed<'a> {
	pub(crate) fn new(
		federation: &'a Federation,
		run: &'a Run,
		tx: &'a mut dyn TransactionExecutor,
	) -> Self {
		Self {
			federation,
			run,
			tx: Mutex::new(tx),
		}
	}
}

#[async_trait]
impl PromptSources for Borrowed<'_> {
	async fn external_agent_seat(&self, _: &RunMetadata) -> Result<bool> {
		Ok(self.run.context.is_external_agent_seat())
	}
	async fn snapshot(&self, _: &RunMetadata) -> Result<BindingSnapshot> {
		binding_snapshot(self.run)
	}
	async fn documents(
		&self,
		_: &RunMetadata,
		sources: &[Entry],
		budget: &aidash_domain::registry::knowledge::delivery::Budget,
	) -> Result<Value> {
		let mut tx = self.tx.lock().await;
		aidash_application::registry::personal::deliver(
			&mut crate::apps::registry::repositories::sql::KnowledgeScope(&mut **tx),
			sources,
			budget,
		)
		.await
	}
	fn validation(&self) -> DefinitionValidation {
		crate::bootstrap::registry_validation_for(&self.federation.store)
	}
	async fn standing_instructions(&self, _: &RunMetadata) -> Result<StandingInstructions> {
		Ok(pinned_instructions(self.run))
	}
	async fn pinned_headroom(&self, run: Uuid) -> Result<usize> {
		let mut tx = self.tx.lock().await;
		aidash_application::capabilities::skills::context_headroom_reserve(
			&mut crate::apps::execution::repositories::skills::BorrowedHeadroom(&mut **tx),
			run,
		)
		.await
	}
}
