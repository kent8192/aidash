//! The operation result a Run reads, and the smaller forms that a waiting Run keeps of it.
use super::OperationState;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A stored operation, borrowed for the result it is shown as.
#[derive(Debug, Clone, Copy)]
pub struct OperationView<'a> {
	pub id: Uuid,
	pub kind: &'a str,
	pub state: OperationState,
	pub input: &'a serde_json::Value,
	pub result: &'a serde_json::Value,
}

impl OperationView<'_> {
	/// When a running command's Time Limit ends: the start the runner reported
	/// plus the limit. An operation that has not started or has ended has none.
	pub fn command_deadline(&self) -> Option<chrono::DateTime<chrono::Utc>> {
		let started = self.result["started_at"].as_f64()?;
		let seconds = self.input["seconds"].as_f64()?;
		chrono::DateTime::from_timestamp_micros(((started + seconds) * 1_000_000.0) as i64)
	}
}

/// One image a Python cell displayed, saved in the Run's Scratch Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Display {
	/// Relative to the Scratch Space root, as `file_read` takes it.
	pub path: String,
	pub digest: String,
	pub size: u64,
	pub media_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationResult {
	pub operation_id: Uuid,
	pub kind: String,
	pub status: String,
	pub termination_confirmed: bool,
	pub session_id: Option<Uuid>,
	pub displays: Vec<Display>,
	pub exit_code: Option<i64>,
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub output: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub output_unchanged: bool,
	/// Actual starting byte when an input offset was clamped or split a UTF-8 scalar.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub corrected_offset: Option<usize>,
	pub next_offset: Option<usize>,
	/// When a running command will be stopped. Absent before it starts and after it ends.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub operation_deadline: Option<chrono::DateTime<chrono::Utc>>,
	pub truncated: bool,
	pub effects_may_have_occurred: bool,
	pub error: Option<crate::capabilities::errors::CapabilityError>,
	/// Seconds since the Runner last obtained the output preview.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub output_stale_seconds: Option<u64>,
	/// How long the command ran, in milliseconds, as the Runner measured it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub runtime_millis: Option<u64>,
	/// Whether the operation's deadline, rather than its command, ended it. Absent when the
	/// Runner could not tell.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deadline_expired: Option<bool>,
	/// Background process adopted after the foreground command exited.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub left_running: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_reason: Option<String>,
	/// Why a command that has not started is still waiting, for example for an Execution Pod.
	/// Absent once it starts or ends.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub waiting_reason: Option<String>,
}

/// Shared by operation admission, polling and the scheduler's SQL predicate.
pub const ACTIVE_OPERATION_STATES: [&str; 4] = ["prepared", "submitted", "running", "cancelling"];

/// Common to full projections, External Agent jobs and compact persisted waits.
/// A blocked call carries an invocation key, not a UUID.
#[derive(Deserialize, Default)]
pub struct OperationHeader {
	pub operation_id: Option<String>,
	pub status: Option<String>,
	pub kind: Option<String>,
}

impl OperationHeader {
	pub fn active(&self) -> bool {
		self.status
			.as_deref()
			.is_some_and(|status| ACTIVE_OPERATION_STATES.contains(&status))
	}

	pub fn id(&self) -> Option<Uuid> {
		self.operation_id.as_deref()?.parse().ok()
	}

	/// A Shell or Python call whose outcome is final.
	pub fn settled_command(&self) -> bool {
		matches!(self.kind.as_deref(), Some("shell" | "code_interpreter"))
			&& matches!(
				self.status.as_deref(),
				Some("completed" | "failed" | "cancelled" | "withdrawn" | "uncertain")
			)
	}
}

/// The part of a command's result that its output page is drawn from.
#[derive(Debug, Deserialize, Default)]
pub struct CommandPage {
	#[serde(default)]
	pub output: String,
	pub exit_code: Option<i64>,
	#[serde(default)]
	pub truncated: bool,
	pub next_offset: Option<usize>,
	pub error: Option<crate::tool::receipts::ReceiptError>,
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn persisted_operation_receipts_distinguish_active_terminal_and_unknown_states() {
		for (status, active, settled) in [
			("prepared", true, false),
			("submitted", true, false),
			("running", true, false),
			("cancelling", true, false),
			("completed", false, true),
			("failed", false, true),
			("cancelled", false, true),
			("withdrawn", false, true),
			("uncertain", false, true),
			("unknown", false, false),
		] {
			for (kind, command) in [
				("shell", true),
				("code_interpreter", true),
				("document_read", false),
			] {
				let header =
					OperationHeader::deserialize(&json!({"kind":kind,"status":status})).unwrap();
				assert_eq!(
					(header.active(), header.settled_command()),
					(active, settled && command),
					"{kind} {status}"
				);
			}
		}
	}

	#[test]
	fn an_output_page_reads_the_error_of_a_command_as_it_was_recorded() {
		for (wire, expected) in [
			(
				json!({"error":{"code":"NO","message":"denied"},"exit_code":2}),
				Some("NO: denied"),
			),
			(json!({"error":"stopped"}), Some("stopped")),
			(json!({"output":"done","exit_code":0}), None),
		] {
			let page = CommandPage::deserialize(&wire).unwrap();
			assert_eq!(
				page.error.map(|error| error.command_message()).as_deref(),
				expected
			);
		}
	}
}
