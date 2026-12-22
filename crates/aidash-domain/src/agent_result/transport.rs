//! Results of calls that leave Aidash, typed by what the transport knows (#2199).
//!
//! A transport puts an outside service's body inside [`OUTSIDE_BODY`], so nothing the
//! service writes can be read as Aidash's report of a failure.

use super::{AgentCode, AgentResult, Explanation, Quote, QuoteAuthor, SameCall, Statement};
use crate::{agent_code, statement};
use serde_json::{Value, json};

/// The key a transport puts an outside body under.
pub const OUTSIDE_BODY: &str = "aidash_outside_body";

/// The text a transport adds when a change may already have started.
pub const CHANGE_MAY_HAVE_STARTED: &str = "The change may have started.";

/// A transport's receipt for a successful call, holding the service's own `body`.
pub fn outside_body(body: Value) -> Value {
	json!({ OUTSIDE_BODY: body })
}

impl AgentResult {
	/// Read a transport's receipt. A body from outside is `done` whatever it says. Only the
	/// `is_error` of an MCP result and the `error` the transport itself writes are failures.
	pub fn from_transport(mut receipt: Value, replay_safe: bool) -> Self {
		if let Some(body) = receipt
			.as_object_mut()
			.filter(|fields| fields.len() == 1)
			.and_then(|fields| fields.remove(OUTSIDE_BODY))
		{
			return Self::Done { data: body };
		}
		if ["is_error", "isError"]
			.iter()
			.any(|key| receipt.get(key) == Some(&Value::Bool(true)))
		{
			let error = explanation(
				agent_code!("tool_reported_error"),
				statement!("The tool reported an error, which is quoted here."),
				SameCall::Unknown,
				&receipt,
			);
			return Self::failed(&error, true);
		}
		let Some(reported) = receipt.get("error").filter(|error| !error.is_null()) else {
			return Self::Done { data: receipt };
		};
		if reported.get("kind").and_then(Value::as_str) == Some("outbound_policy") {
			return Self::rejected(&explanation(
				agent_code!("outbound_policy"),
				statement!("The deployment's outbound policy refused this destination."),
				SameCall::FailsAgain,
				&receipt,
			));
		}
		if reported.as_str() == Some(crate::oauth_connections::CONNECTION_REQUIRED) {
			return Self::rejected(&explanation(
				agent_code!("connection_required"),
				statement!("The call needs a connection that is not in place."),
				SameCall::MaySucceed,
				&receipt,
			));
		}
		let error = explanation(
			agent_code!("tool_service_error"),
			statement!("The tool's service did not complete the call; its report is quoted here."),
			SameCall::Unknown,
			&receipt,
		);
		let started =
			reported.get("message").and_then(Value::as_str) == Some(CHANGE_MAY_HAVE_STARTED);
		if started && !replay_safe {
			Self::uncertain(&error)
		} else {
			Self::failed(&error, true)
		}
	}
}

fn explanation(
	code: AgentCode,
	message: Statement,
	same_call: SameCall,
	receipt: &Value,
) -> Explanation {
	Explanation::new(code, message, same_call)
		.quoting(Quote::new(QuoteAuthor::Service, receipt.to_string()))
}
