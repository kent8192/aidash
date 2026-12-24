//! Sandbox management shares current draft authority and the existing admission/stop transactions.
use crate::{OutsideTx, Result, outside_tx::Within};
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
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
/// Who acts on a test approval: the Subject, and the person behind it when the
/// request came through that person's browser session.
#[derive(Debug, Clone)]
pub struct Approver {
	pub subject: String,
	pub person: Option<Uuid>,
}
#[async_trait]
pub trait SandboxScope: Send {
	async fn draft(&mut self, id: Uuid, lock: bool) -> Result<Draft>;
	async fn authorize_draft(&mut self, draft: &Draft, action: &str, shares: bool) -> Result<()>;
	/// Requires a Tenant action of a Subject of `tenant` on resource `id` in
	/// this transaction, auditing a denial. A Deployment Administrator passes.
	async fn authorize_tenant(&mut self, tenant: &str, action: &str, id: &str) -> Result<()>;
	/// The limits that apply, within the Deployment's ceilings. Preserve the
	/// tenant limits UPDATE lock, including creation of missing defaults.
	async fn limits(&mut self, tenant: &str) -> Result<TestLimits>;
	/// The limits as the Tenant set them, under the same lock.
	async fn stored_limits(&mut self, tenant: &str) -> Result<TestLimits>;
	/// Writes limits read at `limits.revision`; returns them at the new one.
	async fn save_limits(&mut self, limits: &TestLimits) -> Result<TestLimits>;
	async fn session(&mut self, id: Uuid, lock: bool) -> Result<TestSession>;
	async fn sessions(&mut self, draft: Uuid) -> Result<Vec<TestSession>>;
	/// Preserve status=running and active-slot release in one atomic update/reload.
	async fn stop(&mut self, id: Uuid) -> Result<TestSession>;
	/// The acting Subject and person; `None` for any other actor.
	fn approver(&self) -> Option<Approver> {
		None
	}
	/// Lock the actor's identity and Tenant policy, then return that policy.
	/// Every approval path takes this lock before the session's.
	async fn approval_policy(&mut self) -> Result<PolicyBundle> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Whether this Deployment admits outbound requests to `origin` at all.
	fn outbound_admitted(&self, _origin: &str) -> bool {
		false
	}
	/// Replace a session's scenario under the session lock already held.
	async fn write_scenario(&mut self, _id: Uuid, _scenario: Value) -> Result<TestSession> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
}
/// Work that borrows one [`SandboxScope`] and leaves the transaction with its scope.
pub type SandboxScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn SandboxScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait SandboxRepository: Send + Sync {
	fn principal(&self) -> Principal;
	/// The Deployment's ceilings on Tenants' Test Limits.
	fn ceilings(&self) -> TestLimitCeilings;
	/// The HTTP adapter retains its existing field-validation diagnostics.
	fn validate_limit_fields(&self, limits: &TestLimits) -> Result<()>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: SandboxScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// This is the original atomic payload purge and abandoned-active-slot cleanup.
	async fn purge(&self, outside: &mut crate::OutsideTx) -> Result<u64>;
}

pub async fn with_sandbox<'o, T: Send + 'static>(
	repository: &'o dyn SandboxRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn SandboxScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("sandbox scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("sandbox scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("sandbox scope lost its value".into()))
}

pub mod dispatch;

pub mod execution;

pub mod admission;
