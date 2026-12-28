use super::*;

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
