//! Results of calls that leave Aidash, typed by what the transport knows (#2199).
//!
//! A transport puts an outside service's body inside [`OUTSIDE_BODY`], so nothing the
//! service writes can be read as Aidash's report of a failure.

use super::{AgentCode, AgentResult, Explanation, Quote, QuoteAuthor, SameCall, Statement};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde_json::{Value, json};

/// The key a transport puts an outside body under.
pub const OUTSIDE_BODY: &str = "aidash_outside_body";

/// The text a transport's receipt holds, for the people who read it, when a change may
/// already have started. The refusal the receipt names is what types it.
pub const CHANGE_MAY_HAVE_STARTED: &str = "The change may have started.";

/// A transport's receipt for a successful call, holding the service's own `body`.
pub fn outside_body(body: Value) -> Value {
	json!({ OUTSIDE_BODY: body })
}

impl AgentResult {
	/// Read a transport's receipt. A body from outside is `done` whatever it says. Otherwise a
	/// receipt that names its refusal is read by it, and only the `is_error` of an MCP result
	/// and an `error` no refusal names are failures.
	pub fn from_transport(mut receipt: Value) -> Self {
		if let Some(body) = receipt
			.as_object_mut()
			.filter(|fields| fields.len() == 1)
			.and_then(|fields| fields.remove(OUTSIDE_BODY))
		{
			return Self::Done { data: body };
		}
		// A server's words never sit beside these keys: HTTP and stdio bodies are wrapped
		// above, and an MCP result is written from a struct of fixed fields.
		if let Some(result) = ReceiptRefusal::result(&receipt) {
			return result;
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
		if receipt.get("error").is_none_or(Value::is_null) {
			return Self::Done { data: receipt };
		}
		let error = explanation(
			agent_code!("tool_service_error"),
			statement!("The tool's service did not complete the call; its report is quoted here."),
			SameCall::Unknown,
			&receipt,
		);
		Self::failed(&error, true)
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
