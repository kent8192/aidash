use super::*;
use crate::agent_result::AgentResult;
use crate::collections::refusal::CollectionArguments;
use rstest::rstest;

/// The stored form an Agent reads for the receipt of `refusal`.
fn read(refusal: DataRefusal) -> Value {
	let receipt = refusal.receipt();
	let result = ReceiptRefusal::result(&receipt).expect("the receipt names its refusal");
	serde_json::to_value(result).unwrap()
}

#[rstest]
#[case(
	DriveReason::Selector,
	"drive_selector_invalid",
	"A Drive file is named by the drive selector alone."
)]
#[case(
	DriveReason::PageWithoutImage,
	"drive_page_without_image",
	"page and visual apply only to representation=page_image."
)]
#[case(
	DriveReason::PageImageByteRange,
	"drive_page_byte_range",
	"A page image has no byte range, so offset and max_bytes do not apply."
)]
#[case(
	DriveReason::ReadRange,
	"drive_read_range_invalid",
	"The read range is outside the file, or max_bytes is not between 1 and 1048576."
)]
#[case(
	DriveReason::NotUtf8,
	"representation_unavailable",
	"The Drive file is not readable as UTF-8 text at that offset."
)]
#[case(
	DriveReason::ModelInputImage,
	"drive_model_input_invalid",
	"model_input needs an image file and its exact digest."
)]
#[case(
	DriveReason::DigestChanged,
	"drive_digest_changed",
	"The Drive file does not have the expected digest."
)]
#[case(
	DriveReason::FileSearchLimit,
	"drive_search_limit",
	"A Drive file search takes a query of at most 1024 bytes and a limit from 1 to 100."
)]
#[case(
	DriveReason::SemanticSearchLimit,
	"drive_search_limit",
	"A Drive search takes a query that is not empty, of at most 4096 bytes, and a limit from 1 to 100."
)]
#[case(
	DriveReason::GlobTooLong,
	"drive_glob_too_long",
	"A Drive glob is at most 1024 bytes."
)]
#[case(
	DriveReason::CursorInvalid,
	"invalid_cursor",
	"The cursor is not one a Drive search returned."
)]
#[case(
	DriveReason::CursorStale,
	"stale_cursor",
	"The cursor belongs to a search with another query, mode, path or glob."
)]
#[case(
	DriveReason::FileChanged,
	"file_changed",
	"The Drive file changed while its page was drawn."
)]
#[case(
	DriveReason::CopiedFileChanged,
	"file_changed",
	"The Drive file changed while it was copied."
)]
#[case(
	DriveReason::VersionPinned,
	"drive_version_pinned",
	"This Run has pinned another version of this Drive."
)]
#[case(
	DriveReason::EmbeddingChanged,
	"drive_embedding_changed",
	"The Drive embedding settings changed during the query."
)]
#[case(
	DriveReason::ObjectIntegrity,
	"object_integrity",
	"The stored bytes of the Drive file failed an integrity check."
)]
#[case(
	DriveReason::FileSizeRange,
	"drive_file_size",
	"A file is too large for a Drive."
)]
#[case(
	DriveReason::CsvKeys,
	"drive_csv_keys_invalid",
	"csv_keys names selected CSV files, each with a key column."
)]
#[case(
	DriveReason::SelectorPaths,
	"drive_sources_empty",
	"The file selector names no path."
)]
#[case(
	DriveReason::NoExecutionPod,
	"runtime_unavailable",
	"Publishing needs an Execution Pod, and this Run has none."
)]
#[case(
	DriveReason::NoTaskGeneration,
	"drive_source_unfenced",
	"The Scratch Space of this Task has no generation to publish from."
)]
#[case(DriveReason::RunNotActive, "run_not_active", "The Run is not active.")]
#[case(
	DriveReason::RuntimeUnavailable,
	"runtime_unavailable",
	"This Run has no Execution Pod."
)]
#[case(
	DriveReason::DuplicateBasePath,
	"drive_base_path_duplicate",
	"base_version names the same Drive path more than once."
)]
fn a_drive_condition_has_its_own_code_and_words(
	#[case] reason: DriveReason,
	#[case] code: &str,
	#[case] message: &str,
) {
	let result = read(DataRefusal::Drive(DriveRefusal::Reason(reason)));
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
	assert_eq!(result["error"]["message"], message, "{result}");
	assert_eq!(result["error"]["may_have_run"], false, "{result}");
}

#[rstest]
#[case::access(DriveRefusal::Access, "drive_access_refused")]
#[case::missing(DriveRefusal::NotFound, "not_found")]
#[case::scratch(DriveRefusal::ScratchAccess, "scratch_access_denied")]
#[case::invalid(DriveRefusal::Invalid { detail: "d".into() }, "drive_invalid_input")]
#[case::conflict(DriveRefusal::Conflict { detail: "d".into() }, "drive_conflict")]
#[case::disclose(DriveRefusal::CopyWouldDisclose, "copy_would_disclose")]
#[case::pattern(DriveRefusal::PatternInvalid { detail: "d".into() }, "drive_pattern_invalid")]
#[case::byproduct(DriveRefusal::ByproductMissing { detail: "d".into() }, "drive_byproduct_missing")]
#[case::archive(
	DriveRefusal::ExchangeNotArchived { job: Uuid::nil(), detail: "d".into() },
	"drive_exchange_not_archived"
)]
fn a_drive_refusal_before_any_effect_is_rejected(
	#[case] refusal: DriveRefusal,
	#[case] code: &str,
) {
	let result = read(DataRefusal::Drive(refusal));
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
}

#[rstest]
fn a_drive_refusal_raised_as_an_error_reads_the_same_as_its_receipt() {
	let refusal: Box<ReceiptRefusal> = DriveRefusal::Access.into();
	let error = crate::Error::ToolRefused(refusal.clone());
	assert_eq!(error.to_string(), refusal.message());
	assert_eq!(
		serde_json::to_value(AgentResult::rejected(&*refusal)).unwrap(),
		read(DataRefusal::Drive(DriveRefusal::Access))
	);
}

#[rstest]
#[case::local_only(ForbiddenReason::LocalRunOnly, "local_run_only")]
#[case::not_granted(ForbiddenReason::NotGranted, "not_granted")]
#[case::authority_changed(ForbiddenReason::AuthorityChanged, "authority_changed")]
#[case::policy(ForbiddenReason::PolicyDenied, "policy_denied")]
#[case::read_grant(ForbiddenReason::DriveAccessDenied, "drive_access_refused")]
#[case::hidden(ForbiddenReason::NotVisible, "not_found")]
#[case::wrong_scope(ForbiddenReason::WrongScope, "not_found")]
#[case::hidden_thread(ForbiddenReason::ThreadVisibilityDenied, "not_found")]
fn an_authority_refusal_reads_as_its_own_reason(
	#[case] reason: ForbiddenReason,
	#[case] code: &str,
) {
	let refusal = DriveRefusal::authority(reason);
	let result = read(DataRefusal::Drive(refusal.clone()));

	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
	// A hidden reason is not even stored: the receipt reads as for what is not there.
	if code == "not_found" {
		assert_eq!(refusal, DriveRefusal::NotFound);
	}
}

#[rstest]
fn a_withheld_copy_result_is_uncertain_and_holds_nothing_of_the_copy() {
	let receipt = DataRefusal::Drive(DriveRefusal::CopyWithheld).receipt();
	let result = read(DataRefusal::Drive(DriveRefusal::CopyWithheld));

	assert_eq!(result["status"], "uncertain", "{result}");
	assert_eq!(
		result["error"]["code"], "drive_copy_result_withheld",
		"{result}"
	);
	assert_eq!(result["error"]["may_have_run"], true, "{result}");
	assert_eq!(receipt.get("path"), None, "{receipt}");
	assert_eq!(receipt.get("source"), None, "{receipt}");
}

#[rstest]
fn a_missing_and_a_hidden_thing_read_the_same() {
	let result = read(DataRefusal::Drive(DriveRefusal::NotFound));
	let collection = read(DataRefusal::Collections(CollectionRefusal::NotFound));
	let harness =
		serde_json::to_value(AgentResult::rejected(&crate::forbidden::not_found())).unwrap();
	assert_eq!(result, harness);
	assert_eq!(collection, harness);
}

#[rstest]
#[case::emptied(
	true,
	"The copy stopped after bytes had reached shared/drive/a.txt. The file there was then emptied."
)]
#[case::left(
	false,
	"The copy stopped after bytes had reached shared/drive/a.txt. Emptying the file there failed, so it may hold them."
)]
fn a_copy_stopped_after_its_bytes_is_failed_and_may_have_run(
	#[case] emptied: bool,
	#[case] message: &str,
) {
	let refusal = DataRefusal::Drive(DriveRefusal::CopyUndone {
		path: "shared/drive/a.txt".into(),
		emptied,
		cause: Box::new(DriveRefusal::CopyWouldDisclose),
	});
	let receipt = refusal.clone().receipt();
	assert_eq!(receipt[PART_COMMITTED], true);
	let result = read(refusal);
	assert_eq!(result["status"], "failed", "{result}");
	assert_eq!(result["error"]["code"], "copy_would_disclose", "{result}");
	assert_eq!(result["error"]["message"], message, "{result}");
	assert_eq!(result["error"]["may_have_run"], true, "{result}");
}

#[rstest]
fn an_unread_publication_is_uncertain_and_quotes_the_error() {
	let result = read(DataRefusal::Drive(DriveRefusal::PublicationUnread {
		job: Uuid::nil(),
		detail: "forbidden".into(),
	}));
	assert_eq!(result["status"], "uncertain", "{result}");
	assert_eq!(
		result["error"]["code"], "drive_publication_unread",
		"{result}"
	);
	assert_eq!(result["error"]["may_have_run"], true, "{result}");
	assert_eq!(
		result["error"]["quotes"][0]["text"], "forbidden",
		"{result}"
	);
	assert_eq!(
		result["error"]["quotes"][0]["author"]["kind"], "node",
		"{result}"
	);
}

#[rstest]
#[case::forbidden("forbidden", "drive_publication_forbidden")]
#[case::conflict("conflict", "drive_publication_conflict")]
#[case::missing("not_found", "drive_publication_not_found")]
#[case::invalid("invalid", "drive_publication_invalid")]
#[case::other("drive_publish_failed", "drive_publication_failed")]
fn a_failed_publication_is_failed(#[case] stored: &str, #[case] code: &str) {
	let result = read(DataRefusal::Drive(DriveRefusal::PublicationFailed {
		job: Uuid::nil(),
		failure: PublicationFailure::read(stored),
		detail: "why".into(),
	}));
	assert_eq!(result["status"], "failed", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
}

#[rstest]
fn a_publication_conflict_is_failed_and_keeps_its_paths_in_a_quote() {
	let result = read(DataRefusal::Drive(DriveRefusal::PublicationConflict {
		detail: r#"{"paths":["a.txt"]}"#.into(),
	}));
	assert_eq!(result["status"], "failed", "{result}");
	assert_eq!(
		result["error"]["code"], "drive_publication_conflict",
		"{result}"
	);
	assert_eq!(
		result["error"]["quotes"][0]["text"], r#"{"paths":["a.txt"]}"#,
		"{result}"
	);
}

/// A new refusal has to be placed here, and its code then has to agree: a code that names a
/// publication job keeps the Run from recording the job's failure a second time.
#[rstest]
fn only_the_codes_of_publication_job_refusals_name_a_job() {
	let job = Uuid::nil();
	let detail = String::new;
	let mut refusals = vec![
		DriveRefusal::Access,
		DriveRefusal::Forbidden {
			reason: crate::ForbiddenReason::NotGranted,
		},
		DriveRefusal::NotFound,
		DriveRefusal::ScratchAccess,
		DriveRefusal::PatternInvalid { detail: detail() },
		DriveRefusal::ByproductMissing { detail: detail() },
		DriveRefusal::ExchangeNotArchived {
			job,
			detail: detail(),
		},
		DriveRefusal::Invalid { detail: detail() },
		DriveRefusal::Conflict { detail: detail() },
		DriveRefusal::CopyWouldDisclose,
		DriveRefusal::CopyWithheld,
		DriveRefusal::CopyUndone {
			path: detail(),
			emptied: false,
			cause: Box::new(DriveRefusal::CopyWouldDisclose),
		},
		DriveRefusal::PublicationUnread {
			job,
			detail: detail(),
		},
		DriveRefusal::PublicationConflict { detail: detail() },
	];
	refusals.extend(
		["forbidden", "conflict", "not_found", "invalid", "other"].map(|code| {
			DriveRefusal::PublicationFailed {
				job,
				failure: PublicationFailure::read(code),
				detail: detail(),
			}
		}),
	);
	for refusal in refusals {
		let has_job = match refusal {
			DriveRefusal::PublicationUnread { .. }
			| DriveRefusal::PublicationFailed { .. }
			| DriveRefusal::PublicationConflict { .. } => true,
			DriveRefusal::Access
			| DriveRefusal::Forbidden { .. }
			| DriveRefusal::NotFound
			| DriveRefusal::ScratchAccess
			| DriveRefusal::PatternInvalid { .. }
			| DriveRefusal::ByproductMissing { .. }
			| DriveRefusal::ExchangeNotArchived { .. }
			| DriveRefusal::Reason(_)
			| DriveRefusal::Invalid { .. }
			| DriveRefusal::Conflict { .. }
			| DriveRefusal::CopyWouldDisclose
			| DriveRefusal::CopyWithheld
			| DriveRefusal::CopyUndone { .. } => false,
		};
		let code = refusal.explain().code();
		assert_eq!(
			DriveRefusal::is_publication_job_code(code.as_str()),
			has_job,
			"{refusal:?}"
		);
	}
}

#[rstest]
#[case::no_text(
	DriveItemError::NoText,
	"representation_unavailable",
	"This file has no UTF-8 text to search."
)]
#[case::long_line(
	DriveItemError::LineTooLong,
	"search_line_limit",
	"A line of this file is longer than 65536 bytes, so the rest of the file was not searched."
)]
fn an_item_a_search_could_not_read_is_typed(
	#[case] item: DriveItemError,
	#[case] code: &str,
	#[case] message: &str,
) {
	let value = serde_json::to_value(item.explain()).unwrap();
	assert_eq!(
		value,
		serde_json::json!({"code": code, "message": message, "same_call": "fails_again"})
	);
}

#[rstest]
#[case::version(
	CollectionRefusal::VersionConflict { record: Uuid::nil(), expected: 1, actual: 2 },
	"version_conflict",
	"Record 00000000-0000-0000-0000-000000000000 is at version 2, not at the expected version 1."
)]
#[case::duplicate(
	CollectionRefusal::DuplicateKey { message: "m".into(), details: None },
	"duplicate_key",
	"The write would repeat a value that must be unique."
)]
#[case::reference(
	CollectionRefusal::BrokenReference { message: "m".into(), details: None },
	"broken_reference",
	"The write would break a reference between records."
)]
#[case::rule(
	CollectionRefusal::RuleViolation { message: "m".into(), details: None },
	"rule_violation",
	"The data does not satisfy a rule of the collection."
)]
#[case::quota(
	CollectionRefusal::QuotaExceeded { message: "m".into() },
	"quota_exceeded",
	"The Tenant's storage quota does not allow this write."
)]
#[case::invalid(
	CollectionRefusal::Invalid { message: "m".into(), details: None },
	"collection_invalid_input",
	"The collection call was not accepted; the reason is quoted here."
)]
#[case::conflict(
	CollectionRefusal::Conflict { message: "m".into() },
	"collection_conflict",
	"The collection call does not fit the current state; the reason is quoted here."
)]
#[case::remote(
	CollectionRefusal::RemoteRun,
	"collections_local_only",
	"A Run that arrived through Federation cannot use collections."
)]
#[case::person(
	CollectionRefusal::NoPerson,
	"collections_need_person",
	"Collections need a Run whose delegation chain starts at a person."
)]
fn a_collection_refusal_is_rejected_with_its_own_words(
	#[case] refusal: CollectionRefusal,
	#[case] code: &str,
	#[case] message: &str,
) {
	let result = read(DataRefusal::Collections(refusal));
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
	assert_eq!(result["error"]["message"], message, "{result}");
}

#[rstest]
#[case(
	CollectionArguments::AddWithoutFieldPath,
	"collection_rule_set with action add needs field_path."
)]
#[case(
	CollectionArguments::AddWithoutRuleKind,
	"collection_rule_set with action add needs rule_kind."
)]
#[case(
	CollectionArguments::UniqueWithExtras,
	"A unique rule takes no value_type and no target_collection."
)]
#[case(
	CollectionArguments::RequiredWithExtras,
	"A required rule takes no value_type and no target_collection."
)]
#[case(
	CollectionArguments::TypeWithTarget,
	"A type rule takes no target_collection."
)]
#[case(
	CollectionArguments::TypeWithoutValueType,
	"A type rule needs value_type."
)]
#[case(
	CollectionArguments::ReferenceWithValueType,
	"A reference rule takes no value_type."
)]
#[case(
	CollectionArguments::ReferenceWithoutTarget,
	"A reference rule needs target_collection."
)]
#[case(
	CollectionArguments::RemoveWithoutRuleId,
	"collection_rule_set with action remove needs rule_id."
)]
#[case(
	CollectionArguments::VersionsOfCombined,
	"versions_of cannot be combined with record_id, filter, sort, group_by, aggregates or include_references."
)]
#[case(
	CollectionArguments::RecordIdCombined,
	"record_id cannot be combined with filter, sort, group_by, aggregates or include_references."
)]
#[case(
	CollectionArguments::AggregateCombined,
	"An aggregate query cannot be combined with sort or include_references."
)]
fn arguments_that_do_not_fit_say_which(
	#[case] arguments: CollectionArguments,
	#[case] message: &str,
) {
	let result = read(DataRefusal::Collections(CollectionRefusal::Arguments(
		arguments,
	)));
	assert_eq!(
		result["error"]["code"], "collection_arguments_invalid",
		"{result}"
	);
	assert_eq!(result["error"]["message"], message, "{result}");
}

#[rstest]
fn a_collection_message_and_its_details_are_quoted_apart() {
	let result = read(DataRefusal::Collections(CollectionRefusal::RuleViolation {
		message: "field is required".into(),
		details: Some(r#"{"field_path":"a"}"#.into()),
	}));
	assert_eq!(
		result["error"]["quotes"][0]["text"], "field is required",
		"{result}"
	);
	assert_eq!(
		result["error"]["quotes"][1]["text"], r#"{"field_path":"a"}"#,
		"{result}"
	);
}
