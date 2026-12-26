//! Revoked scoped cancellation precedes fresh worker admission and agent effects.
use aidash_application::{Result, ports::execution::worker::WorkerStep};
use uuid::Uuid;

pub async fn advance(
	outside: &mut aidash_application::OutsideTx,
	scope: &mut dyn WorkerStep,
	token: Uuid,
) -> Result<()> {
	if scope.cancel_scoped(token).await? {
		super::timings::outcome("scoped_cancellation");
		return Ok(());
	}
	scope.admit().await?;
	let result = scope.invoke(outside, token).await;
	scope.finish_authority(result).await
}

#[cfg(test)]
mod tests;
