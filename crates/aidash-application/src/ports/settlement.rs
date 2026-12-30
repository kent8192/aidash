//! The single port that ends a Task or a Run, and the readers of the immutable
//! Task Settlement records it stores (ADR 0253, #1195, #1621).

use crate::{Result, tenancy::TenancyScope};
use aidash_domain::settlement::{
	ExternalEffectAcknowledgement, SettlementId, SettlementRecord, TerminalTransition,
};
use async_trait::async_trait;
use uuid::Uuid;

/// The rows a terminal transition was decided on. A row that changed since then
/// refuses the transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalFence {
	/// The Task that ends. For a Queue Item, its Item Task.
	pub task_id: Uuid,
	pub task_revision: i64,
	/// `None` when the attempt has no Run.
	pub run_revision: Option<i64>,
}

#[async_trait]
pub trait SettlementRepository: Send + Sync {
	/// Commit the terminal state of `transition` and its settlement in one
	/// transaction. The transition says how the attempt ended. The Task's current
	/// attempt, its calls, children and Deliverables come from the locked rows.
	/// A replay of the same end returns the stored record; another end is a
	/// conflict.
	///
	/// An end these rows cannot prove is refused: a Run of another Node, which
	/// ends with the record that Node froze, a Queue Item, which ends with its
	/// Fold, any Fold failure, and a verdict this Home did not adopt.
	async fn settle(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		transition: &TerminalTransition,
		fence: &TerminalFence,
	) -> Result<SettlementRecord>;

	async fn by_id(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		id: SettlementId,
	) -> Result<Option<SettlementRecord>>;

	async fn latest_for_task(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		task_id: Uuid,
	) -> Result<Option<SettlementRecord>>;

	async fn latest_for_run(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> Result<Option<SettlementRecord>>;

	async fn acknowledgements_for(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		settlement_id: SettlementId,
	) -> Result<Vec<ExternalEffectAcknowledgement>>;

	/// Append a human verification acknowledgement for an unrecorded call on `settlement_id`.
	/// The underlying `UnrecordedCallRecord` remains immutable.
	async fn acknowledge_external_effect(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		settlement_id: SettlementId,
		acknowledgement: &ExternalEffectAcknowledgement,
	) -> Result<ExternalEffectAcknowledgement>;
}
