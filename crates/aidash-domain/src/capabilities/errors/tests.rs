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
#[case::its_own_code("STORAGE_QUOTA: the volume is full", "STORAGE_QUOTA")]
fn plain_stored_text_is_never_called_a_conflict(#[case] text: &str, #[case] code: &str) {
	let error = CapabilityError::stored(&json!(text)).unwrap();
	assert_eq!(error.code, code);
	assert_eq!(error.message, text);
	assert!(!error.retryable);
}

#[rstest]
fn a_refused_request_still_reads_as_a_conflict() {
	assert_eq!(CapabilityError::message(409, "taken").code, "CONFLICT");
}

#[rstest]
fn a_typed_runner_error_keeps_its_code() {
	let error = CapabilityError::stored(&json!({"code":"COMMAND_FAILED","message":"log"})).unwrap();
	assert_eq!(
		(error.code.as_str(), error.message.as_str()),
		("COMMAND_FAILED", "log")
	);
}

fn stopped(limit_seconds: u64, python: bool) -> CapabilityError {
	CapabilityError::command_timed_out(&TimedOut {
		limit_seconds,
		maximum_seconds: 600,
		python,
	})
}

#[rstest]
fn a_timed_out_command_says_what_remains_and_that_a_repeat_stops_the_same_way() {
	let error = stopped(120, false);
	assert_eq!(error.code, COMMAND_TIMED_OUT);
	assert!(!error.retryable);
	assert_eq!(error.details, Some(json!({"limit_seconds": 120})));
	for part in [
		"120 s",
		"The Scratch Space keeps what the command wrote",
		"again unchanged",
		"timeout_seconds (at most 600)",
		"shorter commands",
	] {
		assert!(error.message.contains(part), "{part} in {}", error.message);
	}
}

#[rstest]
fn a_command_at_the_maximum_is_not_told_of_a_higher_limit() {
	let error = stopped(600, false);
	assert!(
		!error.message.contains("timeout_seconds"),
		"{}",
		error.message
	);
}

#[rstest]
fn a_timed_out_python_cell_speaks_of_cells() {
	assert!(stopped(60, true).message.contains("shorter cells"));
}

#[rstest]
fn a_timed_out_error_survives_being_stored() {
	let error = stopped(60, false);
	let stored = CapabilityError::stored(&serde_json::to_value(&error).unwrap()).unwrap();
	assert_eq!(stored.code, COMMAND_TIMED_OUT);
	assert_eq!(stored.details, error.details);
}

#[rstest]
fn a_refused_background_limit_keeps_the_ceiling_as_a_number() {
	let error = CapabilityError::message(400, &format!("{BACKGROUND_LIMIT_PREFIX}14400"));
	assert_eq!(error.code, "BACKGROUND_TIME_LIMIT_EXCEEDED");
	assert_eq!(error.details, Some(json!({"maximum_seconds": 14_400})));
}
