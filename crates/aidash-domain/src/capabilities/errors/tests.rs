use super::*;
use rstest::rstest;

#[rstest]
#[case::null(json!(null))]
#[case::empty(json!(""))]
#[case::blank(json!(" \n"))]
fn a_stored_error_with_nothing_to_say_is_no_error(#[case] value: Value) {
	assert!(CapabilityError::stored(&value).is_none());
}

#[rstest]
#[case::runner_text("runner lost a previously accepted operation", EXECUTION_UNVERIFIED)]
#[case::its_own_code("AREA_BUSY: a command is running", "AREA_BUSY")]
fn plain_stored_text_is_never_called_a_conflict(#[case] text: &str, #[case] code: &str) {
	let error = CapabilityError::stored(&json!(text)).unwrap();
	assert_eq!(error.code, code);
	assert_eq!(error.message, text);
	assert!(!error.retryable);
}

#[rstest]
fn a_stale_revision_stored_as_text_keeps_the_revision_to_retry_with() {
	let error = CapabilityError::stored(&json!(area_revision_changed(3))).unwrap();
	assert_eq!(error.code, "AREA_REVISION_CHANGED");
	assert_eq!(error.details, Some(json!({"current_revision": 3})));
}

#[rstest]
fn a_timed_out_error_survives_being_stored() {
	let error = CapabilityError::command_timed_out(&TimedOut {
		limit_seconds: 60,
		maximum_seconds: 600,
		revision: 4,
		python: false,
	});
	let stored = CapabilityError::stored(&serde_json::to_value(&error).unwrap()).unwrap();
	assert_eq!(stored.code, COMMAND_TIMED_OUT);
	assert_eq!(stored.details, error.details);
}
