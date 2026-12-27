//! Live admission and terminal outcomes are shared by background and explicit delivery.
use aidash_application::{
	Error, Result, authorization::refusal_note, ports::execution::terminal::*,
	recovery::AuthorityFailure,
};
use aidash_domain::{RunControl, TaskStatus, run_state::TerminalKind};

/// Receiver cancellation after revocation must not require reaching its Home node.
pub async fn finish_cancelled(
	outside: &mut aidash_application::OutsideTx,
	scope: &mut dyn FailureScope,
) -> Result<bool> {
	if scope.metadata().control != RunControl::Cancelled {
		return Ok(false);
	}
	// Recovery preserves a declared could_not as a failure even when the
	// grant was cancelled during the next inference (#1848).
	if scope.target() == TaskStatus::Failed
		&& scope.metadata().causes.ended_by() == Some(TerminalKind::CouldNot)
	{
		return scope.finish_cancelled_declaration(outside).await;
	}
	if scope.target() == TaskStatus::Cancelled && scope.remote_grant(outside).await? {
		scope.finish(Ok(TaskStatus::Cancelled)).await?;
		return Ok(true);
	}
	Ok(false)
}

pub async fn deliver(
	outside: &mut aidash_application::OutsideTx,
	scope: &mut dyn FailureScope,
) -> Result<TaskStatus> {
	if let Err(error) = scope.admit(outside).await {
		if let Some(status) = scope.recover_terminal_transition(outside, &error).await? {
			return Ok(status);
		}
		return Err(error);
	}
	let result = async {
		scope.deliver_inputs(outside).await?;
		let task = scope.task(outside).await?;
		if task.status.is_terminal() {
			return Ok(task.status);
		}
		Ok(scope.transition(outside, scope.target()).await?.status)
	}
	.await;
	scope.finish_authority(result).await
}

pub async fn settle(scope: &mut dyn FailureScope, result: Result<TaskStatus>) -> Result<()> {
	let failure = match &result {
		Err(
			Error::ForbiddenBecause(_)
			| Error::Unauthorized
			| Error::RemoteSemantic(aidash_domain::semantic::Failure::Authority),
		) => Some(AuthorityFailure::Denied(None)),
		Err(Error::AuthorityRefused(refusal)) => {
			Some(AuthorityFailure::Denied(Some((**refusal).clone())))
		}
		Err(Error::IdentityStatusUnavailable) => Some(AuthorityFailure::IdentityUnavailable),
		Err(Error::AccountSuspended { epoch }) => {
			Some(AuthorityFailure::AccountSuspended { epoch: *epoch })
		}
		_ => None,
	};
	if let Some(failure) = failure {
		// A stopped Run cannot resume from an authority pause. Preserve a
		// saved failure and let the delivery store schedule its next attempt.
		if scope.metadata().control == RunControl::Cancelled {
			if scope.target() == TaskStatus::Cancelled {
				return scope.cancel().await;
			}
			return scope.finish(result).await;
		}
		let failure = failure.named("failure delivery", refusal_note::take());
		scope.pause_authority(&failure).await?;
		return Ok(());
	}
	scope.finish(result).await
}

/// A failed input delivery is deferred without starving ordinary runnable work.
pub async fn pending(
	outside: &mut aidash_application::OutsideTx,
	repository: &dyn TerminalRepository,
) -> Result<bool> {
	let Some(run) = repository.pending_inputs(outside).await? else {
		return Ok(false);
	};
	match repository.deliver_inputs(outside, &run).await {
		Ok(()) => Ok(true),
		Err(error) => {
			tracing::warn!(run_id=%run.id, %error, "terminal run message delivery deferred");
			repository.defer_inputs(outside, run.id).await?;
			Ok(false)
		}
	}
}

#[cfg(test)]
mod tests;
