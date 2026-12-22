//! The one adapter for tools that do not build an [`AgentResult`] yet (#2199).

use super::{AgentResult, Explanation, Quote, QuoteAuthor, SameCall};
use crate::{agent_code, statement};
use serde_json::Value;

impl AgentResult {
	/// Read a tool's old-form value. `replay_safe` is the tool's declaration: the old form
	/// does not say whether anything ran, so an error of a tool that is not replay-safe
	/// leaves the outcome unknown.
	///
	/// Only the top level is read. Errors of single items inside a value are the tool's data.
	///
	/// A static check counts the callers and only lets their number fall.
	pub fn from_untyped(value: Value, replay_safe: bool) -> Self {
		// An outside tool that says it failed ran the call.
		let tool_failed = ["is_error", "isError"]
			.iter()
			.any(|key| value.get(key) == Some(&Value::Bool(true)));
		let refused = value.get("error").is_some_and(|error| !error.is_null())
			|| matches!(
				value.get("status").and_then(Value::as_str),
				Some("blocked" | "refused")
			);
		if !tool_failed && !refused {
			return Self::Done { data: value };
		}
		let error = Explanation::new(
			agent_code!("untyped_error"),
			statement!("The tool reported an error, which is quoted here."),
			SameCall::Unknown,
		)
		.quoting(Quote::new(QuoteAuthor::Untyped, untyped_words(&value)));
		if tool_failed || replay_safe {
			Self::failed(&error, true)
		} else {
			Self::uncertain(&error)
		}
	}
}

/// The error text alone when the value holds nothing else, otherwise the whole value, so a
/// reason or an operation id beside the error is not lost.
fn untyped_words(value: &Value) -> String {
	match value.as_object() {
		Some(fields) if fields.len() == 1 => match fields.get("error") {
			Some(Value::String(error)) => error.clone(),
			Some(_) | None => value.to_string(),
		},
		Some(_) | None => value.to_string(),
	}
}
