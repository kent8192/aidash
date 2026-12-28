use super::*;
use rstest::{fixture, rstest};

#[fixture]
fn operation() -> OperationScope {
	OperationScope {
		area_id: Uuid::from_u128(1),
		run_id: Uuid::from_u128(2),
		principal: "saved-subject".into(),
		kind: "code_interpreter".into(),
		state: OperationState::Prepared,
		pod: false,
	}
}
#[rstest]
#[case::same(1, 2, "saved-subject", "code_interpreter", true)]
#[case::area(3, 2, "saved-subject", "code_interpreter", false)]
#[case::run(1, 3, "saved-subject", "code_interpreter", false)]
#[case::principal(1, 2, "other-subject", "code_interpreter", false)]
#[case::kind(1, 2, "saved-subject", "shell", false)]
fn operation_disclosure_requires_same_area_run_principal_and_kind(
	operation: OperationScope,
	#[case] area: u128,
	#[case] run: u128,
	#[case] principal: &str,
	#[case] kind: &str,
	#[case] visible: bool,
) {
	assert_eq!(
		operation.visible_to(Uuid::from_u128(area), Uuid::from_u128(run), principal, kind),
		visible
	);
}
#[rstest]
#[case::prepared("prepared", Some("cancelled"), true)]
#[case::submitted("submitted", Some("cancelling"), false)]
#[case::running("running", Some("cancelling"), false)]
#[case::cancelling("cancelling", Some("cancelling"), false)]
#[case::uncertain("uncertain", Some("cancelling"), false)]
#[case::completed("completed", None, false)]
#[case::cancelled("cancelled", None, false)]
#[case::failed("failed", None, false)]
#[case::withdrawn("withdrawn", None, false)]
fn cancellation_never_marks_a_dispatched_or_unknown_writer_as_safely_terminated(
	mut operation: OperationScope,
	#[case] state: &str,
	#[case] next: Option<&str>,
	#[case] never_dispatched: bool,
) {
	operation.state = state.parse().unwrap();
	let change = operation.cancellation();
	assert_eq!(change.as_ref().map(|change| change.state.as_str()), next);
	if let Some(change) = change {
		assert_eq!(change.never_dispatched, never_dispatched);
		assert_eq!(
			change.result,
			never_dispatched
				.then(|| json!({"termination_confirmed":true,"effects_may_have_occurred":false}))
		);
	}
}
#[rstest]
#[case::pending(json!({"dispatch_pending":true}), Some("runner"), true)]
#[case::runner_answered(json!({"preview":""}), Some("runner"), false)]
#[case::not_pending(json!({"dispatch_pending":false}), Some("runner"), false)]
#[case::no_recorded_runner(json!({"dispatch_pending":true}), None, false)]
fn only_a_send_the_recorded_runner_may_not_have_is_refused(
	#[case] result: Value,
	#[case] instance: Option<&str>,
	#[case] refused: bool,
) {
	assert_eq!(
		undelivered_refusal(&result, "digest", instance),
		refused.then(|| json!({"digest":"digest","instance":"runner"}))
	);
}
#[fixture]
fn input() -> ShellRequest {
	ShellRequest {
		background: false,
		notify_on_exit: false,
		idempotency_key: Uuid::from_u128(1),
		command: "printf 'ok'".into(),
		timeout_seconds: None,
		expected_revision: 7,
	}
}
#[fixture]
fn limits() -> AdmissionLimits {
	AdmissionLimits {
		admission: true,
		working_bytes: 16,
		operation_seconds: 10,
		maximum_seconds: 20,
	}
}
fn file(scope: FileScope, path: &str, size: u64) -> MountedFile {
	MountedFile {
		file_id: Uuid::from_u128(2),
		path: path.into(),
		digest: "immutable".into(),
		size,
		media_type: "text/plain".into(),
		scope,
		provenance: json!({"saved":true}),
	}
}
#[rstest]
#[case::default(None, 10)]
#[case::explicit(Some(20), 20)]
fn valid_shell_requests_keep_default_and_explicit_seconds(
	mut input: ShellRequest,
	limits: AdmissionLimits,
	#[case] seconds: Option<u64>,
	#[case] expected: u64,
) {
	input.timeout_seconds = seconds;
	assert_eq!(input.seconds(limits).unwrap(), expected);
}
fn fault(error: Error) -> PodFault {
	match &error {
		Error::ToolRefused(refusal) => refusal.pod_fault().cloned(),
		_ => None,
	}
	.expect("a typed shell limit fault")
}

#[rstest]
#[case::empty("", None)]
#[case::zero("ok", Some(0))]
#[case::too_long_timeout("ok", Some(21))]
fn invalid_shell_bounds_keep_the_same_contract_code(
	mut input: ShellRequest,
	limits: AdmissionLimits,
	#[case] command: &str,
	#[case] seconds: Option<u64>,
) {
	input.command = command.into();
	input.timeout_seconds = seconds;
	assert_eq!(
		fault(input.seconds(limits).unwrap_err()),
		PodFault::InvalidShellLimit {
			maximum_seconds: limits.maximum_seconds
		}
	);
}
#[rstest]
fn oversized_shell_command_names_the_argv_limit(mut input: ShellRequest, limits: AdmissionLimits) {
	input.command = "x".repeat(COMMAND_BYTES);
	assert!(input.seconds(limits).is_ok());
	input.command.push('x');
	assert_eq!(
		fault(input.seconds(limits).unwrap_err()),
		PodFault::ShellCommandTooLong {
			maximum_bytes: 65_536
		}
	);
}
#[rstest]
fn command_limit_follows_the_kernel_argv_limit() {
	// A base64-encoded command (4/3 larger) still fits one argv string.
	assert_eq!(COMMAND_BYTES, 65536);
	assert!(COMMAND_BYTES.div_ceil(3) * 4 < MAX_ARG_STRLEN);
}
#[rstest]
fn operation_identity_binds_kind_run_and_complete_request_metadata(input: ShellRequest) {
	let run = Uuid::from_u128(3);
	let extra = json!({"session_id":Uuid::from_u128(4),"package_files":[]});
	assert_eq!(
		input.digest("code_interpreter", run, &extra),
		crate::registry::rules::digest(&json!(["code_interpreter",run,{
        "idempotency_key":Uuid::from_u128(1),"command":"printf 'ok'","timeout_seconds":null,"expected_revision":7
    },extra]))
	);
	assert_eq!(input.key(run), format!("core:{run}:{}", Uuid::from_u128(1)));
	assert_ne!(
		input.digest("shell", run, &extra),
		input.digest("code_interpreter", run, &extra)
	);
	assert_ne!(
		input.digest("shell", run, &extra),
		input.digest("shell", Uuid::from_u128(5), &extra)
	);
	assert_ne!(
		input.digest("shell", run, &extra),
		input.digest("shell", run, &json!({}))
	);
}
#[rstest]
fn mounted_file_paths_collide_only_within_the_same_scope() {
	assert!(has_input_path_collision(&[
		file(FileScope::References, "same", 1),
		file(FileScope::References, "same", 1)
	]));
	assert!(!has_input_path_collision(&[
		file(FileScope::References, "same", 1),
		file(FileScope::Working, "same", 1),
		file(FileScope::Received, "same", 1)
	]));
}
#[rstest]
#[case::working_exact(vec![file(FileScope::Working,"w",16)],Some("WORKING_QUOTA_EXCEEDED"))]
#[case::too_big(vec![file(FileScope::Working,"w",17)],Some("WORKING_QUOTA_EXCEEDED"))]
#[case::readonly_full(vec![file(FileScope::References,"r",16)],Some("WORKING_QUOTA_EXCEEDED"))]
#[case::some_writable(vec![file(FileScope::References,"r",15)],None)]
#[case::collision_before_quota(vec![file(FileScope::Received,"r",17),file(FileScope::Received,"r",17)],Some("INPUT_PATH_COLLISION"))]
#[case::overflow(vec![file(FileScope::Working,"a",u64::MAX),file(FileScope::Working,"b",1)],Some("WORKING_QUOTA_EXCEEDED"))]
fn mounted_inputs_preserve_quota_boundaries_and_collision_precedence(
	#[case] files: Vec<MountedFile>,
	#[case] code: Option<&str>,
) {
	assert_eq!(
		request_validation_failure(16, &files).map(|failure| failure.0),
		code
	);
}
#[rstest]
#[case::active("active", None)]
#[case::running("running", Some("AREA_BUSY"))]
#[case::uncertain("uncertain", Some("AREA_UNAVAILABLE"))]
#[case::uncertain("uncertain", Some("AREA_UNAVAILABLE"))]
fn area_availability_keeps_busy_distinct_from_unavailable(
	#[case] state: &str,
	#[case] code: Option<&str>,
) {
	match code {
		None => available(state).unwrap(),
		Some(code) => {
			assert!(matches!(available(state),Err(Error::Conflict(actual)) if actual==code))
		}
	}
}

#[test]
fn registered_reference_files_are_distinct_from_other_legacy_entries() {
	let file = |scope, kind: &str| MountedFile {
		file_id: Uuid::new_v4(),
		path: "file".into(),
		digest: "a".repeat(64),
		size: 1,
		media_type: "text/plain".into(),
		scope,
		provenance: json!({"kind":kind}),
	};
	assert!(file(FileScope::References, "reference").is_reference_file());
	assert!(!file(FileScope::References, "reference_text").is_reference_file());
	assert!(!file(FileScope::Working, "reference").is_reference_file());
}

#[test]
fn only_a_recorded_pod_runtime_marks_a_pod_operation() {
	assert!(runs_in_pod(&json!({"runtime": "pod", "command": "ls"})));
	assert!(!runs_in_pod(&json!({"command": "ls"})));
	assert!(!runs_in_pod(&json!({"runtime": "runner"})));
}

#[test]
fn stored_states_round_trip_and_only_a_prepared_writer_can_dispatch() {
	for state in OperationState::ACTIVE
		.into_iter()
		.chain(OperationState::SETTLED)
		.chain([OperationState::Uncertain])
	{
		assert_eq!(state.as_str().parse::<OperationState>().unwrap(), state);
		assert_eq!(json!(state), state.as_str());
		assert_eq!(
			state.next(OperationEvent::Dispatch).is_ok(),
			state == OperationState::Prepared
		);
	}
	assert!("unknown".parse::<OperationState>().is_err());
	let stopping = OperationState::Running
		.next(OperationEvent::Cancel)
		.unwrap()
		.state;
	for late in [OperationEvent::Started, OperationEvent::Accepted] {
		assert_eq!(
			stopping.next(late).unwrap().state,
			OperationState::Cancelling
		);
	}
}
