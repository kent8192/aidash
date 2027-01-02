//! Prompts that begin with a slash. A command alone lists what there is, for which nobody needs an
//! engine. With words after it, it is a prompt like any other that also says what it is about.
use super::{tools::ListKind, view};
use serde_json::Value;

/// Each command, what it is about and the tool that changes that.
const COMMANDS: [(&str, ListKind, &str); 9] = [
	("model", ListKind::Models, "`model_upsert`"),
	("skill", ListKind::Skills, "`skill_upsert`"),
	("agent", ListKind::Agents, "`agent_upsert`"),
	(
		"plugin",
		ListKind::Plugins,
		"`plugin_register_and_test`, after `plugin_files_write` for a new one",
	),
	("script", ListKind::Scripts, "`script_upsert`"),
	("connection", ListKind::Connections, "`connection_draft`"),
	(
		"workspace",
		ListKind::Workspaces,
		"`workspace_create` or `workspace_update`",
	),
	(
		"policy",
		ListKind::DependencyPolicy,
		"`dependency_policy_set`, `dependency_policy_import`, `dependency_exception_grant` or `dependency_exception_revoke`",
	),
	(
		"image",
		ListKind::Images,
		"`image_register` or `image_approve`",
	),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Command {
	List(ListKind),
	/// Something for the engine, with what it should know about the command.
	Ask {
		hint: Option<String>,
	},
	/// Holds what people can type instead.
	Unknown(String),
}

pub(super) fn read(prompt: &str) -> Command {
	let prompt = prompt.trim();
	let (first, words) = prompt
		.split_once(char::is_whitespace)
		.unwrap_or((prompt, ""));
	let Some(typed) = first
		.strip_prefix('/')
		.filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphabetic()))
	else {
		return Command::Ask { hint: None };
	};
	let Some((_, kind, tool)) = COMMANDS
		.iter()
		.find(|(name, ..)| name.eq_ignore_ascii_case(typed))
	else {
		let known: Vec<_> = COMMANDS
			.iter()
			.map(|(name, ..)| format!("`/{name}`"))
			.collect();
		return Command::Unknown(format!(
			"There is no command `/{typed}`. The commands are {}.",
			known.join(", ")
		));
	};
	if words.trim().is_empty() {
		return Command::List(*kind);
	}
	Command::Ask {
		hint: Some(format!(
			"The prompt begins with a command: it is about {} and about nothing else. The tool that changes them is {tool}.",
			kind.name()
		)),
	}
}

/// The answer to a command alone, as Markdown.
pub(super) fn listing(kind: ListKind, found: &Value) -> String {
	let name = kind.name();
	let items = found[name]
		.as_array()
		.map(Vec::as_slice)
		.unwrap_or_default();
	if items.is_empty() {
		return format!("There are no {name} yet.");
	}
	let total = found["total"].as_u64().unwrap_or_default();
	let mut lines: Vec<_> = items.iter().map(view::line).collect();
	let hidden = total.saturating_sub(items.len() as u64);
	if hidden > 0 {
		lines.push(format!("- and {hidden} more"));
	}
	lines.join("\n")
}
