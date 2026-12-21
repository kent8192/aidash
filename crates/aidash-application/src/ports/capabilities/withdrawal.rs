//! One withdrawal scope owns the Area-before-operation locks until commit or drop.
use crate::Result;
use aidash_domain::capabilities::operations::withdrawal::{Change, Snapshot, WriterStop};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait OperationWithdrawalScope: Send {
	async fn finish_read(self: Box<Self>) -> Result<()>;
	fn snapshot(&self) -> Snapshot;
	/// Apply both updates and commit atomically. Errors and cancellation roll back.
	async fn commit(self: Box<Self>, change: Change) -> Result<()>;
}
#[async_trait]
pub trait OperationWithdrawalRepository: Send + Sync {
	async fn lock(&self, area: Uuid, operation: Uuid) -> Result<Box<dyn OperationWithdrawalScope>>;
	async fn cancel(
		&self,
		outside: &mut crate::OutsideTx,
		operation: Uuid,
		refusal: Option<Value>,
	) -> Result<Value>;
	/// Positive proof for the original physical instance, operation and digest.
	async fn cancel_bound(
		&self,
		outside: &mut crate::OutsideTx,
		operation: Uuid,
		digest: &str,
		instance: &str,
		refusal: Option<Value>,
	) -> Result<WriterStop>;
}
