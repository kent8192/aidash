use super::*;
use crate::Error;
use rstest::{fixture, rstest};

#[fixture]
fn operation() -> OperationScope {
	OperationScope {
		run_id: run(2),
		kind: "code_interpreter".into(),
		state: OperationState::Prepared,
	}
}
fn run(id: u128) -> RunId {
	Uuid::from_u128(id).into()
}
#[rstest]
#[case::same(2, "code_interpreter", true)]
#[case::another_run(3, "code_interpreter", false)]
#[case::another_kind(2, "shell", false)]
fn a_run_reaches_only_its_own_operation_of_the_same_kind(
	operation: OperationScope,
	#[case] by: u128,
	#[case] kind: &str,
	#[case] visible: bool,
) {
	assert_eq!(operation.visible_to(run(by), kind), visible);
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
	}
}
#[fixture]
fn limits() -> AdmissionLimits {
	AdmissionLimits {
		admission: true,
		operation_seconds: 10,
		maximum_seconds: 20,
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
	let by = run(3);
	let extra = json!({"session_id":Uuid::from_u128(4),"package_files":[]});
	assert_eq!(
		input.digest("code_interpreter", by, &extra),
		crate::registry::rules::digest(&json!(["code_interpreter",by,{
			"idempotency_key":Uuid::from_u128(1),"command":"printf 'ok'","timeout_seconds":null
		},extra]))
	);
	assert_eq!(input.key(by), format!("core:{by}:{}", Uuid::from_u128(1)));
	assert_ne!(
		input.digest("shell", by, &extra),
		input.digest("code_interpreter", by, &extra)
	);
	assert_ne!(
		input.digest("shell", by, &extra),
		input.digest("shell", run(5), &extra)
	);
	assert_ne!(
		input.digest("shell", by, &extra),
		input.digest("shell", by, &json!({}))
	);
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
