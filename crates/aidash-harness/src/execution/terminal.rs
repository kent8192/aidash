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

/// Read and acknowledge the outcome in separate, Task-scoped transactions
/// around the external call.
pub async fn deliver(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	sink: &dyn OutcomeSink,
	workspace: WorkspaceId,
	task: TaskId,
) -> Result<bool> {
	let outcome = repo
		.read_task(outside, workspace, task, move |state, _| {
			Ok(state.task(task)?.outcome())
		})
		.await?;
	let Some(outcome) = outcome else {
		return Ok(false);
	};
	reclaim(outside, repo, storage, workspace, task).await?;
	sink.deliver(outside, outcome).await?;
	let delivered = repo
		.transact_task(outside, workspace, task, move |state, now| {
			state.task_mut(task)?.mark_delivered(now)
		})
		.await?;
	// Purge any explicit-stop checkpoints retained until outcome delivery (ADR 0295 CK15).
	reclaim(outside, repo, storage, workspace, task).await?;
	Ok(delivered)
}
