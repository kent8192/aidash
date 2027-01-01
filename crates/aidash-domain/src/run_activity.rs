//! What a Run did, step by step, in one form for Aidash's own loop and every External Agent
//! (ADR 0291).
//!
//! `Graph View` replays it beside the Board. It tells what happened and when, how much of the
//! Workspace reached the model and what that cost. It never names where credentials are kept.
use crate::external_agent::Harness;
use crate::ids::{ActivityId, RunId, TaskId, WorkspaceId};
use crate::task::TaskRun;
use crate::text::text_enum;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value};

mod content;
mod diff;
mod redaction;
mod source;
mod tool_kind;
pub use content::{ContentState, NewContent, RunActivityContent, RunActivityDetail};
pub use diff::FileDiff;
use redaction::text_names_credentials;
pub use redaction::{REDACTED, names_credentials, redact_activity, redact_text, redact_value};
pub use source::SharedSource;
pub use tool_kind::ToolKind;

/// What the `tool_name` of a step begins with if the harness of an External Agent tells about a tool
/// of Aidash's own server. Aidash carried the call out and has recorded it in another step.
pub const TOLD_AGAIN: &str = "mcp__aidash_coordination__";

const MAX_HEADLINE_CHARS: usize = 200;

/// Where credentials are mounted: the account an External Agent is signed in to, and what
/// Kubernetes and Aidash hand to a Pod. `/var/run` is another name for `/run`.
const CREDENTIAL_ROOTS: [&str; 5] = [
	"/profile/",
	"/run/secrets/",
	"/var/run/secrets/",
	"/run/aidash/",
	"/var/run/aidash/",
];

text_enum! {
	/// What executed a step.
	pub enum HarnessKind {
		/// Aidash's own loop over a Model.
		InternalModel => "internal_model",
		ClaudeCode => "claude_code",
		Codex => "codex",
		Antigravity => "antigravity",
	}

	pub enum RunActivityKind {
		/// A paid call of a model left.
		DispatchStarted => "dispatch_started",
		DispatchFinished => "dispatch_finished",
		/// An External Agent received a prompt.
		AcpTurnStarted => "acp_turn_started",
		AcpTurnFinished => "acp_turn_finished",
		ToolCall => "tool_call",
		/// News of a tool call that was recorded before.
		ToolUpdate => "tool_update",
		PlanUpdate => "plan_update",
		/// A call that concerns the other participants: a Message, a Work Claim, an Artifact.
		CoordinationCall => "coordination_call",
		/// The Agent read a Notice.
		NoticeDelivered => "notice_delivered",
		/// A file or Artifact of the Workspace reached the model.
		SourceRead => "source_read",
		/// Execution Pod lifecycle transition (created, reused, released, discarded, lost).
		ExecutionPod => "execution_pod",
		/// Run environment event (checkpoint saved/failed, restored, packages changed, image pinned/replaced).
		Environment => "environment",
	}
}

impl HarnessKind {
	pub fn is_external(self) -> bool {
		match self {
			Self::InternalModel => false,
			Self::ClaudeCode | Self::Codex | Self::Antigravity => true,
		}
	}
}

impl From<Harness> for HarnessKind {
	fn from(harness: Harness) -> Self {
		match harness {
			Harness::ClaudeCode => Self::ClaudeCode,
			Harness::Codex => Self::Codex,
			Harness::Antigravity => Self::Antigravity,
		}
	}
}

/// One step as whoever saw it reports it.
#[derive(Debug, Clone)]
pub struct NewActivity {
	pub kind: RunActivityKind,
	/// What people read first. Recorded as one line and cut where it gets long.
	pub label: String,
	pub status: Option<String>,
	pub started_at: DateTime<Utc>,
	pub finished_at: Option<DateTime<Utc>>,
	pub usage: ActivityUsage,
	pub payload: Map<String, Value>,
}

/// What one step read and cost. `None` is what nobody reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActivityUsage {
	pub input_tokens: Option<u64>,
	pub output_tokens: Option<u64>,
	pub cost_nanocredits: Option<i64>,
	pub source_bytes_read: u64,
}

/// One recorded step of a Run.
///
/// It has no deserializer: what an adapter reports becomes one only through
/// [`record`](Self::record), which refuses to name credentials.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct RunActivity {
	pub id: ActivityId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	/// Its place among the steps of the Run.
	pub sequence: u64,
	pub harness_kind: HarnessKind,
	pub activity_kind: RunActivityKind,
	pub label: String,
	pub status: Option<String>,
	pub started_at: DateTime<Utc>,
	pub finished_at: Option<DateTime<Utc>>,
	pub input_tokens: Option<u64>,
	pub output_tokens: Option<u64>,
	pub cost_nanocredits: Option<i64>,
	/// How much of the Workspace's files and Artifacts this step gave the model.
	pub source_bytes_read: u64,
	pub payload: Map<String, Value>,
}

impl RunActivity {
	/// Record a step of `run`. It takes no authority: what happened stays true once the Run has
	/// ended or another Worker has taken it over.
	pub fn record(
		id: ActivityId,
		run: &TaskRun,
		harness_kind: HarnessKind,
		sequence: u64,
		new: NewActivity,
	) -> Result<Self> {
		let refuse = |why: &str| Err(Error::Invalid(why.into()));
		let ActivityUsage {
			input_tokens,
			output_tokens,
			cost_nanocredits,
			source_bytes_read,
		} = new.usage;
		if matches!(
			new.kind,
			RunActivityKind::AcpTurnStarted | RunActivityKind::AcpTurnFinished
		) && !harness_kind.is_external()
		{
			return refuse("only an External Agent takes ACP turns");
		}
		if new.finished_at.is_some_and(|end| end < new.started_at) {
			return refuse("an activity cannot finish before it starts");
		}
		if cost_nanocredits.is_some_and(|cost| cost < 0)
			|| [
				Some(sequence),
				input_tokens,
				output_tokens,
				Some(source_bytes_read),
			]
			.into_iter()
			.flatten()
			.any(|count| i64::try_from(count).is_err())
		{
			return refuse("the counts and the cost of an activity are from 0 to 2^63 - 1");
		}
		// Checked as they are recorded: leaving out a control character can complete a path.
		let label = one_line(&new.label);
		let status = new
			.status
			.map(|status| one_line(&status))
			.filter(|status| !status.is_empty());
		let is_named = |text: &str| text_names_credentials(text, harness_kind);
		if is_named(&label)
			|| status.as_deref().is_some_and(is_named)
			|| new
				.payload
				.iter()
				.any(|(key, value)| is_named(key) || any_text(value, &is_named))
		{
			return refuse("an activity cannot name a credential profile or a secret's path");
		}
		if label.is_empty() {
			return refuse("an activity needs a label");
		}
		Ok(Self {
			id,
			workspace_id: run.workspace_id,
			task_id: run.task_id,
			run_id: run.id,
			sequence,
			harness_kind,
			activity_kind: new.kind,
			label: shortened(label),
			status: status.map(shortened),
			started_at: new.started_at,
			finished_at: new.finished_at,
			input_tokens,
			output_tokens,
			cost_nanocredits,
			source_bytes_read,
			payload: new.payload,
		})
	}
}

fn one_line(text: &str) -> String {
	text.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.replace(char::is_control, "")
}

/// The first line of `text` that says something, as short as a label.
pub fn first_line(text: &str) -> Option<String> {
	text.lines()
		.map(one_line)
		.find(|line| !line.is_empty())
		.map(shortened)
}

/// A tool's title can be a whole script. People see its first line's worth.
fn shortened(line: String) -> String {
	match line.char_indices().nth(MAX_HEADLINE_CHARS) {
		Some((end, _)) => format!("{}…", &line[..end]),
		None => line,
	}
}

fn any_text(value: &Value, test: &impl Fn(&str) -> bool) -> bool {
	match value {
		Value::String(text) => test(text),
		Value::Array(items) => items.iter().any(|item| any_text(item, test)),
		Value::Object(fields) => fields
			.iter()
			.any(|(key, value)| test(key) || any_text(value, test)),
		Value::Null | Value::Bool(_) | Value::Number(_) => false,
	}
}

#[cfg(test)]
mod tests;
