//! Why the arguments of a call do not fit the tool they were sent to, whichever tool it is, and
//! what is read when a tool reports an error without naming it.
#![deny(clippy::wildcard_enum_match_arm)]

use crate::agent_result::{
	AgentCode, AgentResult, Explain, Explanation, Quote, QuoteAuthor, SameCall,
};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A call that no tool could have carried out as it was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgumentRefusal {
	UnknownTool,
	/// `words` are the parser's.
	NotDecoded {
		words: String,
	},
	/// `field` is a name the tool gave, never the value that was sent.
	FieldEmpty {
		field: String,
	},
	AgentReferenceInvalid,
	RequestNotOpen,
	/// A person takes the browser over with its own tool, not with a question.
	BrowserWithPerson,
}

impl Explain for ArgumentRefusal {
	fn explain(&self) -> Explanation {
		use SameCall::FailsAgain;
		let new = Explanation::new;
		match self {
			Self::UnknownTool => new(
				agent_code!("unknown_tool"),
				statement!("The tool is not known here."),
				FailsAgain,
			),
			Self::NotDecoded { words } => new(
				agent_code!("arguments_not_decoded"),
				statement!(
					"The arguments of the call could not be read; the reason is quoted here."
				),
				FailsAgain,
			)
			.quoting(Quote::new(QuoteAuthor::InputDecoder, words.as_str())),
			Self::FieldEmpty { field } => new(
				agent_code!("field_empty"),
				statement!("A field, quoted here, is not a non-empty string."),
				FailsAgain,
			)
			.quoting(Quote::new(QuoteAuthor::InputDecoder, field.as_str())),
			Self::AgentReferenceInvalid => new(
				agent_code!("agent_reference_invalid"),
				statement!("agent does not have the form id, id@latest or id@version."),
				FailsAgain,
			),
			Self::RequestNotOpen => new(
				agent_code!("request_id_not_open"),
				statement!("request_id does not identify an open request."),
				FailsAgain,
			),
			Self::BrowserWithPerson => new(
				agent_code!("browser_handed_by_handover"),
				statement!("browser_handover is what hands the browser to a person."),
				FailsAgain,
			),
		}
	}
}

/// The code of an error that named no case.
pub const UNNAMED: AgentCode = agent_code!("unnamed_refusal");

struct Unnamed<'a>(&'a Value);

impl Explain for Unnamed<'_> {
	fn explain(&self) -> Explanation {
		Explanation::new(
			UNNAMED,
			statement!(
				"The tool refused or failed without naming why; its receipt is quoted here."
			),
			SameCall::Unknown,
		)
		.quoting(Quote::new(QuoteAuthor::Records, self.0.to_string()))
	}
}

/// The result of a builtin's receipt that names no refusal: a success, unless it reports an error.
/// Every such receipt is meant to name its case, so it reads as [`UNNAMED`] instead of passing as
/// a success.
pub fn unnamed(receipt: Value, replay_safe: bool) -> AgentResult {
	let errored = matches!(
		receipt.get("status").and_then(Value::as_str),
		Some("refused" | "blocked")
	) || ["is_error", "isError"]
		.iter()
		.any(|key| receipt.get(key) == Some(&Value::Bool(true)))
		|| receipt.get("error").is_some_and(|error| !error.is_null());
	if !errored {
		AgentResult::Done { data: receipt }
	} else if replay_safe {
		AgentResult::failed(&Unnamed(&receipt), true)
	} else {
		AgentResult::uncertain(&Unnamed(&receipt))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::agent_result::AgentStatus;
	use rstest::rstest;
	use serde_json::json;

	#[rstest]
	#[case::refused(json!({"status": "refused"}))]
	#[case::blocked(json!({"status": "blocked"}))]
	#[case::is_error(json!({"is_error": true}))]
	#[case::mcp_is_error(json!({"isError": true}))]
	#[case::error(json!({"status": "completed", "error": "no"}))]
	fn an_unnamed_error_is_never_read_as_a_success(#[case] receipt: Value) {
		let failed = unnamed(receipt.clone(), true);
		let uncertain = unnamed(receipt, false);

		assert_eq!(failed.status(), AgentStatus::Failed);
		assert_eq!(uncertain.status(), AgentStatus::Uncertain);
		assert_eq!(failed.explanation().map(Explanation::code), Some(UNNAMED));
	}

	#[rstest]
	#[case::nothing_said(json!({"status": "completed"}))]
	#[case::no_error(json!({"status": "completed", "error": null, "is_error": false}))]
	fn a_receipt_without_an_error_is_a_result(#[case] receipt: Value) {
		assert_eq!(
			unnamed(receipt.clone(), false),
			AgentResult::Done { data: receipt }
		);
	}

	#[rstest]
	fn the_parsers_words_are_quoted_and_never_the_message() {
		let explanation = ArgumentRefusal::NotDecoded {
			words: "missing field `path`".into(),
		}
		.explain();

		assert_eq!(explanation.quotes()[0].text(), "missing field `path`");
		assert_eq!(explanation.quotes()[0].author(), &QuoteAuthor::InputDecoder);
		assert!(!explanation.message().as_str().contains("path"));
	}
}
