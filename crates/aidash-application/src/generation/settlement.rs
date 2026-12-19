//! Serialized attempt decisions, bounded refunds and idempotent settlement.
use crate::{
	Error, Result,
	ports::generation::settlement::{GenerationSettlementRepository, GenerationSettlementScope},
};
use aidash_domain::generation::remote::{Attempt, Finalization, Settlement, Usage};
use serde_json::{Value, json};
use uuid::Uuid;

/// Decode only after taking the attempt lock. A corrupt or newer receipt
/// is a conflicting decision, never an unspent reservation to refund.
pub fn restored_charge(
	request_id: Uuid,
	state: &str,
	reported_tokens: Option<i64>,
) -> Result<aidash_domain::generation::remote::ReservedCharge> {
	use aidash_domain::generation::{lifecycle::ReservationState, remote::ReservedCharge};
	let state = ReservationState::parse(state)
		.map_err(|_| Error::Conflict("provider attempt already finalized differently".into()))?;
	Ok(ReservedCharge {
		request_id,
		state,
		reported_tokens,
	})
}

/// Reservation and settlement use the same attempt lock and digest binding.
pub async fn lock_attempt(
	scope: &mut dyn GenerationSettlementScope,
	attempt: Uuid,
	digest: &str,
) -> Result<Option<Value>> {
	attempt_result(scope.lock_attempt(attempt, digest).await?, digest)
}

pub(super) fn attempt_result(saved: Attempt, digest: &str) -> Result<Option<Value>> {
	if saved.digest != digest {
		return Err(Error::Conflict(
			"provider attempt has a different reservation".into(),
		));
	}
	Ok(saved.result)
}

/// Record the reported usage and terminal decision in the same transaction.
pub async fn finalize(
	repository: &dyn GenerationSettlementRepository,
	usage: &Usage,
	result: &Finalization,
) -> Result<()> {
	usage.validate()?;
	let digest = usage.digest()?;
	let decision = result.accounting();
	if decision.reported.is_some_and(|tokens| tokens < 0) {
		return Err(Error::Invalid(
			"reported token usage must be nonnegative".into(),
		));
	}
	let mut scope = repository.begin().await?;
	finalize_in(scope.as_mut(), usage, result, &digest, &decision).await?;
	scope.commit().await?;
	Ok(())
}

async fn finalize_in(
	scope: &mut dyn GenerationSettlementScope,
	usage: &Usage,
	result: &Finalization,
	digest: &str,
	decision: &Settlement,
) -> Result<()> {
	if let Some(previous) = lock_attempt(scope, usage.attempt_id, digest).await?
		&& previous != json!(result)
	{
		return Err(Error::Conflict(
			"provider attempt already finalized differently".into(),
		));
	}
	for row in scope.reservations(usage.attempt_id, digest).await? {
		if row.state != aidash_domain::generation::lifecycle::ReservationState::Reserved {
			if row.state != decision.state || row.reported_tokens != decision.reported {
				return Err(Error::Conflict(
					"provider attempt already finalized differently".into(),
				));
			}
			continue;
		}
		if scope
			.record_usage(
				row.request_id,
				decision.reported.unwrap_or(0),
				usage.purpose,
				decision.release_call,
			)
			.await? != 1
		{
			return Err(Error::Conflict("generation usage record is missing".into()));
		}
		let job = scope.request(row.request_id).await?;
		if job.quota_released
			&& scope
				.refund_policy(&job, usage.purpose, decision.release_call)
				.await? != 1
		{
			return Err(Error::Conflict(
				"provider refund exceeds policy allocation".into(),
			));
		}
		scope
			.settle_reservation(
				row.request_id,
				usage.attempt_id,
				decision.state,
				decision.reported,
			)
			.await?;
	}
	scope
		.save_finalization(usage.attempt_id, &json!(result))
		.await
}

#[cfg(test)]
mod tests;
