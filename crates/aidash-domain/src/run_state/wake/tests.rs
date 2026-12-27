use super::*;
use crate::{
	ReadyState, ResumeState, RunPhase, RunState, TerminalState,
	run_state::{
		FailureTarget, OutageCadence, PlacementWait, RetryState, RunCauses, RunMetadata, encode,
	},
};
use chrono::Duration;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

fn now() -> DateTime<Utc> {
	"2026-12-20T00:00:00Z".parse().unwrap()
}

fn meta(phase: RunPhase, control: RunControl, updated_at: DateTime<Utc>) -> RunMetadata {
	RunMetadata {
		id: Uuid::from_u128(1),
		task_id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(3),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		home_node: "aidash://test/brave-otter-k3m9q2xa".into(),
		agent_id: "fixture".into(),
		agent_version: "1.0.0".into(),
		phase,
		control,
		control_revision: 0,
		control_source: Default::default(),
		step: 0,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		causes: RunCauses::default(),
		lease_owner: None,
		updated_at,
	}
}

#[rstest]
#[case::completed(RunPhase::Completed, RunControl::Active, RunState::Completed(TerminalState {}))]
#[case::failed(RunPhase::Failed, RunControl::Active, RunState::Failed(TerminalState {}))]
#[case::cancelled_phase(RunPhase::Cancelled, RunControl::Active, RunState::Cancelled(TerminalState {}))]
#[case::paused(RunPhase::Ready, RunControl::Paused, RunState::Ready(ReadyState {}))]
fn terminal_and_paused_are_event_only(
	#[case] phase: RunPhase,
	#[case] control: RunControl,
	#[case] state: RunState,
) {
	let t = now();
	let pending = encode(&state, &RecoveryState::default()).unwrap();
	assert_eq!(
		wake_schedule(&meta(phase, control, t), &pending, &json!({})),
		WakeSchedule::EVENT_ONLY
	);
}

#[test]
fn settle_wait_is_event_only_and_cancelled_control_is_immediate() {
	let t = now();
	let settle = RunState::Waiting(Box::new(WaitingState::Settle {
		request_id: Uuid::from_u128(5),
		resume: ResumeState::Ready(ReadyState {}),
	}));
	let pending = encode(&settle, &RecoveryState::default()).unwrap();
	for control in [RunControl::Active, RunControl::Cancelled] {
		assert_eq!(
			wake_schedule(&meta(RunPhase::Waiting, control, t), &pending, &json!({})),
			WakeSchedule::EVENT_ONLY,
			"{control:?}"
		);
	}

	let cancelled = meta(RunPhase::Waiting, RunControl::Cancelled, t);
	assert_eq!(
		wake_schedule(&cancelled, &json!({"corrupt": true}), &json!({})),
		WakeSchedule::REPAIR
	);
	let ordinary_cancelled = encode(
		&RunState::Waiting(Box::new(WaitingState::Timer {
			wake_at: t + Duration::minutes(10),
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&RecoveryState::default(),
	)
	.unwrap();
	assert_eq!(
		wake_schedule(&cancelled, &ordinary_cancelled, &json!({})),
		WakeSchedule::IMMEDIATE
	);
}

#[test]
fn malformed_pending_or_context_requires_repair() {
	let t = now();
	let m = meta(RunPhase::Waiting, RunControl::Active, t);
	assert_eq!(
		wake_schedule(&m, &json!({"state_version": 1, "data": {}}), &json!({})),
		WakeSchedule::REPAIR
	);
	let valid = encode(&RunState::Ready(ReadyState {}), &RecoveryState::default()).unwrap();
	assert_eq!(
		wake_schedule(
			&meta(RunPhase::Ready, RunControl::Active, t),
			&valid,
			&json!(null)
		),
		WakeSchedule::REPAIR
	);
}

#[test]
fn runnable_phases_and_review_rechecks_honor_retry_and_placement_floors() {
	let t = now();
	let m = meta(RunPhase::ToolCall, RunControl::Active, t);
	let state = RunState::ToolCall(Box::default());
	let plain = encode(&state, &RecoveryState::default()).unwrap();
	assert_eq!(
		wake_schedule(&m, &plain, &json!({})),
		WakeSchedule::IMMEDIATE
	);

	let retry_at = t + Duration::seconds(15);
	let placement_at = t + Duration::seconds(30);
	let released_at = t + Duration::seconds(20);
	let recovery = RecoveryState {
		retry: Some(RetryState {
			count: 1,
			at: retry_at,
			waits: 0,
		}),
		placement: Some(PlacementWait {
			space: Uuid::from_u128(9),
			operation: "op".into(),
			ticket: Uuid::from_u128(10),
			since: t,
			retry_at: placement_at,
			collisions: 3,
			warned_at: None,
			released_at: Some(released_at),
		}),
		..Default::default()
	};
	let floored = encode(&state, &recovery).unwrap();
	assert_eq!(
		wake_schedule(&m, &floored, &json!({})),
		WakeSchedule::timed(released_at)
	);

	let review = RunState::Waiting(Box::new(WaitingState::CompletionReview {
		review_id: Uuid::new_v4(),
		resume: ResumeState::ToolCall(Box::default()),
	}));
	let waiting = meta(RunPhase::Waiting, RunControl::Active, t);
	assert_eq!(
		wake_schedule(&waiting, &encode(&review, &recovery).unwrap(), &json!({})),
		WakeSchedule::timed(released_at)
	);
}

#[test]
fn covers_all_waiting_state_variants_and_remote_home_poll() {
	let t = now();
	let wake_at = t + Duration::minutes(10);
	let m = meta(RunPhase::Waiting, RunControl::Active, t);
	let remote_ctx = json!({"binding_snapshot": {"remote": true}});
	let req_id = Uuid::from_u128(42);
	let cases = [
		(
			WaitingState::Outage {
				service: "svc".into(),
				started_at: t,
				wake_at,
				cadence: OutageCadence::Service,
				cause: None,
				asked: None,
				outage_id: None,
				resume: ResumeState::Ready(ReadyState {}),
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::TaskWait {
				wake_at,
				cursor: 5,
				resume: ResumeState::Ready(ReadyState {}),
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::TaskWait {
				wake_at,
				cursor: 5,
				resume: ResumeState::Ready(ReadyState {}),
			},
			remote_ctx.clone(),
			WakeSchedule::timed(t + Duration::seconds(2)),
		),
		(
			WaitingState::Operation {
				operation_id: Uuid::from_u128(7),
				wake_at,
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::ExternalAgentAllowance {
				resets_at: None,
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::EVENT_ONLY,
		),
		(
			WaitingState::ExternalAgentAllowance {
				resets_at: Some(wake_at),
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::ProfileHold {
				hold_id: Uuid::from_u128(8),
				hold_generation: 1,
				hold: crate::external_agent::ProfileHoldKind::SignIn,
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::EVENT_ONLY,
		),
		(
			WaitingState::Dependencies {
				wake_at,
				resume: ReadyState {},
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::Timer {
				wake_at,
				resume: ResumeState::Ready(ReadyState {}),
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::Human {
				request_id: req_id,
				answer_by: None,
				resume: ResumeState::Ready(ReadyState {}),
			},
			json!({}),
			WakeSchedule::EVENT_ONLY,
		),
		(
			WaitingState::Human {
				request_id: req_id,
				answer_by: Some(wake_at),
				resume: ResumeState::Ready(ReadyState {}),
			},
			remote_ctx.clone(),
			WakeSchedule::timed(t + Duration::seconds(2)),
		),
		(
			WaitingState::Reconciliation {
				request_id: req_id,
				key: "k".into(),
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::EVENT_ONLY,
		),
		(
			WaitingState::Reconciliation {
				request_id: req_id,
				key: "k".into(),
				resume: Box::default(),
			},
			remote_ctx.clone(),
			WakeSchedule::timed(t + Duration::seconds(2)),
		),
		(
			WaitingState::Approval {
				approval: ApprovalRef::Capability {
					approval_id: Uuid::from_u128(12),
				},
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::EVENT_ONLY,
		),
		(
			WaitingState::Approval {
				approval: ApprovalRef::Home {
					request_id: req_id,
					key: "k".into(),
					call: crate::provider::ToolCall {
						id: "c1".into(),
						name: "t".into(),
						arguments: json!({}),
					},
					expires_at: wake_at,
				},
				resume: Box::default(),
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::Approval {
				approval: ApprovalRef::Home {
					request_id: req_id,
					key: "k".into(),
					call: crate::provider::ToolCall {
						id: "c1".into(),
						name: "t".into(),
						arguments: json!({}),
					},
					expires_at: wake_at,
				},
				resume: Box::default(),
			},
			remote_ctx.clone(),
			WakeSchedule::timed(t + Duration::seconds(2)),
		),
		(
			WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at,
				last_delivery_error: None,
			},
			json!({}),
			WakeSchedule::timed(wake_at),
		),
		(
			WaitingState::CompletionReview {
				review_id: req_id,
				resume: ResumeState::ToolCall(Box::default()),
			},
			json!({}),
			WakeSchedule::EVENT_ONLY,
		),
		(
			WaitingState::CompletionReview {
				review_id: req_id,
				resume: ResumeState::ToolCall(Box::default()),
			},
			remote_ctx,
			WakeSchedule::EVENT_ONLY,
		),
	];
	for (wait, ctx, expected) in cases {
		let reason = wait.reason();
		let pending = encode(
			&RunState::Waiting(Box::new(wait)),
			&RecoveryState::default(),
		)
		.unwrap();
		assert_eq!(wake_schedule(&m, &pending, &ctx), expected, "wait={reason}");
	}
}

#[test]
fn an_unread_page_of_wait_events_continues_at_once() {
	let t = now();
	let wait = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: t + Duration::minutes(10),
		cursor: 5,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	let recovery = RecoveryState {
		wait_continuation: Some(crate::WaitContinuation {
			filter: crate::WaitFilter::ThreadActivity,
			next_cursor: 5,
			upper_bound_gen: 9,
		}),
		..Default::default()
	};
	let pending = encode(&wait, &recovery).unwrap();
	for context in [json!({}), json!({"binding_snapshot": {"remote": true}})] {
		assert_eq!(
			wake_schedule(
				&meta(RunPhase::Waiting, RunControl::Active, t),
				&pending,
				&context
			),
			WakeSchedule::IMMEDIATE
		);
	}
}

#[test]
fn cancelled_failure_delivery_scheduling_and_wake_agree_across_backoff_and_edges() {
	use crate::run_state::{SchedulingContract, contracts::derive_scheduling};

	let t = now();
	let future = t + Duration::minutes(10);
	let past = t - Duration::seconds(5);
	let recovery = RecoveryState::default();

	// 1. Immediate first cancellation (no saved delivery error) ignores future wake_at.
	let first_stop = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: future,
		last_delivery_error: None,
	}));
	assert_eq!(
		derive_scheduling(&first_stop, &recovery, RunControl::Cancelled),
		SchedulingContract::WorkerNow
	);
	assert_eq!(
		wake_schedule(
			&meta(RunPhase::Waiting, RunControl::Cancelled, t),
			&encode(&first_stop, &recovery).unwrap(),
			&json!({}),
		),
		WakeSchedule::IMMEDIATE
	);

	// 2. Stopped retry with a future deadline obeys wake_at backoff.
	let future_retry = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: future,
		last_delivery_error: Some("Home refused authority".into()),
	}));
	assert_eq!(
		derive_scheduling(&future_retry, &recovery, RunControl::Cancelled),
		SchedulingContract::Deadline { wake_at: future }
	);
	assert_eq!(
		wake_schedule(
			&meta(RunPhase::Waiting, RunControl::Cancelled, t),
			&encode(&future_retry, &recovery).unwrap(),
			&json!({}),
		),
		WakeSchedule::timed(future)
	);

	// 3. Due retry (past deadline) remains timed at wake_at (<= now).
	let due_retry = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: past,
		last_delivery_error: Some("Home unavailable".into()),
	}));
	assert_eq!(
		derive_scheduling(&due_retry, &recovery, RunControl::Cancelled),
		SchedulingContract::Deadline { wake_at: past }
	);
	assert_eq!(
		wake_schedule(
			&meta(RunPhase::Waiting, RunControl::Cancelled, t),
			&encode(&due_retry, &recovery).unwrap(),
			&json!({}),
		),
		WakeSchedule::timed(past)
	);

	// 4. Ordinary cancelled Run (Timer wait or Ready with retry floor) stays immediate.
	let ordinary_wait = RunState::Waiting(Box::new(WaitingState::Timer {
		wake_at: future,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	let retry_floor = RecoveryState {
		retry: Some(RetryState {
			count: 1,
			at: future,
			waits: 0,
		}),
		..Default::default()
	};
	assert_eq!(
		derive_scheduling(&ordinary_wait, &retry_floor, RunControl::Cancelled),
		SchedulingContract::WorkerNow
	);
	assert_eq!(
		wake_schedule(
			&meta(RunPhase::Waiting, RunControl::Cancelled, t),
			&encode(&ordinary_wait, &retry_floor).unwrap(),
			&json!({}),
		),
		WakeSchedule::IMMEDIATE
	);

	// 5. Malformed cancelled FailureDelivery requires repair (never stranded behind failure_delivery filter).
	let mut broken = encode(&future_retry, &recovery).unwrap();
	broken["data"]["last_delivery_error"] = json!(5);
	assert_eq!(
		wake_schedule(
			&meta(RunPhase::Waiting, RunControl::Cancelled, t),
			&broken,
			&json!({}),
		),
		WakeSchedule::REPAIR
	);

	// 6. Settle wait belongs to Card Writer even when cancelled.
	let request_id = Uuid::from_u128(55);
	let settle = RunState::Waiting(Box::new(WaitingState::Settle {
		request_id,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	for control in [RunControl::Active, RunControl::Cancelled] {
		assert_eq!(
			derive_scheduling(&settle, &recovery, control),
			SchedulingContract::CardWriter { request_id }
		);
		assert_eq!(
			wake_schedule(
				&meta(RunPhase::Waiting, control, t),
				&encode(&settle, &recovery).unwrap(),
				&json!({}),
			),
			WakeSchedule::EVENT_ONLY
		);
	}
}
