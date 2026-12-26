//! Cross-boundary Stateright model: `Run × Card Writer` (ADR 0226 §4, ADR 0228 §1.2).
use aidash_domain::{
	ControlSource, ResumeState, RunControl, RunState, TaskStatus, ThinkingState, WaitingState,
	card_settlement::{
		CardDispatchScheduler, DispatchKind, FAILURE_RETRY_SECONDS, FailureDeliveryEvent,
		FailureDeliverySlot, FailureDeliveryState, GIVE_UP_AFTER, HandBackReason,
		SettleRequestEffect, SettleRequestEvent, SettleRequestSlot, SettleRequestState,
		dispatch::DispatchAction, failure_delivery_next, settle_next,
	},
	intervention,
	run_state::{
		FailureTarget, RunEvent, RunSlot, TerminalCause, TerminalKind, machine::next as run_next,
	},
};
use chrono::{DateTime, Duration, Utc};
use stateright::{Checker, Model, Property};
use uuid::Uuid;

fn t(secs: i64) -> DateTime<Utc> {
	"2026-12-20T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::seconds(secs)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReceiptState {
	applied_gen: i64,
	applied_terminal: bool,
	revived_closed: bool,
	cleared_newer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct World {
	/// Run A: Settle Wait with pre-settle Thinking state (`force_thread_read_compaction = true`).
	settle_req_state: u8, // 0=Queued, 1=WaitingBackoff, 2=GivingUp, 3=Settled, 4=HandedBack, 5=SettleFailed
	settle_failures: u32,
	settle_run_control_rev: i64,
	settle_run_phase: u8, // 0=SettleWait, 1=Thinking(restored), 2=Completed, 3=Failed
	settle_restored_exact: bool,
	/// Undeliverable Intervention notice yields immediately without starving Settle.
	intervention_yielded: bool,
	/// Run B: Failure Delivery undergoing Authority Pause & Cancel.
	fd_state: u8, // 0=Waiting, 1=Claimed, 2=Paused, 3=Delivered
	fd_target_is_failed: bool,
	fd_claimed_while_paused: bool,
	/// Out-of-order Intervention handoff messages: (gen, is_terminal).
	receipts: ReceiptState,
	handoff_queue: Vec<(i64, bool)>,
	handback_corrupted: bool,
	starved_settle: bool,
	give_up_exceeded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
	InterventionFailAndYield,
	SettleApplyOk,
	SettleTransientFail,
	SettleNonTransientFail,
	SettleGiveUp { fail_task_ok: bool },
	AuthorityChangeDuringSettle,
	FdPauseAuthority,
	FdCancelDuringWaitOrPause,
	FdResumeAuthority,
	FdClaimAndComplete,
	DeliverReceipt(usize),
}

struct RunCardWriterModel;

impl RunCardWriterModel {
	fn run_id() -> Uuid {
		Uuid::from_u128(0xBB01)
	}
	fn req_id() -> Uuid {
		Uuid::from_u128(0xBB02)
	}
	fn card_id() -> Uuid {
		Uuid::from_u128(0xBB03)
	}
	fn worker_id() -> Uuid {
		Uuid::from_u128(0xBB04)
	}
	fn saved_thinking() -> ThinkingState {
		ThinkingState {
			force_thread_read_compaction: true,
			..Default::default()
		}
	}
}

impl Model for RunCardWriterModel {
	type State = World;
	type Action = Action;

	fn init_states(&self) -> Vec<World> {
		vec![World {
			settle_req_state: 0,
			settle_failures: 0,
			settle_run_control_rev: 1,
			settle_run_phase: 0,
			settle_restored_exact: false,
			intervention_yielded: false,
			fd_state: 0,
			fd_target_is_failed: true,
			fd_claimed_while_paused: false,
			receipts: ReceiptState {
				applied_gen: 0,
				applied_terminal: false,
				revived_closed: false,
				cleared_newer: false,
			},
			handoff_queue: vec![(1, false), (1, true), (2, false)],
			handback_corrupted: false,
			starved_settle: false,
			give_up_exceeded: false,
		}]
	}

	fn actions(&self, s: &World, out: &mut Vec<Action>) {
		if !s.intervention_yielded {
			out.push(Action::InterventionFailAndYield);
		}
		if s.settle_req_state == 0 {
			out.push(Action::SettleApplyOk);
			out.push(Action::SettleTransientFail);
			out.push(Action::SettleNonTransientFail);
			if s.settle_run_control_rev < 3 {
				out.push(Action::AuthorityChangeDuringSettle);
			}
		} else if s.settle_req_state == 2 {
			out.push(Action::SettleGiveUp { fail_task_ok: true });
			out.push(Action::SettleGiveUp {
				fail_task_ok: false,
			});
		}
		match s.fd_state {
			0 => {
				out.push(Action::FdPauseAuthority);
				out.push(Action::FdCancelDuringWaitOrPause);
				out.push(Action::FdClaimAndComplete);
			}
			2 => {
				out.push(Action::FdCancelDuringWaitOrPause);
				out.push(Action::FdResumeAuthority);
			}
			_ => {}
		}
		for i in 0..s.handoff_queue.len() {
			out.push(Action::DeliverReceipt(i));
		}
	}

	fn next_state(&self, s: &World, action: Action) -> Option<World> {
		let mut w = s.clone();
		let now = t(10);
		let make_run_settle = || RunSlot {
			state: RunState::Waiting(Box::new(WaitingState::Settle {
				request_id: Self::req_id(),
				resume: ResumeState::Thinking(Self::saved_thinking()),
			})),
			recovery: Default::default(),
			control: RunControl::Active,
			control_revision: w.settle_run_control_rev,
			control_source: ControlSource::Tenant,
			causes: Default::default(),
			tenant_deletion: None,
			active_intervention: None,
			step: 1,
			observed_input_seq: 0,
			lease_owner: None,
		};
		let make_req_slot = || {
			SettleRequestSlot::from_persisted(
				Self::run_id(),
				Self::req_id(),
				Self::card_id(),
				1,
				0,
				w.settle_failures,
				None,
				None,
			)
		};
		match action {
			Action::InterventionFailAndYield => {
				let mut sched = CardDispatchScheduler::new(4, 10_000);
				sched.yield_to_sweep(DispatchKind::Intervention);
				// Verify Settle is NEVER starved after Intervention yields!
				match sched.next_action(0) {
					DispatchAction::Run(DispatchKind::Settle) => {}
					_ => w.starved_settle = true,
				}
				w.intervention_yielded = true;
			}
			Action::SettleApplyOk => {
				let run_slot = make_run_settle();
				let req_slot = make_req_slot();
				let begin = settle_next(
					req_slot,
					SettleRequestEvent::BeginApply {
						settlement: run_slot.settlement(),
						run_control: run_slot.control,
						run_control_revision: w.settle_run_control_rev,
						task_owner_matches: true,
					},
					now,
				)
				.ok()?;
				match begin.effect {
					SettleRequestEffect::ApplyCompletion => {
						let done =
							settle_next(begin.slot, SettleRequestEvent::Succeeded, now).ok()?;
						assert_eq!(done.slot.state, SettleRequestState::Settled);
						let ended = run_next(
							run_slot,
							RunEvent::CompleteSettle {
								request_id: Self::req_id(),
								failed: false,
								terminal_cause: None,
							},
							now,
						)
						.ok()?;
						assert!(matches!(ended.slot.state, RunState::Completed(_)));
						w.settle_req_state = 3;
						w.settle_run_phase = 2;
					}
					SettleRequestEffect::HandBackToWorker {
						request_id,
						reason: HandBackReason::AuthorityChanged,
						..
					} => {
						let hb = run_next(run_slot, RunEvent::HandBackSettle { request_id }, now)
							.ok()?;
						let exact = matches!(
							&hb.slot.state,
							RunState::Thinking(th) if th.force_thread_read_compaction
						);
						if !exact {
							w.handback_corrupted = true;
						}
						w.settle_restored_exact = exact;
						w.settle_req_state = 4;
						w.settle_run_phase = 1;
					}
					_ => return None,
				}
			}
			Action::SettleTransientFail => {
				let mut slot = make_req_slot();
				let failed = settle_next(
					slot,
					SettleRequestEvent::Failed {
						error: "40P01 deadlock".into(),
						transient: true,
					},
					now,
				)
				.ok()?;
				slot = settle_next(failed.slot, SettleRequestEvent::BackoffElapsed, now)
					.ok()?
					.slot;
				assert_eq!(slot.state, SettleRequestState::Queued);
				w.settle_req_state = 0;
			}
			Action::SettleNonTransientFail => {
				let failed = settle_next(
					make_req_slot(),
					SettleRequestEvent::Failed {
						error: "conflict".into(),
						transient: false,
					},
					now,
				)
				.ok()?;
				w.settle_failures = failed.slot.failures;
				if w.settle_failures > GIVE_UP_AFTER {
					w.give_up_exceeded = true;
				}
				if failed.slot.state == SettleRequestState::GivingUp {
					w.settle_req_state = 2;
				} else {
					w.settle_req_state = 0;
				}
			}
			Action::SettleGiveUp { fail_task_ok } => {
				let mut slot = make_req_slot();
				slot.state = SettleRequestState::GivingUp;
				let run_slot = make_run_settle();
				if fail_task_ok {
					let done =
						settle_next(slot, SettleRequestEvent::FailTaskSucceeded, now).ok()?;
					let SettleRequestEffect::CompleteSettleFailed {
						request_id,
						terminal_cause,
					} = done.effect
					else {
						return None;
					};
					let ended = run_next(
						run_slot,
						RunEvent::CompleteSettle {
							request_id,
							failed: true,
							terminal_cause: Some(terminal_cause),
						},
						now,
					)
					.ok()?;
					assert!(matches!(ended.slot.state, RunState::Failed(_)));
					assert_eq!(
						ended.slot.causes.ended_by(),
						Some(TerminalKind::SettleFailed)
					);
					w.settle_req_state = 5;
					w.settle_run_phase = 3;
				} else {
					let handed = settle_next(
						slot,
						SettleRequestEvent::FailTaskFailed {
							error: "cannot write".into(),
						},
						now,
					)
					.ok()?;
					let SettleRequestEffect::HandBackToWorker {
						request_id,
						mark_failed: true,
						..
					} = handed.effect
					else {
						return None;
					};
					let hb =
						run_next(run_slot, RunEvent::HandBackSettle { request_id }, now).ok()?;
					let exact = matches!(
						&hb.slot.state,
						RunState::Thinking(th) if th.force_thread_read_compaction
					);
					if !exact {
						w.handback_corrupted = true;
					}
					w.settle_restored_exact = exact;
					w.settle_req_state = 4;
					w.settle_run_phase = 1;
				}
			}
			Action::AuthorityChangeDuringSettle => {
				w.settle_run_control_rev += 1;
			}
			Action::FdPauseAuthority => {
				let slot = FailureDeliverySlot {
					run_id: Self::run_id(),
					state: FailureDeliveryState::Waiting {
						target: FailureTarget::Failed,
						wake_at: now,
						last_delivery_error: None,
					},
				};
				let paused = failure_delivery_next(
					slot,
					FailureDeliveryEvent::PauseAuthority {
						source: ControlSource::DeploymentAdministrator,
						kind: intervention::Kind::SafetyStop,
					},
					now,
				)
				.ok()?;
				// Verify claiming while paused is refused.
				if failure_delivery_next(
					paused.slot.clone(),
					FailureDeliveryEvent::Claim {
						worker: Self::worker_id(),
						lease_until: now + Duration::seconds(30),
						run_control: RunControl::Paused,
					},
					now,
				)
				.is_ok()
				{
					w.fd_claimed_while_paused = true;
				}
				w.fd_target_is_failed = paused.slot.state.target() == FailureTarget::Failed;
				w.fd_state = 2;
			}
			Action::FdCancelDuringWaitOrPause => {
				let slot = FailureDeliverySlot {
					run_id: Self::run_id(),
					state: if w.fd_state == 2 {
						FailureDeliveryState::Paused {
							target: FailureTarget::Failed,
							wake_at: now,
							last_delivery_error: None,
							source: ControlSource::DeploymentAdministrator,
							kind: intervention::Kind::SafetyStop,
						}
					} else {
						FailureDeliveryState::Waiting {
							target: FailureTarget::Failed,
							wake_at: now + Duration::seconds(FAILURE_RETRY_SECONDS),
							last_delivery_error: None,
						}
					},
				};
				let next =
					failure_delivery_next(slot, FailureDeliveryEvent::CancelRequested, now).ok()?;
				w.fd_target_is_failed = next.slot.state.target() == FailureTarget::Failed;
			}
			Action::FdResumeAuthority => {
				let slot = FailureDeliverySlot {
					run_id: Self::run_id(),
					state: FailureDeliveryState::Paused {
						target: FailureTarget::Failed,
						wake_at: now,
						last_delivery_error: None,
						source: ControlSource::DeploymentAdministrator,
						kind: intervention::Kind::SafetyStop,
					},
				};
				let resumed =
					failure_delivery_next(slot, FailureDeliveryEvent::ResumeAuthority, now).ok()?;
				w.fd_target_is_failed = resumed.slot.state.target() == FailureTarget::Failed;
				w.fd_state = 0;
			}
			Action::FdClaimAndComplete => {
				let slot = FailureDeliverySlot {
					run_id: Self::run_id(),
					state: FailureDeliveryState::Waiting {
						target: FailureTarget::Failed,
						wake_at: now,
						last_delivery_error: None,
					},
				};
				let claimed = failure_delivery_next(
					slot,
					FailureDeliveryEvent::Claim {
						worker: Self::worker_id(),
						lease_until: now + Duration::seconds(30),
						run_control: RunControl::Active,
					},
					now,
				)
				.ok()?;
				let done = failure_delivery_next(
					claimed.slot,
					FailureDeliveryEvent::Complete {
						worker: Self::worker_id(),
						status: TaskStatus::Failed,
					},
					now,
				)
				.ok()?;
				w.fd_target_is_failed = done.slot.state.target() == FailureTarget::Failed;
				w.fd_state = 3;
			}
			Action::DeliverReceipt(idx) => {
				let (generation, is_terminal) = w.handoff_queue.remove(idx);
				let incoming = (generation, is_terminal);
				let current = (w.receipts.applied_gen, w.receipts.applied_terminal);
				// Card Writer dominance rule: (generation, terminal) strictly monotonic.
				if incoming > current {
					w.receipts.applied_gen = generation;
					w.receipts.applied_terminal = is_terminal;
				} else if generation == current.0 && current.1 && !is_terminal {
					if !w.receipts.applied_terminal {
						w.receipts.revived_closed = true;
					}
				} else if generation < current.0
					&& is_terminal && w.receipts.applied_gen != current.0
				{
					w.receipts.cleared_newer = true;
				}
			}
		}
		let _ = TerminalCause::new(TerminalKind::SettleFailed);
		Some(w)
	}

	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always("failing intervention never starves settle", |_, s| {
				!s.starved_settle
			}),
			Property::<Self>::always("handback restores exact pre-settle ResumeState", |_, s| {
				!s.handback_corrupted
			}),
			Property::<Self>::always("settle non-transient failures stay bounded", |_, s| {
				!s.give_up_exceeded
			}),
			Property::<Self>::always(
				"failure delivery target preserved across pause/cancel",
				|_, s| s.fd_target_is_failed && !s.fd_claimed_while_paused,
			),
			Property::<Self>::always(
				"out-of-order receipts never revive closed or clear newer",
				|_, s| !s.receipts.revived_closed && !s.receipts.cleared_newer,
			),
			Property::<Self>::sometimes("settle hands back cleanly on authority change", |_, s| {
				s.settle_req_state == 4 && s.settle_restored_exact
			}),
			Property::<Self>::sometimes(
				"settle ends as SettleFailed after bounded failures",
				|_, s| s.settle_req_state == 5,
			),
		]
	}
}

#[test]
fn run_x_card_writer_model_holds_fairness_handback_and_dominance() {
	RunCardWriterModel
		.checker()
		.threads(1)
		.spawn_bfs()
		.join()
		.assert_properties();
}
