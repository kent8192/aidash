//! Native sandbox management retains current identity, tenant limits and atomic stop predicates.
use crate::apps::registry::workbench::models::{AgentDraft, AgentTestLimit, AgentTestSession};
use crate::{authorization::identity::Actor, store::Store};
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::{
		DraftAuthority,
		sandbox::{Approver, SandboxRepository, SandboxScope},
	},
};
use aidash_domain::{
	identity::Principal,
	policy::PolicyBundle,
	registry::workbench::{
		Draft,
		sandbox::{TestLimitCeilings, TestLimits, TestSession},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Repository {
	pub(crate) store: Store,
	pub(crate) node_id: String,
	pub(crate) actor: Actor,
	/// Shared with every scope, so the caller audits a denial after the scope's
	/// transaction has rolled back.
	pub(crate) tenant_actions: super::authority::TenantActions,
}
struct Scope<'t> {
	node_id: String,
	tx: &'t mut crate::database::native::Transaction,
	actor: Actor,
	tenant_actions: super::authority::TenantActions,
	ceilings: TestLimitCeilings,
	/// Resolves the Tenant Secret a real-tool rule names at dispatch.
	tenant_secrets: Option<std::sync::Arc<aidash_application::tenant_secrets::Service>>,
	/// Which outbound origins this Deployment admits, for a test approval.
	capabilities: crate::capabilities::Runtime,
}
#[async_trait]
impl SandboxRepository for Repository {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	fn ceilings(&self) -> TestLimitCeilings {
		self.store.test_limit_ceilings
	}
	fn validate_limit_fields(&self, limits: &TestLimits) -> Result<()> {
		let native: crate::apps::registry::workbench::serializers::test::TestLimits =
			limits.clone().into();
		crate::http::validate(&native).map_err(Into::into)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SandboxScope,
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
	async fn purge(&self, outside: &mut aidash_application::OutsideTx) -> Result<u64> {
		crate::apps::registry::workbench::services::test::purge_expired(outside, &self.store.pool)
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl SandboxScope for Scope<'_> {
	async fn draft(&mut self, id: Uuid, lock: bool) -> Result<Draft> {
		// The policy, credential and browser session before the draft row, the
		// order an edit of the same draft takes (ADR 0256).
		if lock {
			let policy = self.tx.pool().dashboard_policy();
			crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy)
				.lock_identity()
				.await?;
		}
		Ok(AgentDraft::read(self.tx, id, lock).await?.into())
	}
	async fn authorize_draft(&mut self, draft: &Draft, action: &str, shares: bool) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::authorize(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			draft,
			action,
			shares,
		)
		.await
	}
	async fn authorize_tenant(&mut self, tenant: &str, action: &str, id: &str) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		let expected = self.tx.checked_actor;
		self.tenant_actions
			.require(self.tx, expected, policy.as_ref(), tenant, action, id)
			.await
			.map_err(Into::into)
	}
	async fn limits(&mut self, tenant: &str) -> Result<TestLimits> {
		let stored = self.stored_limits(tenant).await?;
		Ok(self.ceilings.effective(stored))
	}
	async fn stored_limits(&mut self, tenant: &str) -> Result<TestLimits> {
		Ok(AgentTestLimit::locked(self.tx, tenant).await?.into())
	}
	async fn save_limits(&mut self, limits: &TestLimits) -> Result<TestLimits> {
		Ok(AgentTestLimit::save(self.tx, &limits.clone().into())
			.await?
			.into())
	}
	async fn session(&mut self, id: Uuid, lock: bool) -> Result<TestSession> {
		AgentTestSession::read(self.tx, id, lock)
			.await
			.map_err(Into::into)
	}
	async fn sessions(&mut self, draft: Uuid) -> Result<Vec<TestSession>> {
		AgentTestSession::page(self.tx, draft)
			.await
			.map_err(Into::into)
	}
	async fn stop(&mut self, id: Uuid) -> Result<TestSession> {
		AgentTestSession::stop(self.tx, id)
			.await
			.map_err(Into::into)
	}
	fn approver(&self) -> Option<Approver> {
		match &self.actor {
			Actor::Subject(identity) => Some(Approver {
				subject: identity.subject.clone(),
				person: identity
					.http_session
					.as_ref()
					.map(|session| session.identity_id),
			}),
			_ => None,
		}
	}
	async fn approval_policy(&mut self) -> Result<PolicyBundle> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let policy = self.tx.pool().dashboard_policy();
		Ok(identity
			.lock_native(self.tx.checked_actor, self.tx, false, policy.as_ref())
			.await?
			.bundle)
	}
	fn outbound_admitted(&self, origin: &str) -> bool {
		self.capabilities.0.admission
			&& self
				.capabilities
				.0
				.outbound_origins
				.iter()
				.any(|admitted| admitted == origin)
	}
	async fn write_scenario(
		&mut self,
		id: Uuid,
		scenario: serde_json::Value,
	) -> Result<TestSession> {
		AgentTestSession::complete_listing(self.tx, id, scenario)
			.await
			.map_err(Into::into)
	}
}

mod dispatch;

mod execution;

mod admission;
