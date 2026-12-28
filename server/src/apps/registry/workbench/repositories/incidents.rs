//! Native incident storage preserves update locks, atomic history and retention SKIP LOCKED batches.
use crate::apps::registry::workbench::models::{AgentIncident, AgentIncidentEvent, AgentTestLimit};
use crate::{
	authorization::{Authorization, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::incidents::{
		IncidentRepository, IncidentRetentionRepository, IncidentRetentionScope, IncidentScope,
	},
};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation},
	registry::{
		EntityRef, Entry,
		workbench::incident::{Incident, IncidentEvent},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) runtime: &'a Federation,
	pub(crate) actor: Actor,
}
pub(crate) struct RetentionRepository<'a> {
	pub(crate) pool: &'a crate::database::native::Pool,
}
struct Scope<'t> {
	tx: &'t mut crate::database::native::Transaction,
	actor: Actor,
	ceilings: aidash_domain::registry::workbench::sandbox::TestLimitCeilings,
}
impl IncidentRepository for Repository<'_> {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn IncidentScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.runtime.store.pool;
		let actor = self.actor.clone();
		let ceilings = self.runtime.store.test_limit_ceilings;
		Box::pin(async move {
			let tenancy = actor.tenancy()?;
			let checked = actor.checked_source(outside, pool).await?;
			pool.scoped_boxed(outside, &tenancy, move |tx, _within| {
				Box::pin(async move {
					tx.checked_actor = checked;
					let mut scope = Scope {
						tx,
						actor,
						ceilings,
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
}
#[async_trait]
impl IncidentScope for Scope<'_> {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	async fn lock_identity(&mut self) -> Result<()> {
		if let Actor::Subject(identity) = &self.actor {
			let policy = self.tx.pool().dashboard_policy();
			identity
				.lock_native(self.tx.checked_actor, self.tx, false, policy.as_ref())
				.await?;
		}
		Ok(())
	}
	async fn evaluate(&mut self, tenant: &str, input: &Evaluation) -> Result<Decision> {
		Authorization::evaluate_native(self.tx, tenant, input)
			.await
			.map_err(Into::into)
	}
	async fn require_inspection(&mut self, reference: &EntityRef) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::inspection::require(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			reference,
		)
		.await
	}
	async fn effective(&mut self, tenant: &str, reference: &EntityRef) -> Result<Entry> {
		crate::apps::registry::models::Definition::read_of(
			self.tx,
			tenant,
			&reference.id,
			&reference.version,
		)
		.await
		.map_err(Into::into)
	}
	async fn target_enabled(&mut self, tenant: &str, subject: &str) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::target_enabled(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			tenant,
			subject,
		)
		.await
	}
	async fn read(&mut self, id: Uuid, lock: bool) -> Result<Incident> {
		AgentIncident::read(self.tx, id, lock)
			.await
			.map_err(Into::into)
	}
	async fn page(
		&mut self,
		reference: &EntityRef,
		tenant: Option<&str>,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Incident>> {
		AgentIncident::page(self.tx, &reference.id, &reference.version, tenant, cursor)
			.await
			.map_err(Into::into)
	}
	async fn insert(&mut self, incident: &Incident) -> Result<()> {
		AgentIncident::insert(self.tx, incident)
			.await
			.map_err(Into::into)
	}
	async fn save(&mut self, incident: &Incident) -> Result<()> {
		AgentIncident::save(self.tx, incident)
			.await
			.map_err(Into::into)
	}
	async fn record_event(&mut self, id: Uuid, actor: &str, change: Value) -> Result<()> {
		AgentIncidentEvent::record(self.tx, id, actor, change)
			.await
			.map_err(Into::into)
	}
	async fn events(&mut self, id: Uuid, limit: usize) -> Result<Vec<IncidentEvent>> {
		AgentIncidentEvent::page(self.tx, id, limit)
			.await
			.map_err(Into::into)
	}
	async fn evidence_days(&mut self, tenant: &str) -> Result<i32> {
		Ok(AgentTestLimit::locked(self.tx, tenant)
			.await?
			.incident_evidence_days
			.min(self.ceilings.incident_evidence_days))
	}
}
impl IncidentRetentionRepository for RetentionRepository<'_> {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn IncidentRetentionScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = self.pool;
		Box::pin(async move {
			let scope = aidash_application::tenancy::TenancyScope::Deployment(
				aidash_application::tenancy::DeploymentScopeReason::Retention,
			);
			pool.scoped_boxed(outside, &scope, move |tx, _within| {
				Box::pin(async move {
					let mut scope = RetentionScope { tx };
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
}
/// Retention is Aidash's own work and acts for no actor.
struct RetentionScope<'t> {
	tx: &'t mut crate::database::native::Transaction,
}
#[async_trait]
impl IncidentRetentionScope for RetentionScope<'_> {
	async fn expired(&mut self) -> Result<Vec<Incident>> {
		AgentIncident::expired(self.tx).await.map_err(Into::into)
	}
	async fn discard(&mut self, id: Uuid, evidence: Value) -> Result<()> {
		AgentIncident::discard_evidence(self.tx, id, evidence)
			.await
			.map_err(Into::into)
	}
}
