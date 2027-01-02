//! Run-private volumes and committed checkpoints. Storage I/O never holds a
//! Workspace transaction. Only the current lease can commit a mounted copy.
use crate::agent::Progress;
use aidash_application::{Error, OutsideTx, Result, ports::WorkspaceRepository};
use aidash_domain::{
	CheckpointPurpose, CheckpointRecord, RunAuthority, RunId, SaveFailureKind, ScratchSpace,
	TaskId, WorkspaceId,
};
use async_trait::async_trait;
use std::fmt;

/// Why there is no checkpoint.
#[derive(Debug)]
pub enum SaveError {
	/// The files themselves are in the way.
	Refused(SaveFailureKind),
	/// Storage or the lease is.
	Failed(Error),
}

impl SaveError {
	pub fn kind(&self) -> SaveFailureKind {
		match self {
			Self::Refused(kind) => kind.clone(),
			Self::Failed(_) => SaveFailureKind::Storage,
		}
	}

	/// Whether a later try can succeed without anybody changing anything.
	pub fn is_transient(&self) -> bool {
		match self {
			Self::Refused(kind) => kind.is_transient(),
			Self::Failed(error) => matches!(
				error,
				Error::Port(_)
					| Error::TemporaryDatabase(_)
					| Error::Upstream(_)
					| Error::Unavailable(_)
			),
		}
	}
}

impl fmt::Display for SaveError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Refused(kind) => f.write_str(&kind.advice()),
			Self::Failed(error) => error.fmt(f),
		}
	}
}

impl From<Error> for SaveError {
	fn from(error: Error) -> Self {
		Self::Failed(error)
	}
}

/// The adapter fences access by generation, disallows other Runs' mounts,
/// and excludes persistent Plugin data from checkpoints.
#[async_trait]
pub trait ScratchStorage: Send + Sync {
	/// Whether the volume of this very lease is there. One of an earlier lease is not: its unsaved
	/// work belongs to a step that is taken again.
	async fn is_mounted(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool>;
	/// Whether a committed checkpoint is whole, measured from its bytes. An error says nothing
	/// about the checkpoint.
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool>;
	/// None creates an empty volume. Reverify the selected checkpoint on mount.
	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: Option<&CheckpointRecord>,
	) -> Result<()>;
	/// Store immutable bytes under this generation. They are eligible for recovery only after the
	/// fenced transaction commits the record.
	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
		purpose: CheckpointPurpose,
	) -> std::result::Result<CheckpointRecord, SaveError>;
	/// Idempotently remove this volume and all of its checkpoints.
	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()>;
}

/// Returns whether the committed checkpoint is known to go through the last step.
pub(crate) async fn restore(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	pods: &dyn crate::ExecutionPods,
	auth: RunAuthority,
	quota_bytes: u64,
) -> Result<bool> {
	if storage.is_mounted(outside, auth).await? {
		return Ok(false);
	}
	let ledger = repo
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				state.admit(auth, now)?;
				state.task(auth.task_id)?.scratch_ledger(auth.run_id)
			},
		)
		.await?;
	let mut intact = None;
	for record in ledger.records() {
		if storage.verify(outside, auth, record).await? {
			intact = Some(record);
			break;
		}
		tracing::warn!(run_id = %auth.run_id, checkpoint = %record.id, "a Scratch checkpoint is damaged");
	}
	let facts = pods.recovery_facts(outside, auth).await?;
	let id = intact.map(|record| record.id);
	// The steps are counted in the conversation, which only a transaction has.
	let is_complete = repo
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				let run = state.task(auth.task_id)?.run(auth.run_id)?;
				let role = run.role_kind;
				let is_external = state
					.engine(run)
					.is_ok_and(|engine| engine.harness_kind().is_external());
				if is_external {
					let steps = crate::acp::completed_turns(state, auth)?;
					let report = state.recover_scratch_with_facts(
						auth,
						id,
						steps,
						facts.pod_replaced,
						facts.replacement_reason.clone(),
						facts.current_image.clone(),
						quota_bytes,
						now,
					)?;
					if let Some(report) = &report {
						crate::acp::note_scratch_recovered(state, auth, report, role)?;
					}
					return Ok(report.is_none_or(|report| !report.has_gap()));
				}
				let mut progress = Progress::load(state, auth)?;
				let report = state.recover_scratch_with_facts(
					auth,
					id,
					progress.steps,
					facts.pod_replaced,
					facts.replacement_reason.clone(),
					facts.current_image.clone(),
					quota_bytes,
					now,
				)?;
				if let Some(report) = &report {
					progress.scratch_recovered(report, role);
					progress.save(state, auth)?;
				}
				Ok(report.is_none_or(|report| !report.has_gap()) && !progress.has_pending_gap())
			},
		)
		.await?;
	storage.mount(outside, auth, intact).await?;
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
		.read_task(outside, workspace, task, move |state, now| {
			Ok(state.task(task)?.scratch_to_delete(run, now))
		})
		.await?;
	match space {
		Some(space) => storage.purge(outside, space).await,
		None => Ok(()),
	}
}

/// A terminal Run can no longer mount anything. Retry this after an interrupted
/// purge or an out-of-band stop, including after final outcome delivery (ADR 0295 CK15).
pub async fn reclaim(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	storage: &dyn ScratchStorage,
	workspace: WorkspaceId,
	task: TaskId,
) -> Result<()> {
	let spaces = repo
		.read_task(outside, workspace, task, move |state, now| {
			let task = state.task(task)?;
			Ok(task
				.runs
				.keys()
				.filter_map(|&run_id| task.scratch_to_delete(run_id, now))
				.collect::<Vec<_>>())
		})
		.await?;
	for space in spaces {
		storage.purge(outside, space).await?;
	}
	Ok(())
}
