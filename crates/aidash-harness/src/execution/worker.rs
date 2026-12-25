//! Revoked scoped cancellation precedes fresh worker admission and agent effects.
use aidash_application::{
	Result,
	ports::execution::worker::{WorkerLeases, WorkerStep},
};
use aidash_domain::RunControl;
use uuid::Uuid;

pub async fn advance(
	outside: &mut aidash_application::OutsideTx,
	scope: &mut dyn WorkerStep,
	token: Uuid,
) -> Result<()> {
	if scope.cancel_scoped(outside, token).await? {
		super::timings::outcome("scoped_cancellation");
		return Ok(());
	}
	scope.admit(outside).await?;
	let result = scope.invoke(outside, token).await;
	scope.finish_authority(result).await
}

pub async fn cancellation_requested(
	outside: &mut aidash_application::OutsideTx,
	leases: &dyn WorkerLeases,
	run: Uuid,
) -> Result<bool> {
	Ok(leases.control(outside, run).await? == RunControl::Cancelled)
}

#[cfg(test)]
mod tests;
