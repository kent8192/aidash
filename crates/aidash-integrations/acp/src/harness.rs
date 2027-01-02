//! What differs between the pinned ACP adapters.

use serde::Deserialize;
use serde_json::json;

use crate::{GatewayConfig, gateway::TOKEN_HEADER};

/// Codex starts its own sandbox inside the Pod and gVisor refuses it, so a
/// command runs only after Codex asks to leave that sandbox.
const CODEX_IN_A_POD: &str = "This Pod is already an isolated sandbox and Codex's own command \
	sandbox cannot start in it. Request `sandbox_permissions: \"require_escalated\"` on the first \
	attempt of every shell command.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
	ClaudeCode,
	Codex,
	Antigravity,
}

impl Harness {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::ClaudeCode => "claude_code",
			Self::Codex => "codex",
			Self::Antigravity => "antigravity",
		}
	}

	pub(crate) fn command(self, gateway: bool) -> (&'static str, &'static [&'static str]) {
		self.command_for(gateway, false)
	}

	pub(crate) fn command_for(
		self,
		gateway: bool,
		delegated_sandbox: bool,
	) -> (&'static str, &'static [&'static str]) {
		match self {
			Self::ClaudeCode if gateway => ("claude-agent-acp", &["--hide-claude-auth"]),
			Self::ClaudeCode => ("claude-agent-acp", &[]),
			Self::Codex => ("codex-acp", &[]),
			Self::Antigravity if delegated_sandbox => (
				"agy",
				&["acp", "--disable-telemetry", "--add-dir", "/context"],
			),
			Self::Antigravity => ("agy", &["acp"]),
		}
	}

	/// The session mode in which the harness asks the client before it writes a
	/// file or runs a command. The defaults of Claude Code and Codex let a
	/// second model answer instead.
	pub(crate) fn asking_mode(self) -> &'static str {
		match self {
			Self::ClaudeCode | Self::Antigravity => "default",
			Self::Codex => "workspace-write",
		}
	}

	/// The environment that makes the adapter ask for a permission it can use.
	pub(crate) fn asking_environment(self) -> Option<(&'static str, String)> {
		(self == Self::Codex).then(|| {
			let config = json!({"developer_instructions": CODEX_IN_A_POD});
			("CODEX_CONFIG", config.to_string())
		})
	}

	/// The environment that sends the adapter's model requests to `gateway`.
	pub(crate) fn gateway_environment(
		self,
		gateway: &GatewayConfig,
	) -> Vec<(&'static str, String)> {
		let base = gateway.base_url.clone();
		match self {
			Self::ClaudeCode => {
				let headers: Vec<_> = gateway
					.headers
					.iter()
					.map(|(name, value)| format!("{name}: {value}"))
					.collect();
				vec![
					("ANTHROPIC_BASE_URL", base),
					("ANTHROPIC_CUSTOM_HEADERS", headers.join("\n")),
				]
			}
			Self::Codex => {
				let token = gateway.headers.get(TOKEN_HEADER).cloned();
				[("OPENAI_BASE_URL", base)]
					.into_iter()
					.chain(token.map(|token| ("OPENAI_API_KEY", token)))
					.collect()
			}
			// The adapter takes the headers from `authenticate`. A
			// `GEMINI_API_KEY` would make it prefer its own key sign-in.
			Self::Antigravity => vec![
				("AGY_ACP_ENABLE_GATEWAY_AUTH", "1".to_owned()),
				("GOOGLE_GEMINI_BASE_URL", base.clone()),
				("GEMINI_API_BASE_URL", base),
			],
		}
	}

	/// Where the harness keeps its sessions below `HOME`, whatever the XDG
	/// variables say.
	pub fn home_session_directories(self) -> &'static [&'static str] {
		match self {
			Self::ClaudeCode => &[
				".claude/projects",
				".claude/todos",
				".claude/plans",
				".claude/session-env",
			],
			Self::Codex => &[".codex/sessions", ".codex/archived_sessions"],
			Self::Antigravity => &[
				".gemini/antigravity-cli/conversations",
				".gemini/antigravity-cli/brain",
			],
		}
	}
}
