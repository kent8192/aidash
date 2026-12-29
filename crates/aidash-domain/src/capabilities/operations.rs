//! The operations a Run starts in its Execution Pod: what a request may ask for, and how one
//! that was sent is followed to its end.
use crate::{Result, capabilities::faults::PodFault, ids::RunId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

mod lifecycle;
pub use lifecycle::{OperationEvent, OperationState, OperationTransition};

pub mod erasure;
pub mod processing;
pub mod projection;
pub mod reconciliation;
pub mod runner;
pub mod withdrawal;

/// Where a file that a Run reads by its id is kept. A file of the Run's own Scratch Space has no id
/// and is named by its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileScope {
	/// An Agent version's Reference Documents, read by the Runs of that version only (#624).
	ReferenceDocuments,
	/// The files people keep in the Workspace.
	WorkspaceFiles,
	/// The saved versions that the Runs of a Task handed to one another.
	Artifacts,
}

/// One immutable file version a Run may read, named by its scope, id and version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountedFile {
	pub scope: FileScope,
	pub file_id: Uuid,
	pub version: i32,
	pub path: String,
	pub digest: String,
	pub size: u64,
	pub media_type: String,
}

/// How long a Background process may run when the Workspace sets no ceiling of its own.
pub const DEFAULT_BACKGROUND_MAXIMUM_SECONDS: u64 = 14_400;
/// The longest ceiling a Workspace may set for Background processes.
pub const BACKGROUND_MAXIMUM_SECONDS: u64 = 86_400;

/// Linux `MAX_ARG_STRLEN`: the most bytes of one argv string, 32 pages of
/// 4 KiB including its terminating NUL.
pub const MAX_ARG_STRLEN: usize = 32 * 4096;
/// The longest command or Python cell a Runner accepts. It travels whole in
/// one argv string, sometimes base64-encoded (4/3 larger), so half of
/// [`MAX_ARG_STRLEN`] keeps it under the kernel's limit. It follows the
/// kernel, not a setting (ADR 0146 amendment, #1168 decision 11).
pub const COMMAND_BYTES: usize = MAX_ARG_STRLEN / 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellRequest {
	pub idempotency_key: Uuid,
	pub command: String,
	pub timeout_seconds: Option<u64>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub background: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub notify_on_exit: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct AdmissionLimits {
	pub admission: bool,
	/// The time limit of a command that names none.
	pub operation_seconds: u64,
	pub maximum_seconds: u64,
}

impl ShellRequest {
	pub fn seconds(&self, limits: AdmissionLimits) -> Result<u64> {
		let seconds = self.timeout_seconds.unwrap_or(limits.operation_seconds);
		if self.command.len() > COMMAND_BYTES {
			return Err(PodFault::ShellCommandTooLong {
				maximum_bytes: COMMAND_BYTES as u64,
			}
			.into());
		}
		if self.command.is_empty() || seconds == 0 || seconds > limits.maximum_seconds {
			return Err(PodFault::InvalidShellLimit {
				maximum_seconds: limits.maximum_seconds,
			}
			.into());
		}
		Ok(seconds)
	}

	pub fn digest(&self, kind: &str, run: RunId, extra: &Value) -> String {
		crate::registry::rules::digest(&json!([kind, run, self, extra]))
	}

	pub fn key(&self, run: RunId) -> String {
		format!("core:{run}:{}", self.idempotency_key)
	}
}

/// What a poll or a cancel compares with the operation it names, so that a Run reaches only
/// the operations it started itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationScope {
	pub run_id: RunId,
	pub kind: String,
	pub state: OperationState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cancellation {
	pub state: OperationState,
	pub result: Option<Value>,
	pub never_dispatched: bool,
}

impl OperationScope {
	pub fn visible_to(&self, run: RunId, kind: &str) -> bool {
		self.run_id == run && self.kind == kind
	}

	pub fn cancellation(&self) -> Option<Cancellation> {
		let transition = self.state.next(OperationEvent::Cancel).ok()?;
		let never_dispatched = transition.never_dispatched;
		Some(Cancellation {
			state: transition.state,
			result: never_dispatched
				.then(|| json!({"termination_confirmed":true,"effects_may_have_occurred":false})),
			never_dispatched,
		})
	}
}

/// What a cancel asks the Runner to refuse, if the operation may not have
/// reached it. `dispatch_pending` records the intent to send, not whether the
/// send arrived: the Runner may hold the operation already, or receive it later
/// from a send its caller gave up on. Only the Runner can settle that, and only
/// the one this intent was recorded against, so it compares itself to `instance`
/// and refuses any later send under the lock that accepts one.
pub fn undelivered_refusal(result: &Value, digest: &str, instance: Option<&str>) -> Option<Value> {
	if result["dispatch_pending"] != true {
		return None;
	}
	instance.map(|instance| json!({"digest":digest,"instance":instance}))
}

#[cfg(test)]
mod tests;
