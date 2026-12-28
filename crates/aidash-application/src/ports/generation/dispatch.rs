//! Dispatch ports preserve admission CAS, durable decisions and Visibility Epochs.
use crate::Result;
use aidash_domain::generation::{
	dispatch::{FinalizeInput, Input, Record},
	remote::{Finalization, Reserved, Usage},
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

/// Dispatch operations under one Visibility Epoch.
#[async_trait]
pub trait DispatchVisibility: Send {
	async fn terminal_record(
		&mut self,
		outside: &mut crate::OutsideTx,
		attempt: Uuid,
	) -> Result<Option<Record>>;
	/// Atomically abort only PREPARING rows older than 120 database-clock seconds.
	/// An aborted row can no longer cross the admission CAS.
	async fn abort_stale_preparations(&mut self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// Return at most 16 terminal, unacknowledged attempts, ordered by creation.
	async fn pending(&mut self, outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>>;
}

#[async_trait]
pub trait GenerationDispatchRepository: Send + Sync {
	fn node_id(&self) -> &str;
	/// Atomically insert the admission binding, re-read it locked, and verify it.
	async fn prepare(&self, input: &Input, peer: &str, digest: &str) -> Result<()>;
	async fn record(&self, outside: &mut crate::OutsideTx, attempt: Uuid)
	-> Result<Option<Record>>;
	/// Change exactly the matching digest's PREPARING row to DISPATCHED.
	async fn admit(
		&self,
		outside: &mut crate::OutsideTx,
		input: &Input,
		receipts: &[Reserved],
	) -> Result<u64>;
	/// Persist the decision only when the existing state matches the expected state.
	async fn finalize(
		&self,
		outside: &mut crate::OutsideTx,
		attempt: Uuid,
		from: aidash_domain::generation::lifecycle::DispatchState,
		state: aidash_domain::generation::lifecycle::DispatchState,
		result: &Value,
	) -> Result<u64>;
	async fn begin_visibility(
		&self,
		outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn DispatchVisibility>>;
	async fn mark_peer_finalized(
		&self,
		outside: &mut crate::OutsideTx,
		attempt: Uuid,
	) -> Result<()>;
}

/// Local allowance settlement and the authenticated, bounded authority RPC.
/// Neither operation contacts a model provider or dispatches another inference.
#[async_trait]
pub trait GenerationDispatchSettlement: Send + Sync {
	async fn local(
		&self,
		outside: &mut crate::OutsideTx,
		usage: &Usage,
		result: &Finalization,
	) -> Result<()>;
	/// Preserve the existing boolean wire response, including a false response.
	/// Transport, authentication and decoding failures remain distinguishable.
	async fn peer(
		&self,
		outside: &mut crate::OutsideTx,
		node: &str,
		input: &FinalizeInput,
	) -> Result<bool>;
}
