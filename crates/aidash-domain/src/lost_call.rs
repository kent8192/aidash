//! What a person says became of a tool call whose answer was lost (ADR 0106,
//! ADR 0213). The question and its answer belong to one call, by its key: no
//! text of a question or an answer is read to find out which call it means.
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

	/// What the Runs that carry the work on are told.
	pub fn told(&self) -> String {
		let noted = |note: &Option<String>| {
			note.as_ref()
				.map(|note| format!(" Their note: {note}"))
				.unwrap_or_default()
		};
		match self {
			Self::Happened { note } => format!(
				"A person confirmed that the change happened. Do not make it again.{}",
				noted(note)
			),
			Self::DidNotHappen { note } => format!(
				"A person confirmed that the change did not happen. You may make it.{}",
				noted(note)
			),
			Self::Result(result) => format!(
				"A person gave this as its result: {result}\nMake the change again only if the \
				 result says that it did not happen."
			),
		}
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
