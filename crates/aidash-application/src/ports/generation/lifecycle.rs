//! Lifecycle scopes retain budget, authority, retirement, history and outbox atomicity.
use crate::tenancy::TenancyScope;
use crate::{Result, authorization::Snapshot};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	generation::{
		policy::Allowances,
		requests::{Control, Request},
	},
	identity::Principal,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait GenerationLifecycleScope: Send {
	fn node_id(&self) -> &str;
	fn now(&self) -> DateTime<Utc>;
	/// Remaining per-purpose call allowances.
	async fn unused(&mut self, job: &Request) -> Result<Allowances>;
	async fn release_policy(&mut self, job: &Request, unused_calls: &Allowances) -> Result<()>;
	async fn mark_quota_released(&mut self, job: &Request) -> Result<()>;
	async fn cancel_runs(&mut self, job: &Request) -> Result<()>;
	async fn authority(&mut self, tenant: &str) -> Result<Snapshot>;
	async fn save_authority(
		&mut self,
		job: &Request,
		snapshot: &Snapshot,
		actor: &str,
	) -> Result<()>;
	async fn retire_catalog(&mut self, job: &Request) -> Result<Option<i64>>;
	async fn record_retirement(&mut self, job: &Request, revision: i64, actor: &str) -> Result<()>;
	async fn update_status(&mut self, job: &Request, status: GenerationStatus) -> Result<Request>;
	async fn history(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> Result<()>;
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()>;
	async fn replay(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		input: &Control,
	) -> Result<bool>;
	async fn load(&mut self, tenant: &str, id: Uuid) -> Result<Request>;
}
#[async_trait]
pub trait GenerationControlScope: GenerationLifecycleScope {
	// This adapter invokes the shared application visibility use case against
	// the same owned subject scope; it must not create another transaction.
	/// Visibility without the Read dependencies of the Task, which
	/// [`GenerationControls::visible_shared`] has checked (#751).
	async fn visible_row(&mut self, job: &Request) -> Result<bool>;
	async fn decide(&mut self, job: &Request, action: &str) -> Result<bool>;
	/// Decide `catalog.approve` on the version the request would publish.
	async fn decide_catalog(&mut self, job: &Request) -> Result<bool>;
}
/// Work that borrows one [`GenerationControlScope`] and leaves the transaction with its scope.
pub type GenerationControlScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn GenerationControlScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait GenerationControls: Send + Sync {
	fn principal(&self) -> &Principal;
	/// Whether the caller may see the request's Task, with the Task's Read
	/// dependencies checked under a shared lease before the exclusive scope
	/// begins. A Node that does not answer is `Error::NodeUnreachable`.
	async fn visible_shared(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<bool>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		scope: &'o TenancyScope,
		work: GenerationControlScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	fn notify(&self);
}

pub async fn in_scope<'o, T: Send + 'static>(
	repository: &'o dyn GenerationControls,
	outside: &'o mut crate::OutsideTx,
	scope: &'o TenancyScope,
	work: impl for<'s> FnOnce(
		&'s mut dyn GenerationControlScope,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			scope,
			Box::new(move |control, within| {
				Box::pin(async move {
					let value = work(control, within).await?;
					*slot_for_work.lock().expect("generation control slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("generation control slot")
		.take()
		.expect("with_scope returned Ok without running closure"))
}
