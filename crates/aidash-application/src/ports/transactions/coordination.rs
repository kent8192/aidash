//! Durable coordinator storage and participant communication capabilities.
use crate::Result;
use aidash_domain::transactions::{
	CoordinatorTransition,
	authority::{Decision, Status},
	coordination::{LocalStatus, ParticipantOperation, Vote},
	share::Share,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Own the recovery lease across peer I/O. Drop releases it on cancellation.
#[async_trait]
pub trait RecoveryScope: Send {
	/// Retain the persistence connection until this scope is released or dropped.
	async fn touch(&mut self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// Update exactly this participant and clear the coordinator error atomically.
	async fn acknowledge(
		&mut self,
		outside: &mut crate::OutsideTx,
		node: &str,
		phase: aidash_domain::transactions::coordination::ParticipantPhase,
	) -> Result<()>;
	async fn record_error(&mut self, outside: &mut crate::OutsideTx, error: &str) -> Result<()>;
	/// Release the persistence connection before committing the recovery lease.
	/// Called even when an advance returns an error; a release error takes priority.
	async fn release(self: Box<Self>) -> Result<()>;
}

/// Own the candidate scan's persistence resources until the batch is finished.
pub trait RecoveryBatch: Send + Sync {
	fn ids(&self) -> &[Uuid];
}

#[async_trait]
pub trait CoordinatorRepository: Send + Sync {
	fn node_id(&self) -> &str;
	fn now(&self) -> DateTime<Utc>;
	async fn status(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Status>;
	async fn votes(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Vec<Vote>>;
	/// Arbitrate immutable decisions under the row lock and append audit history
	/// in the same transaction, retaining the existing before/after fault cuts.
	async fn transition(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		change: CoordinatorTransition,
		detail: &str,
	) -> Result<()>;
	async fn acquire_recovery(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
	) -> Result<Box<dyn RecoveryScope>>;
	async fn recovery_batch(
		&self,
		outside: &mut crate::OutsideTx,
		aborted: bool,
	) -> Result<Box<dyn RecoveryBatch>>;
	async fn issue_authority(
		&self,
		outside: &mut crate::OutsideTx,
		state: &Status,
		node: &str,
	) -> Result<()>;
	async fn settle_authority(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		node: &str,
		phase: aidash_domain::transactions::coordination::ParticipantPhase,
	) -> Result<()>;
	async fn scoped(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<bool>;
	async fn fault(&self, id: Uuid, point: &str) -> Result<()>;
}

#[async_trait]
pub trait ParticipantTransport: Send + Sync {
	/// The coordinator's decision for the participant holding `share`.
	async fn decision(&self, outside: &mut crate::OutsideTx, share: &Share) -> Result<Decision>;
	async fn send(
		&self,
		outside: &mut crate::OutsideTx,
		share: &Share,
		node: &str,
		operation: ParticipantOperation,
	) -> Result<LocalStatus>;
}
