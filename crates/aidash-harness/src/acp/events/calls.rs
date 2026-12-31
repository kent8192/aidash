//! The tools that a harness runs by itself. It tells about one call in several records, and each
//! adapter puts the same facts elsewhere.
use super::*;
use crate::activity::{Summary, has_failed, pretty};
use aidash_domain::{
	ArtifactVersionRef, HarnessKind,
	ids::FileId,
	run_activity::{FileDiff, NewContent, SharedSource, TOLD_AGAIN, names_credentials},
	run_alert::{CallNews, CallOutcome, digest},
};
use std::collections::BTreeSet;

/// The MCP server of Aidash's own tools, in the names that harnesses give them.
const COORDINATION: &str = "aidash_coordination";
/// The directories with the copies of Files and Artifacts that an External Agent imported.
const FILES: &str = "files/";
const ARTIFACTS: &str = "artifacts/";
/// So many calls of a turn are remembered, those that still run before any other.
const MOST_CALLS: usize = 128;
const MOST_LOCATIONS: usize = 8;
/// So many copies are remembered of one call. Of a call that names more no text is kept, because
/// nothing would tell that one of them was deleted.
const MOST_SOURCES: usize = 64;

/// The facts of a call that say nothing new once the call is known.
const KNOWN: [&str; 3] = ["toolCallId", "tool_name", "kind"];

/// What has been told about a call so far.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::acp) struct OpenCall {
	id: String,
	tool: Option<String>,
	/// What the harness says it does, one of a few words.
	kind: Option<String>,
	/// Aidash carried it out and records it itself.
	is_ours: bool,
	is_command: bool,
	/// It reached for the account of the Agent or for another credential.
	is_confidential: bool,
	/// Every shared version that any of its records named.
	sources: BTreeSet<SharedSource>,
	arguments_sha256: Option<String>,
	outcome_sha256: Option<String>,
	exit_code: Option<i64>,
	is_over: bool,
}

impl OpenCall {
	pub(super) fn reports_ours(&self, step: &ToolStep) -> bool {
		self.is_ours && step.content.tool_call_id.as_deref() == Some(&self.id)
	}

	pub(in crate::acp) fn is_over(&self) -> bool {
		self.is_over
	}

	fn learn(&mut self, told: &Value, harness: HarnessKind) {
		let input = &told["rawInput"];
		let text = |value: &Value| {
			value
				.as_str()
				.filter(|text| !text.is_empty())
				.map(str::to_owned)
		};
		self.kind = text(&told["kind"]).or(self.kind.take());
		let name = text(&told["name"]);
		// The title of a command is the command, so an Agent can write our name there.
		let own = if command(input).is_some() {
			self.is_ours = false;
			None
		} else if let Some(name) = &name {
			let own = own_tool(name);
			self.is_ours = own.is_some();
			own
		} else if let Some(server) = input["server"].as_str() {
			self.is_ours = server == COORDINATION;
			input["tool"].as_str().filter(|_| self.is_ours)
		} else if self.tool.is_none() && self.kind.as_deref() != Some("execute") {
			let own = told["title"].as_str().and_then(own_tool);
			self.is_ours |= own.is_some();
			own
		} else {
			None
		};
		self.tool = own
			.map(|tool| format!("{TOLD_AGAIN}{tool}"))
			.or(name)
			.or_else(|| text(&input["tool"]))
			.or(self.tool.take());
		self.is_command = !self.is_ours
			&& (command(input).is_some()
				|| self.is_command
				|| self.kind.as_deref() == Some("execute")
				|| matches!(
					self.tool.as_deref(),
					Some("Bash" | "shell" | "exec_command" | "run_command")
				));
		if pretty(input).is_some() {
			self.arguments_sha256 = Some(digest(input));
		}
		if has_output(told) {
			self.outcome_sha256 = Some(digest(&json!([told["rawOutput"], told["content"]])));
		}
		self.exit_code = exit_code(told).or(self.exit_code);
		self.is_confidential |= [input, &told["locations"]]
			.into_iter()
			.any(|asked| names_credentials(asked, harness));
		if self.is_ours {
			// Its row is the one that Aidash wrote.
			return;
		}
		let asked = json!([input, told["locations"]]).to_string();
		let answered = json!([told["rawOutput"], told["content"]]).to_string();
		for copy in copies(&asked).chain(copies(&answered)) {
			if self.sources.len() > MOST_SOURCES {
				break;
			}
			self.sources.extend(copy.sources());
		}
	}

	fn outcome(&self, status: Option<&str>) -> Option<CallOutcome> {
		(!self.is_ours).then(|| CallOutcome {
			tool: [&self.tool, &self.kind]
				.into_iter()
				.find_map(Clone::clone)
				.unwrap_or_else(|| "tool".into()),
			arguments_sha256: self.arguments_sha256.clone().unwrap_or_default(),
			outcome_sha256: digest(&json!([status, self.outcome_sha256, self.exit_code])),
			failed: status.is_some_and(has_failed),
		})
	}
}

/// The tool of Aidash's own server that a harness calls `name`.
fn own_tool(name: &str) -> Option<&str> {
	let name = name.strip_prefix("Run ").unwrap_or(name);
	let name = name.trim_start_matches("mcp").trim_start_matches('_');
	let rest = name.strip_prefix(COORDINATION)?;
	// `mcp__aidash_coordination_2__retire` is a tool of another server.
	let is_ours = rest.starts_with([':', '.', '/'])
		|| rest.starts_with("__")
		|| (rest.starts_with('_') && !rest.contains("__"));
	let tool = rest.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
	let end = tool.find(|c: char| !c.is_ascii_alphanumeric() && c != '_');
	is_ours.then(|| &tool[..end.unwrap_or(tool.len())])
}

/// Take in what one record tells about a call. `step` is its row without any fact of the call.
pub(super) fn take_in(
	calls: &mut Vec<OpenCall>,
	harness: HarnessKind,
	told: &Value,
	mut step: NewActivity,
) -> Option<Taken> {
	let id = told["toolCallId"].as_str().unwrap_or_default();
	let index = calls
		.iter()
		.position(|call| call.id == id && !id.is_empty());
	let mut unknown = OpenCall {
		id: id.into(),
		..OpenCall::default()
	};
	let call = match index {
		Some(index) => &mut calls[index],
		None => &mut unknown,
	};
	call.learn(told, harness);

	let is_named = step.status.is_some() || !told["title"].is_null();
	let was_over = call.is_over;
	if call.exit_code.is_some_and(|code| code != 0)
		&& (step.status.as_deref() == Some("completed") || (step.status.is_none() && was_over))
	{
		step.status = Some("failed".into());
	}
	let is_over = matches!(
		step.status.as_deref(),
		Some("completed" | "failed" | "rejected")
	);
	let is_first = step.kind == RunActivityKind::ToolCall && index.is_none();
	if !is_first {
		step.kind = RunActivityKind::ToolUpdate;
	}
	let (summary, mut content) = seen(call, told);
	content.is_update = !is_first;
	step.payload = summary.payload();
	if is_over && !is_first {
		step.finished_at = Some(step.started_at);
	}
	let news = if id.is_empty() || was_over {
		None
	} else if is_over {
		call.is_over = true;
		Some(CallNews::Closed {
			id: id.into(),
			outcome: call.outcome(step.status.as_deref()),
		})
	} else if index.is_none() {
		Some(CallNews::Opened { id: id.into() })
	} else {
		None
	};

	let has_facts = step.payload.keys().any(|key| !KNOWN.contains(&&**key));
	let has_texts = content.input.is_some() || content.diff.is_some() || content.output.is_some();
	// Most updates only bring more output. It goes to the call.
	let is_shown = is_named || has_facts || (has_texts && index.is_none());
	// Even an unnamed or invisible call can be writing. Without a usable ID
	// no later update can establish that it is safe to cancel this turn.
	if index.is_none() && (!id.is_empty() || !is_over) {
		remember(calls, unknown);
	}
	if !is_shown && !has_texts {
		return None;
	}
	Some(Taken::Tool(Box::new(ToolStep {
		activity: step,
		content,
		news,
		is_shown,
	})))
}

fn remember(calls: &mut Vec<OpenCall>, call: OpenCall) {
	// Bound completed history only. Never forget proof of a running tool.
	if calls.len() >= MOST_CALLS
		&& let Some(oldest) = calls.iter().position(OpenCall::is_over)
	{
		calls.remove(oldest);
	}
	calls.push(call);
}

/// The facts of a call that one record tells, and its texts.
fn seen(call: &OpenCall, told: &Value) -> (Summary, NewContent) {
	let input = &told["rawInput"];
	let mut summary = Summary::new(call.tool.as_deref());
	summary.copy("toolCallId", &told["toolCallId"]);
	summary.line("kind", call.kind.as_deref());
	let locations = locations(&told["locations"]);
	let path = ["file_path", "path", "Path", "AbsolutePath", "notebook_path"]
		.iter()
		.find_map(|key| input[*key].as_str())
		.or_else(|| locations.first()?["path"].as_str());
	summary.line("path", path);

	let command = call.is_command.then(|| command(input)).flatten();
	if call.is_command {
		let why = ["description", "toolSummary", "justification"]
			.iter()
			.find_map(|key| input[*key].as_str());
		summary.line("description", why);
		summary.line("command_preview", command.as_deref());
	}
	if let Some(code) = exit_code(told) {
		summary.set("exit_code", json!(code));
	}
	if call.kind.as_deref() == Some("search") {
		let query = input["query"].as_str().or(input["pattern"].as_str());
		summary.line("query", query);
	}

	let mut content = NewContent {
		tool_call_id: told["toolCallId"].as_str().map(Into::into),
		sources: call.sources.clone(),
		is_confidential: call.is_confidential,
		..NewContent::default()
	};
	let named = json!([input, locations]).to_string();
	if let Some(copy) = copies(&named).find(|copy| copy.file.is_some() != copy.artifact.is_some()) {
		if let Some(file) = copy.file {
			summary.set("file_id", json!(file));
		}
		if let Some(version) = copy.artifact {
			summary.set("artifact_id", json!(version.artifact_id));
		}
		summary.set("version", json!(copy.version));
	}
	if !locations.is_empty() {
		summary.set("locations", json!(locations));
	}

	let diff = blocks(told, "diff")
		.map(|block| {
			FileDiff::new(
				block["path"].as_str().unwrap_or_default(),
				block["oldText"].as_str().unwrap_or_default(),
				block["newText"].as_str().unwrap_or_default(),
			)
		})
		.reduce(FileDiff::join);
	if let Some(diff) = &diff {
		summary.diff(diff);
	}
	// What Aidash's own tools were asked and gave back is kept with the row that Aidash wrote. Here
	// it could be the text of a Memory note.
	if !call.is_ours && call.sources.len() <= MOST_SOURCES {
		content.input = command
			.map(
				|command| match input["cwd"].as_str().or(input["Cwd"].as_str()) {
					Some(cwd) => format!("# cwd: {cwd}\n{command}"),
					None => command,
				},
			)
			.or_else(|| pretty(input));
		content.diff = diff.map(|diff| diff.text);
		content.output = output(told);
	}
	(summary, content)
}

fn blocks<'a>(told: &'a Value, kind: &'static str) -> impl Iterator<Item = &'a Value> {
	told["content"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(move |block| block["type"] == kind)
}

fn has_output(told: &Value) -> bool {
	pretty(&told["rawOutput"]).is_some() || pretty(&told["content"]).is_some()
}

fn output(told: &Value) -> Option<String> {
	let raw = &told["rawOutput"];
	// Claude Code shows the purpose of a command there until it has an output.
	let purpose = &told["rawInput"]["description"];
	let shown: Vec<_> = blocks(told, "content")
		.map(|block| &block["content"]["text"])
		.filter(|text| *text != purpose)
		.filter_map(Value::as_str)
		.collect();
	if !shown.is_empty() {
		return Some(shown.join("\n"));
	}
	let streams: Vec<_> = ["stdout", "stderr"]
		.iter()
		.filter_map(|key| raw[*key].as_str())
		.filter(|text| !text.is_empty())
		.collect();
	if !streams.is_empty() {
		return Some(streams.join("\n"));
	}
	["formatted_output", "aggregated_output", "output"]
		.iter()
		.find_map(|key| raw[*key].as_str().map(str::to_owned))
		.or_else(|| pretty(raw))
}

fn exit_code(told: &Value) -> Option<i64> {
	let raw = &told["rawOutput"];
	[&told["exitCode"], &raw["exit_code"], &raw["exitCode"]]
		.into_iter()
		.find_map(Value::as_i64)
}

/// The command line. Codex wraps it into the call of a shell.
fn command(input: &Value) -> Option<String> {
	let command = ["command", "CommandLine", "cmd"]
		.iter()
		.map(|key| &input[*key])
		.find(|command| !command.is_null())?;
	if let Some(line) = command.as_str() {
		return Some(line.into());
	}
	let words: Vec<_> = command
		.as_array()?
		.iter()
		.filter_map(Value::as_str)
		.collect();
	Some(match &words[..] {
		[_, flag, script] if flag.starts_with('-') && flag.ends_with('c') => (*script).into(),
		words => words.join(" "),
	})
}

fn locations(told: &Value) -> Vec<Value> {
	told.as_array()
		.into_iter()
		.flatten()
		.take(MOST_LOCATIONS)
		.filter_map(|location| {
			let mut shown = Map::from_iter([("path".into(), json!(location["path"].as_str()?))]);
			if let Some(line) = location["line"].as_u64() {
				shown.insert("line".into(), json!(line));
			}
			Some(Value::Object(shown))
		})
		.collect()
}

/// The copy of a shared version. Its name begins with `<id>_v<version>`.
struct NamedCopy {
	version: i32,
	/// Where the directory is not told, it can be the copy of either.
	file: Option<FileId>,
	artifact: Option<ArtifactVersionRef>,
}

impl NamedCopy {
	fn sources(self) -> impl Iterator<Item = SharedSource> {
		let file = self.file.map(SharedSource::File);
		file.into_iter()
			.chain(self.artifact.map(SharedSource::Artifact))
	}
}

/// The copies that `text` names.
fn copies(text: &str) -> impl Iterator<Item = NamedCopy> {
	text.match_indices("_v").filter_map(|(end, mark)| {
		let start = end.checked_sub(uuid::fmt::Hyphenated::LENGTH)?;
		let id: Uuid = text.get(start..end)?.parse().ok()?;
		let rest = &text[end + mark.len()..];
		let digits = rest.find(|c: char| !c.is_ascii_digit());
		let version = rest[..digits.unwrap_or(rest.len())].parse().ok()?;
		let directory = &text[..start];
		Some(NamedCopy {
			version,
			file: (!directory.ends_with(ARTIFACTS)).then(|| id.into()),
			artifact: (!directory.ends_with(FILES)).then(|| ArtifactVersionRef {
				artifact_id: id.into(),
				version,
			}),
		})
	})
}

#[cfg(test)]
mod tests;
