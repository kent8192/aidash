//! Exact identities and optional Runner bindings of the release-owned Agents.
use super::QualifiedRef;

pub const VERSION: &str = "1.0.0";
/// Model-less Built-in agent that runs direct Script tool invocations (#1657 d9).
pub const SCRIPT_RUNNER_ID: &str = "aidash.script-runner";
pub const SCRIPT_RUNNER_VERSION: &str = "1.0.0";
pub const IDS: [&str; 8] = [
	"aidash.general-assistant",
	"aidash.researcher",
	"aidash.developer",
	"aidash.code-reviewer",
	"aidash.data-analyst",
	"aidash.document-maker",
	"aidash.writer-translator",
	"aidash.secretary",
];

pub fn sandbox_tools(id: &str) -> &'static [(&'static str, &'static str)] {
	match id {
		"aidash.developer" => &[("shell", "1.1.0"), ("apply_patch", "1.1.0")],
		"aidash.data-analyst" => &[("code_interpreter", "1.1.0"), ("document_read", "1.0.0")],
		"aidash.document-maker" => &[("document_read", "1.0.0"), ("document_create", "1.0.0")],
		SCRIPT_RUNNER_ID => &[("shell", "1.1.0"), ("code_interpreter", "1.1.0")],
		_ => &[],
	}
}

/// Page reading is a versioned optional dependency for the request-reading
/// Agents. Keep this pin when the provider releases a later declaration.
pub fn page_target() -> QualifiedRef {
	QualifiedRef::builtin("research_fetch")
}

pub fn optional_page(agent: &QualifiedRef, target: &QualifiedRef) -> bool {
	matches!(
		agent.id.as_str(),
		"aidash.general-assistant" | "aidash.researcher"
	) && agent.version == VERSION
		&& target == &page_target()
}

const SEARCH: &[&str] = &["exa_search", "parallel_search", "perplexity_search"];
const REPOSITORIES: &[&str] = &["github_search_repositories", "github_get_file_contents"];
const DRIVE: &[&str] = &["google_drive_search_files", "google_drive_read_file"];
const MAIL: &[&str] = &[
	"gmail_search_threads",
	"gmail_get_thread",
	"gmail_get_message",
];
const CALENDAR: &[&str] = &[
	"google_calendar_search_events",
	"google_calendar_list_events",
];

/// Exact operation definitions supplied by the Workspace's MCP inventory.
fn connector_aliases(agent: &QualifiedRef) -> impl Iterator<Item = &'static str> {
	let groups: &[&[&str]] = match (agent.id.as_str(), agent.version.as_str()) {
		("aidash.general-assistant", VERSION) => &[SEARCH, DRIVE],
		("aidash.researcher", VERSION) => &[SEARCH, REPOSITORIES, DRIVE],
		("aidash.developer" | "aidash.code-reviewer", VERSION) => &[REPOSITORIES],
		("aidash.data-analyst" | "aidash.document-maker" | "aidash.writer-translator", VERSION) => {
			&[DRIVE]
		}
		("aidash.secretary", VERSION) => &[
			MAIL,
			CALENDAR,
			&["gmail_list_drafts", "gmail_get_draft", "gmail_create_draft"],
		],
		_ => &[],
	};
	groups.iter().flat_map(|group| group.iter().copied())
}

pub fn connector_targets(agent: &QualifiedRef) -> impl Iterator<Item = QualifiedRef> {
	connector_aliases(agent).map(move |alias| QualifiedRef {
		id: format!("aidash.preinstalled.{alias}"),
		version: "1.0.0".into(),
	})
}

fn optional_connector(agent: &QualifiedRef, target: &QualifiedRef) -> bool {
	target.version == "1.0.0"
		&& target
			.id
			.strip_prefix("aidash.preinstalled.")
			.is_some_and(|alias| connector_aliases(agent).any(|allowed| allowed == alias))
}

pub fn optional_tool(agent: &QualifiedRef, target: &QualifiedRef) -> bool {
	optional_page(agent, target)
		|| optional_connector(agent, target)
		|| optional_sandbox_operation(agent, target).is_some()
}

/// Execution still requires the Workspace to permit the sandbox operation.
fn optional_sandbox_operation<'a>(
	agent: &QualifiedRef,
	target: &'a QualifiedRef,
) -> Option<&'a str> {
	let expected_version = if agent.id == SCRIPT_RUNNER_ID {
		SCRIPT_RUNNER_VERSION
	} else {
		VERSION
	};
	if agent.version != expected_version {
		return None;
	}
	let operation = target.id.strip_prefix("aidash.")?;
	(sandbox_tools(&agent.id).contains(&(operation, target.version.as_str()))
		|| (matches!(agent.id.as_str(), "aidash.developer" | SCRIPT_RUNNER_ID)
			&& matches!(operation, "shell_poll" | "shell_cancel")
			&& target.version == "1.0.0")
		|| (matches!(agent.id.as_str(), "aidash.data-analyst" | SCRIPT_RUNNER_ID)
			&& matches!(operation, "python_poll" | "python_cancel")
			&& target.version == "1.0.0")
		|| (matches!(
			agent.id.as_str(),
			"aidash.data-analyst" | "aidash.document-maker"
		) && matches!(operation, "document_poll" | "document_cancel")
			&& target.version == "1.0.0"))
		.then_some(operation)
}
