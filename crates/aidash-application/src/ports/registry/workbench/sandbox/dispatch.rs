//! Real-tool dispatch holds current session, draft, profile and identity leases through network I/O.
use super::SandboxScope;
use crate::{
	OutsideTx, Result,
	outside_tx::Within,
	tenant_secrets::{CallSecret, SecretCall},
};
use aidash_domain::{
	provider::ToolCall,
	registry::{
		EntityRef, Entry,
		workbench::profile::{RealToolRule, TestProfile},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait RealDispatchScope: SandboxScope {
	async fn lock_identity(&mut self) -> Result<()>;
	async fn profile(&mut self, tenant: &str, id: &str) -> Result<TestProfile>;
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry>;
	async fn write_calls(&mut self, id: Uuid, calls: Value, running: bool) -> Result<()>;
	/// The profile Tenant's Tenant Secret, for a rule that names one, to be
	/// sent to `endpoint`. `call` names the broker destination, methods and
	/// Workbench subject. `secret_unavailable` when it is missing, deleted or
	/// does not record the endpoint's host.
	async fn tenant_secret(
		&mut self,
		_tenant: &str,
		_name: &str,
		_endpoint: &str,
		_call: SecretCall,
	) -> Result<CallSecret> {
		Err(crate::Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		))
	}
}
/// Work that borrows one [`RealDispatchScope`] and leaves the transaction with its scope.
pub type RealDispatchScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn RealDispatchScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait RealDispatchRepository: Send + Sync {
	fn with_real<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: RealDispatchScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

pub async fn with_real<'o, T: Send + 'static>(
	repository: &'o dyn RealDispatchRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn RealDispatchScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_real(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("real dispatch scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("real dispatch scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("real dispatch scope lost its value".into()))
}
#[async_trait]
pub trait PreparedRealRequest: Send {
	async fn send(self: Box<Self>) -> Result<(Value, &'static str)>;
}
#[async_trait]
pub trait RealToolTransport: Send + Sync {
	/// Build and validate without sending; preserve failures before the durable pending marker.
	async fn prepare(
		&self,
		session: Uuid,
		rule: &RealToolRule,
		call: &ToolCall,
		secret: Option<&CallSecret>,
	) -> Result<Box<dyn PreparedRealRequest>>;
}
