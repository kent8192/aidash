//! Why a Memory, journal, Skill or capability call did not end in its result (#2199).
// A new variant must be given its own text, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

use super::{BuiltinTool, ReceiptRefusal};
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, Recorded, SameCall};
use crate::forbidden::not_found;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Whether a tool belongs to this family.
pub const fn is_knowledge_tool(tool: BuiltinTool) -> bool {
	use BuiltinTool as Tool;
	matches!(
		tool,
		Tool::JournalRead
			| Tool::JournalSearch
			| Tool::JournalQuery
			| Tool::CapabilitySearch
			| Tool::CapabilityDescribe
			| Tool::CapabilityLoad
			| Tool::SkillAssetRead
			| Tool::MemoryLookup
	)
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

	CapabilityUnknown,
	CapabilityChanged,
	CapabilityNotLoaded,
	CapabilitySearchCursorInvalid,

	SkillFileUnavailable,
	SkillReadRangeInvalid,
	SkillReadBudget,
}

impl KnowledgeRefusal {
	/// The receipt a tool returns for this refusal.
	pub fn receipt(self, settlement: Settlement) -> Value {
		let status = match settlement {
			Settlement::Rejected => "refused",
			Settlement::Failed => "failed",
			Settlement::Uncertain => "uncertain",
		};
		json!({"status": status, "refusal": ReceiptRefusal::Knowledge(self)})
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
				QuoteAuthor::Records,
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
				QuoteAuthor::Records,
				detail,
			),
			Self::Conflicting { detail } => quoting(
				new(
					agent_code!("conflict"),
					statement!("The call conflicts with the current state."),
					Unknown,
				),
				QuoteAuthor::Records,
				detail,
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
	#[case::file(
		KnowledgeRefusal::SkillFileUnavailable,
		"skill_file_unavailable",
		"The Skill has no readable file at that path."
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

	#[test]
	fn stored_refusals_preserve_retry_advice_for_the_same_call() {
		use KnowledgeRefusal::*;
		// A retry without correcting the input cannot fix these calls.
		for refusal in [
			JournalQueryEmpty,
			JournalQueryTooLong,
			JournalCursorInvalid,
			JournalRangeMissing,
			JournalRangeInvalid,
			JournalRunIdInvalid,
			JournalOffsetInvalid,
			JournalMaxCharsInvalid,
			JournalExpired,
			JournalQueryUnavailable,
			JournalOutputLimit,
			JournalInputChanged,
			RunNotActive,
			MemoryCursorInvalid,
			CapabilitySearchCursorInvalid,
		] {
			let error = &read(refusal.receipt(Settlement::Rejected))["error"];
			assert_eq!(error["same_call"], "fails_again", "{error}");
			assert_eq!(error["may_have_run"], false);
		}

		// The server can settle or reset a busy session. A missing outcome
		// after dispatch must not promise that repeating the call is safe.
		for (refusal, code) in [
			(JournalSessionBusy, "journal_session_busy"),
			(JournalReceiptPending, "journal_receipt_pending"),
			(JournalOperationChanged, "journal_operation_changed"),
			(JournalGenerationChanged, "journal_generation_changed"),
			(JournalKernelStopping, "journal_termination_unconfirmed"),
			(JournalKernelNotStopped, "journal_termination_unconfirmed"),
			(JournalUploadIncomplete, "journal_upload_incomplete"),
			(JournalSessionReset, "session_reset"),
		] {
			let result = read(refusal.receipt(Settlement::Failed));
			assert_eq!(result["error"]["same_call"], "may_succeed", "{result}");
			assert_eq!(result["error"]["code"], code);
			assert!(!failed_cell_printed(&result));
		}
		for refusal in [
			JournalCellNotSettled,
			JournalOutputInvalid,
			JournalCellPending,
		] {
			let result = read(refusal.receipt(Settlement::Uncertain));
			assert_eq!(result["error"]["same_call"], "unknown", "{result}");
			assert_eq!(result["error"]["may_have_run"], true);
			assert!(!is_failed_cell(&result));
		}
	}

	#[test]
	fn transport_details_stay_quoted_when_a_refusal_is_replayed() {
		let detail = "untrusted text";
		for (refusal, code) in [
			(
				KnowledgeRefusal::InputUnreadable {
					detail: detail.into(),
				},
				"input_unreadable",
			),
			(
				KnowledgeRefusal::Refused {
					detail: detail.into(),
				},
				"refused",
			),
			(
				KnowledgeRefusal::Conflicting {
					detail: detail.into(),
				},
				"conflict",
			),
		] {
			let result = read(refusal.receipt(Settlement::Rejected));
			let error = &result["error"];
			assert_eq!(error["code"], code);
			assert_eq!(error["quotes"][0]["text"], detail);
			assert!(!error["message"].as_str().unwrap().contains(detail));
		}
	}

	#[rstest]
	#[case("partial", true)]
	#[case("", false)]
	fn a_failed_cell_keeps_its_error_and_output_apart_from_the_message(
		#[case] stdout: &str,
		#[case] printed: bool,
	) {
		let result = read(
			KnowledgeRefusal::JournalCellFailed {
				error: "ZeroDivisionError".into(),
				stdout: stdout.into(),
			}
			.receipt(Settlement::Failed),
		);

		assert_eq!(result["error"]["quotes"][0]["text"], "ZeroDivisionError");
		assert!(is_failed_cell(&result));
		assert_eq!(failed_cell_printed(&result), printed);
		if printed {
			assert_eq!(result["error"]["quotes"][1]["text"], stdout);
		}
	}

	#[rstest]
	#[case(BuiltinTool::MemoryLookup, true)]
	#[case(BuiltinTool::JournalQuery, true)]
	#[case(BuiltinTool::SkillAssetRead, true)]
	#[case(BuiltinTool::CapabilityLoad, true)]
	#[case(BuiltinTool::MessageSearch, false)]
	#[case(BuiltinTool::FileRead, false)]
	fn the_family_is_the_tools_this_module_types(
		#[case] tool: BuiltinTool,
		#[case] expected: bool,
	) {
		assert_eq!(is_knowledge_tool(tool), expected);
	}
}
