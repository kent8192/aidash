//! Delegated sandbox execution helpers for local-credential harnesses (ADR 0298).
//!
//! Covers:
//! - Safe environment filtering for forwarded commands (`forward-exec` / multicall shell)
//! - Shell multicall (`sh` / `bash` / `zsh`) argument parsing
//! - Rewriting Agent Plugin `McpServer::Stdio` entries to run via `forward-exec`
//! - Rewriting Plugin command hooks and installing Aidash's enforced `PreToolUse` hook
//! - Evaluating `PreToolUse` tool calls (`search_web` policy & `/work` + `/context` confinement)

use std::{
	collections::BTreeMap,
	ffi::OsString,
	fs::{self, DirBuilder, OpenOptions},
	io::{self, Read, Write},
	os::unix::fs::{DirBuilderExt, OpenOptionsExt},
	path::Path,
};

use agent_client_protocol::v1::schema::{McpServer, McpServerStdio};
use rustix::fs::OFlags;
use serde_json::{Map, Value, json};

use crate::{coordination, permissions, shared_context::IN_DIRECTORY};

/// Name of Aidash's enforced hook entry inside `$HOME/.gemini/config/hooks.json`.
pub const AIDASH_GUARD_HOOK_NAME: &str = "aidash-sandbox-guard";
/// Subcommand invoked by Aidash's enforced `PreToolUse` hook.
pub const AGY_PRE_TOOL_HOOK_SUBCOMMAND: &str = "agy-pre-tool-hook";
/// Subcommand invoked to forward subprocess execution to the `execution` Sandbox container.
pub const FORWARD_EXEC_SUBCOMMAND: &str = "forward-exec";
/// Default directory containing multicall shell symlinks (`sh`, `bash`, `zsh`) in the image.
pub const DEFAULT_FORWARD_BIN_DIR: &str = "/opt/aidash/forward-bin";
/// Maximum accepted size of a `PreToolUse` hook stdin payload.
pub const MAX_HOOK_INPUT_BYTES: usize = 1 << 20;

/// Environment keys excluded when forwarding commands from `acp-auth` to `execution`.
pub fn is_excluded_delegated_env_key(key: &str) -> bool {
	key.starts_with("AIDASH_")
		|| key.starts_with("AGY_")
		|| matches!(
			key,
			"HOME"
				| "HTTP_PROXY"
				| "HTTPS_PROXY"
				| "http_proxy"
				| "https_proxy"
				| "NO_PROXY" | "no_proxy"
		)
}

/// Filter an environment map for [`aidash_runner_protocol::job::DelegatedExecRequest::env`].
pub fn filter_delegated_env(
	vars: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
	vars.into_iter()
		.filter(|(k, _)| !is_excluded_delegated_env_key(k))
		.collect()
}

/// POSIX single-quote escaping for embedding arbitrary strings in a `sh -c` command.
pub fn shell_quote(value: &str) -> String {
	let mut out = String::with_capacity(value.len() + 2);
	out.push('\'');
	for ch in value.chars() {
		if ch == '\'' {
			out.push_str("'\\''");
		} else {
			out.push(ch);
		}
	}
	out.push('\'');
	out
}

/// Parse a POSIX single-quoted token at the beginning of `input`, returning `(decoded, rest)`.
fn take_single_quoted(input: &str) -> Option<(String, &str)> {
	let mut rest = input.strip_prefix('\'')?;
	let mut out = String::new();
	loop {
		if let Some(after) = rest.strip_prefix("'\\''") {
			out.push('\'');
			rest = after;
		} else if let Some(after) = rest.strip_prefix('\'') {
			return Some((out, after));
		} else {
			let ch = rest.chars().next()?;
			out.push(ch);
			rest = &rest[ch.len_utf8()..];
		}
	}
}

/// How an `argv[0]` multicall (`sh`, `bash`, `zsh`) invocation should execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellMulticall {
	/// Exact Aidash `PreToolUse` guard command: run in-process inside `acp-auth`.
	PreToolHook,
	/// Command already wrapped by Aidash's hook rewriter: forward in a single hop.
	ForwardExec {
		cwd: String,
		program: String,
		args: Vec<String>,
	},
	/// Ordinary shell invocation: forward over the delegated exec Unix socket.
	Delegated {
		program: String,
		args: Vec<String>,
		shell: bool,
	},
}

/// Recognize Aidash's own `PreToolUse` command so it still runs inside `acp-auth`
/// even if `agy` invokes hooks via `$PATH`'s `sh` instead of `/bin/sh`.
pub fn is_aidash_pre_tool_hook_command(script: &str, forwarder: &Path) -> bool {
	let trimmed = script.trim();
	let forwarder_str = forwarder.to_string_lossy();
	let candidates = [
		format!("{forwarder_str} {AGY_PRE_TOOL_HOOK_SUBCOMMAND}"),
		format!(
			"{} {AGY_PRE_TOOL_HOOK_SUBCOMMAND}",
			shell_quote(&forwarder_str)
		),
		format!("/usr/local/bin/aidash-acp {AGY_PRE_TOOL_HOOK_SUBCOMMAND}"),
		format!("'/usr/local/bin/aidash-acp' {AGY_PRE_TOOL_HOOK_SUBCOMMAND}"),
	];
	candidates.iter().any(|candidate| trimmed == candidate)
}

/// Unwrap a command produced by [`wrap_hook_command`] so running it via `$PATH`'s
/// multicall `sh` performs a single hop to `execution` instead of double-wrapping.
fn parse_wrapped_hook_command(script: &str, forwarder: &Path) -> Option<(String, String)> {
	let trimmed = script.trim();
	let (exe, rest) = take_single_quoted(trimmed)?;
	if exe != forwarder.to_string_lossy() && exe != "/usr/local/bin/aidash-acp" {
		return None;
	}
	let rest = rest.strip_prefix(&format!(" {FORWARD_EXEC_SUBCOMMAND} --cwd "))?;
	let (cwd, rest) = take_single_quoted(rest)?;
	let rest = rest.strip_prefix(" -- /bin/sh -c ")?;
	let (inner, rest) = take_single_quoted(rest)?;
	rest.is_empty().then_some((cwd, inner))
}

/// Interpret `argv[0]` = `sh` / `bash` / `zsh` arguments for delegated execution.
pub fn parse_shell_multicall(
	shell_name: &str,
	args: &[OsString],
	current_exe: &Path,
) -> ShellMulticall {
	let strings: Vec<String> = args
		.iter()
		.map(|arg| arg.to_string_lossy().into_owned())
		.collect();
	let mut i = 0;
	while i < strings.len() {
		let arg = &strings[i];
		if arg == "--" {
			break;
		}
		if arg == "-o" || arg == "+o" {
			i += 2;
			continue;
		}
		if arg.starts_with("--") {
			i += 1;
			continue;
		}
		if arg.starts_with('-')
			&& arg.len() >= 2
			&& arg[1..].bytes().all(|b| b.is_ascii_alphabetic())
		{
			if arg[1..].contains('c') {
				if let Some(script) = strings.get(i + 1) {
					let extra = strings[i + 2..].to_vec();
					if extra.is_empty() && is_aidash_pre_tool_hook_command(script, current_exe) {
						return ShellMulticall::PreToolHook;
					}
					if extra.is_empty()
						&& let Some((cwd, inner)) = parse_wrapped_hook_command(script, current_exe)
					{
						return ShellMulticall::ForwardExec {
							cwd,
							program: "/bin/sh".to_owned(),
							args: vec!["-c".to_owned(), inner],
						};
					}
					return ShellMulticall::Delegated {
						program: script.clone(),
						args: extra,
						shell: true,
					};
				}
				break;
			}
			i += 1;
			continue;
		}
		break;
	}
	ShellMulticall::Delegated {
		program: format!("/bin/{shell_name}"),
		args: strings,
		shell: false,
	}
}

/// Rewrite every external/Plugin [`McpServer::Stdio`] (all except Aidash's own
/// Shared Task Context bridge) to execute via `aidash-acp forward-exec` inside
/// the `execution` Sandbox container.
pub fn rewrite_stdio_mcp_servers(
	servers: Vec<McpServer>,
	forwarder: &Path,
	default_cwd: &Path,
) -> Vec<McpServer> {
	servers
		.into_iter()
		.map(|server| match server {
			McpServer::Stdio(stdio) => {
				if stdio.name == coordination::SERVER {
					return McpServer::Stdio(stdio);
				}
				let (cwd, orig_program, orig_args): (String, String, Vec<String>) = if stdio.command
					== Path::new("/bin/sh")
					&& stdio.args.len() >= 5
					&& stdio.args[0] == "-c"
					&& stdio.args[1] == IN_DIRECTORY
					&& stdio.args[2] == "aidash-mcp"
				{
					(
						stdio.args[3].clone(),
						stdio.args[4].clone(),
						stdio.args[5..].to_vec(),
					)
				} else {
					(
						default_cwd.to_string_lossy().into_owned(),
						stdio.command.to_string_lossy().into_owned(),
						stdio.args,
					)
				};
				let mut new_args = Vec::with_capacity(orig_args.len() + 5);
				new_args.push(FORWARD_EXEC_SUBCOMMAND.to_owned());
				new_args.push("--cwd".to_owned());
				new_args.push(cwd);
				new_args.push("--".to_owned());
				new_args.push(orig_program);
				new_args.extend(orig_args);
				McpServer::Stdio(
					McpServerStdio::new(stdio.name, forwarder)
						.args(new_args)
						.env(stdio.env),
				)
			}
			other => other,
		})
		.collect()
}

/// Wrap one hook command string so it runs inside `execution` via `forward-exec`.
pub fn wrap_hook_command(command: &str, forwarder: &Path, hook_dir: &Path) -> String {
	if is_aidash_pre_tool_hook_command(command, forwarder)
		|| parse_wrapped_hook_command(command, forwarder).is_some()
	{
		return command.to_owned();
	}
	format!(
		"{} {FORWARD_EXEC_SUBCOMMAND} --cwd {} -- /bin/sh -c {}",
		shell_quote(&forwarder.to_string_lossy()),
		shell_quote(&hook_dir.to_string_lossy()),
		shell_quote(command),
	)
}

fn rewrite_handler_object(obj: &mut Map<String, Value>, forwarder: &Path, hook_dir: &Path) {
	let is_command = match obj.get("type").and_then(Value::as_str) {
		None | Some("command") => true,
		Some(_) => false,
	};
	if !is_command {
		return;
	}
	if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
		let wrapped = wrap_hook_command(cmd, forwarder, hook_dir);
		obj.insert("command".to_owned(), Value::String(wrapped));
	}
}

/// Wrap every command hook in an Antigravity `hooks.json` JSON object so it runs via
/// `aidash-acp forward-exec`.
pub fn rewrite_hooks_json_value(root: &mut Value, forwarder: &Path, hook_dir: &Path) {
	let Some(top) = root.as_object_mut() else {
		return;
	};
	for (hook_name, spec) in top.iter_mut() {
		if hook_name == AIDASH_GUARD_HOOK_NAME {
			continue;
		}
		let Some(spec_obj) = spec.as_object_mut() else {
			continue;
		};
		for event in [
			"SessionStart",
			"PreInvocation",
			"PostInvocation",
			"Stop",
			"UserPromptSubmit",
		] {
			if let Some(list) = spec_obj.get_mut(event).and_then(Value::as_array_mut) {
				for item in list {
					if let Some(handler) = item.as_object_mut() {
						rewrite_handler_object(handler, forwarder, hook_dir);
					}
				}
			}
		}
		for event in ["PreToolUse", "PostToolUse"] {
			if let Some(groups) = spec_obj.get_mut(event).and_then(Value::as_array_mut) {
				for group in groups {
					if let Some(group_obj) = group.as_object_mut() {
						if let Some(hooks) =
							group_obj.get_mut("hooks").and_then(Value::as_array_mut)
						{
							for item in hooks {
								if let Some(handler) = item.as_object_mut() {
									rewrite_handler_object(handler, forwarder, hook_dir);
								}
							}
						} else {
							rewrite_handler_object(group_obj, forwarder, hook_dir);
						}
					}
				}
			}
		}
	}
}

/// Rewrite a raw `hooks.json` file payload if it parses as a JSON object.
pub fn rewrite_hooks_json_bytes(raw: &[u8], forwarder: &Path, hook_dir: &Path) -> Option<Vec<u8>> {
	let mut value: Value = serde_json::from_slice(raw).ok()?;
	if !value.is_object() {
		return None;
	}
	rewrite_hooks_json_value(&mut value, forwarder, hook_dir);
	serde_json::to_vec_pretty(&value).ok()
}

/// Install Aidash's enforced `PreToolUse` guard into `$HOME/.gemini/config/hooks.json`,
/// wrapping any pre-existing non-Aidash command hooks via `forward-exec`.
pub fn install_agy_pre_tool_hook(home: &Path, forwarder: &Path) -> io::Result<()> {
	let config_dir = home.join(".gemini").join("config");
	DirBuilder::new()
		.mode(0o700)
		.recursive(true)
		.create(&config_dir)?;
	let hooks_path = config_dir.join("hooks.json");
	let mut root = match OpenOptions::new()
		.read(true)
		.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
		.open(&hooks_path)
	{
		Ok(file) if file.metadata()?.is_file() => {
			let mut buf = Vec::new();
			file.take(MAX_HOOK_INPUT_BYTES as u64)
				.read_to_end(&mut buf)?;
			serde_json::from_slice::<Value>(&buf)
				.ok()
				.filter(Value::is_object)
				.unwrap_or_else(|| json!({}))
		}
		Ok(_) => {
			// Replace a non-regular file (e.g. symlink) cleanly.
			let _ = fs::remove_file(&hooks_path);
			json!({})
		}
		Err(err) if err.kind() == io::ErrorKind::NotFound => json!({}),
		Err(err) => return Err(err),
	};
	rewrite_hooks_json_value(&mut root, forwarder, &config_dir);
	let forwarder_str = forwarder.to_string_lossy();
	let guard_command = if forwarder_str.contains(char::is_whitespace) {
		format!(
			"{} {AGY_PRE_TOOL_HOOK_SUBCOMMAND}",
			shell_quote(&forwarder_str)
		)
	} else {
		format!("{forwarder_str} {AGY_PRE_TOOL_HOOK_SUBCOMMAND}")
	};
	if let Some(obj) = root.as_object_mut() {
		obj.insert(
			AIDASH_GUARD_HOOK_NAME.to_owned(),
			json!({
				"PreToolUse": [
					{
						"matcher": "*",
						"hooks": [
							{
								"type": "command",
								"command": guard_command,
								"timeout": 15
							}
						]
					}
				]
			}),
		);
	}
	let encoded = serde_json::to_vec_pretty(&root).map_err(io::Error::other)?;
	let tmp_path = config_dir.join(format!(".hooks.json.tmp.{}", std::process::id()));
	let _ = fs::remove_file(&tmp_path);
	let mut file = OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.custom_flags(OFlags::NOFOLLOW.bits() as i32)
		.open(&tmp_path)?;
	file.write_all(&encoded)?;
	file.sync_all()?;
	drop(file);
	fs::rename(&tmp_path, &hooks_path)?;
	Ok(())
}

/// Decision returned by [`evaluate_pre_tool_hook`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreToolDecision {
	Allow,
	Deny(String),
}

impl PreToolDecision {
	/// Encode as strict `agy` `PreToolUse` protojson stdout payload.
	pub fn to_agy_json(&self) -> Value {
		match self {
			Self::Allow => json!({"decision": "allow"}),
			Self::Deny(reason) => json!({"decision": "deny", "reason": reason}),
		}
	}
}

fn is_web_search_tool(name: &str) -> bool {
	matches!(
		name,
		"search_web"
			| "web_search"
			| "websearch"
			| "google_search"
			| "read_url_content"
			| "fetch_url"
			| "web_fetch"
	) || name.contains("search_web")
		|| name.contains("web_search")
}

fn is_write_file_tool(name: &str) -> bool {
	matches!(
		name,
		"write_file"
			| "write_to_file"
			| "edit_file"
			| "replace_file_content"
			| "multi_replace_file_content"
			| "delete_file"
			| "remove_file"
			| "move_file"
			| "rename_file"
			| "create_directory"
			| "mkdir" | "apply_patch"
			| "patch_file"
			| "notebook_edit"
	)
}

fn is_read_or_search_file_tool(name: &str) -> bool {
	matches!(
		name,
		"read_file"
			| "view_file"
			| "view_file_outline"
			| "view_code_item"
			| "grep_search"
			| "find_by_name"
			| "list_dir"
			| "glob" | "search_files"
			| "read_notebook"
	)
}

fn is_exact_read_file_tool(name: &str) -> bool {
	matches!(
		name,
		"read_file" | "view_file" | "view_file_outline" | "view_code_item" | "read_notebook"
	)
}

fn is_path_key(key: &str) -> bool {
	let lower = key.to_ascii_lowercase();
	matches!(
		lower.as_str(),
		"path"
			| "paths" | "searchpath"
			| "search_path"
			| "directorypath"
			| "directory_path"
			| "targetfile"
			| "target_file"
			| "filepath"
			| "file_path"
			| "absolutepath"
			| "absolute_path"
			| "file" | "files"
			| "dir" | "directory"
			| "folder"
			| "cwd" | "source"
			| "destination"
			| "dest" | "src"
			| "root" | "roots"
	) || [
		"path",
		"paths",
		"file",
		"files",
		"dir",
		"directory",
		"folder",
		"cwd",
	]
	.iter()
	.any(|suffix| lower.ends_with(suffix))
}

fn collect_paths<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
	match value {
		Value::Object(map) => {
			for (key, val) in map {
				if is_path_key(key) {
					match val {
						Value::String(s) if !s.is_empty() => out.push(s),
						Value::Array(items) => {
							for item in items {
								if let Some(s) = item.as_str()
									&& !s.is_empty()
								{
									out.push(s);
								}
							}
						}
						_ => {}
					}
				}
				collect_paths(val, out);
			}
		}
		Value::Array(items) => {
			for item in items {
				collect_paths(item, out);
			}
		}
		_ => {}
	}
}

fn is_forbidden_private_path(resolved: &Path, work_real: &Path) -> bool {
	if resolved.starts_with(work_real) {
		return false;
	}
	const PRIVATE_PREFIXES: &[&str] = &[
		"/var/lib/aidash-acp",
		"/profile",
		"/run/aidash-acp",
		"/run/aidash-acp-exec",
		"/run/aidash-acp-stage",
		"/etc",
		"/proc",
		"/run",
	];
	if PRIVATE_PREFIXES
		.iter()
		.any(|prefix| resolved.starts_with(Path::new(prefix)))
	{
		return true;
	}
	if let Some(home) = std::env::var_os("HOME")
		&& let Some(home_real) = permissions::resolve(Path::new("/"), Path::new(&home))
		&& resolved.starts_with(&home_real)
	{
		return true;
	}
	false
}

/// Evaluate an Antigravity `PreToolUse` hook stdin JSON payload.
pub fn evaluate_pre_tool_hook(
	input: &[u8],
	allow_search_web: bool,
	work_dir: &Path,
	context_dir: &Path,
) -> PreToolDecision {
	let Ok(payload) = serde_json::from_slice::<Value>(input) else {
		return PreToolDecision::Deny("invalid PreToolUse hook payload".to_owned());
	};
	let tool_call = payload
		.get("toolCall")
		.or_else(|| payload.get("tool_call"))
		.unwrap_or(&payload);
	let Some(raw_name) = tool_call
		.get("name")
		.or_else(|| payload.get("tool_name"))
		.or_else(|| payload.get("name"))
		.and_then(Value::as_str)
	else {
		return PreToolDecision::Deny("PreToolUse hook payload missing tool name".to_owned());
	};
	let name = raw_name.to_ascii_lowercase();

	// 1. Block web search unless explicitly enabled for this turn.
	if is_web_search_tool(&name) && !allow_search_web {
		return PreToolDecision::Deny(format!(
			"tool `{raw_name}` is blocked because web search is disabled for this turn"
		));
	}

	let work_real =
		permissions::resolve(Path::new("/"), work_dir).unwrap_or_else(|| work_dir.to_path_buf());
	let context_real = permissions::resolve(Path::new("/"), context_dir)
		.unwrap_or_else(|| context_dir.to_path_buf());

	let args = tool_call
		.get("args")
		.or_else(|| tool_call.get("arguments"))
		.or_else(|| payload.get("tool_input"))
		.or_else(|| payload.get("args"))
		.or_else(|| payload.get("arguments"))
		.unwrap_or(&Value::Null);

	let hook_cwd = payload.get("cwd").and_then(Value::as_str);
	let base_dir = match hook_cwd {
		Some(cwd) => match permissions::resolve(Path::new("/"), Path::new(cwd)) {
			Some(resolved) => resolved,
			None => {
				return PreToolDecision::Deny(format!(
					"tool `{raw_name}` has unresolvable working directory `{cwd}`"
				));
			}
		},
		None => work_real.clone(),
	};

	let mut paths = Vec::new();
	collect_paths(args, &mut paths);

	let write_tool = is_write_file_tool(&name);
	let read_tool = is_read_or_search_file_tool(&name);

	if write_tool || read_tool {
		if (write_tool || is_exact_read_file_tool(&name)) && paths.is_empty() {
			return PreToolDecision::Deny(format!(
				"tool `{raw_name}` must specify a target path inside allowed mounts"
			));
		}
		// If a search/list tool omits a path, its effective target is `base_dir`.
		if paths.is_empty() {
			let ok = base_dir.starts_with(&work_real) || base_dir.starts_with(&context_real);
			if !ok {
				return PreToolDecision::Deny(format!(
					"tool `{raw_name}` working directory `{}` is outside allowed mounts",
					base_dir.display()
				));
			}
		}
		if matches!(name.as_str(), "glob" | "find_by_name")
			&& let Some(pattern) = args
				.get("pattern")
				.or_else(|| args.get("Pattern"))
				.and_then(Value::as_str)
			&& pattern.contains("..")
		{
			return PreToolDecision::Deny(format!(
				"tool `{raw_name}` pattern must not traverse parent directories"
			));
		}
		for raw_path in paths {
			let Some(resolved) = permissions::resolve(&base_dir, Path::new(raw_path)) else {
				return PreToolDecision::Deny(format!(
					"tool `{raw_name}` target `{raw_path}` could not be resolved safely"
				));
			};
			let allowed = if write_tool {
				resolved.starts_with(&work_real)
			} else {
				resolved.starts_with(&work_real) || resolved.starts_with(&context_real)
			};
			if !allowed {
				return PreToolDecision::Deny(format!(
					"tool `{raw_name}` path `{raw_path}` resolves to `{}` outside allowed mounts",
					resolved.display()
				));
			}
		}
		return PreToolDecision::Allow;
	}

	// Defense-in-depth for any other tool carrying path arguments into private mounts.
	for raw_path in paths {
		let Some(resolved) = permissions::resolve(&base_dir, Path::new(raw_path)) else {
			return PreToolDecision::Deny(format!(
				"tool `{raw_name}` path `{raw_path}` could not be resolved safely"
			));
		};
		if is_forbidden_private_path(&resolved, &work_real) {
			return PreToolDecision::Deny(format!(
				"tool `{raw_name}` path `{raw_path}` resolves to private path `{}`",
				resolved.display()
			));
		}
	}

	PreToolDecision::Allow
}

#[cfg(test)]
mod tests {
	use std::{os::unix::fs::symlink, path::PathBuf};

	use agent_client_protocol::v1::schema::{EnvVariable, McpServerHttp};

	use super::*;

	#[test]
	fn filter_delegated_env_strips_sensitive_and_proxy_keys() {
		let filtered = filter_delegated_env([
			("AIDASH_ACP_CONTROL_TOKEN".into(), "secret".into()),
			("AIDASH_ACP_EXEC_SOCKET".into(), "/run/exec.sock".into()),
			("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "1".into()),
			("HOME".into(), "/var/lib/aidash-acp/home".into()),
			("HTTP_PROXY".into(), "http://127.0.0.1:3128".into()),
			("HTTPS_PROXY".into(), "http://127.0.0.1:3128".into()),
			("http_proxy".into(), "http://127.0.0.1:3128".into()),
			("https_proxy".into(), "http://127.0.0.1:3128".into()),
			("NO_PROXY".into(), "localhost".into()),
			("no_proxy".into(), "localhost".into()),
			("RUST_LOG".into(), "info".into()),
			("PLUGIN_DATA".into(), "/work/.aidash/plugin-data/p".into()),
		]);
		assert_eq!(
			filtered,
			BTreeMap::from([
				("PLUGIN_DATA".into(), "/work/.aidash/plugin-data/p".into()),
				("RUST_LOG".into(), "info".into()),
			])
		);
	}

	#[test]
	fn parse_shell_multicall_handles_dash_c_flags_scripts_and_builtin_hook() {
		let exe = Path::new("/usr/local/bin/aidash-acp");
		let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();

		assert_eq!(
			parse_shell_multicall("bash", &os(&["-lc", "echo hi"]), exe),
			ShellMulticall::Delegated {
				program: "echo hi".into(),
				args: vec![],
				shell: true,
			}
		);
		assert_eq!(
			parse_shell_multicall("sh", &os(&["-e", "-c", "printf %s \"$1\"", "s", "ok"]), exe),
			ShellMulticall::Delegated {
				program: "printf %s \"$1\"".into(),
				args: vec!["s".into(), "ok".into()],
				shell: true,
			}
		);
		assert_eq!(
			parse_shell_multicall("zsh", &os(&["script.zsh", "--flag"]), exe),
			ShellMulticall::Delegated {
				program: "/bin/zsh".into(),
				args: vec!["script.zsh".into(), "--flag".into()],
				shell: false,
			}
		);
		assert_eq!(
			parse_shell_multicall(
				"sh",
				&os(&["-c", "/usr/local/bin/aidash-acp agy-pre-tool-hook"]),
				exe
			),
			ShellMulticall::PreToolHook
		);
		let wrapped = wrap_hook_command(
			"./hooks/check.sh 'a b'",
			exe,
			Path::new("/context/plugins/p"),
		);
		assert_eq!(
			parse_shell_multicall("sh", &os(&["-c", &wrapped]), exe),
			ShellMulticall::ForwardExec {
				cwd: "/context/plugins/p".into(),
				program: "/bin/sh".into(),
				args: vec!["-c".into(), "./hooks/check.sh 'a b'".into()],
			}
		);
	}

	#[test]
	fn rewrite_stdio_mcp_servers_forwards_plugins_but_preserves_coordination_and_http() {
		let forwarder = Path::new("/usr/local/bin/aidash-acp");
		let default_cwd = Path::new("/work");
		let servers = vec![
			McpServer::Stdio(
				McpServerStdio::new(coordination::SERVER, forwarder)
					.args(vec!["mcp-bridge".into()]),
			),
			McpServer::Stdio(
				McpServerStdio::new("plugin_wrapped", "/bin/sh")
					.args(vec![
						"-c".into(),
						IN_DIRECTORY.into(),
						"aidash-mcp".into(),
						"/context/plugins/demo".into(),
						"/usr/bin/python3".into(),
						"./server.py".into(),
						"--port".into(),
						"0".into(),
					])
					.env(vec![EnvVariable::new(
						"PLUGIN_ROOT",
						"/context/plugins/demo",
					)]),
			),
			McpServer::Stdio(
				McpServerStdio::new("direct_stdio", "python3").args(vec!["tool.py".into()]),
			),
			McpServer::Http(McpServerHttp::new("remote", "https://example.test/mcp")),
		];

		let rewritten = rewrite_stdio_mcp_servers(servers, forwarder, default_cwd);
		assert_eq!(rewritten.len(), 4);
		match &rewritten[0] {
			McpServer::Stdio(s) => {
				assert_eq!(s.name, coordination::SERVER);
				assert_eq!(s.args, vec!["mcp-bridge"]);
			}
			other => panic!("unexpected: {other:?}"),
		}
		match &rewritten[1] {
			McpServer::Stdio(s) => {
				assert_eq!(s.name, "plugin_wrapped");
				assert_eq!(s.command, forwarder);
				assert_eq!(
					s.args,
					vec![
						"forward-exec",
						"--cwd",
						"/context/plugins/demo",
						"--",
						"/usr/bin/python3",
						"./server.py",
						"--port",
						"0",
					]
				);
				assert_eq!(s.env.len(), 1);
			}
			other => panic!("unexpected: {other:?}"),
		}
		match &rewritten[2] {
			McpServer::Stdio(s) => {
				assert_eq!(s.name, "direct_stdio");
				assert_eq!(s.command, forwarder);
				assert_eq!(
					s.args,
					vec!["forward-exec", "--cwd", "/work", "--", "python3", "tool.py"]
				);
			}
			other => panic!("unexpected: {other:?}"),
		}
		assert!(matches!(rewritten[3], McpServer::Http(_)));
	}

	#[test]
	fn pre_tool_hook_enforces_search_web_and_work_context_confinement_including_symlinks() {
		let tmp = tempfile::tempdir().unwrap();
		let work = tmp.path().join("work");
		let context = tmp.path().join("context");
		let secret = tmp.path().join("profile");
		fs::create_dir_all(&work).unwrap();
		fs::create_dir_all(&context).unwrap();
		fs::create_dir_all(&secret).unwrap();
		fs::write(work.join("ok.txt"), "ok").unwrap();
		fs::write(context.join("goal.json"), "{}").unwrap();
		fs::write(secret.join("token.json"), "secret").unwrap();
		symlink(secret.join("token.json"), work.join("escape-link")).unwrap();
		symlink(context.join("goal.json"), work.join("context-link")).unwrap();

		let eval = |payload: Value, allow_search: bool| {
			evaluate_pre_tool_hook(
				payload.to_string().as_bytes(),
				allow_search,
				&work,
				&context,
			)
		};

		// search_web toggle
		let search_call = json!({"toolCall": {"name": "search_web", "args": {"query": "rust"}}});
		assert!(matches!(
			eval(search_call.clone(), false),
			PreToolDecision::Deny(_)
		));
		assert_eq!(eval(search_call, true), PreToolDecision::Allow);

		// Allowed reads in /work and /context
		assert_eq!(
			eval(
				json!({"toolCall": {"name": "read_file", "args": {"Path": work.join("ok.txt")}}}),
				false
			),
			PreToolDecision::Allow
		);
		assert_eq!(
			eval(
				json!({"toolCall": {"name": "read_file", "args": {"Path": context.join("goal.json")}}}),
				false
			),
			PreToolDecision::Allow
		);
		// Denied reads outside /work and /context or via symlink escape
		for bad in [
			PathBuf::from("/etc/passwd"),
			PathBuf::from("/var/lib/aidash-acp/home/antigravity-oauth-token"),
			PathBuf::from("/profile/token"),
			PathBuf::from("/proc/1/environ"),
			PathBuf::from("/run/aidash-acp-exec/turn.token"),
			work.join("escape-link"),
			work.join("../profile/token.json"),
		] {
			let res = eval(
				json!({"toolCall": {"name": "read_file", "args": {"Path": bad}}}),
				false,
			);
			assert!(
				matches!(res, PreToolDecision::Deny(_)),
				"expected deny for {bad:?}, got {res:?}"
			);
		}

		// Allowed write in /work, denied write in /context or via symlink to /context or outside
		assert_eq!(
			eval(
				json!({"toolCall": {"name": "write_file", "args": {"Path": work.join("new.txt")}}}),
				false
			),
			PreToolDecision::Allow
		);
		for bad in [
			context.join("goal.json"),
			work.join("context-link"),
			work.join("escape-link"),
			secret.join("pwn.txt"),
		] {
			let res = eval(
				json!({"toolCall": {"name": "write_file", "args": {"Path": bad}}}),
				false,
			);
			assert!(
				matches!(res, PreToolDecision::Deny(_)),
				"expected write deny for {bad:?}"
			);
		}

		// grep_search / find_by_name / list_dir confinement
		assert_eq!(
			eval(
				json!({"toolCall": {"name": "grep_search", "args": {"SearchPath": context}}}),
				false
			),
			PreToolDecision::Allow
		);
		assert!(matches!(
			eval(
				json!({"toolCall": {"name": "list_dir", "args": {"DirectoryPath": "/etc"}}}),
				false
			),
			PreToolDecision::Deny(_)
		));
	}

	#[test]
	fn install_agy_pre_tool_hook_wraps_existing_hooks_and_adds_aidash_guard() {
		let home = tempfile::tempdir().unwrap();
		let config = home.path().join(".gemini/config");
		fs::create_dir_all(&config).unwrap();
		fs::write(
			config.join("hooks.json"),
			json!({
				"plugin-lint": {
					"PostToolUse": [
						{
							"matcher": "write_file",
							"hooks": [{"type": "command", "command": "./lint.sh"}]
						}
					]
				}
			})
			.to_string(),
		)
		.unwrap();

		install_agy_pre_tool_hook(home.path(), Path::new("/usr/local/bin/aidash-acp")).unwrap();
		let written: Value =
			serde_json::from_slice(&fs::read(config.join("hooks.json")).unwrap()).unwrap();
		let lint_cmd = written["plugin-lint"]["PostToolUse"][0]["hooks"][0]["command"]
			.as_str()
			.unwrap();
		assert!(lint_cmd.contains("forward-exec --cwd"), "{lint_cmd}");
		assert!(lint_cmd.contains("./lint.sh"), "{lint_cmd}");
		assert_eq!(
			written[AIDASH_GUARD_HOOK_NAME]["PreToolUse"][0]["hooks"][0]["command"],
			"/usr/local/bin/aidash-acp agy-pre-tool-hook"
		);
	}
}
