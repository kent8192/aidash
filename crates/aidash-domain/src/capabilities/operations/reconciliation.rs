//! What a worker holds of an operation while it settles what the Runner did, and when that is
//! still the operation it started from.
use super::OperationState;
use crate::{
	ids::{RunId, WorkspaceId},
	task::TaskRun,
};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub run_id: RunId,
	pub digest: String,
	pub kind: String,
	pub state: OperationState,
	pub input: Value,
	pub result: Value,
	pub runner_instance: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
	pub admission: bool,
	pub output_bytes: u64,
	pub read_bytes: usize,
	pub maximum_seconds: u64,
}

impl Snapshot {
	pub fn active(&self) -> bool {
		self.state.active()
	}

	/// Whether the operation is only to be stopped: somebody asked for that, commands are
	/// turned off, or the Run that started it is over. A Run that merely waits, or that another
	/// worker took up, keeps what it started.
	pub fn cancelling(&self, limits: Limits, run: &TaskRun) -> bool {
		!limits.admission || self.state == OperationState::Cancelling || run.phase.has_ended()
	}

	/// Whether the Runner that answers is not the one that was sent the operation. A cancel
	/// needs a positive match, because a Runner that never had the operation cannot stop it.
	pub fn runner_changed(&self, instance: &str, cancelling: bool) -> bool {
		if cancelling {
			self.runner_instance.as_deref() != Some(instance)
		} else {
			self.runner_instance
				.as_deref()
				.is_some_and(|old| old != instance)
		}
	}
}

/// Whether nothing about the operation moved between the read a worker acted on and the write
/// of what it learned.
pub fn state_matches(
	current: &Snapshot,
	expected: &Snapshot,
	current_cancelling: bool,
	expected_cancelling: bool,
) -> bool {
	current.active() && current_cancelling == expected_cancelling && current == expected
}

#[cfg(test)]
mod tests;
