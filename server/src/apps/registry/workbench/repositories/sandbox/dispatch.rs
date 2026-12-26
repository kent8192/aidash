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
		self.with_session_scope(outside, move |scope, within| work(scope, within))
	}
}
#[async_trait]
impl RealDispatchScope for Scope<'_> {
	async fn lock_identity(&mut self) -> Result<()> {
		if let Actor::Subject(identity) = &self.actor {
			let policy = self.tx.pool().dashboard_policy();
			identity
				.lock_native(self.tx, false, policy.as_ref())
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
