//! Persistence port for immutable Task Settlement records and append-only
//! external-effect acknowledgements (ADR 0238, #1195, #1621).

use crate::{Result, tenancy::TenancyScope};
use aidash_domain::settlement::{
	ExternalEffectAcknowledgement, SettlementId, SettlementRecord, TerminalTransition,
};
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
pub trait SettlementRepository: Send + Sync {
	/// Persist an immutable settlement derived from a combined terminal transition.
	/// Replays with the same `attempt_id` or `settlement_id` return the existing record.
	async fn record_transition(
		&self,
		scope: &TenancyScope,
		transition: &TerminalTransition,
	) -> Result<SettlementRecord>;

	async fn by_id(
		&self,
		scope: &TenancyScope,
		id: SettlementId,
	) -> Result<Option<SettlementRecord>>;

	async fn latest_for_task(
		&self,
		scope: &TenancyScope,
		task_id: Uuid,
	) -> Result<Option<SettlementRecord>>;

	async fn latest_for_run(
		&self,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> Result<Option<SettlementRecord>>;

	async fn acknowledgements_for(
		&self,
		scope: &TenancyScope,
		settlement_id: SettlementId,
	) -> Result<Vec<ExternalEffectAcknowledgement>>;

	/// Append a human verification acknowledgement for an unrecorded call on `settlement_id`.
	/// The underlying `UnrecordedCallRecord` remains immutable.
	async fn acknowledge_external_effect(
		&self,
		scope: &TenancyScope,
		settlement_id: SettlementId,
		acknowledgement: &ExternalEffectAcknowledgement,
	) -> Result<ExternalEffectAcknowledgement>;
}
