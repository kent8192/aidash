use super::*;

#[test]
fn bounded_wait_seconds_holds_its_bounds_at_every_constructor() {
	assert_eq!(BoundedWaitSeconds::try_new(0), Err(WaitSecondsError::Zero));
	assert_eq!(BoundedWaitSeconds::try_new(1).unwrap().get(), 1);
	assert_eq!(
		BoundedWaitSeconds::try_new(MAX_WAIT_SECONDS).unwrap().get(),
		MAX_WAIT_SECONDS
	);
	assert_eq!(
		BoundedWaitSeconds::try_new(MAX_WAIT_SECONDS + 1),
		Err(WaitSecondsError::TooLong(MAX_WAIT_SECONDS + 1))
	);
	assert_eq!(BoundedWaitSeconds::clamped(0), BoundedWaitSeconds::MIN);
	assert_eq!(BoundedWaitSeconds::clamped(1).get(), 1);
	assert_eq!(
		BoundedWaitSeconds::clamped(MAX_WAIT_SECONDS + 1),
		BoundedWaitSeconds::MAX
	);
	assert_eq!(BoundedWaitSeconds::MAX.get(), MAX_WAIT_SECONDS);
	assert_eq!(
		BoundedWaitSeconds::TEAM_CEILING.duration(),
		chrono::Duration::hours(1)
	);
}

#[test]
fn bounded_wait_seconds_rejects_out_of_range_values_when_deserialized() {
	for rejected in [json!(0), json!(MAX_WAIT_SECONDS + 1), json!(-1), json!(1.5)] {
		assert!(
			serde_json::from_value::<BoundedWaitSeconds>(rejected.clone()).is_err(),
			"{rejected} must not deserialize"
		);
	}
	for accepted in [1, 3600, MAX_WAIT_SECONDS] {
		let seconds: BoundedWaitSeconds = serde_json::from_value(json!(accepted)).unwrap();
		assert_eq!(seconds.get(), accepted);
		assert_eq!(serde_json::to_value(seconds).unwrap(), json!(accepted));
	}
}

#[test]
fn work_return_and_reading_outcomes_derive_their_continuation() {
	let peers = BoundedWaitSeconds::try_new(120).unwrap();
	for (outcome, expected) in [
		(
			ToolOutcome::WorkReturn(WorkReturnOutcome::MoreHeldWork),
			ToolContinuation::Continue,
		),
		(
			ToolOutcome::WorkReturn(WorkReturnOutcome::Continued),
			ToolContinuation::Continue,
		),
		(
			ToolOutcome::WorkReturn(WorkReturnOutcome::ReturnedIdle),
			ToolContinuation::AwaitTeam(TeamWaitCause::Participant),
		),
		(
			ToolOutcome::IndependentReading(IndependentReadingReceipt::MorePages),
			ToolContinuation::Continue,
		),
		(
			ToolOutcome::IndependentReading(IndependentReadingReceipt::WaitingForPeers {
				wait_seconds: peers,
			}),
			ToolContinuation::AwaitTeam(TeamWaitCause::ReadingPeers { duration: peers }),
		),
		(
			ToolOutcome::IndependentReading(IndependentReadingReceipt::AllReleased),
			ToolContinuation::Continue,
		),
	] {
		assert_eq!(outcome.continuation(), expected, "{outcome:?}");
	}
}

#[test]
fn continue_receipts_never_carry_a_wait_length() {
	let mut stale = json!({"team_wait": true, "wait_seconds": 3600, "status": "returned"});
	ToolOutcome::WorkReturn(WorkReturnOutcome::MoreHeldWork).write_receipt(&mut stale);
	assert_eq!(stale, json!({"team_wait": false, "status": "returned"}));
	for outcome in [
		ToolOutcome::WorkReturn(WorkReturnOutcome::MoreHeldWork),
		ToolOutcome::WorkReturn(WorkReturnOutcome::Continued),
		ToolOutcome::TeamAction(TeamActionOutcome::Passed { holds_more: true }),
		ToolOutcome::TeamAction(TeamActionOutcome::Noted),
		ToolOutcome::TeamAction(TeamActionOutcome::Enqueued { final_wave: false }),
		ToolOutcome::TeamAction(TeamActionOutcome::DispatchFailed),
		ToolOutcome::TeamAction(TeamActionOutcome::TeamSettled),
		ToolOutcome::Handoff(HandoffOutcome::Committed),
		ToolOutcome::Handoff(HandoffOutcome::DispatchFailed),
	] {
		let receipt = outcome.receipt();
		assert_eq!(receipt, json!({"team_wait": false}), "{outcome:?}");
		assert!(receipt.get("wait_seconds").is_none());
	}
	let more_pages = ToolOutcome::IndependentReading(IndependentReadingReceipt::MorePages);
	let mut legacy = json!({"team_wait": false, "wait_seconds": 0});
	more_pages.write_receipt(&mut legacy);
	assert_eq!(legacy, json!({"status": "more_pages"}));
	assert_eq!(
		serde_json::from_value::<IndependentReadingReceipt>(legacy).unwrap(),
		IndependentReadingReceipt::MorePages
	);
}

/// Every receipt a host writes reads back as the continuation it was derived
/// from, so the projection and the decoder cannot drift apart.
#[test]
fn every_host_outcome_round_trips_through_its_receipt() {
	let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let cases = [
		(
			WaitReceipt::TeamAction,
			ToolOutcome::WorkReturn(WorkReturnOutcome::MoreHeldWork),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::WorkReturn(WorkReturnOutcome::Continued),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::WorkReturn(WorkReturnOutcome::ReturnedIdle),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::Asked),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::Passed { holds_more: false }),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::Passed { holds_more: true }),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::TopologyRequested),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::NodeQuestionAnswered),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::PlanProposed),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::Noted),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::Enqueued { final_wave: true }),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::Enqueued { final_wave: false }),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::DispatchFailed),
		),
		(
			WaitReceipt::TeamAction,
			ToolOutcome::TeamAction(TeamActionOutcome::TeamSettled),
		),
		(
			WaitReceipt::ConductorHandoff,
			ToolOutcome::Handoff(HandoffOutcome::Team {
				tasks: vec![a, b],
				wait_tasks: None,
			}),
		),
		(
			WaitReceipt::ConductorHandoff,
			ToolOutcome::Handoff(HandoffOutcome::Team {
				tasks: vec![a, b],
				wait_tasks: Some(vec![b]),
			}),
		),
		(
			WaitReceipt::ConductorHandoff,
			ToolOutcome::Handoff(HandoffOutcome::Single { task_id: a }),
		),
		(
			WaitReceipt::ConductorHandoff,
			ToolOutcome::Handoff(HandoffOutcome::Committed),
		),
		(
			WaitReceipt::ConductorHandoff,
			ToolOutcome::Handoff(HandoffOutcome::DispatchFailed),
		),
		(
			WaitReceipt::TaskWait,
			ToolOutcome::TaskWait {
				duration: BoundedWaitSeconds::try_new(42).unwrap(),
			},
		),
	];
	for (contract, outcome) in cases {
		let receipt = outcome.receipt();
		assert_eq!(
			ToolContinuation::decode_wait_receipt(contract, &receipt).unwrap(),
			outcome.continuation(),
			"{outcome:?} wrote {receipt}"
		);
	}
}

#[test]
fn host_receipts_keep_the_legacy_wire_shape() {
	let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
	assert_eq!(
		ToolOutcome::TeamAction(TeamActionOutcome::Asked).receipt(),
		json!({"team_wait": true, "wait_seconds": 3600})
	);
	assert_eq!(
		ToolOutcome::Handoff(HandoffOutcome::Team {
			tasks: vec![a, b],
			wait_tasks: Some(vec![b]),
		})
		.receipt(),
		json!({"team_wait": true, "team_tasks": [a, b], "team_wait_tasks": [b], "wait_seconds": 3600})
	);
	assert_eq!(
		ToolOutcome::Handoff(HandoffOutcome::Single { task_id: a }).receipt(),
		json!({"task_id": a, "wait_seconds": 3600})
	);
	assert_eq!(
		ToolOutcome::IndependentReading(IndependentReadingReceipt::WaitingForPeers {
			wait_seconds: BoundedWaitSeconds::TEAM_CEILING,
		})
		.receipt(),
		json!({"status": "waiting_for_peers", "wait_seconds": 3600})
	);
	// A Participant answering a Node question replaces the single handoff the
	// answer itself announces.
	let mut reply = ToolOutcome::Handoff(HandoffOutcome::Single { task_id: a }).receipt();
	ToolOutcome::TeamAction(TeamActionOutcome::NodeQuestionAnswered).write_receipt(&mut reply);
	assert_eq!(
		ToolContinuation::decode_wait_receipt(WaitReceipt::TeamAction, &reply).unwrap(),
		ToolContinuation::AwaitTeam(TeamWaitCause::Participant)
	);
}

/// The receipts that caused defects #7 and #8 (ADR 0240) continue.
#[test]
fn legacy_contradictory_team_receipts_continue() {
	for legacy in [
		json!({"team_wait": false, "wait_seconds": 3600, "status": "returned"}),
		json!({"team_wait": false, "wait_seconds": 0}),
		json!({"status": "more_pages"}),
		json!({"status": "returned"}),
		json!({"team_wait": true}),
	] {
		assert_eq!(
			ToolContinuation::decode_wait_receipt(WaitReceipt::TeamAction, &legacy).unwrap(),
			ToolContinuation::Continue,
			"{legacy}"
		);
	}
	assert_eq!(
		ToolContinuation::decode_wait_receipt(
			WaitReceipt::TeamAction,
			&json!({"team_wait": true, "wait_seconds": 3600, "status": "returned"}),
		)
		.unwrap(),
		ToolContinuation::AwaitTeam(TeamWaitCause::Participant)
	);
}

#[test]
fn task_wait_receipts_hold_the_bound_and_zero_continues() {
	assert_eq!(
		ToolContinuation::decode_wait_receipt(WaitReceipt::TaskWait, &json!({"wait_seconds": 0}))
			.unwrap(),
		ToolContinuation::Continue
	);
	assert_eq!(
		ToolContinuation::decode_wait_receipt(WaitReceipt::TaskWait, &json!({})).unwrap(),
		ToolContinuation::Continue
	);
	assert_eq!(
		ToolContinuation::decode_wait_receipt(WaitReceipt::TaskWait, &json!({"wait_seconds": 7}))
			.unwrap(),
		ToolContinuation::AwaitTaskWait {
			duration: BoundedWaitSeconds::try_new(7).unwrap()
		}
	);
	// The model's wish is clamped to 30 days; a negative length is malformed.
	assert_eq!(
		ToolContinuation::decode_wait_receipt(
			WaitReceipt::TaskWait,
			&json!({"wait_seconds": MAX_WAIT_SECONDS + 1}),
		)
		.unwrap(),
		ToolContinuation::AwaitTaskWait {
			duration: BoundedWaitSeconds::MAX
		}
	);
	assert!(
		ToolContinuation::decode_wait_receipt(WaitReceipt::TaskWait, &json!({"wait_seconds": -5}))
			.is_err()
	);
}

#[test]
fn conductor_handoff_receipts_install_their_wake_tasks() {
	let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let mut recovery = RecoveryState::default();
	ToolContinuation::decode_wait_receipt(
		WaitReceipt::ConductorHandoff,
		&json!({"team_wait": true, "team_tasks": [a, b], "team_wait_tasks": [b], "wait_seconds": 3600}),
	)
	.unwrap()
	.install(&mut recovery);
	assert!(recovery.team_wait);
	assert_eq!(recovery.team_tasks, vec![b]);
	let single = ToolContinuation::decode_wait_receipt(
		WaitReceipt::ConductorHandoff,
		&json!({"task_id": a, "wait_seconds": 3600}),
	)
	.unwrap();
	assert_eq!(single, ToolContinuation::AwaitSingleHandoff { task_id: a });
	assert_eq!(single.wake_after(), Some(BoundedWaitSeconds::TEAM_CEILING));
	single.install(&mut recovery);
	assert_eq!(recovery.handoff_task, Some(a));
	// A dispatch failure keeps the team list but continues.
	assert_eq!(
		ToolContinuation::decode_wait_receipt(
			WaitReceipt::ConductorHandoff,
			&json!({"team_wait": false, "team_tasks": [a], "wait_seconds": 3600}),
		)
		.unwrap(),
		ToolContinuation::Continue
	);
	assert!(
		ToolContinuation::decode_wait_receipt(
			WaitReceipt::ConductorHandoff,
			&json!({"wait_seconds": 3600}),
		)
		.is_err()
	);
}

#[test]
fn only_the_conductor_attests_to_a_handoff() {
	assert_eq!(
		WaitReceipt::for_call(true, "task_plan_apply"),
		WaitReceipt::ConductorHandoff
	);
	assert_eq!(
		WaitReceipt::for_call(false, "task_plan_apply"),
		WaitReceipt::TaskWait
	);
	assert_eq!(
		WaitReceipt::for_call(true, "work_return"),
		WaitReceipt::TeamAction
	);
	assert_eq!(
		WaitReceipt::for_call(false, "workspace_wait"),
		WaitReceipt::TaskWait
	);
}

#[test]
fn a_replayed_delivery_follow_up_waits_only_for_the_remaining_time() {
	let contract = WaitReceipt::for_call(false, "queue_delivery_ask");
	for remaining in [Some(BoundedWaitSeconds::try_new(37).unwrap()), None] {
		let mut receipt =
			json!({"status":"admitted", "delivery_ref":Uuid::new_v4(), "request_id":"r1"});
		ToolOutcome::TeamAction(TeamActionOutcome::DeliveryFollowUp { remaining })
			.write_receipt(&mut receipt);
		let decoded = ToolContinuation::decode_wait_receipt(contract, &receipt).unwrap();
		assert_eq!(decoded.wake_after(), remaining);
		let mut recovery = RecoveryState::default();
		decoded.install(&mut recovery);
		assert_eq!(recovery.team_wait, remaining.is_some());
		assert_eq!(receipt["request_id"], "r1");
	}
}
