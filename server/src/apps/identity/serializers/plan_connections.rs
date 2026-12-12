//! Plan Connection settings and contracts (#159). No request or response
//! carries a Plan Token, the issued client or the PKCE verifier.
use aidash_application::plan_connections::{Metadata, Outcome};
use aidash_domain::plan_connections::PlanModel;
use serde::{Deserialize, Serialize};

/// Starts one authorization. A desktop client names the loopback port it
/// listens on; without one, the server listens itself (ADR 0201).
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlanAuthorizationStart")]
pub struct Start {
	#[serde(default)]
	pub port: Option<u16>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanAuthorizationStarted")]
pub struct Started {
	/// Opaque identifier of this pending authorization. It conveys no authority.
	pub attempt_id: String,
	pub expires_at: chrono::DateTime<chrono::Utc>,
	/// OpenAI's consent page; the system or dashboard browser opens it.
	pub authorization_url: String,
	/// The exact loopback address the provider must use after consent.
	pub redirect_uri: String,
	/// Whether to poll for a receipt from the callback browser.
	pub listening: bool,
}

/// The callback URL a desktop client relayed or the owner pasted.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlanAuthorizationComplete")]
pub struct Complete {
	/// The dashboard also checks that the pasted URL belongs to its tab.
	#[serde(default)]
	pub attempt_id: Option<String>,
	pub callback_url: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanAuthorizationCompleted")]
pub struct Completed {
	pub outcome: Outcome,
	/// The owner's connection after the attempt, if any.
	pub connection: Option<Metadata>,
}

/// Omit the receipt to check whether this attempt is still pending.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlanAuthorizationPoll")]
pub struct Poll {
	pub attempt_id: String,
	#[serde(default)]
	pub receipt: Option<String>,
}

/// What the server's loopback listener received for this session.
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanAuthorizationReceived")]
pub struct Received {
	/// The completed attempt, or `null` while waiting for a valid receipt.
	pub completed: Option<Completed>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlanDisconnect")]
pub struct Disconnect {
	pub expected_revision: i64,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanConnectionStatus")]
pub struct Status {
	/// Whether this Deployment lets its subjects connect a ChatGPT plan.
	pub enabled: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub unavailable: Option<aidash_domain::plan_connections::Unavailable>,
	pub connection: Option<Metadata>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanModels")]
pub struct Models {
	pub models: Vec<PlanModel>,
}
