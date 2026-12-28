//! Inspection uses one native audit allocation for usage and contained resource checks.
use crate::apps::{
	execution::models::Run,
	registry::workbench::models::{AgentDraft, AgentDraftRegistration, AgentTestSession},
	workspaces::models::Thread,
};
use crate::{
	authorization::{access::NativeAccess, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::inspection::{InspectionRepository, InspectionScope},
};
use aidash_domain::{
	RunMetadata,
	identity::Principal,
	policy::Resource,
	registry::{
		EntityRef, Entry,
		workbench::{Draft, audit::Registration, inspection::TestObservation},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use reinhardt::db::backends::TransactionExecutor;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) runtime: &'a Federation,
	pub(crate) actor: Actor,
}
struct Scope<'a> {
	policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
	// Opening another audited transaction while this lease is live would wait on its own advisory lock.
	lease: &'a mut NativeAccess,
	actor: Actor,
}
impl Scope<'_> {
	fn tx(&mut self) -> &mut dyn TransactionExecutor {
		self.lease.tx.native_mut()
	}
}
impl InspectionRepository for Repository<'_> {
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn InspectionScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let store = &self.runtime.store;
		let policy = self.runtime.config.dashboard_policy();
		let actor = self.actor.clone();
		Box::pin(async move {
			// Agent versions are Tenant content: only a Subject inspects them (#484).
			let Actor::Subject(identity) = actor.clone() else {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			};
			let checked = actor.checked_source(outside, &store.pool).await?;
			NativeAccess::scoped_boxed_ordinary(outside, store, &identity, move |lease, _within| {
				Box::pin(async move {
					lease.tx.checked_actor = checked;
					let mut scope = Scope {
						policy,
						lease,
						actor,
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
impl InspectionScope for Scope<'_> {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	async fn require_inspection(&mut self, reference: &EntityRef) -> Result<()> {
		let actor = self.actor.clone();
		let policy = self.policy.clone();
		aidash_application::registry::workbench::inspection::require(
			&mut crate::bootstrap::draft_authority_scope(
				self.lease.tx.native_mut(),
				&actor,
				policy,
			),
			reference,
		)
		.await
	}
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry> {
		let entry = crate::apps::registry::services::admission::definition(
			self.tx(),
			&reference.id,
			&reference.version,
		)
		.await
		.map_err(aidash_application::Error::from)?;
		if entry.installation.is_some() {
			crate::apps::identity::services::catalog::entry(self.lease, reference, "registry.read")
				.await?;
		}
		Ok(entry)
	}
	async fn agent_runs(
		&mut self,
		reference: &EntityRef,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<RunMetadata>> {
		Run::agent_page(self.tx(), &reference.id, &reference.version, cursor)
			.await
			.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.lease.thread(id).await.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.lease
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn run_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		self.lease
			.run_visible(run.clone())
			.await
			.map_err(Into::into)
	}
	async fn thread_title(&mut self, id: Uuid) -> Result<Option<String>> {
		Thread::title_in(self.tx(), id).await.map_err(Into::into)
	}
	async fn registrations(&mut self, reference: &EntityRef) -> Result<Vec<Registration>> {
		Ok(
			AgentDraftRegistration::for_agent(self.tx(), &reference.id, &reference.version, 1)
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
		Ok(AgentDraft::read(self.tx(), id, false).await?.into())
	}
	async fn authorize_draft(&mut self, draft: &Draft) -> Result<()> {
		let actor = self.actor.clone();
		let policy = self.policy.clone();
		aidash_application::registry::workbench::authorize(
			&mut crate::bootstrap::draft_authority_scope(
				self.lease.tx.native_mut(),
				&actor,
				policy,
			),
			draft,
			"agent_draft.read",
			true,
		)
		.await
	}
	async fn test_observations(
		&mut self,
		draft: Uuid,
		revision: i64,
	) -> Result<Vec<TestObservation>> {
		Ok(
			AgentTestSession::evidence_page(self.tx(), draft, revision, 101)
				.await?
				.into_iter()
				.map(|r| TestObservation {
					id: r.id,
					status: r.status,
					scenario: r.scenario,
					usage: r.usage,
					created_at: r.created_at,
					expires_at: r.expires_at,
					expired_at: r.expired_at,
				})
				.collect(),
		)
	}
}
