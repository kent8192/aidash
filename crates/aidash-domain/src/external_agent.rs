//! The opt-in External Agent tool's input and authorization evidence (ADR 0169).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod direction;
pub mod permission;
pub mod sign_in;

pub const POLL: &str = "external_agent_poll";
pub const JOBS_PATH: &str = "/v3/external-agent-jobs";
pub const TOOL: &str = "external_agent_delegate";
pub const PROVIDER: &str = "core.external_agent@1";
pub const GROUP: &str = "external_agent";

/// The human request kind that asks the requester to sign in to an external harness
/// in their own real browser (ADR 0187).
pub const SIGN_IN_REQUEST_KIND: &str = "EXTERNAL_AGENT_SIGN_IN";
/// How long an External Agent sign-in waits for the requester, matching Browser Handover.
pub const SIGN_IN_SECONDS: i64 = 1800;

/// Tenant Secret name used by Claude Code in API-key Gateway mode (Cloud / Dedicated).
pub const CLAUDE_API_KEY_SECRET: &str = "anthropic_api_key";
/// Upstream origin sealed onto `anthropic_api_key` Tenant Secrets.
pub const CLAUDE_API_ORIGIN: &str = "https://api.anthropic.com";
/// Cluster-internal Egress Gateway header carrying the HMAC-signed per-operation token.
pub const GATEWAY_HEADER: &str = "x-aidash-external-agent-gateway";
/// Cluster-internal Egress Gateway path prefix for per-operation Claude API requests.
pub const GATEWAY_PATH_PREFIX: &str = "/v3/external-agent-gateway/";

/// How Claude Code authenticates in the current Deployment Offering (ADR 0187).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeAuthMode {
	SubscriptionOAuth,
	ApiKeyGateway,
}

impl ClaudeAuthMode {
	/// Selects the Claude Code authentication policy for `offering`.
	pub const fn for_offering(offering: crate::offering::Offering) -> Self {
		match offering {
			crate::offering::Offering::SelfHosted => Self::SubscriptionOAuth,
			crate::offering::Offering::Cloud | crate::offering::Offering::Dedicated => {
				Self::ApiKeyGateway
			}
		}
	}
}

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

#[cfg(test)]
mod tests {
	use super::{
		CLAUDE_API_KEY_SECRET, CLAUDE_API_ORIGIN, ClaudeAuthMode, GATEWAY_HEADER,
		GATEWAY_PATH_PREFIX,
	};
	use crate::offering::Offering;
	use rstest::rstest;

	#[rstest]
	#[case(Offering::SelfHosted, ClaudeAuthMode::SubscriptionOAuth)]
	#[case(Offering::Cloud, ClaudeAuthMode::ApiKeyGateway)]
	#[case(Offering::Dedicated, ClaudeAuthMode::ApiKeyGateway)]
	fn claude_auth_mode_follows_offering_policy(
		#[case] offering: Offering,
		#[case] expected: ClaudeAuthMode,
	) {
		assert_eq!(ClaudeAuthMode::for_offering(offering), expected);
	}

	#[test]
	fn claude_gateway_constants_match_contract() {
		assert_eq!(CLAUDE_API_KEY_SECRET, "anthropic_api_key");
		assert_eq!(CLAUDE_API_ORIGIN, "https://api.anthropic.com");
		assert_eq!(GATEWAY_HEADER, "x-aidash-external-agent-gateway");
		assert_eq!(GATEWAY_PATH_PREFIX, "/v3/external-agent-gateway/");
	}
}
