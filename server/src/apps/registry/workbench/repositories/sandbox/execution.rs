//! Current inference authority and running-only progress/finalization keep their original transactions.
use super::{Repository, Scope};
use crate::apps::registry::workbench::models::AgentTestSession;
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::sandbox::execution::{ExecutionRepository, ExecutionScope},
};
use aidash_domain::registry::{
	Entry,
	workbench::{
		Draft,
		sandbox::{TestOutcome, TestSession},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::marker::PhantomData;
use uuid::Uuid;
#[async_trait]
impl ExecutionRepository for Repository {
	fn with_execution<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn ExecutionScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.store.pool;
		let actor = self.actor.clone();
		let tenant_actions = self.tenant_actions.clone();
		let node_id = self.node_id.clone();
		let ceilings = self.store.test_limit_ceilings;
		let tenant_secrets = self.store.tenant_secrets.clone();
		let capabilities = self.store.capabilities.clone();
		Box::pin(async move {
			let tenancy = actor.tenancy()?;
			let checked = actor.checked_source(outside, pool).await?;
			pool.scoped_boxed(outside, &tenancy, move |tx, _within| {
				Box::pin(async move {
					tx.checked_actor = checked;
					let mut scope = Scope {
						tx,
						actor,
						tenant_actions,
						node_id,
						ceilings,
						tenant_secrets,
						capabilities,
					};
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
	async fn read_session(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<TestSession> {
		self.store
			.pool
			.atomic_with(outside, &self.actor.tenancy()?, async |tx| {
				AgentTestSession::read(tx, id, false).await
			})
			.await
			.map_err(Into::into)
	}
	async fn progress(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		conversation: Value,
		calls: Value,
		usage: Value,
	) -> Result<()> {
		self.store
			.pool
			.atomic_with(outside, &self.actor.tenancy()?, async |tx| {
				AgentTestSession::progress(tx, id, conversation, calls, usage).await
			})
			.await
			.map_err(Into::into)
	}
	async fn finish(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		outcome: &TestOutcome,
	) -> Result<()> {
		self.store
			.pool
			.atomic_with(outside, &self.actor.tenancy()?, async |tx| {
				AgentTestSession::finish(
					tx,
					id,
					&outcome.status,
					outcome.conversation.clone(),
					outcome.tool_calls.clone(),
					outcome.usage.clone(),
					outcome.error.clone(),
				)
				.await
			})
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl ExecutionScope for Scope<'_> {
	async fn bindings(
		&mut self,
		draft: &Draft,
		entry: &Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let mut lookup = super::super::authority::Scope {
			policy: self.tx.pool().dashboard_policy(),
			tx: self.tx,
			actor: &self.actor,
		};
		let source = if draft
			.documents
			.as_array()
			.is_some_and(|docs| !docs.is_empty())
		{
			let mut raw: Entry = serde_json::from_value(draft.entry.clone())?;
			Some(aidash_application::registry::bindings::private::attach(
				&mut raw,
				&self.node_id,
				&draft.documents,
			)?)
		} else {
			None
		};
		let definitions: &mut dyn aidash_application::ports::registry::DefinitionLookup =
			if let Some(source) = &source {
				&mut aidash_application::registry::bindings::private::Preview {
					scope: &mut lookup,
					source,
				}
			} else {
				&mut lookup
			};
		aidash_application::registry::bindings::resolve(
			&mut aidash_application::registry::bindings::catalog::LookupCatalog {
				definitions,
				node: &self.node_id,
			},
			&crate::bootstrap::registry_validation(),
			aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: self.node_id.clone(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			},
			entry,
			false,
		)
		.await
	}

	async fn validate_content(&mut self, draft: &Draft) -> Result<Entry> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::validate_content(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			&crate::bootstrap::registry_validation(),
			draft,
			&self.node_id,
		)
		.await
	}
}
