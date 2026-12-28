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
