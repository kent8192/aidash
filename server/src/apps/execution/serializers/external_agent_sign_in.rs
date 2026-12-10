//! Request and response contracts for External Agent OAuth loopback sign-in.

use aidash_domain::external_agent::sign_in::Challenge;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub type SignInChallenge = Challenge;

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ExternalAgentSignInCallbackInput")]
#[serde(deny_unknown_fields)]
pub struct CallbackInput {
	pub callback_url: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ExternalAgentSignInCallbackAccepted")]
pub struct CallbackAccepted {
	pub accepted: bool,
}
