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
		self.with_session_scope(outside, move |scope, within| work(scope, within))
	}
	async fn read_session(&self, id: Uuid) -> Result<TestSession> {
		self.store
			.pool
			.atomic(&self.actor.tenancy()?, async |tx| {
				AgentTestSession::read(tx, id, false).await
			})
			.await
			.map_err(Into::into)
	}
	async fn progress(
		&self,
		id: Uuid,
		conversation: Value,
		calls: Value,
		usage: Value,
	) -> Result<()> {
		self.store
			.pool
			.atomic(&self.actor.tenancy()?, async |tx| {
				AgentTestSession::progress(tx, id, conversation, calls, usage).await
			})
			.await
			.map_err(Into::into)
	}
	async fn finish(&self, id: Uuid, outcome: &TestOutcome) -> Result<()> {
		self.store
			.pool
			.atomic(&self.actor.tenancy()?, async |tx| {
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
