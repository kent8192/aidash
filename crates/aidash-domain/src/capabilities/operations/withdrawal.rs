//! What happens to an operation whose Run lost the right to it.
use super::OperationState;
use serde_json::{Value, json};
use uuid::Uuid;

/// Why an operation's authority ended, recorded in its result. A refused request
/// keeps answering that its authority was revoked, not that it expired.
pub const AUTHORITY_WITHDRAWN: &str = "AUTHORITY_WITHDRAWN";

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
	pub operation_id: Uuid,
	pub digest: String,
	pub runner_instance: Option<String>,
	/// Operation kind, such as `shell`.
	pub kind: String,
	pub state: OperationState,
	/// Preserve saved command output while narrowing authority.
	pub result: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Change {
	pub state: OperationState,
	pub result: Value,
}

/// What a cancel proved about the program an operation started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterStop {
	Unconfirmed,
	Confirmed,
	/// It stopped before it started, so the command changed nothing.
	NeverRan,
}

impl WriterStop {
	/// Only a settled outcome can say that nothing ran: an `uncertain` one lost
	/// track of its command, and `absent` says nothing about it at all.
	pub fn from_reply(reply: &Value) -> Self {
		if reply["termination_confirmed"] != true {
			Self::Unconfirmed
		} else if reply["executed"] == false
			&& matches!(
				reply["status"].as_str(),
				Some("completed" | "cancelled" | "failed")
			) {
			Self::NeverRan
		} else {
			Self::Confirmed
		}
	}
}

impl Snapshot {
	pub fn active(&self) -> bool {
		self.state.active()
	}

	pub fn never_dispatched(&self) -> bool {
		self.state == OperationState::Prepared
	}

	/// A withdrawal has already recorded that this operation's authority ended.
	/// The program's stop may still be unconfirmed.
	pub fn marked_withdrawn(&self) -> bool {
		self.result["error"] == AUTHORITY_WITHDRAWN
	}

	pub fn undelivered_refusal(&self) -> Option<Value> {
		if !self.active() {
			return None;
		}
		super::undelivered_refusal(&self.result, &self.digest, self.runner_instance.as_deref())
	}

	/// Cleanup keeps how an ended command turned out and adds only whether it is known to have
	/// stopped.
	pub fn confirm_terminal_stop(&self, stopped: bool) -> Change {
		let mut result = self.result.clone();
		result["termination_confirmed"] = json!(stopped);
		result
			.as_object_mut()
			.expect("operation result object")
			.entry("runner_acknowledged")
			.or_insert(json!(false));
		Change {
			state: self.state,
			result,
		}
	}

	pub fn change(&self, stop: WriterStop) -> crate::Result<Change> {
		let stopped = stop != WriterStop::Unconfirmed;
		let never_dispatched = self.never_dispatched();
		let never_ran = never_dispatched || stop == WriterStop::NeverRan;
		let mut result = self.result.clone();
		result["termination_confirmed"] = json!(stopped);
		result["effects_may_have_occurred"] = json!(!never_ran);
		result["error"] = json!(AUTHORITY_WITHDRAWN);
		if !never_dispatched {
			result
				.as_object_mut()
				.expect("operation result object")
				.entry("runner_acknowledged")
				.or_insert(json!(false));
		}
		Ok(Change {
			state: self
				.state
				.next(super::OperationEvent::Withdraw { stopped })?
				.state,
			result,
		})
	}
}

/// Physical deletion requires both the program's stop and the acknowledgement that its output
/// was saved. Uncertain outcomes never qualify through the never-dispatched shortcut.
pub fn safe_to_erase(state: OperationState, result: &Value, instance: Option<&str>) -> bool {
	let confirmed =
		result["termination_confirmed"] == true && result["runner_acknowledged"] == true;
	match state {
		OperationState::Completed
		| OperationState::Cancelled
		| OperationState::Failed
		| OperationState::Withdrawn => {
			confirmed || (instance.is_none() && result["effects_may_have_occurred"] == false)
		}
		OperationState::Uncertain => confirmed,
		_ => false,
	}
}

#[cfg(test)]
mod tests;
