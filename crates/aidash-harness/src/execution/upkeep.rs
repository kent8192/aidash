//! What the clock brings to the Runs of a Workspace, whether or not a Worker holds them.
use aidash_application::{OutsideTx, Result, ports::WorkspaceRepository};
use aidash_domain::{TaskId, WorkspaceId};

/// Warn of stalls, reclaim what stays stalled, and give up on model calls whose Run is gone.
/// Returns the Tasks whose outcome nobody has been sent yet.
///
/// Every Worker process does this each second for as long as a Run is at work, and mostly nothing
/// has come due. So it looks first, and locks the Tenant only for a change.
pub async fn keep_up(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	workspace: WorkspaceId,
) -> Result<Vec<TaskId>> {
	let (is_due, undelivered) = repo
		.read_workspace(outside, workspace, |state, now| {
			Ok((state.upkeep_is_due(now)?, state.undelivered()))
		})
		.await?;
	if !is_due {
		return Ok(undelivered);
	}
	// Decided again under the locks, since somebody else may have been quicker.
	repo.transact(outside, workspace, |state, now| {
		state.keep_up(now)?;
		Ok(state.undelivered())
	})
	.await
}

#[cfg(test)]
mod tests;
