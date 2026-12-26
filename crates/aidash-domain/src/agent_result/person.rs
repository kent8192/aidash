//! What a person says about a call whose outcome Aidash did not know.

use super::{AgentResult, Explanation, Quote, QuoteAuthor, SameCall};
use crate::{agent_code, statement};
use serde_json::Value;

impl AgentResult {
	/// A person's reconciliation answer. An `error` in it says the call did not succeed.
	pub fn from_person(result: Value) -> Self {
		let Some(reported) = result.get("error").filter(|error| !error.is_null()) else {
			return Self::Done { data: result };
		};
		let words = match reported.as_str() {
			Some(text) => text.to_owned(),
			None => reported.to_string(),
		};
		let error = Explanation::new(
			agent_code!("reconciled_as_failed"),
			statement!("A person reconciled this call and reported that it did not succeed."),
			SameCall::Unknown,
		)
		.quoting(Quote::new(QuoteAuthor::Person, words));
		Self::failed(&error, true)
	}
}
