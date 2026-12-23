//! Permission inspection keeps effective definitions, catalog rows and policy in one transaction.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait PermissionScope: Send {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	async fn require_inspection(&mut self, entry: &EntityRef) -> Result<()>;
	async fn effective(&mut self, entry: &EntityRef) -> Result<Entry>;
	/// Retain the existing shared catalog row lock.
	async fn catalog_enabled(&mut self, tenant: &str, entry: &EntityRef) -> Result<Option<bool>>;
	async fn evaluate(&mut self, tenant: &str, input: &Evaluation) -> Result<Decision>;
	/// Read ownership for the selected tenant under the existing shared lock.
	async fn thread_owner(
		&mut self,
		thread: Uuid,
		tenant: &str,
	) -> Result<Option<crate::ports::authorization::threads::ThreadOwner>>;
}
/// Work that borrows one [`PermissionScope`] and leaves the transaction with its scope.
pub type PermissionScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn PermissionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait PermissionRepository: Send + Sync {
	fn principal(&self) -> Principal;
	fn node_id(&self) -> &str;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: PermissionScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

pub async fn with_permissions<'o, T: Send + 'static>(
	repository: &'o dyn PermissionRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn PermissionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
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
					*slot_for_work.lock().expect("permission scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("permission scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("permission scope lost its value".into()))
}
