//! Run one maintenance service per supervised loop. Only the scan can use
//! system scope. All work on a returned id takes a fresh Workspace scope.
use crate::background::Passes;
use aidash_application::{OutsideTx, Result, TaskGroup};
use aidash_domain::WorkspaceId;
use async_trait::async_trait;
use std::{collections::HashSet, num::NonZeroUsize, sync::Arc};
use tokio::sync::watch;

/// The server supplies a timer-driven job, e.g. stall detection or Duty
/// delivery. Scanning never claims work. Recheck it under Workspace RLS in
/// `maintain` so another process can safely race the same scan.
#[async_trait]
pub trait Maintenance: Send + Sync {
	async fn due(&self, outside: &mut OutsideTx) -> Result<Vec<WorkspaceId>>;
	async fn maintain(&self, outside: &mut OutsideTx, workspace: WorkspaceId) -> Result<()>;
}

/// Spawn as a Supervisor worker with its stop receiver. Stop selects no more
/// Workspaces, allowing already admitted work to finish before the deadline.
pub async fn run(
	outside: &mut OutsideTx,
	mut passes: Passes,
	job: Arc<dyn Maintenance>,
	parallelism: NonZeroUsize,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	outside.settle().await?;
	while accepting(&stopping) {
		passes
			.run(sweep(outside, &job, parallelism, &stopping))
			.await;
		outside.settle().await?;
		outside.require_disposed("the next pass")?;
		passes.pause(&mut stopping).await;
	}
	Ok(())
}

fn accepting(stop: &watch::Receiver<bool>) -> bool {
	!*stop.borrow() && stop.has_changed().is_ok()
}

async fn sweep(
	outside: &mut OutsideTx,
	job: &Arc<dyn Maintenance>,
	parallelism: NonZeroUsize,
	stopping: &watch::Receiver<bool>,
) -> Result<()> {
	let due = job.due(outside).await?;
	outside.settle().await?;
	let mut seen = HashSet::new();
	let mut pending = due.into_iter().filter(|id| seen.insert(*id));
	let mut group = TaskGroup::new();
	let mut running = 0;
	let mut result = Ok(());
	loop {
		outside.require_disposed("the next workspace")?;
		while running < parallelism.get() && accepting(stopping) {
			let Some(workspace) = pending.next() else {
				break;
			};
			let job = Arc::clone(job);
			group.spawn_root(outside, move |child| {
				Box::pin(async move {
					let outcome = job.maintain(child, workspace).await;
					child.settle().await?;
					outcome
				})
			});
			running += 1;
		}
		let Some(done) = group.join_next().await else {
			return result;
		};
		running -= 1;
		// Drain siblings even on failure. The first error triggers backoff.
		result = result.and(done.value);
	}
}

#[cfg(test)]
mod tests;
