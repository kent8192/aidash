//! Profile reads keep draft-test authority separate from the existing profile transaction.
use crate::{OutsideTx, Result, outside_tx::Within};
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
use std::sync::{Arc, Mutex};
use uuid::Uuid;
pub trait ProfileConfiguration: Send + Sync {
	/// How a test endpoint may connect: public addresses only, unless the
	/// Deployment permits its origin (#361, ADR 0036).
	fn destination(&self, endpoint: &str) -> Result<aidash_domain::keyless::Destination>;
}
#[async_trait]
pub trait ProfileDraftScope: Send {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	async fn draft(&mut self, id: Uuid) -> Result<Draft>;
	async fn authorize(&mut self, draft: &Draft, action: &str, shares: bool) -> Result<()>;
}
/// Work that borrows one [`ProfileDraftScope`] and leaves the transaction with its scope.
pub type ProfileDraftScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn ProfileDraftScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait ProfileRepository: Send + Sync {
	fn principal(&self) -> Principal;
	fn with_draft<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: ProfileDraftScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// Preserve the existing ordered 100-row native profile transaction.
	async fn page(&self, outside: &mut crate::OutsideTx, tenant: &str) -> Result<Vec<TestProfile>>;
	/// At most 100 ordered profiles after the exclusive ID cursor. A Subject
	/// needs `workbench.test_profile.update` in the same transaction.
	async fn administered(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		after: Option<&str>,
	) -> Result<Vec<TestProfile>>;
	/// Decides `workbench.test_profile.update` for a Subject before anything
	/// about the rules is read, keeping nothing; `save` decides it again with
	/// the write, which keeps that decision.
	async fn authorize_update(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		id: &str,
	) -> Result<()>;
	/// The hosts the Tenant's active Tenant Secret `name` records, or `None`
	/// when there is none. A Subject needs `secret.use` on it; a placement
	/// without a Secret Store holds none.
	async fn tenant_secret_hosts(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		name: &str,
	) -> Result<Option<Vec<String>>> {
		let _ = (tenant, name);
		Ok(None)
	}
	/// The definition in the profile's Tenant, which the caller names.
	async fn definition(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		reference: &EntityRef,
	) -> Result<Entry>;
	/// Preserve the exclusive row lock, expected-revision fence and atomic
	/// update/reload. A Subject needs `workbench.test_profile.update` in the
	/// same transaction.
	async fn save(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		id: &str,
		input: &ProfileInput,
	) -> Result<TestProfile>;
}

pub async fn with_profile_draft<'o, T: Send + 'static>(
	repository: &'o dyn ProfileRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn ProfileDraftScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_draft(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("profile draft slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("profile draft slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("profile draft scope lost its value".into()))
}
