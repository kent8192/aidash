//! Which copies of its Scratch Space a Run has committed. Storage also holds copies that no
//! transaction ever committed, and nothing in them tells so: only these names lead to one that a
//! recovery may use.
use super::*;
use aidash_domain::ScratchCheckpoint;
use serde::{Deserialize, Serialize};

const FAILED: &str = "scratch_save_failed_at";
const COMMITTED: &str = "scratch_committed";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedCopy {
	pub id: Uuid,
	/// `None` for a copy that was committed before this list was kept.
	pub sha256: Option<String>,
	pub saved_at: Option<DateTime<Utc>>,
}

impl CommittedCopy {
	fn of(copy: &ScratchCheckpoint) -> Self {
		Self {
			id: copy.id,
			sha256: Some(copy.sha256.clone()),
			saved_at: Some(copy.saved_at),
		}
	}
}

/// What to fall back to from a copy with the digest `sha256`. Most steps change no file, and a copy
/// of the same files is no way back from a damaged one, so the last one that differs comes first.
pub fn scratch_fallback<'a>(
	committed: &'a [CommittedCopy],
	sha256: &str,
) -> Option<&'a CommittedCopy> {
	committed
		.iter()
		.find(|copy| copy.sha256.as_deref() != Some(sha256))
		.or(committed.first())
}

impl TaskState {
	/// Expose the time of an outstanding save failure without disclosing file names.
	pub fn scratch_save_failed_at(&self, run: RunId) -> Result<Option<DateTime<Utc>>> {
		self.kept(run, FAILED)
	}

	/// The copies of the Scratch Space of `run` that recovery may use, the newest first.
	pub fn committed_scratch(&self, run: RunId) -> Result<Vec<CommittedCopy>> {
		let Some(newest) = self.run(run)?.scratch_checkpoint_id else {
			return Ok(Vec::new());
		};
		let committed: Vec<CommittedCopy> = self.kept(run, COMMITTED)?.unwrap_or_default();
		if committed.first().is_some_and(|copy| copy.id == newest) {
			return Ok(committed);
		}
		Ok(vec![CommittedCopy {
			id: newest,
			sha256: None,
			saved_at: None,
		}])
	}

	/// Forget the copies of a Run whose storage is purged. Returns whether any were kept.
	pub fn forget_scratch(&mut self, run: RunId) -> bool {
		self.contexts
			.get_mut(&run)
			.and_then(serde_json::Value::as_object_mut)
			.is_some_and(|context| context.remove(COMMITTED).is_some())
	}

	/// Whether [`forget_scratch`](Self::forget_scratch) has anything to forget.
	pub fn keeps_scratch(&self, run: RunId) -> bool {
		self.contexts
			.get(&run)
			.is_some_and(|context| context.get(COMMITTED).is_some())
	}
}

impl WorkspaceState {
	/// A stale Worker must never mark its replacement's checkpoint as unsaved.
	pub fn scratch_save_failed(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<()> {
		self.admit(auth, now)?;
		self.task_mut(auth.task_id)?.keep(auth.run_id, FAILED, &now)
	}

	/// Commit a copy of the Scratch Space that goes through `step`.
	pub fn commit_scratch(
		&mut self,
		auth: RunAuthority,
		id: Uuid,
		step: u64,
		sha256: &str,
		now: DateTime<Utc>,
	) -> Result<ScratchCheckpoint> {
		self.admit(auth, now)?;
		let task = self.task_mut(auth.task_id)?;
		let before = task.committed_scratch(auth.run_id)?;
		let copy = task
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?
			.checkpoint_scratch(&auth, id, step, sha256, now)?;
		let fallback = scratch_fallback(&before, &copy.sha256).cloned();
		let committed: Vec<_> = std::iter::once(CommittedCopy::of(&copy))
			.chain(fallback)
			.collect();
		task.keep(auth.run_id, COMMITTED, &committed)?;
		if let Some(context) = task
			.contexts
			.get_mut(&auth.run_id)
			.and_then(serde_json::Value::as_object_mut)
		{
			context.remove(FAILED);
		}
		Ok(copy)
	}

	/// Go back to the most advanced intact one of `copies`, each with its digest measured now. Those
	/// that were committed after it are of no use any more.
	pub fn restore_scratch<'a>(
		&mut self,
		auth: RunAuthority,
		last_step: u64,
		copies: impl IntoIterator<Item = (&'a ScratchCheckpoint, &'a str)> + Clone,
		now: DateTime<Utc>,
	) -> Result<Option<Uuid>> {
		self.admit(auth, now)?;
		let task = self.task_mut(auth.task_id)?;
		let mut committed = task.committed_scratch(auth.run_id)?;
		let selected = task
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?
			.restore_scratch(&auth, last_step, copies.clone(), now)?;
		let copy = copies
			.into_iter()
			.map(|(copy, _)| copy)
			.find(|copy| Some(copy.id) == selected);
		let place = committed.iter().position(|copy| Some(copy.id) == selected);
		committed.drain(..place.unwrap_or(committed.len()));
		match (copy, committed.first_mut()) {
			(Some(copy), Some(first)) => *first = CommittedCopy::of(copy),
			(Some(copy), None) => committed.push(CommittedCopy::of(copy)),
			(None, _) => {}
		}
		if committed.is_empty() {
			task.forget_scratch(auth.run_id);
		} else {
			task.keep(auth.run_id, COMMITTED, &committed)?;
		}
		Ok(selected)
	}
}
