use super::RunManagement;
use crate::domain::{RecoveryState, RetryState, RunControl, RunInspection, RunMetadata, RunPhase};
use aidash_domain::semantic::{
	Failure,
	recovery::{Action, Recovery},
};
use rstest::rstest;
use uuid::Uuid;

fn inspection(
	phase: RunPhase,
	control: RunControl,
	cause: Option<Failure>,
	retry: bool,
) -> RunInspection {
	RunInspection {
		state_version: Default::default(),
		metadata: RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::now_v7(),
			task_id: Uuid::now_v7(),
			thread_id: Uuid::now_v7(),
			home_node: "home".into(),
			agent_id: "agent".into(),
			agent_version: "1.0.0".into(),
			phase,
			control,
			step: 1,
			revision: 1,
			observed_input_seq: 0,
			ledger_worker_ready: false,
			control_revision: 0,
			control_source: Default::default(),
			error: cause.map(|cause| cause.to_string()),
			lease_owner: None,
			lease_until: None,
			updated_at: chrono::Utc::now(),
		},
		state: None,
		recovery: Some(RecoveryState {
			semantic_reason: cause,
			retry: retry.then(|| RetryState {
				count: 1,
				at: chrono::Utc::now(),
				waits: 0,
			}),
			..Default::default()
		}),
		context: None,
		state_error: None,
		lease_wait: None,
		declinable_call: None,
	}
}

#[rstest]
#[case::invalidated(RunControl::Paused, Failure::Invalidated, false, &[Action::CreateFollowUpTask])]
#[case::retrying(RunControl::Active, Failure::Unavailable, true, &[Action::Wait])]
// A paused Run keeps its retry deadline but is never scheduled until resumed.
#[case::paused_retry(RunControl::Paused, Failure::Unavailable, true, &[Action::RetryUnchangedBinding, Action::CreateFollowUpTask])]
#[case::pending(RunControl::Active, Failure::Pending, true, &[Action::Wait])]
// Without a scheduled retry nothing observes the pending operation complete.
#[case::paused_pending(RunControl::Paused, Failure::Pending, true, &[Action::RetryUnchangedBinding, Action::CreateFollowUpTask])]
#[case::exhausted(RunControl::Paused, Failure::RetriesExhausted, false, &[Action::RetryUnchangedBinding, Action::CreateFollowUpTask])]
fn management_reports_the_exact_cause_and_its_authorized_actions(
	#[case] control: RunControl,
	#[case] cause: Failure,
	#[case] retry: bool,
	#[case] actions: &[Action],
) {
	// Act
	let view = RunManagement::from(inspection(RunPhase::Ready, control, Some(cause), retry));

	// Assert
	assert_eq!(view.semantic_reason, Some(cause));
	assert_eq!(
		view.semantic_recovery,
		Some(Recovery {
			cause,
			actions: actions.to_vec(),
		})
	);
	let body = serde_json::to_value(&view).unwrap();
	assert_eq!(body["semantic_recovery"]["cause"], serde_json::json!(cause));
}

#[rstest]
#[case::cancelled(RunPhase::Ready, RunControl::Cancelled, Some(Failure::Invalidated))]
#[case::failed(RunPhase::Failed, RunControl::Active, Some(Failure::Invalidated))]
#[case::healthy(RunPhase::Ready, RunControl::Active, None)]
fn management_offers_no_recovery_without_a_recoverable_semantic_stop(
	#[case] phase: RunPhase,
	#[case] control: RunControl,
	#[case] cause: Option<Failure>,
) {
	let view = RunManagement::from(inspection(phase, control, cause, false));
	assert_eq!(view.semantic_recovery, None);
	assert!(
		serde_json::to_value(&view)
			.unwrap()
			.get("semantic_recovery")
			.is_none()
	);
}

fn summary_exhaustion_fixture() -> aidash_domain::context::recovery::SummaryExhaustion {
	serde_json::from_value(serde_json::json!({
		"pause_id": Uuid::from_u128(99),
		"scope": "until_accepted",
		"used": 8,
		"limit": 8,
		"last_reduction_tokens": 512,
		"needed_tokens": 2048
	}))
	.unwrap()
}

#[rstest]
fn management_exposes_summary_exhaustion_only_when_paused_for_that_reason() {
	use aidash_domain::context::recovery::Failure as ContextFailure;
	let exhaustion = summary_exhaustion_fixture();
	let mut run = inspection(RunPhase::Thinking, RunControl::Paused, None, false);
	run.recovery.as_mut().unwrap().context_reason = Some(ContextFailure::SummaryAllowanceExhausted);
	run.recovery.as_mut().unwrap().summary_exhaustion = Some(exhaustion);

	let view = RunManagement::from(run.clone());
	assert_eq!(
		view.context_reason,
		Some(ContextFailure::SummaryAllowanceExhausted)
	);
	assert_eq!(view.summary_exhaustion, Some(exhaustion));
	let wire = serde_json::to_value(&view).unwrap();
	assert_eq!(wire["context_reason"], "summary_allowance_exhausted");
	assert_eq!(
		wire["summary_exhaustion"]["pause_id"],
		serde_json::json!(exhaustion.pause_id)
	);

	for (phase, control, reason) in [
		(
			RunPhase::Thinking,
			RunControl::Active,
			Some(ContextFailure::SummaryAllowanceExhausted),
		),
		(
			RunPhase::Thinking,
			RunControl::Cancelled,
			Some(ContextFailure::SummaryAllowanceExhausted),
		),
		(
			RunPhase::Failed,
			RunControl::Paused,
			Some(ContextFailure::SummaryAllowanceExhausted),
		),
		(
			RunPhase::Completed,
			RunControl::Paused,
			Some(ContextFailure::SummaryAllowanceExhausted),
		),
		(
			RunPhase::Thinking,
			RunControl::Paused,
			Some(ContextFailure::SummaryInvalid),
		),
		(RunPhase::Thinking, RunControl::Paused, None),
	] {
		let mut other = run.clone();
		other.metadata.phase = phase;
		other.metadata.control = control;
		other.recovery.as_mut().unwrap().context_reason = reason;
		let view = RunManagement::from(other);
		assert_eq!(
			view.summary_exhaustion, None,
			"{phase:?} {control:?} {reason:?}"
		);
		assert!(
			serde_json::to_value(&view)
				.unwrap()
				.get("summary_exhaustion")
				.is_none()
		);
	}
}
