//! What is recorded of the tools a Run calls and the Notices it reads, the same for both engines.
use aidash_application::{
	Result,
	coordination::{ToolStep, WorkspaceState},
};
use aidash_domain::{
	ArtifactVersionRef, RunAuthority,
	ids::{ClaimId, MessageId},
	message::Author,
	notice::Notice,
	run_activity::{
		ActivityUsage, FileDiff, NewActivity, NewContent, RunActivityKind, SharedSource,
		first_line, names_credentials,
	},
	run_alert::{CallNews, CallOutcome},
	tool::BuiltinTool,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// The arguments that people read beside the name of a tool, as they came.
const PLAIN: [&str; 6] = [
	"file_id",
	"artifact_id",
	"version",
	"agent_id",
	"resource_key",
	"resource_kind",
];
/// How much of a step stays with the Task for good.
const MAX_SUMMARY_BYTES: usize = 2048;

/// A tool call that has its answer.
pub(crate) struct Answered<'a> {
	pub kind: RunActivityKind,
	pub call_id: &'a str,
	pub name: &'a str,
	pub arguments: &'a Value,
	pub result: &'a Value,
	pub source_bytes: Option<u64>,
	/// How many notes a lookup found, and whether there are more.
	pub notes: Option<(usize, bool)>,
	pub started_at: DateTime<Utc>,
}

/// Whether a tool works on what the participants share.
pub(crate) fn concerns_the_others(name: &str) -> bool {
	use BuiltinTool as Tool;
	matches!(
		BuiltinTool::parse(name),
		Some(
			Tool::MessagePost
				| Tool::MessageRead
				| Tool::ParticipantList
				| Tool::PeerWait
				| Tool::MessageSearch
				| Tool::TaskWait
				| Tool::WorkClaim
				| Tool::WorkClaimRenew
				| Tool::WorkClaimRelease
				| Tool::HelpRequest
				| Tool::AgentDiscover
				| Tool::SpecialistCreate
				| Tool::Retire
				| Tool::ArtifactPublish
				| Tool::CandidateSubmit
				| Tool::GoalPropose
				| Tool::HumanRequest
		)
	)
}

pub(crate) fn tool_call(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	call: Answered<'_>,
	now: DateTime<Utc>,
) -> Result<()> {
	let status = status(call.result);
	let (mut summary, mut content) = seen(&call);
	let harness = state.harness_kind(state.task(auth.task_id)?.run(auth.run_id)?)?;
	content.is_confidential = names_credentials(call.arguments, harness);
	peers(state, auth, &call, &mut summary)?;
	let news = CallNews::Answered(CallOutcome::new(
		call.name,
		call.arguments,
		&json!([call.result, call.notes]),
		status.as_deref().is_some_and(has_failed),
	));
	state.record_tool_step(
		auth.task_id,
		auth.run_id,
		ToolStep {
			activity: NewActivity {
				kind: call.kind,
				label: call.name.into(),
				status,
				started_at: call.started_at,
				finished_at: Some(now),
				usage: ActivityUsage {
					source_bytes_read: call.source_bytes.unwrap_or_default(),
					..ActivityUsage::default()
				},
				payload: summary.payload(),
			},
			content,
			news: Some(news),
			is_shown: true,
		},
	)
}

/// Whether a step with this status counts as a failure of its tool. A refusal does: the Agent did
/// not get what it asked for.
pub(crate) fn has_failed(status: &str) -> bool {
	matches!(status, "failed" | "rejected")
}

/// The status that people see. The Agent reads that its command was carried out; people see
/// whether the command succeeded.
fn status(result: &Value) -> Option<String> {
	let data = &result["data"];
	let went_wrong = result["status"] == "done"
		&& (data["exit_code"].as_i64().is_some_and(|code| code != 0)
			|| matches!(data["status"].as_str(), Some("failed" | "timed_out")));
	if went_wrong {
		return Some("failed".into());
	}
	result["status"].as_str().map(Into::into)
}

/// The summary that stays with the Task, and the texts that are kept for a while.
fn seen(call: &Answered<'_>) -> (Summary, NewContent) {
	let (arguments, data) = (call.arguments, &call.result["data"]);
	let tool = BuiltinTool::parse(call.name);
	let is_command = matches!(call.name, "shell" | "code_interpreter");
	let is_file = matches!(call.name, "file_save" | "artifact_publish");
	let argument = |key: &str| arguments[key].as_str();
	let mut summary = Summary::new(Some(call.name));
	summary.set("tool_call_id", json!(call.call_id));
	for key in PLAIN {
		summary.copy(key, &arguments[key]);
	}
	summary.copy("agent_id", &arguments["agent"]["agent_id"]);
	summary.copy("target_run_id", &data["run_id"]);
	if tool == Some(BuiltinTool::MessagePost) {
		summary.copy("message_id", &data["id"]);
		summary.copy("priority", &data["priority"]);
		if let Some(ids) = data["recipient_run_ids"].as_array() {
			summary.set("recipient_run_ids", json!(ids));
			if let [id] = ids.as_slice() {
				summary.copy("target_run_id", id);
			}
		}
	}
	if tool == Some(BuiltinTool::PeerWait) {
		summary.copy("deadline_at", &data["deadline_at"]);
		if let Some(conditions) = data["any_of"].as_array() {
			summary.set("any_of", json!(conditions));
		}
	}
	summary.line("path", argument("path"));
	if call.name == "file_read" {
		summary.copy("as", &arguments["as"]);
		if arguments["as"] == "image" {
			summary.copy("media_type", &data["media_type"]);
			summary.copy("width", &data["width"]);
			summary.copy("height", &data["height"]);
			summary.copy("bytes", &data["bytes"]);
		}
	}
	if call.name == "shell" {
		summary.line("description", argument("description"));
	}
	if is_command {
		summary.line(
			"command_preview",
			argument("command").or_else(|| argument("code")),
		);
		summary.copy("exit_code", &data["exit_code"]);
	}

	let mut content = NewContent {
		tool_call_id: Some(call.call_id.into()),
		..NewContent::default()
	};
	let mut version = (&arguments["artifact_id"], &arguments["version"]);
	if tool == Some(BuiltinTool::ArtifactPublish) && call.result["status"] == "done" {
		version = (&data["id"], &data["version"]);
		summary.copy("artifact_id", version.0);
		summary.copy("version", version.1);
	}
	content
		.sources
		.extend(artifact(version.0, version.1).map(SharedSource::Artifact));
	references(arguments, &mut content.sources);
	references(data, &mut content.sources);

	if tool == Some(BuiltinTool::MemoryLookup) {
		// A note is kept in the Memory and nowhere else, so only its count is recorded.
		summary.line("query", argument("query"));
		if let Some((count, has_more)) = call.notes {
			summary.set("note_count", json!(count));
			summary.set("has_more", json!(has_more));
		}
		content.input = pretty(arguments);
		return (summary, content);
	}
	if matches!(
		tool,
		Some(BuiltinTool::MessageSearch | BuiltinTool::FileSearch)
	) {
		summary.line("query", argument("query"));
	}

	content.output = output(call.result);
	if is_command {
		let command = argument("command").or_else(|| argument("code"));
		content.input = match (command, argument("cwd")) {
			(Some(command), Some(cwd)) => Some(format!("# cwd: {cwd}\n{command}")),
			(Some(command), None) => Some(command.into()),
			(None, _) => pretty(arguments),
		};
	} else if call.name == "apply_patch" {
		let path = argument("path").unwrap_or_default();
		let diff = FileDiff::new(
			path,
			argument("old_text").unwrap_or_default(),
			argument("new_text").unwrap_or_default(),
		);
		summary.diff(&diff);
		content.input = Some(path.into());
		content.diff = Some(diff.text);
	} else if is_file {
		if let Some(text) = argument("content") {
			let name = argument("path").or_else(|| argument("name"));
			let diff = FileDiff::new(name.unwrap_or_default(), "", text);
			if call.name == "file_save" {
				summary.diff(&diff);
			}
			content.diff = Some(diff.text);
		} else if let Some(encoded) = argument("content_base64") {
			content.diff = Some(binary(encoded));
		}
		let mut metadata = arguments.clone();
		if let Some(fields) = metadata.as_object_mut() {
			fields.remove("content");
			fields.remove("content_base64");
		}
		content.input = pretty(&metadata);
	} else {
		content.input = pretty(arguments);
	}
	(summary, content)
}

/// Name whom and what a call concerns that names only a Work Claim or a Message.
fn peers(
	state: &WorkspaceState,
	auth: RunAuthority,
	call: &Answered<'_>,
	summary: &mut Summary,
) -> Result<()> {
	let task = state.task(auth.task_id)?;
	let (arguments, data) = (call.arguments, &call.result["data"]);
	let claim = [
		&arguments["claim_id"],
		&arguments["hold"]["claim_id"],
		&data["claim_id"],
	]
	.into_iter()
	.find_map(|id| id.as_str()?.parse::<ClaimId>().ok())
	.and_then(|id| task.claims.iter().find(|claim| claim.id == id));
	if let Some(claim) = claim {
		summary.line("resource_kind", Some(&claim.resource.resource_kind));
		summary.line("resource_key", Some(&claim.resource.resource_key));
		if claim.holder_run_id != auth.run_id {
			summary.set("target_run_id", json!(claim.holder_run_id));
		}
	}
	let answered = arguments["reply_to_id"]
		.as_str()
		.and_then(|id| id.parse::<MessageId>().ok())
		.and_then(|id| task.messages.iter().find(|message| message.id == id));
	if let Some(Author::Run(run)) = answered.map(|message| &message.author) {
		summary.set("target_run_id", json!(run));
	}
	Ok(())
}

/// What a tool gave back, or why it did not.
fn output(result: &Value) -> Option<String> {
	let data = &result["data"];
	let streams: Vec<_> = ["stdout", "stderr"]
		.iter()
		.filter_map(|key| data[*key].as_str())
		.filter(|text| !text.is_empty())
		.collect();
	if data.get("stdout").is_some() {
		let mut text = String::new();
		for part in streams.into_iter().chain(data["message"].as_str()) {
			if !text.is_empty() && !text.ends_with('\n') {
				text.push('\n');
			}
			text.push_str(part);
		}
		return Some(text);
	}
	if let Some(text) = data["content"].as_str() {
		return Some(text.into());
	}
	if let Some(encoded) = data["content_base64"].as_str() {
		return Some(binary(encoded));
	}
	let told = match (result.get("data"), result.get("error")) {
		(Some(data), _) => data,
		(None, Some(error)) => error,
		(None, None) => result,
	};
	pretty(told)
}

/// What stands for bytes that nobody can read.
fn binary(base64: &str) -> String {
	let bytes = base64.trim_end_matches('=').len() * 3 / 4;
	format!("Binary content, {bytes} bytes")
}

pub(crate) fn artifact(id: &Value, version: &Value) -> Option<ArtifactVersionRef> {
	Some(ArtifactVersionRef {
		artifact_id: id.as_str()?.parse().ok()?,
		version: version.as_i64()?.try_into().ok()?,
	})
}

/// Every File and Artifact version that is named in `value`, however deep.
fn references(value: &Value, found: &mut BTreeSet<SharedSource>) {
	match value {
		Value::Object(fields) => {
			let file = value["file_id"].as_str().and_then(|id| id.parse().ok());
			found.extend(file.map(SharedSource::File));
			let version = artifact(&value["artifact_id"], &value["version"]);
			found.extend(version.map(SharedSource::Artifact));
			for field in fields.values() {
				references(field, found);
			}
		}
		Value::Array(items) => {
			for item in items {
				references(item, found);
			}
		}
		Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
	}
}

/// JSON as people read it, unless there is nothing in it.
pub(crate) fn pretty(value: &Value) -> Option<String> {
	let is_empty = match value {
		Value::Null => true,
		Value::Object(fields) => fields.is_empty(),
		Value::Array(items) => items.is_empty(),
		Value::String(text) => return Some(text.clone()),
		Value::Bool(_) | Value::Number(_) => false,
	};
	(!is_empty)
		.then(|| serde_json::to_string_pretty(value).ok())
		.flatten()
}

/// The few facts about a call that stay with the Task. Each one is short.
pub(crate) struct Summary(Map<String, Value>);

impl Summary {
	pub fn new(tool: Option<&str>) -> Self {
		let mut summary = Self(Map::new());
		summary.line("tool_name", tool);
		summary
	}

	pub fn set(&mut self, key: &str, value: Value) {
		self.0.insert(key.into(), value);
	}

	/// Take over an id, a number or a flag.
	pub fn copy(&mut self, key: &str, value: &Value) {
		match value {
			Value::String(text) => self.line(key, Some(text)),
			Value::Number(_) | Value::Bool(_) => self.set(key, value.clone()),
			Value::Null | Value::Array(_) | Value::Object(_) => {}
		}
	}

	/// The first line of a text.
	pub fn line(&mut self, key: &str, text: Option<&str>) {
		if let Some(line) = text.and_then(first_line) {
			self.set(key, json!(line));
		}
	}

	pub fn diff(&mut self, diff: &FileDiff) {
		self.set("added_lines", json!(diff.added_lines));
		self.set("removed_lines", json!(diff.removed_lines));
	}

	/// The longest facts go first if they are too much together.
	pub fn payload(mut self) -> Map<String, Value> {
		if let Some(Value::Array(locations)) = self.0.get_mut("locations") {
			for location in locations {
				let line = location["path"].as_str().and_then(first_line);
				location["path"] = json!(line);
			}
		}
		let size = |value: &Value| value.to_string().len();
		while self
			.0
			.iter()
			.map(|(k, v)| k.len() + size(v) + 4)
			.sum::<usize>()
			> MAX_SUMMARY_BYTES
		{
			let longest = self.0.iter().max_by_key(|(_, value)| size(value));
			let Some(key) = longest.map(|(key, _)| key.clone()) else {
				break;
			};
			self.0.remove(&key);
		}
		self.0
	}
}

pub(crate) fn notices(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	told: &[Notice],
	now: DateTime<Utc>,
) -> Result<()> {
	for notice in told {
		let kind = serde_json::to_value(&notice.kind)?;
		let latency = (now - notice.created_at).num_milliseconds().max(0);
		let mut payload = Map::from_iter([
			("notice_id".to_owned(), json!(notice.id)),
			("priority".into(), json!(notice.priority)),
			("delivery_state".into(), json!(notice.delivery_state)),
			("interrupted".into(), json!(notice.interrupted_at.is_some())),
			("created_at".into(), json!(notice.created_at)),
			("presented_at".into(), json!(notice.presented_at)),
			("interrupted_at".into(), json!(notice.interrupted_at)),
			("latency_ms".into(), json!(latency)),
			("task_seq".into(), json!(notice.task_seq)),
		]);
		if let Some(reason) = &notice.reason {
			payload.insert("reason".into(), json!(reason));
		}
		if let Some(message) = kind.get("message_id") {
			payload.insert("message_id".into(), message.clone());
		}
		state.record_activity(
			auth.task_id,
			auth.run_id,
			NewActivity {
				kind: RunActivityKind::NoticeDelivered,
				label: kind["kind"].as_str().unwrap_or("notice").into(),
				status: None,
				started_at: now,
				finished_at: Some(now),
				usage: ActivityUsage::default(),
				payload,
			},
		)?;
	}
	Ok(())
}

pub(crate) fn interrupt(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	mut notice: Notice,
	now: DateTime<Utc>,
) -> Result<bool> {
	if !state.note_urgent_interruption(auth, notice.id, now)? {
		return Ok(false);
	}
	notice.interrupted_at = Some(now);
	notices(state, auth, &[notice], now)?;
	Ok(true)
}

#[cfg(test)]
mod tests;
