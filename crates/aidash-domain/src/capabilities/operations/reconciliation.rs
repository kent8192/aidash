//! Reconciliation retains a complete durable operation snapshot and its writer fence.
use super::OperationState;
use crate::{RunControl, RunMetadata};
use serde_json::Value;
use uuid::Uuid;
#[derive(Clone)]
pub struct Snapshot {
	pub id: Uuid,
	pub area_id: Uuid,
	pub run_id: Uuid,
	pub tenant: String,
	pub principal: String,
	pub credential_id: Uuid,
	pub subjects: Value,
	pub digest: String,
	pub kind: String,
	pub state: OperationState,
	pub epoch: i64,
	pub generation: i64,
	pub revision: i64,
	pub policy_revision: i64,
	pub input: Value,
	pub result: Value,
	pub runner_instance: Option<String>,
}
#[derive(Clone)]
pub struct Area {
	pub id: Uuid,
	pub thread_id: Uuid,
	pub generation: i64,
	pub revision: i64,
	pub epoch: i64,
	pub manifest: Value,
}
#[derive(Clone, Copy)]
pub struct Limits {
	pub admission: bool,
	pub working_bytes: u64,
	pub output_bytes: u64,
	pub read_bytes: usize,
	pub maximum_seconds: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterFence {
	pub epoch: i64,
	pub generation: i64,
	pub revision: i64,
}
impl WriterFence {
	pub fn next(
		self,
		current: Self,
		state: OperationState,
		event: super::OperationEvent,
	) -> crate::Result<super::OperationTransition> {
		if self != current {
			return Err(crate::Error::Conflict("operation writer changed".into()));
		}
		state.next(event)
	}
}
impl Area {
	pub fn writer(&self) -> WriterFence {
		WriterFence {
			epoch: self.epoch,
			generation: self.generation,
			revision: self.revision,
		}
	}
}
impl Snapshot {
	pub fn writer(&self) -> WriterFence {
		WriterFence {
			epoch: self.epoch,
			generation: self.generation,
			revision: self.revision,
		}
	}
	pub fn active(&self) -> bool {
		self.state.active()
	}
	pub fn writer_matches(&self, area: &Area) -> bool {
		self.writer() == area.writer()
	}
	pub fn cancelling(&self, limits: Limits, run: &RunMetadata) -> bool {
		!limits.admission
			|| self.state == OperationState::Cancelling
			|| run.control == RunControl::Cancelled
			|| run.phase.is_terminal()
	}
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
#[cfg(test)]
mod tests;
pub fn state_matches(
	current: &Snapshot,
	expected: &Snapshot,
	current_cancelling: bool,
	expected_cancelling: bool,
) -> bool {
	current.active()
		&& current_cancelling == expected_cancelling
		&& current.id == expected.id
		&& current.area_id == expected.area_id
		&& current.run_id == expected.run_id
		&& current.digest == expected.digest
		&& current.policy_revision == expected.policy_revision
		&& current.state == expected.state
		&& current.writer() == expected.writer()
		&& current.runner_instance == expected.runner_instance
		&& current.result == expected.result
}
