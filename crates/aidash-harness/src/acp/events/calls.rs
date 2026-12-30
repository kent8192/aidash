//! The tools that a harness runs by itself. It tells about one call in several records, and each
//! adapter puts the same facts elsewhere.
use super::*;
use crate::activity::{Summary, artifact, has_failed, pretty};
use aidash_domain::{
	ArtifactVersionRef,
	ids::FileId,
	run_activity::{FileDiff, NewContent},
	run_alert::{CallNews, CallOutcome, digest},
};

/// The MCP server of Aidash's own tools, in the names that harnesses give them.
const COORDINATION: &str = "aidash_coordination";
/// Where an External Agent finds the copies of Files and Artifacts it imported.
const FILES: &str = "/context/files/";
const ARTIFACTS: &str = "/context/artifacts/";
/// So many calls of a turn are remembered, those that still run before any other.
const MOST_CALLS: usize = 128;
const MOST_LOCATIONS: usize = 8;

/// The facts of a call that say nothing new once the call is known.
const KNOWN: [&str; 3] = ["toolCallId", "tool_name", "kind"];

/// What has been told about a call so far.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::acp) struct OpenCall {
	id: String,
	tool: String,
	/// Aidash carried it out and records it itself.
	is_ours: bool,
	is_command: bool,
	arguments_sha256: Option<String>,
	outcome_sha256: Option<String>,
	exit_code: Option<i64>,
	is_over: bool,
}

impl OpenCall {
	fn learn(&mut self, told: &Value) {
		let input = &told["rawInput"];
		let text = |value: &Value| {
			value
				.as_str()
				.filter(|text| !text.is_empty())
				.map(str::to_owned)
		};
		self.is_ours |= input["server"] == COORDINATION
			|| [&told["name"], &told["title"]]
				.iter()
				.any(|name| is_ours(name));
		if let Some(name) = text(&told["name"]).or_else(|| text(&input["tool"])) {
			self.tool = name;
		} else if self.tool.is_empty() {
			self.tool = text(&told["kind"]).unwrap_or_else(|| "tool".into());
		}
		self.is_command |= !self.is_ours
			&& (told["kind"] == "execute"
				|| matches!(
					told["name"].as_str(),
					Some("Bash" | "shell" | "exec_command" | "run_command")
				));
		if pretty(input).is_some() {
			self.arguments_sha256 = Some(digest(input));
		}
		if has_output(told) {
			self.outcome_sha256 = Some(digest(&json!([told["rawOutput"], told["content"]])));
		}
		self.exit_code = exit_code(told).or(self.exit_code);
	}

	fn outcome(&self, status: Option<&str>) -> Option<CallOutcome> {
		(!self.is_ours).then(|| CallOutcome {
			tool: self.tool.clone(),
			arguments_sha256: self.arguments_sha256.clone().unwrap_or_default(),
			outcome_sha256: digest(&json!([status, self.outcome_sha256, self.exit_code])),
			failed: status.is_some_and(has_failed),
		})
	}
}

/// Whether `name` is what a harness calls a tool of Aidash's own server.
fn is_ours(name: &Value) -> bool {
	let Some(name) = name.as_str() else {
		return false;
	};
	let name = name.strip_prefix("Run ").unwrap_or(name);
	let name = name.trim_start_matches("mcp").trim_start_matches('_');
	name.strip_prefix(COORDINATION)
		.is_some_and(|rest| rest.starts_with(['_', ':', '.', '/']))
}

/// Take in what one record tells about a call. `step` is its row without any fact of the call.
pub(super) fn take_in(
	calls: &mut Vec<OpenCall>,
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
	call.learn(told);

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
	if !is_shown && !has_texts {
		return None;
	}
	if index.is_none() && !id.is_empty() {
		remember(calls, unknown);
	}
	Some(Taken::Tool(Box::new(ToolStep {
		activity: step,
		content,
		news,
		is_shown,
	})))
}

fn remember(calls: &mut Vec<OpenCall>, call: OpenCall) {
	if calls.len() >= MOST_CALLS {
		let oldest = calls.iter().position(|call| call.is_over).unwrap_or(0);
		calls.remove(oldest);
	}
	calls.push(call);
}

/// The facts of a call that one record tells, and its texts.
fn seen(call: &OpenCall, told: &Value) -> (Summary, NewContent) {
	let input = &told["rawInput"];
	let mut summary = Summary::new(told["name"].as_str().or(input["tool"].as_str()));
	summary.copy("toolCallId", &told["toolCallId"]);
	summary.copy("kind", &told["kind"]);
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
	if told["kind"] == "search" {
		let query = input["query"].as_str().or(input["pattern"].as_str());
		summary.line("query", query);
	}

	let mut content = NewContent {
		tool_call_id: told["toolCallId"].as_str().map(Into::into),
		..NewContent::default()
	};
	let (version, file) = imported(&json!([input, locations]).to_string());
	if let Some(version) = version {
		summary.set("artifact_id", json!(version.artifact_id));
		summary.set("version", json!(version.version));
	} else if let Some((file, version)) = file {
		summary.set("file_id", json!(file));
		summary.set("version", json!(version));
	}
	content.artifact = version;
	content.file_id = file.map(|(file, _)| file);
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
	if !call.is_ours {
		content.input = command
			.map(|command| match input["cwd"].as_str() {
				Some(cwd) => format!("# cwd: {cwd}\n{command}"),
				None => command,
			})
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

/// The first shared version whose copy `text` names. The name of a copy begins with
/// `<id>_v<version>`.
fn imported(text: &str) -> (Option<ArtifactVersionRef>, Option<(FileId, i64)>) {
	let named = |directory: &str| {
		let name = text.split(directory).nth(1)?;
		let (id, rest) = name.split_once("_v")?;
		let digits = rest.find(|c: char| !c.is_ascii_digit());
		let version: i64 = rest[..digits.unwrap_or(rest.len())].parse().ok()?;
		Some((id, version))
	};
	(
		named(ARTIFACTS).and_then(|(id, version)| artifact(&json!(id), &json!(version))),
		named(FILES).and_then(|(id, version)| Some((id.parse().ok()?, version))),
	)
}
