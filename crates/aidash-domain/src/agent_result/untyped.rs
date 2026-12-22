//! The one adapter for tools that do not build an [`AgentResult`] yet (#2199).

use super::{AgentResult, Explanation, Quote, QuoteAuthor, SameCall};
use crate::{agent_code, statement};
use serde_json::Value;

/// The code of every error read from the old form. It covers different reasons, so the
/// repeat guard does not count it.
pub(super) const UNTYPED_CODE: super::AgentCode = agent_code!("untyped_error");

/// Set by the few Aidash tools that refuse a call after part of it is already kept, such as
/// a saved proposal or a delivered notice. Such a refusal is not `rejected`.
pub const PART_COMMITTED: &str = "part_committed";

impl AgentResult {
	/// Read the old-form value of a tool of Aidash's own. `replay_safe` is the tool's
	/// declaration: an `error` or `blocked` value does not say whether anything ran, so for a
	/// tool that is not replay-safe the outcome stays unknown. A `refused` value is a
	/// refusal before anything was committed, unless it carries [`PART_COMMITTED`].
	///
	/// Only the top level is read. Errors of single items inside a value are the tool's data.
	/// An outside tool's body is not read this way: see
	/// [`from_transport`](Self::from_transport).
	///
	/// A static check counts the callers and only lets their number fall.
	pub fn from_untyped(value: Value, replay_safe: bool) -> Self {
		let status = value.get("status").and_then(Value::as_str);
		let refused = status == Some("refused");
		let errored = value.get("error").is_some_and(|error| !error.is_null())
			|| status == Some("blocked")
			|| ["is_error", "isError"]
				.iter()
				.any(|key| value.get(key) == Some(&Value::Bool(true)));
		if !refused && !errored {
			return Self::Done { data: value };
		}
		let part_committed = value.get(PART_COMMITTED) == Some(&Value::Bool(true));
		let error = Explanation::new(
			UNTYPED_CODE,
			statement!("The tool reported an error, which is quoted here."),
			SameCall::Unknown,
		)
		.quoting(Quote::new(QuoteAuthor::Untyped, untyped_words(&value)));
		if refused && !part_committed {
			Self::rejected(&error)
		} else if refused || replay_safe {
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
