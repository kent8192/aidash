//! Native ORM records are converted at the audit boundary without importing rows into business crates.
use crate::apps::{
	identity::models::AuthorizationCatalogHistory,
	registry::workbench::{
		models::{AgentDraft, AgentDraftRegistration, AgentTestSession},
		services::core::incident,
	},
};
use crate::{
	authorization::{Authorization, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::audit::{AuditRepository, AuditScope},
};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation},
	registry::{
		EntityRef,
		workbench::{
			Draft,
			audit::{CatalogChange, IncidentChange, Registration, TestRecord},
		},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) runtime: &'a Federation,
	pub(crate) actor: Actor,
}
struct Scope<'t> {
	tx: &'t mut crate::database::native::Transaction,
	actor: Actor,
}
#[async_trait]
impl AuditRepository for Repository<'_> {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn AuditScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.runtime.store.pool;
		let actor = self.actor.clone();
		Box::pin(async move {
			let tenancy = actor.tenancy()?;
			let checked = actor.checked_source(outside, pool).await?;
			pool.scoped_boxed(outside, &tenancy, move |tx, _within| {
				Box::pin(async move {
					tx.checked_actor = checked;
					let mut scope = Scope { tx, actor };
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
	async fn incidents(&self, outside: &mut OutsideTx, reference: &EntityRef) -> Result<Vec<Uuid>> {
		incident::Incidents {
			runtime: self.runtime.clone(),
		}
		.list(
			outside,
			self.actor.clone(),
			(reference.id.clone(), reference.version.clone()),
		)
		.await
		.map(|rows| rows.into_iter().map(|r| r.id).collect())
		.map_err(Into::into)
	}
	async fn incident_events(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
	) -> Result<Vec<IncidentChange>> {
		incident::read_events(outside, self.runtime, &self.actor, id, 100)
			.await
			.map(|rows| {
				rows.into_iter()
					.map(|r| IncidentChange {
						actor: r.actor,
						change: r.change,
						created_at: r.created_at,
					})
					.collect()
			})
			.map_err(Into::into)
	}
}
#[async_trait]
impl AuditScope for Scope<'_> {
	async fn require_inspection(&mut self, reference: &EntityRef) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::inspection::require(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			reference,
		)
		.await
	}
	async fn registrations(&mut self, reference: &EntityRef) -> Result<Vec<Registration>> {
		Ok(
			AgentDraftRegistration::for_agent(self.tx, &reference.id, &reference.version, 100)
				.await?
				.into_iter()
				.map(|r| Registration {
					draft_id: r.draft_id(),
					revision: r.revision,
					actor: r.actor,
					registered_at: r.registered_at,
				})
				.collect(),
		)
	}
	async fn draft(&mut self, id: Uuid) -> Result<Draft> {
		Ok(AgentDraft::read(self.tx, id, false).await?.into())
	}
	async fn authorize_draft(&mut self, draft: &Draft) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::authorize(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			draft,
			"agent_draft.read",
			true,
		)
		.await
	}
	async fn test_records(&mut self, draft: Uuid, revision: i64) -> Result<Vec<TestRecord>> {
		Ok(
			AgentTestSession::evidence_page(self.tx, draft, revision, 100)
				.await?
				.into_iter()
				.map(|r| TestRecord {
					id: r.id,
					status: r.status,
					usage: r.usage,
					created_at: r.created_at,
				})
				.collect(),
		)
	}
	async fn evaluate(&mut self, tenant: &str, input: &Evaluation) -> Result<Decision> {
		Authorization::evaluate_native(self.tx, tenant, input)
			.await
			.map_err(Into::into)
	}
	async fn catalog_history(
		&mut self,
		tenant: &str,
		reference: &EntityRef,
	) -> Result<Vec<CatalogChange>> {
		Ok(AuthorizationCatalogHistory::for_entry(
			self.tx,
			tenant,
			&reference.id,
			&reference.version,
		)
		.await?
		.into_iter()
		.map(|r| CatalogChange {
			node: aidash_domain::nodes::NodeName::parse(&r.node).expect("stored Node name"),
			revision: r.revision,
			enabled: r.enabled,
			actor: r.actor,
			created_at: r.created_at,
		})
		.collect())
	}
}
