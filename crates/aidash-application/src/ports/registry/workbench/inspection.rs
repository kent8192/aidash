//! Inspection keeps current policy, usage, draft sharing and evidence on one audit lease.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	RunMetadata,
	identity::Principal,
	policy::Resource,
	registry::{
		EntityRef, Entry,
		workbench::{Draft, audit::Registration, inspection::TestObservation},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait InspectionScope: Send {
	fn principal(&self) -> Principal;
	async fn require_inspection(&mut self, reference: &EntityRef) -> Result<()>;
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry>;
	/// Preserve the 501-row keyset page and the metadata-only Run boundary.
	async fn agent_runs(
		&mut self,
		reference: &EntityRef,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<RunMetadata>>;
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool>;
	async fn run_visible(&mut self, run: &RunMetadata) -> Result<bool>;
	async fn thread_title(&mut self, id: Uuid) -> Result<Option<String>>;
	/// Preserve the existing one-registration source bound and order.
	async fn registrations(&mut self, reference: &EntityRef) -> Result<Vec<Registration>>;
	async fn draft(&mut self, id: Uuid) -> Result<Draft>;
	async fn authorize_draft(&mut self, draft: &Draft) -> Result<()>;
	/// Preserve the 101-row overflow sentinel for the 100 visible observations.
	async fn test_observations(
		&mut self,
		draft: Uuid,
		revision: i64,
	) -> Result<Vec<TestObservation>>;
}
/// Work that borrows one [`InspectionScope`] and leaves the transaction with its scope.
pub type InspectionScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn InspectionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait InspectionRepository: Send + Sync {
	fn node_id(&self) -> &str;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: InspectionScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

pub async fn with_inspection<'o, T: Send + 'static>(
	repository: &'o dyn InspectionRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn InspectionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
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
					*slot_for_work.lock().expect("inspection scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("inspection scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("inspection scope lost its value".into()))
}
