//! The one way out for the memory, journal, Playbook, Skill, capability and
//! `workspace_search` tools: what they could not do leaves as a typed refusal (#2199).

use crate::capabilities::journal_query::TERMINATION_UNCONFIRMED;
use crate::{Error, Result};
use aidash_domain::tool::{KnowledgeRefusal, ReceiptRefusal, Settlement, is_knowledge_tool};
use serde_json::Value;

/// Turn the refusal or failure of a call of `tool` into its receipt. Waits, outages and
/// refusals of authority stay errors: the harness handles them.
pub fn settle(tool: &str, result: Result<Value>) -> Result<Value> {
	if !is_knowledge_tool(tool) {
		return result;
	}
	match result {
		Ok(value) => Ok(receipt(tool, value)),
		Err(error) => {
			let settlement = settlement(tool, &error);
			Ok(refusal_of(tool, error)?.receipt(settlement))
		}
	}
}

/// How a Journal Query call ended, told where it is known whether its cell was sent to the
/// Runner: before that nothing ran, and after it the cell may have.
pub fn settle_cell(sent: bool, result: Result<Value>) -> Result<Value> {
	result.or_else(|error| {
		let settlement = if sent {
			Settlement::Failed
		} else {
			Settlement::Rejected
		};
		Ok(refusal_of("journal_query", error)?.receipt(settlement))
	})
}

/// The typed refusal that says what `error` says, or `error` itself where it stays an error.
fn refusal_of(tool: &str, error: Error) -> Result<KnowledgeRefusal> {
	Ok(match &error {
		// A journal cell may already have run when its refusal is raised, so this tool's
		// typed refusals become receipts that say what is known.
		Error::ToolRefused(refusal) | Error::Domain(aidash_domain::Error::ToolRefused(refusal))
			if tool == "journal_query" =>
		{
			match refusal.as_ref() {
				ReceiptRefusal::Knowledge(refusal) => refusal.clone(),
				_ => return Err(error),
			}
		}
		// The words below are a shared or foreign layer's, and are only quoted. The harness
		// answers `UNAVAILABLE_TOOL` with the words of every tool a remote Run lacks.
		Error::Invalid(message) | Error::Domain(aidash_domain::Error::Invalid(message))
			if message != aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL =>
		{
			KnowledgeRefusal::InvalidInput {
				detail: message.clone(),
			}
		}
		// An outage waits and is tried again, and an unconfirmed kernel stop says nothing
		// about this call.
		Error::Conflict(message) | Error::Domain(aidash_domain::Error::Conflict(message))
			if !message.starts_with("RUNTIME_UNAVAILABLE")
				&& message != TERMINATION_UNCONFIRMED =>
		{
			KnowledgeRefusal::Conflicting {
				detail: message.clone(),
			}
		}
		Error::Refused(message) => KnowledgeRefusal::Refused {
			detail: message.clone(),
		},
		Error::NotFound(_) => KnowledgeRefusal::NotFound,
		Error::InvalidDocument(violations) => KnowledgeRefusal::InvalidDocument {
			violations: serde_json::to_string(violations)?,
		},
		Error::Json(cause) => KnowledgeRefusal::InputUnreadable {
			detail: cause.to_string(),
		},
		Error::JournalExpired => KnowledgeRefusal::JournalExpired,
		_ => return Err(error),
	})
}

/// What is known about the effect of a call that ended in `error`. A Journal Query that
/// reached its cell was already settled by [`settle_cell`].
fn settlement(tool: &str, error: &Error) -> Settlement {
	// A stored change answers with a value this Node reads; when that fails, the change
	// may be kept.
	if matches!(error, Error::Json(_)) && tool == "memory_amend" {
		return Settlement::Uncertain;
	}
	Settlement::Rejected
}

/// A success value that says the call did not succeed.
fn receipt(tool: &str, value: Value) -> Value {
	if tool == "playbook_draft"
		&& let Some(violations) = value.get("violations")
	{
		// `pending: false` says the draft request was released, so part of the call is kept.
		let settlement = if value["pending"] == false {
			Settlement::PartKept
		} else {
			Settlement::Rejected
		};
		return KnowledgeRefusal::PlaybookDraftViolations {
			violations: violations.to_string(),
		}
		.receipt(settlement);
	}
	if let Some(refusal) = blocked(&value) {
		return refusal.receipt(Settlement::Rejected);
	}
	// An error this module does not type would fall back to the old form unseen.
	debug_assert!(
		value.get("refusal").is_some()
			// A refusal of authority stays as the core tool path wrote it.
			|| value["status"] == "blocked"
			|| (value.get("error").is_none_or(Value::is_null) && value["status"] != "refused"),
		"{tool} returned an untyped error: {value}"
	);
	value
}

/// The general refusal for a `blocked` receipt, by the code its HTTP status gave it.
fn blocked(value: &Value) -> Option<KnowledgeRefusal> {
	if value["status"] != "blocked" {
		return None;
	}
	let detail = || value["error"]["message"].as_str().map(str::to_owned);
	match value["error"]["code"].as_str()? {
		"INVALID_INPUT" => Some(KnowledgeRefusal::InvalidInput { detail: detail()? }),
		"CONFLICT" => Some(KnowledgeRefusal::Conflicting { detail: detail()? }),
		"NOT_FOUND" => Some(KnowledgeRefusal::NotFound),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;
	use serde_json::json;

	fn envelope(result: Result<Value>) -> Value {
		let receipt = result.expect("a receipt");
		serde_json::to_value(ReceiptRefusal::result(&receipt).expect("a typed refusal")).unwrap()
	}

	#[rstest]
	#[case::invalid("memory_amend", Error::Invalid("bad path".into()), "rejected", "invalid_input")]
	#[case::conflict("memory_amend", Error::Conflict("stale".into()), "rejected", "conflict")]
	#[case::absent("capability_load", Error::NotFound("row".into()), "rejected", "not_found")]
	#[case::expired("journal_read", Error::JournalExpired, "rejected", "journal_expired")]
	#[case::busy(
		"journal_query",
		Error::ToolRefused(KnowledgeRefusal::JournalSessionBusy.boxed()),
		"rejected",
		"journal_session_busy"
	)]
	fn a_refusal_leaves_the_tool_as_its_own_receipt(
		#[case] tool: &str,
		#[case] error: Error,
		#[case] status: &str,
		#[case] code: &str,
	) {
		let result = envelope(settle(tool, Err(error)));

		assert_eq!(result["status"], status, "{result}");
		assert_eq!(result["error"]["code"], code, "{result}");
	}

	#[rstest]
	#[case::inactive_run(false, KnowledgeRefusal::RunNotActive, "rejected")]
	#[case::source_changed(true, KnowledgeRefusal::JournalGenerationChanged, "failed")]
	#[case::inactive_after_the_cell(true, KnowledgeRefusal::RunNotActive, "failed")]
	fn a_cell_that_was_not_sent_ran_nothing(
		#[case] sent: bool,
		#[case] refusal: KnowledgeRefusal,
		#[case] status: &str,
	) {
		let result = envelope(settle_cell(sent, Err(Error::ToolRefused(refusal.boxed()))));

		assert_eq!(result["status"], status, "{result}");
		assert_eq!(result["error"]["may_have_run"], sent, "{result}");
	}

	#[rstest]
	#[case::memory(Error::MemoryClosed)]
	#[case::authority(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied))]
	#[case::outage(Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into()))]
	#[case::unconfirmed_stop(Error::Conflict("JOURNAL_TERMINATION_UNCONFIRMED".into()))]
	fn a_wait_and_an_authority_refusal_stay_errors(#[case] error: Error) {
		assert!(settle("memory_read", Err(error)).is_err());
	}

	#[rstest]
	fn a_typed_refusal_before_any_effect_stays_typed() {
		let error = Error::ToolRefused(KnowledgeRefusal::CapabilityUnknown.boxed());
		assert!(matches!(
			settle("capability_load", Err(error)),
			Err(Error::ToolRefused(_))
		));
	}

	#[rstest]
	#[case::invalid("INVALID_INPUT", "invalid_input")]
	#[case::conflict("CONFLICT", "conflict")]
	#[case::absent("NOT_FOUND", "not_found")]
	fn a_blocked_receipt_of_a_shared_layer_takes_a_general_code(
		#[case] blocked: &str,
		#[case] code: &str,
	) {
		let value = json!({"status":"blocked","error":{"code":blocked,"message":"words"}});

		let result = envelope(settle("capability_load", Ok(value)));

		assert_eq!(result["status"], "rejected", "{result}");
		assert_eq!(result["error"]["code"], code, "{result}");
	}

	#[rstest]
	fn another_family_is_left_alone() {
		assert!(settle("file_read", Err(Error::Invalid("x".into()))).is_err());
		let value = json!({"error": "x"});
		assert_eq!(settle("file_read", Ok(value.clone())).unwrap(), value);
	}

	#[rstest]
	#[case::released(json!({"violations": [], "pending": false}), "failed")]
	#[case::still_pending(json!({"violations": []}), "rejected")]
	fn a_draft_with_violations_is_not_a_success(#[case] value: Value, #[case] status: &str) {
		let result = envelope(settle("playbook_draft", Ok(value)));

		assert_eq!(result["status"], status, "{result}");
		assert_eq!(result["error"]["code"], "playbook_draft_violations");
	}
}
