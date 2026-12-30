//! A terminal Task remains due until its outcome has a delivery receipt.
use crate::recovery::{ScratchStorage, reclaim};
use aidash_application::{OutsideTx, Result, coordination::Outcome, ports::WorkspaceRepository};
use aidash_domain::{TaskId, WorkspaceId};
use async_trait::async_trait;

/// Deliver idempotently under (Workspace, Task). A transport success followed
/// by a crash can repeat delivery with that same key.
#[async_trait]
pub trait OutcomeSink: Send + Sync {
	async fn deliver(&self, outside: &mut OutsideTx, outcome: Outcome) -> Result<()>;
}

/// Server scans only return ids. Read the outcome and acknowledge it under
/// Workspace scope, in separate short transactions around the external call.
pub async fn deliver(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	sink: &dyn OutcomeSink,
	workspace: WorkspaceId,
	task: TaskId,
) -> Result<bool> {
	let outcome = repo
		.read_workspace(outside, workspace, move |state, _| {
			Ok(state.task(task)?.outcome())
		})
		.await?;
	let Some(outcome) = outcome else {
		return Ok(false);
	};
	reclaim(outside, repo, storage, workspace, task).await?;
	sink.deliver(outside, outcome).await?;
	repo.transact(outside, workspace, move |state, now| {
		state.task_mut(task)?.mark_delivered(now)
	})
	.await
}
