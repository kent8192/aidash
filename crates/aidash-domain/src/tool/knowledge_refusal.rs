//! Why a memory, journal, Playbook, Skill, capability or `workspace_search` call did not end
//! in its result (#2199).
// A new variant must be given its own text, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

use super::ReceiptRefusal;
use crate::agent_result::{
	Explain, Explanation, PART_COMMITTED, Quote, QuoteAuthor, Recorded, SameCall,
};
use crate::forbidden::not_found;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Whether a tool belongs to this family.
pub fn is_knowledge_tool(name: &str) -> bool {
	name == "workspace_search"
		|| ["memory_", "journal_", "playbook_", "skill_", "capability_"]
			.iter()
			.any(|prefix| name.starts_with(prefix))
}

/// Whether `result`, as stored or as the Agent received it, is a Journal Query cell that
/// failed. The cell ran, so the Runner still holds its receipt.
pub fn is_failed_cell(result: &Value) -> bool {
	Recorded::read(result).and_then(Recorded::code) == Some("journal_cell_failed")
}

/// Whether `result`, as the Agent received it, is a Journal Query cell that failed after it
/// printed. What it printed reached the Agent, so it counts as a read of the Journal.
pub fn failed_cell_printed(result: &Value) -> bool {
	// The second quote of `JournalCellFailed` is the cell's output.
	is_failed_cell(result)
		&& result["error"]["quotes"][1]["text"]
			.as_str()
			.is_some_and(|printed| !printed.is_empty())
}

/// What a receipt that names a refusal says about the call's effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
	/// Nothing ran.
	Rejected,
	/// Refused, but a part of the call is already kept.
	PartKept,
	/// Ran or was attempted, and is known not to have succeeded.
	Failed,
	/// Whether it took effect is unknown.
	Uncertain,
}

/// Why a call of this family did not end in its result. Words that are not Aidash's are kept
/// in `detail` fields and only ever quoted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum KnowledgeRefusal {
	InvalidInput {
		detail: String,
	},
	InputUnreadable {
		detail: String,
	},
	Refused {
		detail: String,
	},
	Conflicting {
		detail: String,
	},
	InvalidDocument {
		violations: String,
	},
	/// A row that is absent, or hidden from this Run.
	NotFound,

	JournalQueryEmpty,
	JournalQueryTooLong,
	JournalCursorInvalid,
	JournalRangeMissing,
	JournalRangeInvalid,
	JournalRunIdInvalid,
	JournalOffsetInvalid,
	JournalMaxCharsInvalid,
	JournalMaxCharsTooLarge,
	JournalExpired,

	JournalQueryUnavailable,
	JournalOutputLimit,
	JournalExportLimit,
	RunNotActive,
	JournalInputChanged,
	JournalSessionBusy,
	JournalReceiptPending,
	JournalOperationChanged,
	JournalGenerationChanged,
	/// The kernel of an earlier call has not been confirmed stopped, so this call did not run.
	JournalKernelStopping,
	/// This call's cell did not finish and its kernel is not confirmed stopped.
	JournalKernelNotStopped,
	JournalUploadIncomplete,
	JournalCellNotSettled,
	JournalOutputInvalid,
	JournalCellPending,
	JournalCellFailed {
		error: String,
		stdout: String,
	},
	JournalSessionReset,

	MemoryUnavailable,
	MemoryCursorInvalid,
	MemoryReadRangeOutside,
	MemoryRevisionConflict {
		current_revision: i64,
	},
	MemoryIdempotencyReused,
	MemoryChanged,

	PlaybookQueryMissing,
	PlaybookIdMissing,
	PlaybookVersionNotText,
	PlaybookDraftNotPending,
	PlaybookDraftRequestUnread,
	PlaybookDraftViolations {
		violations: String,
	},

	CapabilityUnknown,
	CapabilityChanged,
	CapabilityNotLoaded,
	CapabilityMandatory,
	CapabilityBudget {
		required: u64,
		budget: u64,
		exposed: String,
	},
	CapabilitySearchCursorInvalid,

	SkillFileUnavailable,
	SkillContentChanged,
	SkillDigestInvalid,
	SkillPageInvalid,
	SkillReadRangeInvalid,
	SkillReadBudget,
}

impl KnowledgeRefusal {
	/// The receipt a tool returns for this refusal.
	pub fn receipt(self, settlement: Settlement) -> Value {
		let status = match settlement {
			Settlement::Rejected | Settlement::PartKept => "refused",
			Settlement::Failed => "failed",
			Settlement::Uncertain => "uncertain",
		};
		let mut receipt = json!({"status": status, "refusal": ReceiptRefusal::Knowledge(self)});
		if settlement == Settlement::PartKept {
			receipt[PART_COMMITTED] = Value::Bool(true);
		}
		receipt
	}

	/// This refusal as the payload of the `ToolRefused` error, for a call that had no effect.
	pub fn boxed(self) -> Box<ReceiptRefusal> {
		Box::new(ReceiptRefusal::Knowledge(self))
	}
}

impl Explain for KnowledgeRefusal {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let new = Explanation::new;
		let quoting = |explanation: Explanation, author: QuoteAuthor, words: &str| {
			explanation.quoting(Quote::new(author, words))
		};
		match self {
			Self::InvalidInput { detail } => quoting(
				new(
					agent_code!("invalid_input"),
					statement!("The call's input was not accepted."),
					FailsAgain,
				),
				QuoteAuthor::Node,
				detail,
			),
			Self::InputUnreadable { detail } => quoting(
				new(
					agent_code!("input_unreadable"),
					statement!("The tool input could not be read."),
					FailsAgain,
				),
				QuoteAuthor::InputDecoder,
				detail,
			),
			Self::Refused { detail } => quoting(
				new(
					agent_code!("refused"),
					statement!("The call was refused."),
					Unknown,
				),
				QuoteAuthor::Node,
				detail,
			),
			Self::Conflicting { detail } => quoting(
				new(
					agent_code!("conflict"),
					statement!("The call conflicts with the current state."),
					Unknown,
				),
				QuoteAuthor::Node,
				detail,
			),
			Self::InvalidDocument { violations } => quoting(
				new(
					agent_code!("invalid_document"),
					statement!("The document breaks its rules."),
					FailsAgain,
				),
				QuoteAuthor::Node,
				violations,
			),
			Self::NotFound => not_found(),

			Self::JournalQueryEmpty => new(
				agent_code!("journal_query_empty"),
				statement!("The search query is empty."),
				FailsAgain,
			),
			Self::JournalQueryTooLong => new(
				agent_code!("journal_query_too_long"),
				statement!("The search query is longer than 2048 bytes."),
				FailsAgain,
			),
			Self::JournalCursorInvalid => new(
				agent_code!("journal_cursor_invalid"),
				statement!("The cursor is not one that journal_search returns."),
				FailsAgain,
			),
			Self::JournalRangeMissing => new(
				agent_code!("journal_range_missing"),
				statement!("A Journal range needs both from_seq and through_seq."),
				FailsAgain,
			),
			Self::JournalRangeInvalid => new(
				agent_code!("journal_range_invalid"),
				statement!(
					"A Journal range is whole numbers from 0, with from_seq not above through_seq."
				),
				FailsAgain,
			),
			Self::JournalRunIdInvalid => new(
				agent_code!("journal_run_id_invalid"),
				statement!("run_id is not a Run id."),
				FailsAgain,
			),
			Self::JournalOffsetInvalid => new(
				agent_code!("journal_offset_invalid"),
				statement!("offset is not a whole number from 0."),
				FailsAgain,
			),
			Self::JournalMaxCharsInvalid => new(
				agent_code!("journal_max_chars_invalid"),
				statement!("max_chars is not a whole number from 0."),
				FailsAgain,
			),
			Self::JournalMaxCharsTooLarge => new(
				agent_code!("journal_max_chars_too_large"),
				statement!("max_chars is above the limit of 4000."),
				FailsAgain,
			),
			Self::JournalExpired => new(
				agent_code!("journal_expired"),
				statement!("This Context Journal is no longer available."),
				FailsAgain,
			),

			Self::JournalQueryUnavailable => new(
				agent_code!("journal_query_unavailable"),
				statement!("Journal Query is not available for this call."),
				FailsAgain,
			),
			Self::JournalOutputLimit => new(
				agent_code!("journal_output_limit"),
				statement!(
					"This Deployment's output budget leaves no room for Journal Query text."
				),
				FailsAgain,
			),
			Self::JournalExportLimit => new(
				agent_code!("journal_export_limit"),
				statement!("The Journal range is too large for the kernel's working memory."),
				FailsAgain,
			),
			Self::RunNotActive => new(
				agent_code!("run_not_active"),
				statement!("This Run is no longer active."),
				FailsAgain,
			),
			Self::JournalInputChanged => new(
				agent_code!("journal_input_changed"),
				statement!(
					"The Journal or the input of this call changed after the call was first sent."
				),
				FailsAgain,
			),
			Self::JournalSessionBusy => new(
				agent_code!("journal_session_busy"),
				statement!("An earlier Journal Query of this Run has not finished."),
				MaySucceed,
			),
			Self::JournalReceiptPending => new(
				agent_code!("journal_receipt_pending"),
				statement!("The result of an earlier Journal Query has not been recorded yet."),
				MaySucceed,
			),
			Self::JournalOperationChanged => new(
				agent_code!("journal_operation_changed"),
				statement!("The Journal Query session changed while this call was in progress."),
				MaySucceed,
			),
			Self::JournalGenerationChanged => new(
				agent_code!("journal_generation_changed"),
				statement!("The Journal changed while the cell ran, so its output is withheld."),
				MaySucceed,
			),
			Self::JournalKernelStopping => new(
				agent_code!("journal_termination_unconfirmed"),
				statement!("The kernel of an earlier Journal Query is still being stopped."),
				MaySucceed,
			),
			Self::JournalKernelNotStopped => new(
				agent_code!("journal_termination_unconfirmed"),
				statement!(
					"The Journal Query cell did not finish and its kernel is still being stopped. No cell output is available."
				),
				MaySucceed,
			),
			Self::JournalUploadIncomplete => new(
				agent_code!("journal_upload_incomplete"),
				statement!("The Runner did not accept the whole Journal export."),
				MaySucceed,
			),
			Self::JournalCellNotSettled => new(
				agent_code!("journal_cell_not_settled"),
				statement!("The Journal Query cell ended without a settled result."),
				Unknown,
			),
			Self::JournalOutputInvalid => new(
				agent_code!("journal_output_invalid"),
				statement!("The Runner's Journal Query output could not be read."),
				Unknown,
			),
			Self::JournalCellPending => new(
				agent_code!("journal_operation_pending"),
				statement!(
					"The Runner did not settle the Journal Query before the wait expired. No cell output is available. The kernel is being stopped."
				),
				Unknown,
			),
			Self::JournalCellFailed { error, stdout } => quoting(
				quoting(
					new(
						agent_code!("journal_cell_failed"),
						statement!(
							"The Journal Query cell failed. Its error and then its printed output are quoted here."
						),
						Unknown,
					),
					QuoteAuthor::Service,
					error,
				),
				QuoteAuthor::Service,
				stdout,
			),
			Self::JournalSessionReset => new(
				agent_code!("session_reset"),
				statement!(
					"The Journal Query kernel was replaced before this call ran. Values from earlier cells are gone."
				),
				MaySucceed,
			),

			Self::MemoryUnavailable => new(
				agent_code!("memory_unavailable"),
				statement!("The memory operation failed."),
				Unknown,
			),
			Self::MemoryCursorInvalid => new(
				agent_code!("memory_cursor_invalid"),
				statement!(
					"The cursor does not belong to this call. Send back the cursor that the same arguments returned, or no cursor."
				),
				FailsAgain,
			),
			Self::MemoryReadRangeOutside => new(
				agent_code!("memory_read_range_invalid"),
				statement!(
					"The read range is outside the document. Lines start at 1 and char_offset stays within the first line read."
				),
				FailsAgain,
			),
			Self::MemoryRevisionConflict { current_revision } => new(
				agent_code!("revision_conflict"),
				statement!(
					"The document is at revision {revision}, not the expected one. Nothing was changed.",
					revision = *current_revision
				),
				FailsAgain,
			),
			Self::MemoryIdempotencyReused => new(
				agent_code!("memory_idempotency_reused"),
				statement!("The idempotency key was already used with different input."),
				FailsAgain,
			),
			Self::MemoryChanged => new(
				agent_code!("memory_changed"),
				statement!("The memory document or its sources changed. Nothing was changed."),
				MaySucceed,
			),

			Self::PlaybookQueryMissing => new(
				agent_code!("playbook_query_missing"),
				statement!("playbook_search needs a query."),
				FailsAgain,
			),
			Self::PlaybookIdMissing => new(
				agent_code!("playbook_id_missing"),
				statement!("playbook_read needs a Playbook id."),
				FailsAgain,
			),
			Self::PlaybookVersionNotText => new(
				agent_code!("playbook_version_invalid"),
				statement!("A Playbook version is a string."),
				FailsAgain,
			),
			Self::PlaybookDraftNotPending => new(
				agent_code!("playbook_draft_not_pending"),
				statement!("No Playbook draft is pending."),
				FailsAgain,
			),
			Self::PlaybookDraftRequestUnread => new(
				agent_code!("playbook_draft_request_unread"),
				statement!("The latest Playbook draft request has not been seen by this Run yet."),
				MaySucceed,
			),
			Self::PlaybookDraftViolations { violations } => quoting(
				new(
					agent_code!("playbook_draft_violations"),
					statement!("The Playbook draft was not saved; its violations are quoted here."),
					FailsAgain,
				),
				QuoteAuthor::Node,
				violations,
			),

			Self::CapabilityUnknown => new(
				agent_code!("capability_unknown"),
				statement!("No capability of this Run has that alias."),
				FailsAgain,
			),
			Self::CapabilityChanged => new(
				agent_code!("capability_changed"),
				statement!("The digest given is not the current digest of this capability."),
				FailsAgain,
			),
			Self::CapabilityNotLoaded => new(
				agent_code!("capability_not_loaded"),
				statement!("This file can be read only after the capability is loaded."),
				MaySucceed,
			),
			Self::CapabilityMandatory => new(
				agent_code!("capability_mandatory"),
				statement!("This capability is mandatory and cannot be unloaded."),
				FailsAgain,
			),
			Self::CapabilityBudget {
				required,
				budget,
				exposed,
			} => quoting(
				new(
					agent_code!("exposure_budget_exceeded"),
					statement!(
						"Loading the capability needs {required} bytes of a {budget} byte budget. The capabilities now exposed are quoted here.",
						required = *required,
						budget = *budget
					),
					MaySucceed,
				),
				QuoteAuthor::Node,
				exposed,
			),
			Self::CapabilitySearchCursorInvalid => new(
				agent_code!("capability_cursor_invalid"),
				statement!("The cursor is not one that capability_search returns."),
				FailsAgain,
			),

			Self::SkillFileUnavailable => new(
				agent_code!("skill_file_unavailable"),
				statement!("The Skill has no readable file at that path."),
				FailsAgain,
			),
			Self::SkillContentChanged => new(
				agent_code!("skill_content_changed"),
				statement!(
					"The digest given is not the content this Run pinned. The Skill id alone selects the pinned Skill."
				),
				FailsAgain,
			),
			Self::SkillDigestInvalid => new(
				agent_code!("skill_digest_invalid"),
				statement!(
					"The digest given is not a digest. The Skill id alone selects the pinned Skill."
				),
				FailsAgain,
			),
			Self::SkillPageInvalid => new(
				agent_code!("skill_page_invalid"),
				statement!(
					"The cursor is not a position in the Skill list, or the limit is zero. A cursor of 0 and a limit of 16 are valid."
				),
				FailsAgain,
			),
			Self::SkillReadRangeInvalid => new(
				agent_code!("read_range_invalid"),
				statement!(
					"The read offset is outside the file, or max_chars is zero. Offsets run from 0 to the file's length."
				),
				FailsAgain,
			),
			Self::SkillReadBudget => new(
				agent_code!("read_budget"),
				statement!(
					"The read budget cannot hold the next character, which takes up to 4 bytes."
				),
				FailsAgain,
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	fn read(receipt: Value) -> Value {
		serde_json::to_value(ReceiptRefusal::result(&receipt).expect("a typed refusal")).unwrap()
	}

	#[rstest]
	#[case(Settlement::Rejected, "rejected", false)]
	#[case(Settlement::PartKept, "failed", true)]
	#[case(Settlement::Failed, "failed", true)]
	#[case(Settlement::Uncertain, "uncertain", true)]
	fn a_receipt_keeps_what_is_known_about_the_effect(
		#[case] settlement: Settlement,
		#[case] status: &str,
		#[case] may_have_run: bool,
	) {
		let result = read(KnowledgeRefusal::MemoryUnavailable.receipt(settlement));

		assert_eq!(result["status"], status, "{result}");
		assert_eq!(result["error"]["may_have_run"], may_have_run, "{result}");
		assert_eq!(result["error"]["code"], "memory_unavailable", "{result}");
		assert_eq!(result["error"]["message"], "The memory operation failed.");
	}

	#[rstest]
	#[case::unknown(
		KnowledgeRefusal::CapabilityUnknown,
		"capability_unknown",
		"No capability of this Run has that alias."
	)]
	#[case::changed(
		KnowledgeRefusal::CapabilityChanged,
		"capability_changed",
		"The digest given is not the current digest of this capability."
	)]
	#[case::not_loaded(
		KnowledgeRefusal::CapabilityNotLoaded,
		"capability_not_loaded",
		"This file can be read only after the capability is loaded."
	)]
	#[case::mandatory(
		KnowledgeRefusal::CapabilityMandatory,
		"capability_mandatory",
		"This capability is mandatory and cannot be unloaded."
	)]
	#[case::file(
		KnowledgeRefusal::SkillFileUnavailable,
		"skill_file_unavailable",
		"The Skill has no readable file at that path."
	)]
	#[case::digest(
		KnowledgeRefusal::SkillContentChanged,
		"skill_content_changed",
		"The digest given is not the content this Run pinned. The Skill id alone selects the pinned Skill."
	)]
	#[case::page(
		KnowledgeRefusal::SkillPageInvalid,
		"skill_page_invalid",
		"The cursor is not a position in the Skill list, or the limit is zero. A cursor of 0 and a limit of 16 are valid."
	)]
	#[case::malformed_digest(
		KnowledgeRefusal::SkillDigestInvalid,
		"skill_digest_invalid",
		"The digest given is not a digest. The Skill id alone selects the pinned Skill."
	)]
	#[case::range(
		KnowledgeRefusal::SkillReadRangeInvalid,
		"read_range_invalid",
		"The read offset is outside the file, or max_chars is zero. Offsets run from 0 to the file's length."
	)]
	#[case::budget(
		KnowledgeRefusal::SkillReadBudget,
		"read_budget",
		"The read budget cannot hold the next character, which takes up to 4 bytes."
	)]
	#[case::max_chars(
		KnowledgeRefusal::JournalMaxCharsTooLarge,
		"journal_max_chars_too_large",
		"max_chars is above the limit of 4000."
	)]
	#[case::export(
		KnowledgeRefusal::JournalExportLimit,
		"journal_export_limit",
		"The Journal range is too large for the kernel's working memory."
	)]
	fn a_refusal_reads_as_its_own_text(
		#[case] refusal: KnowledgeRefusal,
		#[case] code: &str,
		#[case] text: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), text);
		assert!(explanation.quotes().is_empty());
	}

	#[rstest]
	fn words_of_another_layer_are_quoted_and_never_the_message() {
		let explanation = KnowledgeRefusal::InvalidInput {
			detail: "expected a map".into(),
		}
		.explain();

		assert_eq!(explanation.code().as_str(), "invalid_input");
		assert_eq!(
			explanation.message().as_str(),
			"The call's input was not accepted."
		);
		assert_eq!(explanation.quotes()[0].text(), "expected a map");
	}

	#[rstest]
	fn a_missing_row_reads_like_a_hidden_one() {
		assert_eq!(KnowledgeRefusal::NotFound.explain(), not_found());
	}

	#[rstest]
	fn a_failed_cell_keeps_its_error_and_output_apart_from_the_message() {
		let result = read(
			KnowledgeRefusal::JournalCellFailed {
				error: "ZeroDivisionError".into(),
				stdout: "partial".into(),
			}
			.receipt(Settlement::Failed),
		);

		assert_eq!(result["error"]["quotes"][0]["text"], "ZeroDivisionError");
		assert_eq!(result["error"]["quotes"][1]["text"], "partial");
	}

	#[rstest]
	fn a_revision_conflict_names_the_current_revision() {
		let result = read(
			KnowledgeRefusal::MemoryRevisionConflict {
				current_revision: 4,
			}
			.receipt(Settlement::Rejected),
		);

		assert_eq!(
			result["error"]["message"],
			"The document is at revision 4, not the expected one. Nothing was changed."
		);
	}

	#[rstest]
	#[case("memory_read", true)]
	#[case("journal_query", true)]
	#[case("playbook_draft", true)]
	#[case("skill_asset_read", true)]
	#[case("capability_load", true)]
	#[case("workspace_search", true)]
	#[case("thread_search", false)]
	#[case("file_read", false)]
	fn the_family_is_the_tools_this_module_types(#[case] tool: &str, #[case] expected: bool) {
		assert_eq!(is_knowledge_tool(tool), expected);
	}
}
