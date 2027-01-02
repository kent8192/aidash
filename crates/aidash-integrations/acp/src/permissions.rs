//! Permission requests of an External Agent, and the broker that answers them
//! inside the agent's own Pod.

use std::{
	collections::HashMap,
	ffi::OsString,
	fs,
	future::Future,
	path::{Component, Path, PathBuf},
	pin::Pin,
	sync::Mutex,
};

use agent_client_protocol::v1::schema::SessionId;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

mod shell;

/// What an External Agent harness asks permission for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionQuery {
	/// The ACP tool kind (`read`, `edit`, `execute`, ...), if the harness sent one.
	pub kind: Option<String>,
	pub title: Option<String>,
	/// The harness's own name for the tool.
	pub name: Option<String>,
	/// Every path the harness reported, with the files of its diffs.
	pub locations: Vec<String>,
	/// The tool's raw input. It may hold the person's materials, so a broker
	/// that asks outside the Pod must leave it out.
	pub input: Option<Value>,
}

impl PermissionQuery {
	/// Take in one tool call message. A later message replaces what it repeats,
	/// but a location once named stays named.
	fn add(&mut self, call: &Value) {
		let text = |key: &str| call[key].as_str().map(str::to_owned);
		self.kind = text("kind").or(self.kind.take());
		self.title = text("title").or(self.title.take());
		self.name = text("name").or(self.name.take());
		if !call["rawInput"].is_null() {
			self.input = Some(call["rawInput"].clone());
		}
		let items = |key: &str| call[key].as_array().into_iter().flatten();
		let diffs = items("content").filter(|content| content["type"] == "diff");
		for path in items("locations")
			.chain(diffs)
			.filter_map(|item| item["path"].as_str())
		{
			if !self.locations.iter().any(|known| known == path) {
				self.locations.push(path.to_owned());
			}
		}
	}

	fn input_text(&self, keys: &[&str]) -> Option<&str> {
		let input = self.input.as_ref()?;
		keys.iter().find_map(|key| input[*key].as_str())
	}

	/// The shell command the tool runs, if this is one that does.
	fn command(&self) -> Option<String> {
		if let Some(command) = self.input_text(&["command", "CommandLine"]) {
			return Some(command.to_owned());
		}
		let words = self.input.as_ref().and_then(|input| {
			let words = input["command"].as_array()?.iter();
			words.map(Value::as_str).collect::<Option<Vec<_>>>()
		});
		if let Some(words) = words {
			return Some(shell::quote(&words));
		}
		let runs = self.kind.as_deref() == Some("execute");
		self.title.clone().filter(|_| runs)
	}
}

/// The only two answers. `AllowOnce` is given only by an allow decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
	AllowOnce,
	RejectOnce,
}

/// Decides a permission request of the root session or of a subagent it
/// announced. An implementation that cannot decide (timeout, stopped job,
/// broken channel) answers `RejectOnce`.
pub trait PermissionBroker: Send + Sync + 'static {
	fn decide(
		&self,
		query: PermissionQuery,
	) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + '_>>;

	/// What to tell an agent whose harness ended the turn at a rejection. Without
	/// it the turn stays ended, as after a person's refusal.
	fn advice(&self) -> Option<String> {
		None
	}
}

/// What the agent said about each tool call that has not finished. A permission
/// request may name nothing but the call (Codex does for MCP tools), so the
/// broker is asked about the request on top of the updates before it.
#[derive(Default)]
pub(crate) struct ToolCalls(Mutex<HashMap<(SessionId, String), PermissionQuery>>);

impl ToolCalls {
	/// Take in a `session/update` payload that reports a tool call.
	pub(crate) fn note(&self, session: &SessionId, call: &Value) {
		let Some(id) = call["toolCallId"].as_str() else {
			return;
		};
		let key = (session.clone(), id.to_owned());
		let mut calls = self.0.lock().expect("ACP tool calls");
		if matches!(call["status"].as_str(), Some("completed" | "failed")) {
			calls.remove(&key);
		} else {
			calls.entry(key).or_default().add(call);
		}
	}

	/// What a permission request for this tool call asks.
	pub(crate) fn query(&self, session: &SessionId, call: &Value) -> PermissionQuery {
		let id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
		let calls = self.0.lock().expect("ACP tool calls");
		let mut query = calls
			.get(&(session.clone(), id))
			.cloned()
			.unwrap_or_default();
		query.add(call);
		query
	}
}

/// The characters with which a shell or the Glob tool leaves a part of a path open.
const WILDCARDS: [char; 6] = ['*', '?', '[', '{', '}', '$'];

/// The mounts of one job's Pod.
#[derive(Debug, Clone)]
pub struct SandboxMounts {
	/// The agent's working directory: its private Scratch Space.
	pub work: PathBuf,
	pub temp: PathBuf,
	/// The Shared Task Context, which the agent reads and never writes.
	pub context: PathBuf,
	/// The harness's `HOME`, with the person's sign-in.
	pub profile: PathBuf,
	/// The harness's own session state.
	pub session: PathBuf,
}

/// Allows what stays inside the agent's mounts and rejects the rest, without
/// asking anyone.
///
/// The Pod is the boundary (ADR 0279): it holds one job, and its volumes and
/// egress are what a hostile command meets. This broker answers what the harness
/// asks. It reads the words of a command, which can hide what the command does.
pub struct SandboxPermissionBroker {
	mounts: SandboxMounts,
	cancel: CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
	/// `/work` and `/tmp`.
	Scratch,
	Context,
	/// The sign-in, the harness's state and other processes.
	Private,
	Elsewhere,
}

impl SandboxPermissionBroker {
	/// `cancel` is the job's own token: a stopped job is allowed nothing.
	pub fn new(mounts: SandboxMounts, cancel: CancellationToken) -> Self {
		let real = |path: PathBuf| resolve(Path::new("/"), &path).unwrap_or(path);
		let mounts = SandboxMounts {
			work: real(mounts.work),
			temp: real(mounts.temp),
			context: real(mounts.context),
			profile: real(mounts.profile),
			session: real(mounts.session),
		};
		Self { mounts, cancel }
	}

	fn allows(&self, query: &PermissionQuery) -> bool {
		let says_nothing = query.title.is_none()
			&& query.name.is_none()
			&& query.input.is_none()
			&& query.locations.is_empty();
		if self.cancel.is_cancelled() || says_nothing {
			return false;
		}
		let kind = query.kind.as_deref();
		let only_reads = matches!(kind, Some("read" | "search" | "execute"));
		let confined = |path: &str| match self.place(&self.mounts.work, path) {
			Place::Scratch => true,
			Place::Context => only_reads,
			Place::Private | Place::Elsewhere => false,
		};
		// A file tool's input names files. In another tool's input a `path` may
		// belong to a remote API, so only the private directories count there.
		let on_files = matches!(kind, Some("read" | "edit" | "delete" | "move" | "search"));
		let mut named = Vec::new();
		if let Some(input) = &query.input {
			paths_in(input, &mut named);
		}
		if query.name.as_deref() == Some("Glob") {
			let pattern = query.input_text(&["pattern"]).unwrap_or_default();
			let (known, open) = pattern.split_at(pattern.find(WILDCARDS).unwrap_or(pattern.len()));
			if open.contains("..") {
				return false;
			}
			named.push(known);
		}
		let command = query.command();
		// Without a path, a search looks through the working directory.
		let needs_target = matches!(kind, Some("read" | "edit" | "delete" | "move" | "execute"));
		if needs_target && query.locations.is_empty() && named.is_empty() && command.is_none() {
			return false;
		}
		query.locations.iter().all(|path| confined(path))
			&& named.iter().all(|path| {
				if on_files {
					confined(path)
				} else {
					self.place(&self.mounts.work, path) != Place::Private
				}
			}) && command
			.is_none_or(|command| self.allows_command(&command, query.input_text(&["cwd", "Cwd"])))
	}

	/// A command may use the image's own files (`/usr/bin/env`, `/dev/null`), so
	/// it is refused only for what it names in the private directories and for
	/// changing the Shared Task Context.
	fn allows_command(&self, command: &str, cwd: Option<&str>) -> bool {
		let Some(reading) = shell::read(command) else {
			return false;
		};
		let mut directories = vec![self.mounts.work.clone()];
		for directory in cwd
			.into_iter()
			.chain(reading.directories.iter().map(String::as_str))
		{
			let current = directories.last().expect("the working directory");
			let Some(next) = resolve(current, Path::new(&self.expand(current, directory))) else {
				return false;
			};
			directories.push(next);
		}
		// `tar -C / profile` names a private directory in two words.
		let names_root = reading
			.paths
			.iter()
			.any(|path| self.is_above(&self.mounts.work, path));
		let from_root = |path: &String| self.place(Path::new("/"), path) == Place::Private;
		if names_root && reading.paths.iter().any(from_root) {
			return false;
		}
		!directories.iter().any(|directory| {
			let any_in = |place: Place, words: &[String]| {
				let mut words = words.iter();
				words.any(|word| self.may_be_in(place, directory, word))
			};
			self.place(directory, ".") == Place::Private
				|| any_in(Place::Private, &reading.paths)
				|| any_in(Place::Context, &reading.writes)
				|| reading
					.trees
					.iter()
					.any(|path| self.is_above(directory, path))
		})
	}

	/// Whether `word` names something in `place`, or may once the shell has filled in
	/// its wildcards.
	fn may_be_in(&self, place: Place, base: &Path, word: &str) -> bool {
		if self.place(base, word) == place {
			return true;
		}
		let word = self.expand(base, word);
		let Some(open) = word.find(WILDCARDS) else {
			return false;
		};
		let Some(known) = resolve(base, Path::new(&word[..open])) else {
			return true;
		};
		let SandboxMounts {
			context,
			profile,
			session,
			..
		} = &self.mounts;
		let roots = match place {
			Place::Context => vec![context.as_path()],
			_ => vec![profile, session, Path::new("/proc")],
		};
		let known = known.as_os_str().as_encoded_bytes();
		roots
			.iter()
			.any(|root| root.as_os_str().as_encoded_bytes().starts_with(known))
	}

	/// Whether a private directory is somewhere below `word`. A variable that is
	/// unknown here doesn't count, or `cp a "$dir/"` would.
	fn is_above(&self, base: &Path, word: &str) -> bool {
		let SandboxMounts {
			profile, session, ..
		} = &self.mounts;
		!word.starts_with('$')
			&& resolve(base, Path::new(&self.expand(base, word)))
				.is_some_and(|path| profile.starts_with(&path) || session.starts_with(&path))
	}

	fn place(&self, base: &Path, path: &str) -> Place {
		let SandboxMounts {
			work,
			temp,
			context,
			profile,
			session,
		} = &self.mounts;
		let Some(path) = resolve(base, Path::new(&self.expand(base, path))) else {
			return Place::Private;
		};
		let within = |mount: &PathBuf| path.starts_with(mount);
		if within(profile) || within(session) || is_other_process(&path) {
			Place::Private
		} else if within(context) {
			Place::Context
		} else if within(work) || within(temp) {
			Place::Scratch
		} else {
			Place::Elsewhere
		}
	}

	/// What the agent's shell makes of the variables `path` starts with. One that is
	/// unknown here counts as empty, so what follows it is still read.
	fn expand(&self, base: &Path, path: &str) -> String {
		let mut rest = path;
		while let Some(variable) = shell::leading_variable(rest) {
			rest = variable.rest;
			let directory = match variable.name {
				"HOME" => &self.mounts.profile,
				"XDG_STATE_HOME" | "XDG_CACHE_HOME" => &self.mounts.session,
				"PWD" if variable.plain => base,
				_ => continue,
			};
			let between = if variable.plain { "" } else { "/" };
			return format!("{}{between}{rest}", directory.display());
		}
		rest.to_owned()
	}
}

impl PermissionBroker for SandboxPermissionBroker {
	fn decide(
		&self,
		query: PermissionQuery,
	) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + '_>> {
		Box::pin(async move {
			if self.allows(&query) {
				PermissionDecision::AllowOnce
			} else {
				PermissionDecision::RejectOnce
			}
		})
	}

	fn advice(&self) -> Option<String> {
		let SandboxMounts {
			work,
			temp,
			context,
			..
		} = &self.mounts;
		Some(format!(
			"Aidash rejected your last tool call, so it did not run. You may change files in {} \
			 and {}, and read {}. Go on with the Task within these directories.",
			work.display(),
			temp.display(),
			context.display(),
		))
	}
}

/// Collect the strings a tool input keeps under keys that name a file or a
/// directory (`file_path`, `TargetFile`, `cwd`, ...).
fn paths_in<'a>(input: &'a Value, paths: &mut Vec<&'a str>) {
	const NAMES: [&str; 8] = [
		"path",
		"paths",
		"file",
		"files",
		"dir",
		"directory",
		"folder",
		"cwd",
	];
	match input {
		Value::Object(fields) => {
			for (key, value) in fields {
				let key = key.to_ascii_lowercase();
				if NAMES.iter().any(|name| key.ends_with(name)) {
					match value {
						Value::String(path) => paths.push(path),
						Value::Array(items) => paths.extend(items.iter().filter_map(Value::as_str)),
						_ => {}
					}
				}
				paths_in(value, paths);
			}
		}
		Value::Array(items) => items.iter().for_each(|item| paths_in(item, paths)),
		_ => {}
	}
}

/// `/proc/<pid>` shows another process's environment, and `cwd`, `root` or an open
/// directory in `/proc/self` is a second way to every file.
fn is_other_process(path: &Path) -> bool {
	let Ok(rest) = path.strip_prefix("/proc") else {
		return false;
	};
	let parts: Option<Vec<_>> = rest
		.components()
		.map(|part| part.as_os_str().to_str())
		.collect();
	match parts.as_deref() {
		Some(["self" | "thread-self", below @ ..]) => {
			!matches!(below, [] | ["fd", _])
				&& !matches!(below, [file] if !matches!(*file, "cwd" | "root"))
		}
		Some([entry, ..]) => !entry
			.bytes()
			.all(|byte| byte.is_ascii_lowercase() || byte == b'-'),
		Some([]) => false,
		None => true,
	}
}

/// The absolute path behind `path`, with `..` and symlinks resolved. Its last
/// parts need not exist. `None` if the links lead round in a circle, or if `..`
/// follows an entry of `/proc`, whose links are not resolved here.
pub(crate) fn resolve(base: &Path, path: &Path) -> Option<PathBuf> {
	/// As many links as Linux follows in one path.
	const MAX_LINKS: usize = 40;
	fn parts(path: &Path) -> impl Iterator<Item = OsString> + '_ {
		path.components().rev().filter_map(|part| match part {
			Component::Normal(name) => Some(name.to_owned()),
			Component::ParentDir => Some("..".into()),
			_ => None,
		})
	}
	let mut pending: Vec<_> = parts(&base.join(path)).collect();
	let mut resolved = PathBuf::from("/");
	let mut links = 0;
	while let Some(part) = pending.pop() {
		if part == ".." {
			if resolved.starts_with("/proc") {
				return None;
			}
			resolved.pop();
			continue;
		}
		resolved.push(part);
		// `/proc/self` is this process here and another one in the agent's shell.
		if resolved.starts_with("/proc") {
			continue;
		}
		if let Ok(target) = fs::read_link(&resolved) {
			links += 1;
			if links > MAX_LINKS {
				return None;
			}
			resolved.pop();
			if target.is_absolute() {
				resolved = PathBuf::from("/");
			}
			pending.extend(parts(&target));
		}
	}
	Some(resolved)
}

#[cfg(test)]
mod tests;
