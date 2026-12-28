//! The Agent Browser (ADR 0163): a headed Chromium an Agent drives in its
//! Scratch Space's Execution Pod through the built-in `browser` tools, and the
//! Browser Handover through which one person operates it on their own screen.
use serde::{Deserialize, Serialize};

/// The built-in tool group (and Catalog Approval bundle `aidash.bundle.browser`).
pub const GROUP: &str = "browser";
/// The provider of every `browser` tool.
pub const PROVIDER: &str = "core.browser@1";
/// The tool that hands the Agent Browser to one person (Browser Handover).
pub const HANDOVER_TOOL: &str = "browser_handover";
/// The human request kind of a Browser Handover.
pub const HANDOVER_REQUEST_KIND: &str = "BROWSER_HANDOVER";
/// A Browser Handover waits this long, whatever the person's Answer Deadline (D8).
pub const HANDOVER_SECONDS: i64 = 30 * 60;
/// At most this many tabs per Run (D10).
pub const MAX_TABS: usize = 5;
/// The virtual display and viewport (D10).
pub const VIEWPORT_WIDTH: u32 = 1280;
pub const VIEWPORT_HEIGHT: u32 = 800;
/// The memory-backed `/dev/shm` of an Execution Pod (D10).
pub const SHM_BYTES: u64 = 512 << 20;
/// The one Pod port the Preview gateway may reach for handover screens; the
/// Pod routes it to each Run's screen by token (ADR 0163).
pub const DEFAULT_HANDOVER_POD_PORT: u16 = 6080;

/// Playwright MCP tools the `browser` group exposes, pinned to the image's
/// `@playwright/mcp` version. Each is forwarded unchanged to the Run's browser.
pub const FORWARDED_TOOLS: &[&str] = &[
	"browser_navigate",
	"browser_navigate_back",
	"browser_snapshot",
	"browser_click",
	"browser_type",
	"browser_fill_form",
	"browser_press_key",
	"browser_select_option",
	"browser_hover",
	"browser_drag",
	"browser_file_upload",
	"browser_handle_dialog",
	"browser_wait_for",
	"browser_tabs",
	"browser_take_screenshot",
	"browser_close",
];

/// Whether `operation` is one of the `browser` group's tools.
pub fn is_browser_tool(operation: &str) -> bool {
	operation == HANDOVER_TOOL || FORWARDED_TOOLS.contains(&operation)
}

/// The prompt payload of a `BROWSER_HANDOVER` human request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverPrompt {
	/// What the person should do, in the Agent's words ("X にログインしてください").
	pub reason: String,
	/// The Run whose Agent Browser is handed over.
	pub run_id: String,
	/// The Scratch Space whose Execution Pod runs it.
	pub scratch_space_id: String,
	/// The Pod's routing token for this Run's screen, returned by the Runner
	/// when the browser started. The Preview gateway serves it only to the
	/// person asked; on its own it opens nothing.
	pub screen_token: String,
}

/// The answer to a `BROWSER_HANDOVER` request: `done` is true when the person
/// pressed 完了, false when the wait ended without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverAnswer {
	pub done: bool,
}

/// Whether a request on a handover screen's origin may reach the Pod's shared screen
/// router. The router picks a Run's screen by its `token` query parameter, so every
/// request naming a token must name this screen's own, and the websocket must name one
/// (ADR 0163). Static noVNC files carry no token.
pub fn screen_request_admitted(path: &str, query: &str, screen_token: &str) -> bool {
	let mut named = false;
	for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
		if key == "token" {
			if value != screen_token {
				return false;
			}
			named = true;
		}
	}
	named || !path.starts_with("/websockify")
}

/// Validates the reason an Agent gives for a handover.
pub fn validate_reason(reason: &str) -> crate::Result<()> {
	let trimmed = reason.trim();
	if trimmed.is_empty() || trimmed.chars().count() > 500 {
		return Err(crate::Error::Invalid(
			"browser_handover reason must be 1 to 500 characters".into(),
		));
	}
	Ok(())
}

/// Only trusted Human continuations can apply this deadline.
#[derive(Serialize, Deserialize)]
pub struct HandoverReceipt {
	pub human_request_id: uuid::Uuid,
	kind: String,
	#[serde(serialize_with = "serialize_deadline")]
	handover_answer_by: chrono::DateTime<chrono::Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	message: Option<String>,
}

// Retain the original +00:00 representation in invocation journals.
fn serialize_deadline<S: serde::Serializer>(
	by: &chrono::DateTime<chrono::Utc>,
	serializer: S,
) -> Result<S::Ok, S::Error> {
	serializer.serialize_str(&by.to_rfc3339())
}

impl HandoverReceipt {
	pub fn new(human_request_id: uuid::Uuid, by: chrono::DateTime<chrono::Utc>) -> Self {
		Self {
			human_request_id,
			kind: HANDOVER_REQUEST_KIND.into(),
			handover_answer_by: by,
			message: Some(
				"The person was asked to operate the browser. Do not use it until they answer."
					.into(),
			),
		}
	}
	pub fn answer_by(&self) -> Option<chrono::DateTime<chrono::Utc>> {
		(self.kind == HANDOVER_REQUEST_KIND).then_some(self.handover_answer_by)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn browser_tools_include_handover_and_forwarded_tools() {
		assert!(is_browser_tool(HANDOVER_TOOL));
		assert!(is_browser_tool("browser_navigate"));
		assert!(!is_browser_tool("browser_evaluate"));
	}

	#[test]
	fn a_screen_request_names_only_its_own_token() {
		assert!(screen_request_admitted(
			"/vnc.html",
			"autoconnect=1",
			"mine"
		));
		assert!(screen_request_admitted("/websockify", "token=mine", "mine"));
		assert!(!screen_request_admitted(
			"/websockify",
			"token=theirs",
			"mine"
		));
		assert!(!screen_request_admitted("/websockify", "", "mine"));
		assert!(!screen_request_admitted(
			"/websockify",
			"token=mine&token=theirs",
			"mine"
		));
		assert!(!screen_request_admitted(
			"/vnc.html",
			"token=theirs",
			"mine"
		));
	}

	#[test]
	fn handover_reason_is_bounded() {
		assert!(validate_reason("X にログインしてください").is_ok());
		assert!(validate_reason("  ").is_err());
		assert!(validate_reason(&"a".repeat(501)).is_err());
	}
}
