//! Participant scopes own the exact transaction through validation and settlement.
use crate::Result;
use aidash_domain::transactions::{
	coordination::{LocalStatus, ParticipantPhase},
	share::Share,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use uuid::Uuid;

#[async_trait]
pub trait ParticipantOps: Send {
	async fn now(&mut self) -> Result<DateTime<Utc>>;
	async fn lock(&mut self, id: Uuid) -> Result<Option<LocalStatus>>;
	async fn gate_exclusive(&mut self) -> Result<Option<Uuid>>;
	async fn reserve_gate(&mut self, id: Uuid) -> Result<()>;
	async fn release_gate(&mut self, committed: bool) -> Result<()>;
	async fn insert(&mut self, share: &Share, phase: ParticipantPhase) -> Result<LocalStatus>;
	async fn transition(&mut self, id: Uuid, phase: ParticipantPhase) -> Result<LocalStatus>;
	async fn reservation_history(&mut self, id: Uuid) -> Result<()>;
	/// Use the same mutation implementation under a rollback-only savepoint.
	/// Session mutation context is established before the savepoint and retained.
	async fn validate_mutations(&mut self, share: &Share) -> Result<()>;
	/// Apply mutations and their events in this transaction under its visibility gate.
	async fn apply_mutations(&mut self, share: &Share) -> Result<()>;
}

#[async_trait]
pub trait ParticipantScope: ParticipantOps {
	/// Success commits. Failure preserves authority auditing or drops the standalone
	/// transaction for RAII rollback; error identity must survive the boundary.
	async fn finish(self: Box<Self>, result: Result<LocalStatus>) -> Result<LocalStatus>;
	/// Explicitly roll back an empty durable-admission probe before live authority.
	async fn rollback(self: Box<Self>) -> Result<()>;
}

pub trait PendingParticipants: Send + Sync {
	fn rows(&self) -> &[LocalStatus];
}

#[async_trait]
pub trait ParticipantRepository: Send + Sync {
	fn node_id(&self) -> &str;
	/// The Node an inbound request is for, once the transport admitted it.
	/// Work the coordinator does for itself has none.
	fn receiver(&self) -> Option<&str> {
		None
	}
	/// Open a native SERIALIZABLE transaction with physical connection affinity.
	/// The scope keeps `outside` until it ends or drops.
	async fn begin<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
	) -> Result<Box<dyn ParticipantScope + 'o>>;
	/// Retain current authority locks inside a closure-scoped transaction.
	async fn with_admission(
		&self,
		outside: &mut crate::OutsideTx,
		caller: &str,
		share: &Share,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn ParticipantOps) -> BoxFuture<'s, Result<LocalStatus>>
				+ Send,
		>,
	) -> Result<Option<LocalStatus>>;
	async fn pending(&self, outside: &mut crate::OutsideTx)
	-> Result<Box<dyn PendingParticipants>>;
	async fn fault(&self, id: Uuid, point: &str) -> Result<()>;
	fn wake(&self);
}
