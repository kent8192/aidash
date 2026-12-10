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
	/// OpenAI's consent page; the system or dashboard browser opens it.
	pub authorization_url: String,
	/// Where the browser lands after consent. For a paste, nothing listens
	/// there and the owner copies the address from the browser.
	pub redirect_uri: String,
	/// Whether the server itself listens on `redirect_uri`. The dashboard
	/// then polls `authorizations/received` and offers the paste only as a
	/// fallback, for a browser on another machine.
	pub listening: bool,
}

/// The callback URL a desktop client relayed or the owner pasted.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlanAuthorizationComplete")]
pub struct Complete {
	pub callback_url: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanAuthorizationCompleted")]
pub struct Completed {
	pub outcome: Outcome,
	/// The owner's connection after the attempt, if any.
	pub connection: Option<Metadata>,
}

/// What the server's loopback listener received for this session.
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanAuthorizationReceived")]
pub struct Received {
	/// The completed attempt, or `null` while the callback has not arrived.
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
