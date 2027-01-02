//! Run-private volumes and immutable recovery copies (ADR 0288).
//!
//! The [ledger](super::ledger) names the verified checkpoints. No checkpoint publishes files.

pub mod observation;

use crate::Result;
use crate::ids::{RunId, TaskId, WorkspaceId};
use crate::task::{RunAuthority, TaskRun};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The storage key of a volume and its archives. It stays the same across lease changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScratchSpace {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
}

impl TaskRun {
	fn scratch_key(&self) -> ScratchSpace {
		ScratchSpace {
			workspace_id: self.workspace_id,
			task_id: self.task_id,
			run_id: self.id,
		}
	}

	/// Authorize creating or mounting this Run's own volume.
	pub fn scratch_space(
		&self,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<ScratchSpace> {
		self.admits(authority, now)?;
		Ok(self.scratch_key())
	}

	/// Authorize accessing this Run's volume under bounded settling authority verified by
	/// the application layer (`admit_settling`, ADR 0295 CK15).
	pub fn scratch_space_for_settling(&self, authority: &RunAuthority) -> Result<ScratchSpace> {
		if *authority != self.authority() {
			return Err(crate::task::run::RunRefusal::Superseded.into());
		}
		Ok(self.scratch_key())
	}

	/// On termination, reclaim the whole namespace, including every checkpoint.
	/// A pause or an expired lease must preserve it.
	pub fn scratch_to_delete(&self) -> Option<ScratchSpace> {
		self.phase.has_ended().then(|| self.scratch_key())
	}

	/// Name the checkpoint that the current lease has committed.
	pub fn checkpoint_scratch(
		&mut self,
		authority: &RunAuthority,
		id: Uuid,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.admits(authority, now)?;
		self.scratch_checkpoint_id = Some(id);
		Ok(())
	}

	/// Name the final checkpoint committed while bounded settling authority holds (ADR 0295 CK15).
	pub fn checkpoint_scratch_settling(
		&mut self,
		authority: &RunAuthority,
		id: Uuid,
	) -> Result<()> {
		if *authority != self.authority() {
			return Err(crate::task::run::RunRefusal::Superseded.into());
		}
		self.scratch_checkpoint_id = Some(id);
		Ok(())
	}

	/// After volume loss, go on from `checkpoint`, or from an empty volume. `has_gap` says whether
	/// files of completed steps can be missing.
	pub fn restore_scratch(
		&mut self,
		authority: &RunAuthority,
		checkpoint: Option<Uuid>,
		has_gap: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.admits(authority, now)?;
		self.scratch_checkpoint_id = checkpoint;
		self.scratch_gap_detected = has_gap;
		Ok(())
	}
}

#[cfg(test)]
mod tests;
