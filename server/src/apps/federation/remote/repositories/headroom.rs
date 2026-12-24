//! Registered definitions and private contents retain their native read authority.
use crate::federation::Federation;
use aidash_application::{
	Result,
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
use std::borrow::Cow;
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

pub(crate) struct Context<'a>(
	pub(crate) &'a Federation,
	pub(crate) Option<(&'a Run, &'a TenantName)>,
);

impl Context<'_> {
	async fn execution(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Cow<'_, Run>> {
		if let Some((run, _)) = self.1 {
			return Ok(Cow::Borrowed(run));
		}
		Ok(Cow::Owned(
			self.0
				.store
				.run(&self.0.store.run_tenancy(outside, id).await?, id)
				.await?,
		))
	}

	async fn tenant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Cow<'_, TenantName>> {
		if let Some((_, tenant)) = self.1 {
			return Ok(Cow::Borrowed(tenant));
		}
		Ok(Cow::Owned(self.0.store.run_tenant(outside, id).await?))
	}
}

#[async_trait]
impl Definitions for Context<'_> {
	fn node(&self) -> &str {
		self.0.config.deployment.as_str()
	}
	async fn definition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
		id: &str,
		version: &str,
	) -> Result<Entry> {
		let tenant = self.tenant(outside, run.id).await?;
		self.0
			.registry
			.get_for_run(outside, &tenant, run.clone(), id, version)
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl PromptSources for Context<'_> {
	async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<BindingSnapshot> {
		binding_snapshot(&*self.execution(outside, run.id).await?)
	}
	async fn documents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
		sources: &[Entry],
		budget: &aidash_domain::registry::knowledge::delivery::Budget,
	) -> Result<Value> {
		let tenant = self.tenant(outside, run.id).await?;
		self.0
			.registry
			.deliver_documents(outside, &tenant, sources, budget)
			.await
			.map_err(Into::into)
	}
	fn validation(&self) -> DefinitionValidation {
		crate::bootstrap::registry_validation_for(&self.0.store)
	}
	async fn standing_instructions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<StandingInstructions> {
		Ok(pinned_instructions(
			&*self.execution(outside, run.id).await?,
		))
	}
	async fn pinned_headroom(&self, run: Uuid) -> Result<usize> {
		if self.1.is_some() {
			// The new execution is still in its admission transaction.
			return Ok(0);
		}
		aidash_application::capabilities::skills::context_headroom_reserve(
			&mut crate::bootstrap::skill_headroom(&self.0.store),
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
	async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		_: &RunMetadata,
	) -> Result<BindingSnapshot> {
		binding_snapshot(self.run)
	}
	async fn documents(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn standing_instructions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		_: &RunMetadata,
	) -> Result<StandingInstructions> {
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
