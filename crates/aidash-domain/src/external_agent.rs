//! The opt-in External Agent tool's input and authorization evidence (ADR 0169).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod direction;

pub const POLL: &str = "external_agent_poll";
pub const JOBS_PATH: &str = "/v3/external-agent-jobs";
pub const TOOL: &str = "external_agent_delegate";
pub const PROVIDER: &str = "core.external_agent@1";
pub const GROUP: &str = "external_agent";

/// The fixed set of account-backed harnesses supported by this tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
	ClaudeCode,
	Codex,
	Antigravity,
}

/// The source Aidash must read back under the Run's authority. The model
/// names the source; the dispatch host checks it against the original.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DirectionSource {
	ThreadMessage { id: Uuid },
	CorrectionRequest,
	AgentInstruction,
}

/// An exact version of a file the Run asks to send with the work.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Material {
	File {
		file_id: Uuid,
		expected_digest: String,
	},
	Scratch {
		path: String,
		expected_digest: String,
	},
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
	pub source: DirectionSource,
	/// The exact words in the source that direct the work to an external harness.
	pub direction: String,
	pub harness: Harness,
	/// An exact model advertised by the selected harness. Follow any named
	/// model. Omission uses the signed-in harness's current model.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	/// The latest recorded exchange of this delegation, for further work in
	/// this Task before delivery. A Correction Request starts a fresh session.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub continue_from_exchange: Option<Uuid>,
	/// Explain your choice of harness and model for this delegation.
	pub selection_reason: String,
	/// State the subtask, requested result, and checks to run.
	pub prompt: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub materials: Vec<Material>,
}
