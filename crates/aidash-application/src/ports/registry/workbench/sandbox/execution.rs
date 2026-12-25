//! Sandbox inference authority and durable observations reuse existing native transactions.
use super::dispatch::{RealDispatchRepository, RealDispatchScope};
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::registry::{
	Entry,
	workbench::{
		Draft,
		sandbox::{TestOutcome, TestSession},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// One approval needed by a test, evaluated without a Run or thread.
#[derive(Debug, Clone)]
pub struct TestApproval {
	pub call: aidash_domain::provider::ToolCall,
	pub resource: aidash_domain::policy::Resource,
	pub action: &'static str,
	pub requires_approval: bool,
}
#[async_trait]
pub trait ExecutionScope: RealDispatchScope {
	/// Reuse the canonical draft-content/dependency authorization use case on this same scope.
	async fn bindings(
		&mut self,
		draft: &Draft,
		entry: &Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	async fn validate_content(&mut self, draft: &Draft) -> Result<Entry>;
}
/// Work that borrows one [`ExecutionScope`] and leaves the transaction with its scope.
pub type ExecutionScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn ExecutionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait ExecutionRepository: RealDispatchRepository {
	fn with_execution<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: ExecutionScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	/// Read and commit one observation before inference or outcome classification.
	async fn read_session(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<TestSession>;
	/// Preserve the running-only predicate and atomic conversation/calls/usage update.
	async fn progress(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		conversation: Value,
		calls: Value,
		usage: Value,
	) -> Result<()>;
	/// Preserve the running-only predicate and release the active slot atomically.
	async fn finish(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		outcome: &TestOutcome,
	) -> Result<()>;
}

pub async fn with_execution<'o, T: Send + 'static>(
	repository: &'o dyn ExecutionRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn ExecutionScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_execution(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("execution scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("execution scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("execution scope lost its value".into()))
}
