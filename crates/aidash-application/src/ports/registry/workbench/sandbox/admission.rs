//! Admission preserves draft authority and tenant-concurrency locking until the session is committed.
use super::{
	SandboxRepository,
	execution::{ExecutionRepository, ExecutionScope},
};
use crate::{OutsideTx, Result, outside_tx::Within, ports::ModelProvider};
use aidash_domain::{
	model::ModelConfig,
	registry::workbench::{
		Draft,
		sandbox::{TestLimits, TestSession},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait AdmissionScope: ExecutionScope {
	/// Pin listing results into an existing running reservation; never insert or revive a slot.
	async fn complete_listing(&mut self, id: Uuid, scenario: Value) -> Result<TestSession>;
	/// The tenant-limits lock is held across expiry, count, active-slot insertion and commit.
	async fn admit(
		&mut self,
		draft: &Draft,
		limits: &TestLimits,
		scenario: Value,
		conversation: Value,
	) -> Result<TestSession>;
}
/// Work that borrows one [`AdmissionScope`] and leaves the transaction with its scope.
pub type AdmissionScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn AdmissionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait AdmissionRepository: ExecutionRepository + SandboxRepository {
	fn with_admission<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: AdmissionScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

pub async fn with_admission<'o, T: Send + 'static>(
	repository: &'o dyn AdmissionRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn AdmissionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_admission(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("admission scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("admission scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("admission scope lost its value".into()))
}
pub trait SandboxModels: Send + Sync {
	fn provider(
		&self,
		tenant: &str,
		reference: &aidash_domain::registry::EntityRef,
		model: ModelConfig,
	) -> Result<Arc<dyn ModelProvider>>;
}
