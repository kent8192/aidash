use super::*;
use crate::run_state::ActivationTrigger;
use crate::{
	activation::{
		ClaimSource, DeferReason, Disposition, ObligationEvent, ObligationSlot, ObligationState,
		SchedulingDecision, SettleReason, StreamView, evaluate_scheduling, next as activation_next,
	},
	run_state::SchedulingContract,
};
use dispatch::{CardDispatchScheduler, DispatchAction, DispatchKind};

fn now() -> DateTime<Utc> {
	"2026-12-20T00:00:00Z".parse().unwrap()
}

#[test]
fn activation_enforces_single_active_worker_and_absorbing_settle() {
	let t0 = now();
	let slot = ObligationSlot::new_pending(Uuid::from_u128(1), 1, Uuid::from_u128(10), 2, t0);
	let w1 = Uuid::from_u128(101);
	let w2 = Uuid::from_u128(102);

	let claimed = activation_next(
		slot,
		ObligationEvent::Claim {
			token: w1,
			run_revision: 3,
			lease_until: t0 + Duration::seconds(30),
			source: ClaimSource::Notification,
		},
		t0,
	)
	.unwrap();
	assert!(claimed.slot.holds_authority(w1));
	assert!(!claimed.slot.holds_authority(w2));
	assert_eq!(claimed.slot.run_revision, 3);

	// Duplicate claim while claimed is rejected.
	assert!(
		activation_next(
			claimed.slot.clone(),
			ObligationEvent::Claim {
				token: w2,
				run_revision: 3,
				lease_until: t0 + Duration::seconds(60),
				source: ClaimSource::Recovery,
			},
			t0,
		)
		.is_err()
	);

	// Lease expiry returns ownership to Pending without dropping wake.
	let expired = activation_next(
		claimed.slot,
		ObligationEvent::ReconcileClaim {
			owner_still_matches: true,
			lease_live: false,
			lease_until: None,
		},
		t0 + Duration::seconds(31),
	)
	.unwrap();
	assert_eq!(expired.slot.state, ObligationState::Pending);
	assert!(expired.effects.increment_epoch);
	assert!(expired.slot.lease_token.is_none());

	// Settled is absorbing.
	let settled = activation_next(
		expired.slot,
		ObligationEvent::Settle {
			reason: SettleReason::Terminal,
		},
		t0 + Duration::seconds(32),
	)
	.unwrap();
	assert!(settled.slot.state.is_terminal());
	assert!(
		activation_next(
			settled.slot,
			ObligationEvent::Claim {
				token: w2,
				run_revision: 3,
				lease_until: t0 + Duration::seconds(60),
				source: ClaimSource::Notification,
			},
			t0 + Duration::seconds(33),
		)
		.is_err()
	);
}

#[test]
fn activation_defer_and_stream_republication_preserve_newer_stream_view() {
	let t0 = now();
	let mut slot = ObligationSlot::new_pending(Uuid::from_u128(1), 1, Uuid::from_u128(10), 1, t0);
	let pub_tok = Uuid::from_u128(201);
	let stream1 = StreamView {
		created: t0,
		first_sequence: 10,
	};
	let prep = activation_next(
		slot,
		ObligationEvent::PreparePublication {
			token: pub_tok,
			publish_until: t0 + Duration::seconds(5),
			stream: Some(stream1),
		},
		t0,
	)
	.unwrap();
	assert!(prep.effects.publish_to_broker);
	assert!(!prep.effects.increment_epoch);

	let acked = activation_next(
		prep.slot,
		ObligationEvent::RecordPublished {
			token: pub_tok,
			epoch: 1,
			sequence: 12,
			stream_created: Some(t0 + Duration::seconds(10)),
		},
		t0,
	)
	.unwrap();
	assert!(acked.effects.ack_recorded);

	// Stale publisher seeing older stream does NOT replace the message.
	let stale = activation_next(
		acked.slot.clone(),
		ObligationEvent::PreparePublication {
			token: Uuid::from_u128(202),
			publish_until: t0 + Duration::seconds(5),
			stream: Some(stream1),
		},
		t0,
	)
	.unwrap();
	assert!(!stale.effects.publish_to_broker);

	// Publisher seeing the same stream with first_sequence > 12 DOES republish with epoch + 1.
	let newer = activation_next(
		acked.slot,
		ObligationEvent::PreparePublication {
			token: Uuid::from_u128(203),
			publish_until: t0 + Duration::seconds(5),
			stream: Some(StreamView {
				created: t0 + Duration::seconds(10),
				first_sequence: 13,
			}),
		},
		t0,
	)
	.unwrap();
	assert!(newer.effects.publish_to_broker);
	assert!(newer.effects.increment_epoch);
	assert_eq!(newer.slot.publication.epoch, 2);

	// Deferral clears publication and bumps epoch.
	slot = newer.slot;
	let deferred = activation_next(
		slot,
		ObligationEvent::Defer {
			reason: DeferReason::CapabilityMismatch,
			due_at: Some(t0 + Duration::seconds(5)),
		},
		t0,
	)
	.unwrap();
	assert_eq!(deferred.slot.state, ObligationState::Deferred);
	assert_eq!(
		deferred.slot.disposition,
		Some(Disposition::CapabilityMismatch)
	);
	assert_eq!(deferred.slot.publication.epoch, 3);
}

#[test]
fn activation_connects_to_scheduling_contract() {
	let t0 = now();
	let req = Uuid::from_u128(9);
	assert_eq!(
		evaluate_scheduling(&SchedulingContract::CardWriter { request_id: req }, t0),
		SchedulingDecision::CardWriterOwned { request_id: req }
	);
	assert_eq!(
		evaluate_scheduling(&SchedulingContract::None, t0),
		SchedulingDecision::DeferUntil(None)
	);
	assert_eq!(
		evaluate_scheduling(&SchedulingContract::WorkerNow, t0),
		SchedulingDecision::ClaimableNow { due_at: t0 }
	);
	for wake_at in [t0 - Duration::seconds(5), t0] {
		assert_eq!(
			evaluate_scheduling(&SchedulingContract::Deadline { wake_at }, t0),
			SchedulingDecision::ClaimableNow { due_at: wake_at }
		);
	}
	assert_eq!(
		evaluate_scheduling(
			&SchedulingContract::Deadline {
				wake_at: t0 + Duration::seconds(5)
			},
			t0
		),
		SchedulingDecision::DeferUntil(Some(t0 + Duration::seconds(5)))
	);
	assert!(matches!(
		evaluate_scheduling(
			&SchedulingContract::Activation(ActivationTrigger::Reconciliation { request_id: req }),
			t0
		),
		SchedulingDecision::CheckTrigger(_)
	));
}

#[test]
fn settle_request_retries_then_gives_up_or_hands_back() {
	let t0 = now();
	let req_id = Uuid::from_u128(44);
	let mut slot = SettleRequestSlot::new(Uuid::from_u128(1), req_id, Uuid::from_u128(2), 7);
	let awaiting = SettlementContract::AwaitingSettle {
		request_id: req_id,
		terminal_cause: None,
	};

	// Authority change hands back cleanly.
	let hb = settle_next(
		slot.clone(),
		SettleRequestEvent::BeginApply {
			settlement: awaiting,
			run_control: RunControl::Active,
			run_control_revision: 8,
			task_owner_matches: true,
		},
		t0,
	)
	.unwrap();
	assert_eq!(
		hb.effect,
		SettleRequestEffect::HandBackToWorker {
			request_id: req_id,
			reason: HandBackReason::AuthorityChanged,
			mark_failed: false,
		}
	);

	// Three non-transient failures enter GivingUp; failing task write failure hands back.
	for i in 1..=GIVE_UP_AFTER {
		let started = settle_next(
			slot,
			SettleRequestEvent::BeginApply {
				settlement: awaiting,
				run_control: RunControl::Active,
				run_control_revision: 7,
				task_owner_matches: true,
			},
			t0,
		)
		.unwrap();
		let failed = settle_next(
			started.slot,
			SettleRequestEvent::Failed {
				error: format!("conflict-{i}"),
				transient: false,
			},
			t0,
		)
		.unwrap();
		slot = failed.slot;
		if i < GIVE_UP_AFTER {
			assert!(matches!(
				failed.effect,
				SettleRequestEffect::WaitBackoff {
					transient: false,
					..
				}
			));
			slot = settle_next(slot, SettleRequestEvent::BackoffElapsed, t0)
				.unwrap()
				.slot;
		} else {
			assert_eq!(slot.state, SettleRequestState::GivingUp);
			assert!(matches!(
				failed.effect,
				SettleRequestEffect::AttemptFailTask { .. }
			));
		}
	}
	let handed = settle_next(
		slot,
		SettleRequestEvent::FailTaskFailed {
			error: "db error".into(),
		},
		t0,
	)
	.unwrap();
	assert_eq!(
		handed.effect,
		SettleRequestEffect::HandBackToWorker {
			request_id: req_id,
			reason: HandBackReason::FailTaskWriteFailed,
			mark_failed: true,
		}
	);
}

#[test]
fn cancellation_expedites_only_the_first_failure_delivery() {
	let t0 = now();
	let due = t0 + Duration::seconds(10);
	for error in [None, Some("retry".to_owned())] {
		let first = error.is_none();
		let slot = FailureDeliverySlot::from_settlement(
			SettlementContract::AwaitingFailureDelivery {
				target: FailureTarget::Failed,
				terminal_cause: Some(TerminalKind::HarnessFailure),
			},
			Uuid::from_u128(99),
			RunControl::Cancelled,
			ControlSource::System,
			due,
			error,
			None,
		)
		.unwrap();
		let claim = |slot, at| {
			failure_delivery_next(
				slot,
				FailureDeliveryEvent::Claim {
					worker: Uuid::from_u128(301),
					lease_until: due + Duration::seconds(30),
					run_control: RunControl::Cancelled,
				},
				at,
			)
		};
		assert_eq!(claim(slot.clone(), t0).is_ok(), first);
		let cancelled = failure_delivery_next(slot, FailureDeliveryEvent::CancelRequested, t0)
			.unwrap()
			.slot;
		assert_eq!(claim(cancelled.clone(), t0).is_ok(), first);
		assert!(claim(cancelled, due).is_ok());
	}
}

#[test]
fn failure_delivery_preserves_target_across_authority_pause_and_cancel() {
	let t0 = now();
	let w1 = Uuid::from_u128(301);
	let mut slot = FailureDeliverySlot::from_settlement(
		SettlementContract::AwaitingFailureDelivery {
			target: FailureTarget::Failed,
			terminal_cause: Some(TerminalKind::HarnessFailure),
		},
		Uuid::from_u128(99),
		RunControl::Active,
		ControlSource::System,
		t0 + Duration::seconds(10),
		None,
		None,
	)
	.unwrap();

	// Authority pause blocks claim while preserving FailureTarget::Failed.
	slot = failure_delivery_next(
		slot,
		FailureDeliveryEvent::PauseAuthority {
			source: ControlSource::DeploymentAdministrator,
			kind: intervention::Kind::SafetyStop,
		},
		t0,
	)
	.unwrap()
	.slot;
	assert!(
		failure_delivery_next(
			slot.clone(),
			FailureDeliveryEvent::Claim {
				worker: w1,
				lease_until: t0 + Duration::seconds(30),
				run_control: RunControl::Paused,
			},
			t0 + Duration::seconds(20),
		)
		.is_err()
	);

	// Cancel during pause never replaces the saved target.
	slot = failure_delivery_next(slot, FailureDeliveryEvent::CancelRequested, t0)
		.unwrap()
		.slot;
	assert_eq!(slot.state.target(), FailureTarget::Failed);

	// Resume restores eligibility at t0 and completes cleanly.
	slot = failure_delivery_next(slot, FailureDeliveryEvent::ResumeAuthority, t0)
		.unwrap()
		.slot;
	slot = failure_delivery_next(
		slot,
		FailureDeliveryEvent::Claim {
			worker: w1,
			lease_until: t0 + Duration::seconds(30),
			run_control: RunControl::Active,
		},
		t0,
	)
	.unwrap()
	.slot;
	let done = failure_delivery_next(
		slot,
		FailureDeliveryEvent::Complete {
			worker: w1,
			status: TaskStatus::Failed,
		},
		t0,
	)
	.unwrap();
	assert_eq!(done.effects.delivered, Some(TerminalOutcome::Failed));
	assert_eq!(done.effects.release_lease, Some(w1));
}

#[test]
fn card_dispatch_scheduler_gives_fair_turns_when_interventions_fail() {
	let mut sched = CardDispatchScheduler::new(4, 10_000);
	assert_eq!(
		sched.next_action(0),
		DispatchAction::Run(DispatchKind::Settle)
	);
	sched.mark_progressed(DispatchKind::Settle);
	assert_eq!(
		sched.next_action(0),
		DispatchAction::Run(DispatchKind::StopEffect)
	);
	sched.mark_progressed(DispatchKind::StopEffect);
	assert_eq!(
		sched.next_action(0),
		DispatchAction::Run(DispatchKind::Intervention)
	);
	// Intervention fails transiently and backs off; Settle still gets the very next turn!
	let (delay, slow) = sched.mark_failed(DispatchKind::Intervention, 0, 0, true);
	assert_eq!(delay, FIRST_BACKOFF_MS);
	assert!(!slow);
	assert_eq!(
		sched.next_action(1),
		DispatchAction::Run(DispatchKind::Settle)
	);
	sched.mark_progressed(DispatchKind::Settle);
	assert_eq!(
		sched.next_action(1),
		DispatchAction::Run(DispatchKind::StopEffect)
	);
	sched.mark_idle(DispatchKind::StopEffect);
	// Settle keeps running without waiting for Intervention backoff.
	assert_eq!(
		sched.next_action(2),
		DispatchAction::Run(DispatchKind::Settle)
	);
	sched.mark_idle(DispatchKind::Settle);
	assert_eq!(sched.next_action(2), DispatchAction::Wait { wait_ms: 48 });
}
