//! Operation output projection borrows its durable input and result without native row types.
use super::MountedFile as FileEntry;
use super::OperationState;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
pub struct OperationView<'a> {
	pub id: Uuid,
	pub area_id: Uuid,
	pub kind: &'a str,
	pub state: OperationState,
	pub generation: i64,
	pub revision: i64,
	pub epoch: i64,
	pub policy_revision: i64,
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationResult {
	pub operation_id: Uuid,
	pub kind: String,
	pub status: String,
	pub area_id: Uuid,
	pub generation: i64,
	pub revision: i64,
	pub epoch: i64,
	pub policy_revision: i64,
	pub termination_confirmed: bool,
	pub writer_frozen: bool,
	pub session_id: Option<Uuid>,
	pub displays: Vec<FileEntry>,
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
	/// How long a Completion Gate Check's command ran, in milliseconds, as the
	/// runner measured it. Absent for every other operation.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub runtime_millis: Option<u64>,
	/// Whether the operation's deadline, rather than its command, ended it, as
	/// the runner observed. A Completion Gate Check says so either way, and is
	/// silent when the runner could not tell; any other operation carries it
	/// only when true.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deadline_expired: Option<bool>,
	/// Background process adopted after the foreground command exited.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub left_running: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_reason: Option<String>,
	/// Why a command that has not started is still waiting, for example a busy
	/// Scratch Space. Absent once it starts or ends.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub waiting_reason: Option<String>,
}

/// Shared by operation admission, polling and the scheduler's SQL predicate.
pub const ACTIVE_OPERATION_STATES: [&str; 4] = ["prepared", "submitted", "running", "cancelling"];

/// Common to full projections, external jobs and compact persisted waits.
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

/// Output pages in older invocation journals omit projection metadata and
/// may be nested under result. Keep this adapter out of the writer.
#[derive(Deserialize, Default)]
pub struct CommandPage {
	#[serde(default)]
	pub output: String,
	pub exit_code: Option<i64>,
	#[serde(default)]
	pub truncated: bool,
	pub next_offset: Option<usize>,
	pub error: Option<crate::tool::receipts::ReceiptError>,
}

impl CommandPage {
	pub fn decode(value: &serde_json::Value) -> serde_json::Result<Self> {
		#[derive(Deserialize)]
		struct Envelope {
			result: Option<CommandPage>,
			#[serde(flatten)]
			flat: CommandPage,
		}
		if let Ok(result) = OperationResult::deserialize(value) {
			return Ok(Self {
				output: result.output,
				exit_code: result.exit_code,
				truncated: result.truncated,
				next_offset: result.next_offset,
				error: result.error.map(Into::into),
			});
		}
		let Envelope { result, flat } = Envelope::deserialize(value)?;
		Ok(match result {
			Some(mut inner) => {
				inner.error = inner.error.or(flat.error);
				inner
			}
			None => flat,
		})
	}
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
	fn legacy_command_errors_keep_inner_precedence_and_outer_fallback() {
		for (wire, expected) in [
			(json!({"error":"outer","result":{"error":"inner"}}), "inner"),
			(
				json!({"error":{"code":"NO","message":"denied"},"result":{"exit_code":2}}),
				"NO: denied",
			),
			(json!({"error":"flat"}), "flat"),
		] {
			assert_eq!(
				CommandPage::decode(&wire)
					.unwrap()
					.error
					.unwrap()
					.command_message(),
				expected
			);
		}
	}
}
