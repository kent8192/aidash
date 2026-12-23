//! The one way out for the memory, journal, Playbook, Skill, capability and
//! `workspace_search` tools: what they could not do leaves as a typed refusal (#2199).

use crate::{Error, Result};
use aidash_domain::tool::{KnowledgeRefusal, Settlement, is_knowledge_tool};
use serde_json::Value;

/// Turn the refusal or failure of a call of `tool` into its receipt. Waits, outages and
/// refusals of authority stay errors: the harness handles them.
pub fn settle(tool: &str, result: Result<Value>) -> Result<Value> {
	if !is_knowledge_tool(tool) {
		return result;
	}
	let error = match result {
		Ok(value) => return Ok(receipt(tool, value)),
		Err(error) => error,
	};
	let refusal = match &error {
		// The harness answers this one with the words of every tool a remote Run lacks.
		Error::Invalid(message) | Error::Domain(aidash_domain::Error::Invalid(message))
			if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL =>
		{
			return Err(error);
		}
		Error::Invalid(message) | Error::Domain(aidash_domain::Error::Invalid(message)) => {
			KnowledgeRefusal::of_invalid(message)
		}
		// An outage waits and is tried again. An unconfirmed kernel stop is raised both before
		// and after a cell, so it says nothing about this call; the retry answers it.
		Error::Conflict(message) | Error::Domain(aidash_domain::Error::Conflict(message))
			if message.starts_with("RUNTIME_UNAVAILABLE")
				|| message == "JOURNAL_TERMINATION_UNCONFIRMED" =>
		{
			return Err(error);
		}
		Error::Conflict(message) | Error::Domain(aidash_domain::Error::Conflict(message)) => {
			KnowledgeRefusal::of_conflict(message)
		}
		Error::Refused(message) => KnowledgeRefusal::of_refused(message),
		Error::NotFound(message) => KnowledgeRefusal::of_not_found(message),
		Error::InvalidDocument(violations) => KnowledgeRefusal::InvalidDocument {
			violations: serde_json::to_string(violations)?,
		},
		Error::Json(cause) => KnowledgeRefusal::InputUnreadable {
			detail: cause.to_string(),
		},
		Error::JournalExpired => KnowledgeRefusal::JournalExpired,
		_ => return Err(error),
	};
	let settlement = settlement(tool, &error, &refusal);
	Ok(refusal.receipt(settlement))
}

/// What is known about the effect of a call that ended in `error`.
fn settlement(tool: &str, error: &Error, refusal: &KnowledgeRefusal) -> Settlement {
	use KnowledgeRefusal as Refusal;
	if tool == "journal_query" {
		// Only these are raised before the cell is sent to the Runner.
		return if matches!(
			refusal,
			Refusal::JournalQueryUnavailable
				| Refusal::JournalOutputLimit
				| Refusal::JournalExportLimit
				| Refusal::JournalInputChanged
				| Refusal::JournalSessionBusy
				| Refusal::JournalReceiptPending
				| Refusal::JournalExpired
		) {
			Settlement::Rejected
		} else {
			Settlement::Failed
		};
	}
	// A stored change answers with a value this Node reads; when that fails, the change
	// may be kept.
	if matches!(error, Error::Json(_)) && matches!(tool, "memory_mutate" | "memory_amend") {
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
	// An error this module does not type would fall back to the old form unseen.
	debug_assert!(
		value.get("refusal").is_some()
			|| (value.get("error").is_none_or(Value::is_null)
				&& !matches!(value["status"].as_str(), Some("refused" | "blocked"))),
		"{tool} returned an untyped error: {value}"
	);
	value
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::tool::ReceiptRefusal;
	use rstest::rstest;
	use serde_json::json;

	fn envelope(result: Result<Value>) -> Value {
		let receipt = result.expect("a receipt");
		serde_json::to_value(ReceiptRefusal::result(&receipt).expect("a typed refusal")).unwrap()
	}

	#[rstest]
	#[case::invalid("memory_amend", Error::Invalid("bad path".into()), "rejected", "invalid_input")]
	#[case::changed(
		"memory_amend",
		Error::Conflict("Memory changed. Re-read and propose the change again.".into()),
		"rejected",
		"memory_changed"
	)]
	#[case::reused(
		"memory_amend",
		Error::Conflict("memory idempotency key reused with different input".into()),
		"rejected",
		"memory_idempotency_reused"
	)]
	#[case::skill(
		"skill_load",
		Error::NotFound("skill unavailable".into()),
		"rejected",
		"skill_unavailable"
	)]
	#[case::draft(
		"playbook_draft",
		Error::Refused("No Playbook draft is pending.".into()),
		"rejected",
		"playbook_draft_not_pending"
	)]
	#[case::expired("journal_read", Error::JournalExpired, "rejected", "journal_expired")]
	#[case::busy(
		"journal_query",
		Error::Conflict("JOURNAL_SESSION_BUSY".into()),
		"rejected",
		"journal_session_busy"
	)]
	#[case::after_the_cell(
		"journal_query",
		Error::Conflict("JOURNAL_GENERATION_CHANGED".into()),
		"failed",
		"journal_generation_changed"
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
	#[case::memory(Error::MemoryClosed)]
	#[case::authority(Error::Forbidden)]
	#[case::outage(Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into()))]
	#[case::unconfirmed_stop(Error::Conflict("JOURNAL_TERMINATION_UNCONFIRMED".into()))]
	fn a_wait_and_an_authority_refusal_stay_errors(#[case] error: Error) {
		assert!(settle("memory_recall", Err(error)).is_err());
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
