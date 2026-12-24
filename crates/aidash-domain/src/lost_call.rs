//! A tool call whose outcome Aidash does not know (ADR 0106, ADR 0213, ADR 0258):
//! what its Agent is told, and what a person says became of it. A person's question and
//! its answer belong to one call, by its key: no text of a question or an answer is read
//! to find out which call it means.
use crate::agent_result::{Explain, Explanation, SameCall};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The code of an outcome left unknown because the worker stopped or the answer was lost.
/// A journal row with this code still has no known outcome.
pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";

/// A call that may have taken effect and that the Agent checks with its reading tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownOutcome {
	pub answer_lost: bool,
}

impl Explain for UnknownOutcome {
	fn explain(&self) -> Explanation {
		let message = if self.answer_lost {
			statement!(
				"The answer to this call was lost after the request was sent, so whether it took effect is unknown. It was not run again."
			)
		} else {
			statement!(
				"The worker stopped while this call was in progress, so whether it took effect is unknown. It was not run again."
			)
		};
		Explanation::new(agent_code!("outcome_unknown"), message, SameCall::Unknown)
	}
}

/// A call whose outcome was lost and that Aidash's record shows committed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NothingCommitted;

impl Explain for NothingCommitted {
	fn explain(&self) -> Explanation {
		Explanation::new(
			agent_code!("not_committed"),
			statement!(
				"This call was interrupted. Aidash's record shows that it committed nothing, and it was not run again."
			),
			SameCall::MaySucceed,
		)
	}
}

/// How a person answers. The question ends with it.
pub const ANSWER_FORMAT: &str = "Answer with {\"outcome\":\"happened\"}, {\"outcome\":\"did_not_happen\"} or {\"outcome\":\"unknown\"}. You can add a \"note\".";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostCallOutcome {
	Happened,
	DidNotHappen,
	/// The person could not find out. It confirms nothing.
	Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LostCallAnswer {
	pub outcome: LostCallOutcome,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub note: Option<String>,
}

/// The one confirmed outcome of a call whose answer was lost.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmedOutcome {
	Happened {
		note: Option<String>,
	},
	DidNotHappen {
		note: Option<String>,
	},
	/// The result a person gave while the call's own Run still waited for it.
	Result(Value),
}

impl LostCallAnswer {
	/// The answer in `response`, or `None` when it does not follow
	/// [`ANSWER_FORMAT`].
	pub fn read(response: &Value) -> Option<Self> {
		serde_json::from_value(response.clone()).ok()
	}

	/// What the answer confirms. `None` when the outcome stays unknown.
	pub fn confirmed(self) -> Option<ConfirmedOutcome> {
		let note = self.note.filter(|note| !note.trim().is_empty());
		match self.outcome {
			LostCallOutcome::Happened => Some(ConfirmedOutcome::Happened { note }),
			LostCallOutcome::DidNotHappen => Some(ConfirmedOutcome::DidNotHappen { note }),
			LostCallOutcome::Unknown => None,
		}
	}
}

impl ConfirmedOutcome {
	/// The result in the answer to the question the call's own Run asked.
	pub fn from_result(response: &Value) -> Option<Self> {
		response
			.get("result")
			.filter(|result| !result.is_null())
			.map(|result| Self::Result(result.clone()))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn only_a_stated_outcome_confirms_what_became_of_a_call() {
		let confirmed =
			|response: Value| LostCallAnswer::read(&response).and_then(LostCallAnswer::confirmed);
		assert_eq!(
			confirmed(json!({"outcome":"happened"})),
			Some(ConfirmedOutcome::Happened { note: None })
		);
		assert_eq!(
			confirmed(json!({"outcome":"did_not_happen","note":"The site is empty."})),
			Some(ConfirmedOutcome::DidNotHappen {
				note: Some("The site is empty.".into())
			})
		);
		for unclear in [
			json!({"outcome":"unknown","note":"The site is down."}),
			json!("Call k1 happened, call k2 is unknown."),
			json!({"outcome":"maybe"}),
			json!({"outcome":"happened","other_call":"unknown"}),
			json!({"result":"ok"}),
		] {
			assert_eq!(confirmed(unclear.clone()), None, "{unclear}");
		}
		assert_eq!(
			ConfirmedOutcome::from_result(&json!({"result":{"id":7}})),
			Some(ConfirmedOutcome::Result(json!({"id":7})))
		);
		assert_eq!(ConfirmedOutcome::from_result(&json!({"result":null})), None);
		assert_eq!(ConfirmedOutcome::from_result(&json!("done")), None);
	}
}
