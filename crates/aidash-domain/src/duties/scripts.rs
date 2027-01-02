//! Workspace Script SDK contracts for model-free Duty filters and polls.
use super::{Duty, DutyEvent, EventInput, schedule::MAX_INTERVAL_SECONDS};
use crate::ids::DutyEventId;
pub use crate::tool::script::ScriptLanguage;
use crate::{Error, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
/// Keep polls at least a minute apart.
pub const MIN_WATCHER_SECONDS: i64 = 60;
/// Refuse oversized batches without advancing over unrecorded events.
pub const MAX_WATCHER_EVENTS: usize = 32;
/// The ids of the calls a script Run makes start with this, so its pending
/// state tells a script response from a model's.
pub const CALL_PREFIX: &str = "duty-script:";
/// The most output the harness reads from a script, in bytes: the Runner's
/// own output cap.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Printed before the script's stdout, so whatever ran before it (a Python
/// session notice, the file writes) is never taken for its output.
const OUTPUT_MARK: &str = "\u{1e}aidash-duty-script-output\n";
/// Printed after the stdout of a script that exited unsuccessfully, followed
/// by its exit code and the tail of its stderr.
const ERROR_MARK: &str = "\u{1e}aidash-duty-script-error ";
/// Base64 characters written per call; a multiple of 4, so each chunk decodes
/// on its own.
const CHUNK: usize = 32 * 1024;
/// Commands are merged into one call while they fit this, below the Runner's
/// 64 KiB command limit.
const MERGE_LIMIT: usize = 60 * 1024;
/// The variables the TypeScript SDK reads (`runner/sdk/ts/aidash/client.ts`)
/// and the proxy settings Deno reads. `runner/script_exec.py` allows the same.
const DENO_ENV: &str =
	"HTTP_PROXY,NO_PROXY,AIDASH_API_URL,AIDASH_WORKSPACE_ID,AIDASH_OPERATION_ID,AIDASH_RUN_ID";
/// The stderr a failed script shows, in bytes.
const STDERR_TAIL: usize = 2_000;

impl ScriptLanguage {
	/// The execution tool for this script.
	pub fn operation(self) -> &'static str {
		match self {
			Self::Python => "code_interpreter",
			Self::Shell | Self::TypeScript => "shell",
		}
	}

	/// The core operation that reads a running call's output.
	pub fn poll_operation(self) -> &'static str {
		match self {
			Self::Python => "python_poll",
			Self::Shell | Self::TypeScript => "shell_poll",
		}
	}

	/// The input field of [`Self::operation`] that carries the code: the
	/// Python operation reads `code`, the shell operation `command`. Both
	/// refuse any other field.
	pub fn code_field(self) -> &'static str {
		match self {
			Self::Python => "code",
			Self::Shell | Self::TypeScript => "command",
		}
	}
}

/// Validate an exact-version Script tool pin such as `normalize-invoice@1.2.0`
/// or `reports.summary@1.0.0` (#1657 d4, d10).
pub fn validate_script_tool_ref(raw: &str) -> Result<(&str, &str)> {
	let Some((id, version)) = raw.split_once('@') else {
		return Err(Error::Invalid(format!(
			"script tool reference '{raw}' must pin an exact version (<id>@<semver>)"
		)));
	};
	if id.is_empty()
		|| id.len() > 200
		|| !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
		|| !id
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
	{
		return Err(Error::Invalid(format!(
			"script tool reference '{raw}' has an invalid tool id"
		)));
	}
	if semver::Version::parse(version).is_err() {
		return Err(Error::Invalid(format!(
			"script tool reference '{raw}' must pin an exact semantic version"
		)));
	}
	Ok((id, version))
}

/// The Registry version an exact pin names.
pub fn script_tool(raw: &str) -> Result<crate::registry::EntityRef> {
	let (id, version) = validate_script_tool_ref(raw)?;
	Ok(crate::registry::EntityRef {
		id: id.to_owned(),
		version: version.to_owned(),
	})
}

/// Check the versions of Script tools available to the Duty.
pub fn validate_allowed_script_tools(refs: &[String]) -> Result<()> {
	let mut seen = BTreeSet::new();
	for reference in refs {
		validate_script_tool_ref(reference)?;
		if !seen.insert(reference.as_str()) {
			return Err(Error::Invalid(format!(
				"duplicate script tool reference '{reference}' in allowed_script_tools"
			)));
		}
	}
	Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Watcher {
	/// Seconds between two runs: one minute to one year. With `cron`, the
	/// shortest gap between two runs.
	pub every_seconds: i64,
	/// The clock times it runs at, in place of a fixed gap: after its first run,
	/// the next of them that is at least `every_seconds` later.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cron: Option<WatcherCron>,
}

/// Clock times of a [`Watcher`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatcherCron {
	/// Five fields: minute, hour, day of month, month and day of week.
	pub expression: String,
	/// An IANA time zone.
	pub time_zone: String,
}

impl WatcherCron {
	fn next_after(&self, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
		Ok(super::cron::Cron::parse(&self.expression)?
			.next_after(super::cron::time_zone(&self.time_zone)?, after))
	}
}

impl Watcher {
	/// When it runs next after a run that started at `now`.
	pub fn next_after(&self, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
		self.validate()?;
		let earliest = now + Duration::seconds(self.every_seconds);
		match &self.cron {
			// A clock time exactly at the end of the gap still counts.
			Some(cron) => cron.next_after(earliest - Duration::seconds(1)),
			None => Ok(Some(earliest)),
		}
	}

	pub fn validate(&self) -> Result<()> {
		if let Some(cron) = &self.cron
			&& cron.next_after(DateTime::UNIX_EPOCH)?.is_none()
		{
			return Err(Error::Invalid(format!(
				"cron expression {:?} never fires",
				cron.expression
			)));
		}
		if !(MIN_WATCHER_SECONDS..=MAX_INTERVAL_SECONDS).contains(&self.every_seconds) {
			return Err(Error::Invalid(format!(
				"a Watcher runs every {MIN_WATCHER_SECONDS} seconds to one year"
			)));
		}
		Ok(())
	}
}

/// What one script Run executes: the frozen script and what it reads on stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invocation {
	pub language: ScriptLanguage,
	pub source: String,
	pub stdin: String,
}

/// Cuts `text` to at most `limit` characters for a recorded reason.
fn short(text: &str, limit: usize) -> String {
	let text = text.trim();
	match text.char_indices().nth(limit) {
		Some((end, _)) => format!("{}…", &text[..end]),
		None => text.to_owned(),
	}
}

/// The end of `text`, where a program says what stopped it.
fn ending(text: &str, limit: usize) -> String {
	let text = text.trim();
	match text.char_indices().rev().nth(limit) {
		Some((start, first)) => format!("…{}", &text[start + first.len_utf8()..]),
		None => text.to_owned(),
	}
}

/// The idempotency key of a script Run's `index`th call, stable across retries.
pub fn call_key(run: Uuid, index: usize) -> Uuid {
	use sha2::{Digest, Sha256};
	let digest = Sha256::digest(format!("aidash-duty-script/v1:{run}:{index}"));
	let mut bytes = [0_u8; 16];
	bytes.copy_from_slice(&digest[..16]);
	uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// The commands a script Run makes, in order, through the tool that runs its
/// language. The Runner takes at most 64 KiB per command, and the source alone
/// may be that long, so the script and its stdin are first written into the
/// Scratch Space as base64 chunks; the last command runs the script with that
/// stdin, prints [`OUTPUT_MARK`] before its stdout and removes the files.
/// Commands are merged while they fit one call.
pub fn plan(invocation: &Invocation, run_id: crate::ids::RunId) -> Result<Vec<String>> {
	if invocation.source.trim().is_empty()
		|| invocation.source.len() > MAX_SOURCE_BYTES
		|| invocation.source.contains('\0')
	{
		return Err(Error::Invalid(format!(
			"a Duty Script requires source code of at most {MAX_SOURCE_BYTES} bytes without NUL"
		)));
	}
	let directory = &format!(".aidash/duty-scripts/{run_id}");
	let language = invocation.language;
	let mut commands = vec![prepare(language, directory)];
	for (name, content) in [
		("script", invocation.source.as_bytes()),
		("stdin", invocation.stdin.as_bytes()),
	] {
		let encoded = STANDARD.encode(content);
		let chunks: Vec<&str> = if encoded.is_empty() {
			vec![""]
		} else {
			encoded
				.as_bytes()
				.chunks(CHUNK)
				.map(|chunk| std::str::from_utf8(chunk).expect("base64 is ASCII"))
				.collect()
		};
		for (index, chunk) in chunks.into_iter().enumerate() {
			commands.push(write(language, directory, name, chunk, index == 0));
		}
	}
	commands.push(run(language, directory));
	let mut merged: Vec<String> = Vec::new();
	for command in commands {
		match merged.last_mut() {
			Some(last) if last.len() + 1 + command.len() <= MERGE_LIMIT => {
				last.push('\n');
				last.push_str(&command);
			}
			_ => merged.push(command),
		}
	}
	Ok(merged)
}

fn prepare(language: ScriptLanguage, directory: &str) -> String {
	match language {
		ScriptLanguage::Shell | ScriptLanguage::TypeScript => {
			format!("set -e\nmkdir -p '{directory}'")
		}
		ScriptLanguage::Python => format!("import os\nos.makedirs(\"{directory}\", exist_ok=True)"),
	}
}

fn write(
	language: ScriptLanguage,
	directory: &str,
	name: &str,
	chunk: &str,
	first: bool,
) -> String {
	match language {
		ScriptLanguage::Shell | ScriptLanguage::TypeScript => format!(
			"printf '%s' '{chunk}' | base64 -d {} '{directory}/{name}'",
			if first { ">" } else { ">>" }
		),
		ScriptLanguage::Python => format!(
			"import base64\nwith open(\"{directory}/{name}\", \"{}\") as _aidash_file:\n    _aidash_file.write(base64.b64decode(\"{chunk}\"))",
			if first { "wb" } else { "ab" }
		),
	}
}

fn run(language: ScriptLanguage, directory: &str) -> String {
	match language {
		ScriptLanguage::Shell => format!(
			"set +e\n\
			 _aidash_dir='{directory}'\n\
			 printf '\\036aidash-duty-script-output\\n'\n\
			 if command -v bash >/dev/null 2>&1; then bash \"$_aidash_dir/script\" < \"$_aidash_dir/stdin\" 2> \"$_aidash_dir/stderr\"; \
			 else sh \"$_aidash_dir/script\" < \"$_aidash_dir/stdin\" 2> \"$_aidash_dir/stderr\"; fi\n\
			 _aidash_code=$?\n\
			 if [ \"$_aidash_code\" -ne 0 ]; then printf '\\n\\036aidash-duty-script-error %s\\n' \"$_aidash_code\"; \
			 tail -c {STDERR_TAIL} \"$_aidash_dir/stderr\"; fi\n\
			 rm -rf \"$_aidash_dir\"\n\
			 exit \"$_aidash_code\""
		),
		// Nothing is downloaded, as in runner/script_exec.py (#1657 d5). Like
		// the other languages, a script reaches what the Egress gateway
		// lets the Run reach: a Watcher polls outside services.
		ScriptLanguage::TypeScript => format!(
			"set +e\n\
			 _aidash_dir='{directory}'\n\
			 printf '\\036aidash-duty-script-output\\n'\n\
			 _aidash_map=\"${{AIDASH_DENO_IMPORT_MAP:-/opt/aidash/sdk/ts/import_map.json}}\"\n\
			 _aidash_flags=\"--no-remote --no-prompt --cached-only --ext=ts --allow-net --allow-env={DENO_ENV}\"\n\
			 if [ -f \"$_aidash_map\" ]; then _aidash_flags=\"$_aidash_flags --import-map=$_aidash_map\"; fi\n\
			 deno run $_aidash_flags \"$_aidash_dir/script\" < \"$_aidash_dir/stdin\" 2> \"$_aidash_dir/stderr\"\n\
			 _aidash_code=$?\n\
			 if [ \"$_aidash_code\" -ne 0 ]; then printf '\\n\\036aidash-duty-script-error %s\\n' \"$_aidash_code\"; \
			 tail -c {STDERR_TAIL} \"$_aidash_dir/stderr\"; fi\n\
			 rm -rf \"$_aidash_dir\"\n\
			 exit \"$_aidash_code\""
		),
		ScriptLanguage::Python => format!(
			"import shutil, subprocess, sys\n\
			 _aidash_dir = \"{directory}\"\n\
			 try:\n\
			 \x20   with open(_aidash_dir + \"/stdin\", \"rb\") as _aidash_in, open(_aidash_dir + \"/stderr\", \"wb\") as _aidash_err:\n\
			 \x20       _aidash_run = subprocess.run([sys.executable, \"-I\", _aidash_dir + \"/script\"], stdin=_aidash_in, stdout=subprocess.PIPE, stderr=_aidash_err)\n\
			 \x20   sys.stdout.write(\"\\x1eaidash-duty-script-output\\n\")\n\
			 \x20   sys.stdout.write(_aidash_run.stdout.decode(\"utf-8\", \"replace\"))\n\
			 \x20   if _aidash_run.returncode != 0:\n\
			 \x20       with open(_aidash_dir + \"/stderr\", \"rb\") as _aidash_err:\n\
			 \x20           _aidash_tail = _aidash_err.read()[-{STDERR_TAIL}:].decode(\"utf-8\", \"replace\")\n\
			 \x20       sys.stdout.write(\"\\n\\x1eaidash-duty-script-error %d\\n%s\" % (_aidash_run.returncode, _aidash_tail))\n\
			 finally:\n\
			 \x20   shutil.rmtree(_aidash_dir, ignore_errors=True)"
		),
	}
}

/// The script's own stdout in the last call's output, or why it failed: it
/// exited unsuccessfully (its exit code and stderr tail), or it never ran.
pub fn script_output(output: &str) -> std::result::Result<String, String> {
	if output.len() > MAX_OUTPUT_BYTES {
		return Err(format!(
			"the Duty Script output exceeds {MAX_OUTPUT_BYTES} bytes"
		));
	}
	let Some(start) = output.find(OUTPUT_MARK) else {
		return Err(format!("the script did not run: {}", short(output, 500)));
	};
	let body = &output[start + OUTPUT_MARK.len()..];
	match body.rfind(ERROR_MARK) {
		Some(end) => {
			let detail = body[end + ERROR_MARK.len()..].trim();
			let (code, stderr) = detail.split_once('\n').unwrap_or((detail, ""));
			let stderr = stderr.trim();
			Err(if stderr.is_empty() {
				format!("the script exited with code {}", code.trim())
			} else {
				format!(
					"the script exited with code {}: {}",
					code.trim(),
					ending(stderr, 500)
				)
			})
		}
		None => Ok(body.to_owned()),
	}
}

/// Send the previous cursor on stdin. Only advance it alongside a valid batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
	pub script_tool_id: Uuid,
	pub input: Value,
	pub next_due_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollOutput {
	pub events: Vec<EventInput>,
	pub cursor: Value,
}

impl PollOutput {
	pub fn parse(output: Value) -> Result<Self> {
		let batch: Self = serde_json::from_value(output)?;
		if batch.events.len() > MAX_WATCHER_EVENTS {
			return Err(Error::Invalid(format!(
				"a poll reports at most {MAX_WATCHER_EVENTS} events"
			)));
		}
		for event in &batch.events {
			event.validate()?;
		}
		Ok(batch)
	}
}

/// A delayed decision on one event cannot apply to its successor.
#[derive(Debug)]
pub struct Filter {
	pub script_tool_id: Uuid,
	pub input: EventInput,
	event_id: DutyEventId,
	attempts: i32,
	enabled_at: Option<DateTime<Utc>>,
}

impl Filter {
	pub(super) fn new(script_tool_id: Uuid, event: &DutyEvent, duty: &Duty) -> Self {
		Self {
			script_tool_id,
			input: EventInput {
				external_event_key: event.external_event_key.clone(),
				payload: event.payload.clone(),
			},
			event_id: event.id,
			attempts: event.attempts,
			enabled_at: duty.enabled_at,
		}
	}

	pub fn result(self, output: Value) -> Result<FilterResult> {
		Ok(FilterResult {
			event_id: self.event_id,
			attempts: self.attempts,
			script_tool_id: self.script_tool_id,
			enabled_at: self.enabled_at,
			accepted: serde_json::from_value(output)?,
		})
	}
}

#[derive(Debug)]
pub struct FilterResult {
	event_id: DutyEventId,
	attempts: i32,
	script_tool_id: Uuid,
	enabled_at: Option<DateTime<Utc>>,
	pub(super) accepted: bool,
}

impl FilterResult {
	pub(super) fn matches(&self, script: Uuid, event: &DutyEvent, duty: &Duty) -> bool {
		self.event_id == event.id
			&& self.attempts == event.attempts
			&& self.script_tool_id == script
			&& self.enabled_at == duty.enabled_at
	}
}

#[cfg(test)]
mod tests;
