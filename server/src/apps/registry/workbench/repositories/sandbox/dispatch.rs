//! Real dispatch reuses native session UPDATE and profile SHARE locks on one current-identity scope.
use super::{Repository, Scope};
use crate::apps::registry::workbench::models::{AgentTestProfile, AgentTestSession};
use crate::authorization::identity::Actor;
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::sandbox::dispatch::{RealDispatchRepository, RealDispatchScope},
};
use aidash_domain::registry::{EntityRef, Entry, workbench::profile::TestProfile};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::marker::PhantomData;
use uuid::Uuid;
impl RealDispatchRepository for Repository {
	fn with_real<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn RealDispatchScope,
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
}
#[async_trait]
impl RealDispatchScope for Scope<'_> {
	async fn lock_identity(&mut self) -> Result<()> {
		if let Actor::Subject(identity) = &self.actor {
			let policy = self.tx.pool().dashboard_policy();
			identity
				.lock_native(self.tx.checked_actor, self.tx, false, policy.as_ref())
				.await?;
		}
		Ok(())
	}
	async fn profile(&mut self, tenant: &str, id: &str) -> Result<TestProfile> {
		AgentTestProfile::locked(self.tx, tenant, id)
			.await
			.map_err(Into::into)
	}
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry> {
		crate::apps::registry::services::admission::definition(
			self.tx,
			&reference.id,
			&reference.version,
		)
		.await
		.map_err(Into::into)
	}
	async fn write_calls(&mut self, id: Uuid, calls: Value, running: bool) -> Result<()> {
		AgentTestSession::calls(self.tx, id, calls, running)
			.await
			.map_err(Into::into)
	}
	async fn tenant_secret(
		&mut self,
		tenant: &str,
		name: &str,
		endpoint: &str,
		call: aidash_application::tenant_secrets::SecretCall,
	) -> Result<aidash_application::tenant_secrets::CallSecret> {
		// A node without a Secret Store holds no Tenant Secret.
		let Some(service) = &self.tenant_secrets else {
			return Err(aidash_application::Error::Invalid(
				aidash_domain::tenant_secrets::UNAVAILABLE.into(),
			));
		};
		service.call_secret(tenant, name, endpoint, call).await
	}
}
