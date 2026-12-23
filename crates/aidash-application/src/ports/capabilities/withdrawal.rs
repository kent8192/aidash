//! Withdrawal operations own their Area-before-operation locks inside a single transaction.
use crate::{OutsideTx, Result};
use aidash_domain::capabilities::operations::withdrawal::{Snapshot, WriterStop};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait OperationWithdrawalRepository: Send + Sync {
	async fn prepare_withdrawal(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		operation: Uuid,
	) -> Result<Option<Snapshot>>;
	async fn finish_withdrawal(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		operation: Uuid,
		reply: &Value,
	) -> Result<()>;
	async fn prepare_captured_stop(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		operation: Uuid,
	) -> Result<Option<Snapshot>>;
	async fn finish_captured_stop(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		operation: Uuid,
		expected: &Snapshot,
		stop: WriterStop,
	) -> Result<()>;
	async fn cancel(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
		refusal: Option<Value>,
	) -> Result<Value>;
	/// Positive proof for the original physical instance, operation and digest.
	async fn cancel_bound(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
		digest: &str,
		instance: &str,
		refusal: Option<Value>,
	) -> Result<WriterStop>;
}
