//! Why a memory, journal, Playbook, Skill, capability or `workspace_search` call did not end
//! in its result (#2199).
// A new variant must be given its own text, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

use super::ReceiptRefusal;
use crate::agent_result::{Explain, Explanation, PART_COMMITTED, Quote, QuoteAuthor, SameCall};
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
	JournalReceiptUnconfirmed,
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
	MemoryVerificationNotAttestable,
	MemoryReplGrammar,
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

	SkillUnavailable,
	SkillFileUnavailable,
	SkillContentChanged,
	SkillDigestInvalid,
	SkillPageInvalid,
	SkillReadRangeInvalid,
	SkillReadBudget,
	SkillInstructionsNotUtf8,
	SkillEncodingInvalid,

	SearchNeedsOneQuery,
	SearchImageNotAttachment,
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

	/// The refusal an `Invalid` message of Aidash's own names. Any other text is quoted.
	pub fn of_invalid(message: &str) -> Self {
		match message {
			"query must not be empty" => Self::JournalQueryEmpty,
			"query is too long" => Self::JournalQueryTooLong,
			"invalid cursor" => Self::JournalCursorInvalid,
			"from_seq and through_seq are required" => Self::JournalRangeMissing,
			"invalid from_seq" | "invalid through_seq" | "invalid journal range" => {
				Self::JournalRangeInvalid
			}
			"invalid run_id" => Self::JournalRunIdInvalid,
			"invalid offset" => Self::JournalOffsetInvalid,
			"invalid max_chars" => Self::JournalMaxCharsInvalid,
			"max_chars must not exceed 4000" => Self::JournalMaxCharsTooLarge,
			"JOURNAL_QUERY_UNAVAILABLE" => Self::JournalQueryUnavailable,
			"JOURNAL_OUTPUT_LIMIT" => Self::JournalOutputLimit,
			"JOURNAL_EXPORT_LIMIT" => Self::JournalExportLimit,
			"invalid Journal Query output" => Self::JournalOutputInvalid,
			"an agent cannot attest memory verification through a model tool" => {
				Self::MemoryVerificationNotAttestable
			}
			"invalid arguments: memory_repl accepts list(), keyword(\"text\"), or inspect(\"unit UUID\")" => {
				Self::MemoryReplGrammar
			}
			"A search query is required." => Self::PlaybookQueryMissing,
			"A Playbook id is required." => Self::PlaybookIdMissing,
			"A Playbook version must be a string." => Self::PlaybookVersionNotText,
			"UNKNOWN_CAPABILITY" => Self::CapabilityUnknown,
			"CAPABILITY_CHANGED" => Self::CapabilityChanged,
			"CAPABILITY_NOT_LOADED" => Self::CapabilityNotLoaded,
			"MANDATORY_EXPOSURE" => Self::CapabilityMandatory,
			"invalid capability_search cursor" => Self::CapabilitySearchCursorInvalid,
			"SKILL_FILE_UNAVAILABLE" => Self::SkillFileUnavailable,
			"SKILL_CONTENT_CHANGED" => Self::SkillContentChanged,
			"INVALID_SKILL_DIGEST" => Self::SkillDigestInvalid,
			"INVALID_READ_RANGE" => Self::SkillReadRangeInvalid,
			"READ_BUDGET" => Self::SkillReadBudget,
			"SKILL_INSTRUCTIONS_REQUIRE_UTF8" => Self::SkillInstructionsNotUtf8,
			"INVALID_SKILL_ENCODING" => Self::SkillEncodingInvalid,
			"provide exactly one text or image query" => Self::SearchNeedsOneQuery,
			"image must name a selected Thread Attachment" => Self::SearchImageNotAttachment,
			other if other.starts_with("INVALID_SKILL_PAGE") => Self::SkillPageInvalid,
			other if other.starts_with("Skill file not found") => Self::SkillFileUnavailable,
			other => Self::InvalidInput {
				detail: other.to_owned(),
			},
		}
	}

	/// The refusal a `Conflict` message of Aidash's own names.
	pub fn of_conflict(message: &str) -> Self {
		match message {
			"RUN_NOT_ACTIVE" => Self::RunNotActive,
			"JOURNAL_INPUT_CHANGED" => Self::JournalInputChanged,
			"JOURNAL_SESSION_BUSY" => Self::JournalSessionBusy,
			"JOURNAL_RECEIPT_PENDING" => Self::JournalReceiptPending,
			"JOURNAL_RECEIPT_UNCONFIRMED" => Self::JournalReceiptUnconfirmed,
			"JOURNAL_OPERATION_CHANGED" => Self::JournalOperationChanged,
			"JOURNAL_GENERATION_CHANGED" => Self::JournalGenerationChanged,
			"JOURNAL_UPLOAD_INCOMPLETE" => Self::JournalUploadIncomplete,
			"JOURNAL_CELL_NOT_SETTLED" => Self::JournalCellNotSettled,
			"memory idempotency key reused with different input" => Self::MemoryIdempotencyReused,
			"Memory changed. Re-read and propose the change again." => Self::MemoryChanged,
			"SKILL_CONTENT_CHANGED" => Self::SkillContentChanged,
			"CAPABILITY_CHANGED" => Self::CapabilityChanged,
			other => Self::Conflicting {
				detail: other.to_owned(),
			},
		}
	}

	/// The refusal a `Refused` message of Aidash's own names.
	pub fn of_refused(message: &str) -> Self {
		match message {
			"No Playbook draft is pending." => Self::PlaybookDraftNotPending,
			"Read the latest Playbook draft request before calling this tool." => {
				Self::PlaybookDraftRequestUnread
			}
			other => Self::Refused {
				detail: other.to_owned(),
			},
		}
	}

	/// The refusal a `NotFound` message of Aidash's own names.
	pub fn of_not_found(message: &str) -> Self {
		match message {
			"skill unavailable" => Self::SkillUnavailable,
			"skill file unavailable" => Self::SkillFileUnavailable,
			// Says no more than a hidden row would.
			_ => Self::NotFound,
		}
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
			Self::JournalReceiptUnconfirmed => new(
				agent_code!("journal_receipt_unconfirmed"),
				statement!("The Runner did not confirm that an earlier result was received."),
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
			Self::MemoryVerificationNotAttestable => new(
				agent_code!("memory_verification_not_attestable"),
				statement!("A model tool cannot attest memory verification."),
				FailsAgain,
			),
			Self::MemoryReplGrammar => new(
				agent_code!("memory_repl_grammar"),
				statement!(
					"memory_repl accepts list(), keyword(\"text\") and inspect(\"unit UUID\")."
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

			Self::SkillUnavailable => new(
				agent_code!("skill_unavailable"),
				statement!("This Run has no Skill with that id."),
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
			Self::SkillInstructionsNotUtf8 => new(
				agent_code!("skill_instructions_not_utf8"),
				statement!("The Skill's instructions are not UTF-8 text."),
				FailsAgain,
			),
			Self::SkillEncodingInvalid => new(
				agent_code!("skill_encoding_invalid"),
				statement!("A Skill file's declared encoding does not match its content."),
				FailsAgain,
			),

			Self::SearchNeedsOneQuery => new(
				agent_code!("search_query_invalid"),
				statement!("A search takes exactly one text query or one image query."),
				FailsAgain,
			),
			Self::SearchImageNotAttachment => new(
				agent_code!("search_image_invalid"),
				statement!("An image query names a selected Thread Attachment."),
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
		"UNKNOWN_CAPABILITY",
		"capability_unknown",
		"No capability of this Run has that alias."
	)]
	#[case::changed(
		"CAPABILITY_CHANGED",
		"capability_changed",
		"The digest given is not the current digest of this capability."
	)]
	#[case::not_loaded(
		"CAPABILITY_NOT_LOADED",
		"capability_not_loaded",
		"This file can be read only after the capability is loaded."
	)]
	#[case::mandatory(
		"MANDATORY_EXPOSURE",
		"capability_mandatory",
		"This capability is mandatory and cannot be unloaded."
	)]
	#[case::file(
		"SKILL_FILE_UNAVAILABLE",
		"skill_file_unavailable",
		"The Skill has no readable file at that path."
	)]
	#[case::digest(
		"SKILL_CONTENT_CHANGED",
		"skill_content_changed",
		"The digest given is not the content this Run pinned. The Skill id alone selects the pinned Skill."
	)]
	#[case::page(
		"INVALID_SKILL_PAGE: cursor must be between 0 and 3 and limit must be positive. Try {}.",
		"skill_page_invalid",
		"The cursor is not a position in the Skill list, or the limit is zero. A cursor of 0 and a limit of 16 are valid."
	)]
	#[case::malformed_digest(
		"INVALID_SKILL_DIGEST",
		"skill_digest_invalid",
		"The digest given is not a digest. The Skill id alone selects the pinned Skill."
	)]
	#[case::range(
		"INVALID_READ_RANGE",
		"read_range_invalid",
		"The read offset is outside the file, or max_chars is zero. Offsets run from 0 to the file's length."
	)]
	#[case::budget(
		"READ_BUDGET",
		"read_budget",
		"The read budget cannot hold the next character, which takes up to 4 bytes."
	)]
	#[case::max_chars(
		"max_chars must not exceed 4000",
		"journal_max_chars_too_large",
		"max_chars is above the limit of 4000."
	)]
	#[case::export(
		"JOURNAL_EXPORT_LIMIT",
		"journal_export_limit",
		"The Journal range is too large for the kernel's working memory."
	)]
	fn a_known_message_reads_as_its_own_text(
		#[case] message: &str,
		#[case] code: &str,
		#[case] text: &str,
	) {
		let explanation = KnowledgeRefusal::of_invalid(message).explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), text);
		assert!(explanation.quotes().is_empty());
	}

	#[rstest]
	fn an_unknown_message_is_quoted_and_never_the_message() {
		let explanation = KnowledgeRefusal::of_invalid("expected a map").explain();

		assert_eq!(explanation.code().as_str(), "invalid_input");
		assert_eq!(
			explanation.message().as_str(),
			"The call's input was not accepted."
		);
		assert_eq!(explanation.quotes()[0].text(), "expected a map");
	}

	#[rstest]
	fn a_missing_row_reads_like_a_hidden_one() {
		assert_eq!(
			KnowledgeRefusal::of_not_found("journal session 7").explain(),
			not_found()
		);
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
	#[case("memory_recall", true)]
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
