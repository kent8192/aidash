//! Profile ORM operations retain their original transactions and revision fence.
use crate::apps::registry::workbench::models::{AgentDraft, AgentTestProfile};
use crate::{authorization::identity::Actor, federation::Federation};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::profile::{
		ProfileConfiguration, ProfileDraftScope, ProfileRepository,
	},
};
use aidash_domain::{
	identity::Principal,
	registry::{
		EntityRef, Entry,
		workbench::{
			Draft,
			profile::{ProfileInput, TestProfile},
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
/// Test endpoints share the Deployment's permitted private origins with
/// Keyless endpoints until #376 decides whether tools keep a list of their own.
pub(crate) struct Configuration {
	pub(crate) keyless: aidash_application::provider_access::KeylessAccess,
}
impl ProfileConfiguration for Configuration {
	fn destination(&self, endpoint: &str) -> Result<aidash_domain::keyless::Destination> {
		self.keyless.destination(endpoint)
	}
}
struct Scope<'t> {
	configured: bool,
	node: String,
	tx: &'t mut crate::database::native::Transaction,
	actor: Actor,
}
#[async_trait]
impl ProfileRepository for Repository<'_> {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	fn with_draft<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn ProfileDraftScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.runtime.store.pool;
		let actor = self.actor.clone();
		let configured = self.runtime.store.provider_credentials.is_some();
		let node = self.runtime.config.deployment.to_string();
		Box::pin(async move {
			let tenancy = actor.tenancy()?;
			let checked = actor.checked_source(outside, pool).await?;
			pool.scoped_boxed(outside, &tenancy, move |tx, _within| {
				Box::pin(async move {
					tx.checked_actor = checked;
					let mut scope = Scope {
						configured,
						node,
						tx,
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
	async fn page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
	) -> Result<Vec<TestProfile>> {
		self.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				AgentTestProfile::page(tx, tenant).await
			})
			.await
			.map_err(Into::into)
	}
	async fn administered(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		after: Option<&str>,
	) -> Result<Vec<TestProfile>> {
		let pool = &self.runtime.store.pool;
		let actions = self.tenant_actions();
		let expected = actions.check_binding(outside, pool).await?;
		let result = pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				actions
					.require(
						&mut *tx,
						expected,
						pool.dashboard_policy().as_ref(),
						tenant,
						aidash_domain::identity::tenant_administration::TEST_PROFILE_UPDATE,
						aidash_domain::identity::tenant_administration::COLLECTION,
					)
					.await?;
				AgentTestProfile::administered(tx, tenant, after).await
			})
			.await;
		actions.record_denial(pool).await?;
		result.map_err(Into::into)
	}
	async fn authorize_update(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: &str,
	) -> Result<()> {
		let pool = self.runtime.store.pool.clone();
		let actions = self.tenant_actions();
		let expected = actions.check_binding(outside, &pool).await?;
		let scope = TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let id = id.to_owned();
		let pool_for_task = pool.clone();
		let actions_for_task = actions.clone();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool_for_task
					.scoped_with(outside, &scope, async |tx| {
						tx.savepoint("profile_check").await?;
						let result = actions_for_task
							.require(
								&mut *tx,
								expected,
								pool_for_task.dashboard_policy().as_ref(),
								&tenant,
								aidash_domain::identity::tenant_administration::TEST_PROFILE_UPDATE,
								&id,
							)
							.await;
						// Nothing is kept: `save` decides again with the write and keeps that
						// decision; a denial is audited after the rollback.
						tx.rollback_to_savepoint("profile_check").await?;
						tx.release_savepoint("profile_check").await?;
						result
					})
					.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		actions.record_denial(&pool).await?;
		output.value.map_err(Into::into)
	}
	async fn tenant_secret_hosts(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		name: &str,
	) -> Result<Option<Vec<String>>> {
		let pool = &self.runtime.store.pool;
		let actions = self.tenant_actions();
		let expected = actions.check_binding(outside, pool).await?;
		// A Subject names a Tenant Secret only with `secret.use`, which is
		// separate from the `secret.manage` that chose its hosts (ADR 0051).
		let result = pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				actions
					.require(
						&mut *tx,
						expected,
						pool.dashboard_policy().as_ref(),
						tenant,
						aidash_domain::identity::tenant_administration::SECRET_USE,
						name,
					)
					.await?;
				crate::apps::identity::repositories::tenant_secrets::active_hosts(&mut *tx, name)
					.await
					.map_err(Into::into)
			})
			.await;
		actions.record_denial(pool).await?;
		result.map_err(Into::into)
	}
	async fn definition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		reference: &EntityRef,
	) -> Result<Entry> {
		self.runtime
			.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new(tenant)?,
				&reference.id,
				&reference.version,
			)
			.await
			.map_err(Into::into)
	}
	async fn save(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: &str,
		input: &ProfileInput,
	) -> Result<TestProfile> {
		let pool = &self.runtime.store.pool;
		let actions = self.tenant_actions();
		let expected = actions.check_binding(outside, pool).await?;
		let result = pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				let allowed = actions
					.decide(
						&mut *tx,
						expected,
						pool.dashboard_policy().as_ref(),
						tenant,
						aidash_domain::identity::tenant_administration::TEST_PROFILE_UPDATE,
						id,
					)
					.await?;
				let saved = AgentTestProfile::save(tx, tenant, id, input).await?;
				allowed.record(tx).await?;
				Ok(saved)
			})
			.await;
		actions.record_denial(pool).await?;
		result.map_err(Into::into)
	}
}
impl Repository<'_> {
	/// A denial is audited after `pool.atomic` has rolled its transaction back.
	fn tenant_actions(&self) -> super::authority::TenantActions {
		super::authority::TenantActions::new(
			self.actor.clone(),
			self.runtime.config.deployment.to_string(),
		)
	}
}
#[async_trait]
impl ProfileDraftScope for Scope<'_> {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> aidash_application::Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let node = self.node.clone();
		let configured = self.configured;
		crate::apps::registry::repositories::bindings::preview(self.tx, &node, entry, configured)
			.await
	}
	async fn draft(&mut self, id: Uuid) -> Result<Draft> {
		Ok(AgentDraft::read(self.tx, id, false).await?.into())
	}
	async fn authorize(&mut self, draft: &Draft, action: &str, shares: bool) -> Result<()> {
		let policy = self.tx.pool().dashboard_policy();
		aidash_application::registry::workbench::authorize(
			&mut crate::bootstrap::draft_authority_scope(self.tx, &self.actor, policy),
			draft,
			action,
			shares,
		)
		.await
	}
}
