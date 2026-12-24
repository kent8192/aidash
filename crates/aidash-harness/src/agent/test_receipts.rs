//! How the test tools of this crate read their own receipts.

use aidash_domain::agent_result::{AgentResult, Explanation, Quote, QuoteAuthor, SameCall};
use aidash_domain::tool::ReceiptRefusal;
use aidash_domain::{agent_code, statement};
use serde_json::Value;

/// A receipt with no `error` or error flag succeeded. Otherwise the error is quoted: alone
/// when the receipt holds nothing else, and with the whole receipt when it does.
pub(super) fn read(receipt: Value, replay_safe: bool) -> AgentResult {
	if let Some(result) = ReceiptRefusal::result(&receipt) {
		return result;
	}
	let errored = receipt.get("error").is_some_and(|error| !error.is_null())
		|| ["is_error", "isError"]
			.iter()
			.any(|key| receipt.get(key) == Some(&Value::Bool(true)));
	if !errored {
		return AgentResult::Done { data: receipt };
	}
	let words = match receipt.as_object() {
		Some(fields) if fields.len() == 1 => fields.get("error").and_then(Value::as_str),
		Some(_) | None => None,
	}
	.map_or_else(|| receipt.to_string(), str::to_owned);
	let error = Explanation::new(
		agent_code!("test_tool_error"),
		statement!("The test tool reported an error, which is quoted here."),
		SameCall::Unknown,
	)
	.quoting(Quote::new(QuoteAuthor::Node, words));
	if replay_safe {
		AgentResult::failed(&error, true)
	} else {
		AgentResult::uncertain(&error)
	}
}
