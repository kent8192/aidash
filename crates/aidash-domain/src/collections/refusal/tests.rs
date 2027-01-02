use super::*;
use crate::agent_result::AgentResult;
use rstest::rstest;

/// The stored form an Agent reads for the receipt of `refusal`.
fn read(refusal: CollectionRefusal) -> Value {
	let receipt = refusal.receipt();
	let result = ReceiptRefusal::result(&receipt).expect("the receipt names its refusal");
	serde_json::to_value(result).unwrap()
}

#[rstest]
fn a_missing_and_a_hidden_record_read_the_same() {
	let harness =
		serde_json::to_value(AgentResult::rejected(&crate::forbidden::not_found())).unwrap();
	assert_eq!(read(CollectionRefusal::NotFound), harness);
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
	"The Workspace's storage quota does not allow this write."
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
fn a_collection_refusal_is_rejected_with_its_own_words(
	#[case] refusal: CollectionRefusal,
	#[case] code: &str,
	#[case] message: &str,
) {
	let result = read(refusal);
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
	let result = read(CollectionRefusal::Arguments(arguments));
	assert_eq!(
		result["error"]["code"], "collection_arguments_invalid",
		"{result}"
	);
	assert_eq!(result["error"]["message"], message, "{result}");
}

#[rstest]
fn a_collection_message_and_its_details_are_quoted_apart() {
	let result = read(CollectionRefusal::RuleViolation {
		message: "field is required".into(),
		details: Some(r#"{"field_path":"a"}"#.into()),
	});
	assert_eq!(
		result["error"]["quotes"][0]["text"], "field is required",
		"{result}"
	);
	assert_eq!(
		result["error"]["quotes"][1]["text"], r#"{"field_path":"a"}"#,
		"{result}"
	);
}
