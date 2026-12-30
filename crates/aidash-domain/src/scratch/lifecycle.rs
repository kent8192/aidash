//! Run-private volumes and immutable recovery copies (ADR 0288).
//!
//! The storage adapter saves checkpoint manifests beside the archives. It presents only
//! committed manifests, with digests measured again on read. No checkpoint publishes files.

pub mod observation;
pub mod pod;

use crate::ids::{ExecutionGeneration, RunId, TaskId, WorkspaceId};
use crate::task::{RunAuthority, TaskRun};
use crate::{Error, Result};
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

/// Metadata of a copy taken while the Run held a lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchCheckpoint {
	pub id: Uuid,
	pub space: ScratchSpace,
	pub execution_generation: ExecutionGeneration,
	pub through_step: u64,
	pub sha256: String,
	pub saved_at: DateTime<Utc>,
}

fn hex(digest: &str) -> &str {
	digest.strip_prefix("sha256:").unwrap_or(digest)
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

	/// On termination, reclaim the whole namespace, including every checkpoint.
	/// A pause or an expired lease must preserve it.
	pub fn scratch_to_delete(&self) -> Option<ScratchSpace> {
		self.phase.has_ended().then(|| self.scratch_key())
	}

	/// Commit the archive with the digest the host measured while saving it.
	pub fn checkpoint_scratch(
		&mut self,
		authority: &RunAuthority,
		id: Uuid,
		through_step: u64,
		sha256: &str,
		now: DateTime<Utc>,
	) -> Result<ScratchCheckpoint> {
		let space = self.scratch_space(authority, now)?;
		if !crate::registry::valid_digest(sha256) {
			return Err(Error::Invalid("invalid archive digest".into()));
		}
		self.scratch_checkpoint_id = Some(id);
		Ok(ScratchCheckpoint {
			id,
			space,
			execution_generation: authority.generation,
			through_step,
			sha256: hex(sha256).to_owned(),
			saved_at: now,
		})
	}

	/// After volume loss, select the most advanced intact copy of this Run. A missing
	/// archive has no measured digest and is omitted. An empty result starts a new volume.
	/// A digest comes from the read of the archive itself, never from its manifest.
	pub fn restore_scratch<'a>(
		&mut self,
		authority: &RunAuthority,
		last_step: u64,
		copies: impl IntoIterator<Item = (&'a ScratchCheckpoint, &'a str)>,
		now: DateTime<Utc>,
	) -> Result<Option<Uuid>> {
		let space = self.scratch_space(authority, now)?;
		let newest = copies
			.into_iter()
			.filter_map(|(copy, measured)| {
				(copy.space == space
					&& copy.execution_generation > ExecutionGeneration::FIRST
					&& copy.execution_generation <= authority.generation
					&& copy.through_step <= last_step
					&& crate::registry::valid_digest(measured)
					&& hex(&copy.sha256) == hex(measured))
				.then_some(copy)
			})
			.max_by_key(|copy| (copy.through_step, copy.execution_generation, copy.saved_at));
		self.scratch_checkpoint_id = newest.map(|copy| copy.id);
		self.scratch_gap_detected = last_step > newest.map_or(0, |copy| copy.through_step);
		Ok(self.scratch_checkpoint_id)
	}
}

/// What the host must do after persisting a Pod transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
	StopPod {
		pod_generation: std::num::NonZeroU64,
	},
	DeletePod {
		pod_generation: std::num::NonZeroU64,
	},
	ForgetPod,
}

/// Why a Runner observation did not advance a Pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
	Stale,
	Duplicate,
	Unrelated,
	Unexpected,
}

#[cfg(test)]
mod tests;
