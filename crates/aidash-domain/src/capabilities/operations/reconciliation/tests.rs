use super::*;
use crate::task::{AgentRef, GoalText, Leave, NewTask, RunKind, Task, WaitReason};
use chrono::{Duration, Utc};
use rstest::{fixture, rstest};
use serde_json::json;

#[fixture]
fn operation() -> Snapshot {
	Snapshot {
		id: Uuid::from_u128(1),
		workspace_id: Uuid::from_u128(2).into(),
		run_id: Uuid::from_u128(3).into(),
		digest: "digest".into(),
		kind: "shell".into(),
		state: OperationState::Submitted,
		input: json!({"command":"echo fixture","seconds":1}),
		result: json!({}),
		runner_instance: Some("runner".into()),
	}
}
#[fixture]
fn run() -> TaskRun {
	let now = chrono::DateTime::<Utc>::UNIX_EPOCH;
	let (task, _) = Task::start(
		NewTask {
			id: Uuid::from_u128(9).into(),
			workspace_id: Uuid::from_u128(2).into(),
			requester: Uuid::from_u128(4).into(),
			title: "Run a command".into(),
			goal: GoalText::parse("Display the fixture").unwrap(),
			limits: Default::default(),
			duty_event_id: None,
		},
		now,
	)
	.unwrap();
	TaskRun::ready(
		Uuid::from_u128(3).into(),
		&task,
		RunKind::Participant,
		AgentRef {
			agent_id: "agent".into(),
			agent_version: "1.0.0".into(),
		},
		now,
	)
}
#[fixture]
fn limits() -> Limits {
	Limits {
		admission: true,
		output_bytes: 1024,
		read_bytes: 8,
		maximum_seconds: 600,
	}
}
#[rstest]
#[case::prepared("prepared", true)]
#[case::submitted("submitted", true)]
#[case::running("running", true)]
#[case::cancelling("cancelling", true)]
#[case::completed("completed", false)]
#[case::failed("failed", false)]
#[case::cancelled("cancelled", false)]
#[case::withdrawn("withdrawn", false)]
#[case::uncertain("uncertain", false)]
fn reconciliation_only_drives_the_original_active_states(
	mut operation: Snapshot,
	#[case] state: &str,
	#[case] active: bool,
) {
	operation.state = state.parse().unwrap();
	assert_eq!(operation.active(), active);
}
#[rstest]
#[case::first_submission(None, false, false)]
#[case::same_runner(Some("runner"), false, false)]
#[case::new_runner(Some("old"), false, true)]
#[case::same_cancel(Some("runner"), true, false)]
#[case::unknown_cancel(None, true, true)]
fn cancellation_needs_positive_runner_identity_instead_of_first_submission_semantics(
	mut operation: Snapshot,
	#[case] previous: Option<&str>,
	#[case] cancelling: bool,
	#[case] changed: bool,
) {
	operation.runner_instance = previous.map(str::to_owned);
	assert_eq!(operation.runner_changed("runner", cancelling), changed);
}
#[rstest]
#[case::active("active", false)]
#[case::taken_up_by_another_worker("moved", false)]
#[case::waiting_for_the_command("waiting", false)]
#[case::waiting_for_a_person("human", false)]
#[case::retired("retired", true)]
#[case::failed("failed", true)]
#[case::profile_disabled("disabled", true)]
#[case::cancel_request("operation", true)]
#[case::run_stopped("stopped", true)]
#[case::run_completed("completed", true)]
fn a_command_is_stopped_only_when_asked_or_when_its_run_ended(
	mut operation: Snapshot,
	mut run: TaskRun,
	mut limits: Limits,
	#[case] change: &str,
	#[case] cancelling: bool,
) {
	let now = run.last_progress_at;
	let lease = Duration::seconds(30);
	let authority = run.acquire("first", lease, now).unwrap();
	match change {
		"active" => {}
		"moved" => {
			run.acquire("next", lease, now + lease).unwrap();
		}
		"waiting" => run
			.leave(&authority, Leave::Wait(WaitReason::ExternalOperation), now)
			.unwrap(),
		"human" => run
			.leave(&authority, Leave::Wait(WaitReason::HumanQuestion), now)
			.unwrap(),
		"retired" => run.leave(&authority, Leave::Retire, now).unwrap(),
		"failed" => run.leave(&authority, Leave::Failed, now).unwrap(),
		"disabled" => limits.admission = false,
		"operation" => operation.state = OperationState::Cancelling,
		"stopped" => run.stop(),
		"completed" => run.wind_down(),
		other => panic!("unexpected transition {other}"),
	}
	assert_eq!(operation.cancelling(limits, &run), cancelling);
}

#[rstest]
fn what_a_worker_learned_is_written_only_over_the_operation_it_read(operation: Snapshot) {
	assert!(state_matches(&operation, &operation, false, false));
	assert!(!state_matches(&operation, &operation, true, false));
	let mut moved = operation.clone();
	moved.result = json!({"preview":"more output"});
	assert!(!state_matches(&moved, &operation, false, false));
	let mut ended = operation.clone();
	ended.state = OperationState::Completed;
	assert!(!state_matches(&ended, &ended, false, false));
}
