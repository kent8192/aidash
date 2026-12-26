use super::*;
use rstest::rstest;

#[rstest]
#[case::hidden(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
	"not_found"
)]
#[case::missing(Error::NotFound("Drive file not found".into()), "not_found")]
#[case::grant(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied),
	"drive_access_refused"
)]
#[case::scratch(Error::ScratchAccessDenied("revoked"), "scratch_access_denied")]
#[case::remote(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::LocalRunOnly),
	"local_run_only"
)]
#[case::revoked_publisher(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged),
	"authority_changed"
)]
#[case::raised(
	because(aidash_domain::drive::refusal::DriveReason::CursorStale),
	"stale_cursor"
)]
// Words are quoted, never read back into a code.
#[case::words(Error::Conflict("STALE_CURSOR".into()), "drive_conflict")]
#[case::pattern(Error::Invalid("regex parse error".into()), "drive_invalid_input")]
#[case::state(Error::Conflict("Drive version exhausted".into()), "drive_conflict")]
fn a_drive_error_is_a_typed_receipt(#[case] error: Error, #[case] code: &str) {
	let receipt = refused("run:1:0", &error).expect("a refusal");
	assert_eq!(receipt["operation_id"], "run:1:0");
	assert_eq!(receipt["error"]["code"], code, "{receipt}");
	let result = ReceiptRefusal::result(&receipt).expect("a named refusal");
	let result = serde_json::to_value(result).unwrap();
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
}

#[rstest]
fn a_failure_that_is_no_refusal_has_no_receipt() {
	assert!(refused("run:1:0", &Error::Unavailable("down".into())).is_none());
}

#[rstest]
#[case::failed(
	json!({"status":"failed","job_id":Uuid::nil(),"error":"forbidden","error_code":"forbidden"}),
	"drive_publication_forbidden"
)]
#[case::conflict(
	json!({"status":"conflict","paths":["a.txt"]}),
	"drive_publication_conflict"
)]
fn a_publication_without_a_version_is_failed(#[case] stored: Value, #[case] code: &str) {
	let receipt = publication(stored.clone());
	assert_eq!(receipt["status"], stored["status"]);
	let result = ReceiptRefusal::result(&receipt).expect("a named refusal");
	let result = serde_json::to_value(result).unwrap();
	assert_eq!(result["status"], "failed", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
}

#[rstest]
#[case::published(json!({"status":"published","version":{"version":1}}))]
#[case::pending(json!({"status":"pending","job_id":Uuid::nil()}))]
fn a_publication_under_way_or_done_is_left_as_it_is(#[case] stored: Value) {
	assert_eq!(publication(stored.clone()), stored);
}
