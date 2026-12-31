//! Run-private volumes and committed archives. Storage I/O never holds a
//! Workspace transaction. Only the current lease can commit a mounted copy.
use crate::agent::Progress;
use aidash_application::{Error, OutsideTx, Result, ports::WorkspaceRepository};
use aidash_domain::{RunAuthority, RunId, ScratchCheckpoint, ScratchSpace, TaskId, WorkspaceId};
use async_trait::async_trait;
use uuid::Uuid;

pub enum Volume {
	/// The volume of this very lease is mounted. One of an earlier lease is not: its unsaved work
	/// belongs to a step that is taken again.
	Present,
	/// Committed manifests and the digests measured again from archive bytes.
	Lost(Vec<(ScratchCheckpoint, String)>),
}

#[derive(Clone)]
pub struct Archive {
	pub id: Uuid,
	pub sha256: String,
}

/// The adapter fences access by generation, disallows other Runs' mounts,
/// and excludes persistent Plugin data from recovery copies.
#[async_trait]
pub trait ScratchStorage: Send + Sync {
	async fn inspect(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<Volume>;
	/// None creates an empty volume. Reverify the selected archive on mount.
	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		copy: Option<&ScratchCheckpoint>,
	) -> Result<()>;
	/// Save immutable bytes under this generation. A manifest is eligible for
	/// recovery only after the fenced transaction commits its checkpoint.
	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
	) -> Result<Archive>;
	/// Idempotently remove this volume and all of its archives.
	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()>;
}

/// Returns whether the committed copy is known to go through the last step.
pub(crate) async fn restore(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	auth: RunAuthority,
) -> Result<bool> {
	let Volume::Lost(copies) = storage.inspect(outside, auth).await? else {
		return Ok(false);
	};
	// The steps are counted in the conversation, which only a transaction has.
	let (mut run, last_step, now) = repo
		.transact(outside, auth.workspace_id, move |state, now| {
			Ok((
				state.admit(auth, now)?.clone(),
				Progress::load(state, auth)?.steps,
				now,
			))
		})
		.await?;
	let selected = run.restore_scratch(
		&auth,
		last_step,
		copies
			.iter()
			.map(|(copy, measured)| (copy, measured.as_str())),
		now,
	)?;
	let space = run.scratch_space(&auth, now)?;
	let mut matches = copies
		.iter()
		.filter(|(c, _)| Some(c.id) == selected && c.space == space);
	let copy = matches.next().map(|(copy, _)| copy);
	if matches.next().is_some() {
		return Err(Error::Conflict("duplicate checkpoint identifier".into()));
	}
	let restored = copy.map_or(0, |copy| copy.through_step);
	let is_complete = !run.scratch_gap_detected;
	repo.transact(outside, auth.workspace_id, move |state, now| {
		state.admit(auth, now)?;
		let mut progress = Progress::load(state, auth)?;
		let stored = state
			.task_mut(auth.task_id)?
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| Error::NotFound("Run".into()))?;
		stored.scratch_checkpoint_id = selected;
		stored.scratch_gap_detected = run.scratch_gap_detected;
		if run.scratch_gap_detected {
			progress.scratch_gap(restored);
			progress.save(state, auth)?;
		}
		Ok(())
	})
	.await?;
	storage.mount(outside, auth, copy).await?;
	Ok(is_complete)
}

/// Purge what one ended Run leaves. A Task can have hundreds of ended Runs, so a Run that ends must
/// not go through all of them again: [`reclaim`] does once, when the Task has ended.
pub(crate) async fn reclaim_run(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	workspace: WorkspaceId,
	task: TaskId,
	run: RunId,
) -> Result<()> {
	let space = repo
		.read_workspace(outside, workspace, move |state, _| {
			Ok(state.task(task)?.run(run)?.scratch_to_delete())
		})
		.await?;
	match space {
		Some(space) => storage.purge(outside, space).await,
		None => Ok(()),
	}
}

/// A terminal Run can no longer mount anything. Retry this after an interrupted
/// purge or an out-of-band stop, including before final outcome delivery.
pub async fn reclaim(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	workspace: WorkspaceId,
	task: TaskId,
) -> Result<()> {
	let spaces = repo
		.read_workspace(outside, workspace, move |state, _| {
			Ok(state
				.task(task)?
				.runs
				.values()
				.filter_map(|run| run.scratch_to_delete())
				.collect::<Vec<_>>())
		})
		.await?;
	for space in spaces {
		storage.purge(outside, space).await?;
	}
	Ok(())
}
