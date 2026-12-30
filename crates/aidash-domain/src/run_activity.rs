//! What a Run did, step by step, in one form for Aidash's own loop and every External Agent
//! (ADR 0288).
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
		let is_named = |text: &str| names_credentials(text, harness_kind);
		if is_named(&new.label)
			|| new.status.as_deref().is_some_and(is_named)
			|| new
				.payload
				.iter()
				.any(|(key, value)| is_named(key) || any_text(value, &is_named))
		{
			return refuse("an activity cannot name a credential profile or a secret's path");
		}
		let label = headline(&new.label);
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
			label,
			status: new
				.status
				.map(|status| headline(&status))
				.filter(|status| !status.is_empty()),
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

/// A tool's title can be a whole script. People see its first line's worth.
fn headline(text: &str) -> String {
	let line: String = text
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.chars()
		.filter(|c| !c.is_control())
		.collect();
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

/// Whether a path anywhere in `text` leads to where credentials are mounted.
fn names_credentials(text: &str, harness: HarnessKind) -> bool {
	// The home directory of an External Agent is its signed-in account.
	let text = if harness.is_external() {
		&text
			.replace("${HOME}", "/profile")
			.replace("$HOME", "/profile")
	} else {
		text
	};
	text.split(|c: char| !(c.is_alphanumeric() || "/._-~".contains(c)))
		.any(|word| match word.strip_prefix('~') {
			Some(path) if path.starts_with('/') => harness.is_external(),
			_ => word.starts_with('/') && leads_to_credentials(word),
		})
}

fn leads_to_credentials(path: &str) -> bool {
	let mut parts = Vec::new();
	for part in path.split('/') {
		match part {
			"" | "." => {}
			".." => {
				parts.pop();
			}
			part => parts.push(part),
		}
	}
	let path = format!("/{}/", parts.join("/"));
	CREDENTIAL_ROOTS.iter().any(|root| path.starts_with(root))
}

#[cfg(test)]
mod tests;
