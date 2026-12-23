//! Audit queries preserve inspection, draft sharing and catalog policy on one native transaction.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation},
	registry::{
		EntityRef,
		workbench::{
			Draft,
			audit::{CatalogChange, IncidentChange, Registration, TestRecord},
		},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait AuditScope: Send {
	async fn require_inspection(&mut self, reference: &EntityRef) -> Result<()>;
	/// Preserve the existing 100-registration source bound and order.
	async fn registrations(&mut self, reference: &EntityRef) -> Result<Vec<Registration>>;
	async fn draft(&mut self, id: Uuid) -> Result<Draft>;
	async fn authorize_draft(&mut self, draft: &Draft) -> Result<()>;
	/// Preserve the 100-session bound for each authored draft revision.
	async fn test_records(&mut self, draft: Uuid, revision: i64) -> Result<Vec<TestRecord>>;
	async fn evaluate(&mut self, tenant: &str, input: &Evaluation) -> Result<Decision>;
	async fn catalog_history(
		&mut self,
		tenant: &str,
		reference: &EntityRef,
	) -> Result<Vec<CatalogChange>>;
}
/// Work that borrows one [`AuditScope`] and leaves the transaction with its scope.
pub type AuditScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn AuditScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait AuditRepository: Send + Sync {
	fn principal(&self) -> Principal;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: AuditScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// This is a separately authorized incident read after the audit transaction has committed.
	async fn incidents(&self, outside: &mut OutsideTx, reference: &EntityRef) -> Result<Vec<Uuid>>;
	async fn incident_events(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
	) -> Result<Vec<IncidentChange>>;
}

pub async fn with_audit<'o, T: Send + 'static>(
	repository: &'o dyn AuditRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn AuditScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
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
					*slot_for_work.lock().expect("audit scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("audit scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("audit scope lost its value".into()))
}
