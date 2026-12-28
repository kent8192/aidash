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
fn fault(error: Error) -> PodFault {
	match &error {
		Error::ToolRefused(refusal) => refusal.pod_fault().cloned(),
		_ => None,
	}
	.expect("a typed shell limit fault")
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
