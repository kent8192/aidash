//! Layer 1 property tests and contract invariants for `RunSlot` / `next` (ADR 0226 §4, ADR 0227 §1–2).
use super::*;
use crate::run_state::contracts::*;
use crate::{RunPhase, StateRequirements, ThinkingState, ToolCallState};
use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use serde_json::json;

fn now() -> DateTime<Utc> {
	DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
		.unwrap()
		.to_utc()
}

fn initial_slot() -> RunSlot {
	RunSlot {
		state: RunState::Ready(Default::default()),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		control_revision: 0,
		control_source: ControlSource::Tenant,
		causes: RunCauses::default(),
		tenant_deletion: None,
		active_intervention: None,
		step: 0,
		observed_input_seq: 0,
		lease_owner: Some(Uuid::from_u128(1)),
	}
}

#[derive(Debug, Clone)]
enum Transition {
	ScheduleRetry { count: u32 },
	PauseSystem { kind: intervention::Kind },
	PauseSafety,
	PauseTenant,
	PauseBudget,
	ResumeByTenant,
	ResumeBySystem,
	ResumeByAdministrator,
	CancelByTenant,
	RepeatPause,
	EnterSettle { request_id: Uuid },
	HandBackSettle { request_id: Uuid },
	CompleteSettle { request_id: Uuid, failed: bool },
	DeclareCouldNotAndEnterDelivery,
	FinishDeliveryFailed,
}

#[derive(Debug, Clone)]
struct Model {
	terminal: bool,
}

struct RunMachine;

impl ReferenceStateMachine for RunMachine {
	type State = Model;
	type Transition = Transition;

	fn init_state() -> BoxedStrategy<Self::State> {
		Just(Model { terminal: false }).boxed()
	}

	fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
		let req = Uuid::from_u128(42);
		let mut choices = vec![
			Just(Transition::ScheduleRetry { count: 1 }).boxed(),
			Just(Transition::PauseSystem {
				kind: intervention::Kind::ContextUnreducible,
			})
			.boxed(),
			Just(Transition::PauseSafety).boxed(),
			Just(Transition::PauseTenant).boxed(),
			Just(Transition::PauseBudget).boxed(),
			Just(Transition::ResumeByTenant).boxed(),
			Just(Transition::ResumeBySystem).boxed(),
			Just(Transition::ResumeByAdministrator).boxed(),
			Just(Transition::CancelByTenant).boxed(),
			Just(Transition::RepeatPause).boxed(),
			Just(Transition::EnterSettle { request_id: req }).boxed(),
			Just(Transition::HandBackSettle { request_id: req }).boxed(),
			Just(Transition::CompleteSettle {
				request_id: req,
				failed: false,
			})
			.boxed(),
			Just(Transition::DeclareCouldNotAndEnterDelivery).boxed(),
			Just(Transition::FinishDeliveryFailed).boxed(),
		];
		if state.terminal {
			choices.push(Just(Transition::ResumeByTenant).boxed());
		}
		proptest::strategy::Union::new(choices).boxed()
	}

	fn apply(state: Self::State, _transition: &Self::Transition) -> Self::State {
		state
	}
}

struct SystemUnderTest {
	slot: RunSlot,
	last_safety_revision: Option<i64>,
	declared_cause: Option<TerminalKind>,
}

impl StateMachineTest for SystemUnderTest {
	type SystemUnderTest = Self;
	type Reference = RunMachine;

	fn init_test(_ref_state: &<Self::Reference as ReferenceStateMachine>::State) -> Self {
		Self {
			slot: initial_slot(),
			last_safety_revision: None,
			declared_cause: None,
		}
	}

	fn apply(
		mut sut: Self::SystemUnderTest,
		_ref_state: &<Self::Reference as ReferenceStateMachine>::State,
		transition: <Self::Reference as ReferenceStateMachine>::Transition,
	) -> Self::SystemUnderTest {
		let before = sut.slot.clone();
		let before_terminal = before.state.phase().is_terminal();
		let before_cause = before.causes.ended_by();
		let before_control_rev = before.control_revision;

		let event = match transition {
			Transition::ScheduleRetry { count } => {
				RunEvent::Observed(StepObservation::RetryScheduled {
					retry_kind: RetryKind::Generic,
					count,
					at: now() + chrono::Duration::seconds(5),
					waits: 0,
					wait_kind: WaitKind::Provider,
					detail: "retry".into(),
					transient: Some(TransientError::Provider),
					semantic_reason: None,
					decider_retry: None,
					node_retry: None,
					track_outage_service: None,
				})
			}
			Transition::PauseSystem { kind } => {
				RunEvent::Observed(StepObservation::PauseRequested {
					kind,
					event_kind: RunEventKind::ContextBlocked,
					source: ControlSource::System,
					detail: "context blocked".into(),
					identity_refresh_scheduled: false,
					account_suspension_epoch: None,
					semantic_reason: None,
					context_reason: Some(crate::context::recovery::Failure::ContextUnreducible),
				})
			}
			Transition::PauseSafety => RunEvent::ControlApplied {
				action: RunControlAction::Pause,
				source: ControlSource::DeploymentAdministrator,
				detail: Some("safety stop".into()),
			},
			Transition::PauseTenant => RunEvent::ControlApplied {
				action: RunControlAction::Pause,
				source: ControlSource::Tenant,
				detail: Some("manual pause".into()),
			},
			Transition::PauseBudget => RunEvent::ControlApplied {
				action: RunControlAction::Pause,
				source: ControlSource::System,
				detail: Some("budget stop".into()),
			},
			Transition::ResumeByAdministrator => RunEvent::ControlApplied {
				action: RunControlAction::Resume,
				source: ControlSource::DeploymentAdministrator,
				detail: None,
			},
			Transition::ResumeByTenant => RunEvent::ControlApplied {
				action: RunControlAction::Resume,
				source: ControlSource::Tenant,
				detail: None,
			},
			Transition::ResumeBySystem => RunEvent::ControlApplied {
				action: RunControlAction::Resume,
				source: ControlSource::System,
				detail: None,
			},
			Transition::CancelByTenant => RunEvent::ControlApplied {
				action: RunControlAction::Cancel,
				source: ControlSource::Tenant,
				detail: None,
			},
			Transition::RepeatPause => RunEvent::Observed(StepObservation::RepeatRefusalLimit {
				tool: "echo".into(),
				detail: "Repeat Pause".into(),
			}),
			Transition::EnterSettle { request_id } => RunEvent::EnterSettle {
				request_id,
				task_id: Uuid::from_u128(10),
				card_id: Uuid::from_u128(20),
			},
			Transition::HandBackSettle { request_id } => RunEvent::HandBackSettle { request_id },
			Transition::CompleteSettle { request_id, failed } => RunEvent::CompleteSettle {
				request_id,
				failed,
				terminal_cause: failed.then(|| TerminalCause::new(TerminalKind::HarnessFailure)),
			},
			Transition::DeclareCouldNotAndEnterDelivery => {
				RunEvent::Observed(StepObservation::FailureDeliveryEntered {
					target: FailureTarget::Failed,
					wake_at: now(),
					declared_cause: Some(TerminalCause::new(TerminalKind::CouldNot)),
					ending_cause: TerminalCause::failed(TerminalKind::HarnessFailure, "boom"),
					detail: "boom".into(),
				})
			}
			Transition::FinishDeliveryFailed => {
				RunEvent::FinishFailureDelivery(Ok(crate::TaskStatus::Failed))
			}
		};

		let is_safety_pause = matches!(transition, Transition::PauseSafety);
		let is_system_resume = matches!(transition, Transition::ResumeBySystem);
		// ADR 0101: only a Tenant's Resume or a cancel ends a Safety Stop.
		let lifts_safety = matches!(
			transition,
			Transition::ResumeByTenant | Transition::CancelByTenant
		);

		match next(before.clone(), event, now()) {
			Ok(result) => {
				// Invariant 1: terminal Runs never leave terminal state.
				assert!(
					!before_terminal,
					"terminal Run must reject transition {transition:?}"
				);
				// Invariant 2: control_revision is monotonic.
				assert!(result.slot.control_revision >= before_control_rev);
				// Invariant 3: Terminal Cause is never overwritten once set.
				if let Some(cause) = before_cause {
					assert_eq!(result.slot.causes.ended_by(), Some(cause));
				}
				// Invariant 4: once cancelled, control never becomes Active or Paused.
				if before.control == RunControl::Cancelled {
					assert_eq!(result.slot.control, RunControl::Cancelled);
				}
				// Invariant 5: nothing but Tenant authority or a cancel clears a
				// Safety Stop, not even by way of a weaker Pause.
				if before.control == RunControl::Paused
					&& before.control_source == ControlSource::DeploymentAdministrator
					&& !lifts_safety
					&& !result.slot.state.phase().is_terminal()
				{
					assert_eq!(
						(result.slot.control, result.slot.control_source),
						(RunControl::Paused, ControlSource::DeploymentAdministrator),
						"{transition:?} cleared a Safety Stop"
					);
				}
				// An administrator never resumes a Run at all.
				assert!(!matches!(transition, Transition::ResumeByAdministrator));
				// Invariant 6: Safety Stop source is never downgraded by system pause.
				if before.control == RunControl::Paused
					&& before.control_source == ControlSource::DeploymentAdministrator
					&& matches!(
						transition,
						Transition::PauseSystem { .. } | Transition::RepeatPause
					) {
					assert_eq!(
						result.slot.control_source,
						ControlSource::DeploymentAdministrator
					);
					assert_eq!(
						result.slot.active_intervention,
						Some(intervention::Kind::SafetyStop)
					);
				}
				// Invariant 7: encoded state always validates.
				result.slot.state.validate().unwrap();
				if matches!(transition, Transition::DeclareCouldNotAndEnterDelivery)
					&& sut.declared_cause.is_none()
					&& before_cause.is_none()
				{
					sut.declared_cause = Some(TerminalKind::CouldNot);
					assert_eq!(result.slot.causes.ended_by(), Some(TerminalKind::CouldNot));
				}
				if is_safety_pause {
					sut.last_safety_revision = Some(result.slot.control_revision);
				}
				// Invariant 8: Settle Wait belongs exclusively to CardWriter and refuses input.
				if let Some((request_id, _)) = result.slot.state.settle_wait() {
					assert_eq!(
						result.slot.scheduling(),
						SchedulingContract::CardWriter { request_id }
					);
					assert_eq!(
						result.slot.input_admission(false, true, false),
						InputAdmission::Refuse(InputRefusal::SettleWait)
					);
					assert_eq!(
						result.slot.execution_lifecycle(),
						ExecutionLifecycle::Ending(EndingState::SettleWait { request_id })
					);
					assert_eq!(result.slot.lease_owner, None);
				}
				sut.slot = result.slot;
			}
			Err(_) => {
				// Rejected transitions leave state unchanged.
				if is_system_resume
					&& before.control == RunControl::Paused
					&& before.control_source == ControlSource::DeploymentAdministrator
				{
					assert_eq!(sut.slot.control, RunControl::Paused);
				}
			}
		}
		sut
	}

	fn check_invariants(
		_sut: &Self::SystemUnderTest,
		_ref_state: &<Self::Reference as ReferenceStateMachine>::State,
	) {
	}
}

prop_state_machine! {
	#[test]
	fn run_slot_state_machine_invariants(sequential 1..30 => SystemUnderTest);
}

#[test]
fn six_orthogonal_contracts_cover_pauses_settle_and_handoff() {
	let mut slot = initial_slot();
	slot.state = RunState::Thinking(ThinkingState::default());
	slot.control = RunControl::Paused;
	slot.control_source = ControlSource::System;
	slot.recovery.paused_call = Some(crate::run_state::PausedCall {
		key: "k".into(),
		index: 0,
		replay_safe: true,
		tool: "echo".into(),
		kind: crate::tool::RefusalKind::Policy,
		tool_call: None,
		ask: None,
	});
	slot.active_intervention = Some(intervention::Kind::AuthorityPause);
	slot.lease_owner = None;

	// ADR 0118: locally paused Run still accepts RunInput.
	assert_eq!(slot.execution_lifecycle(), ExecutionLifecycle::Active);
	assert_eq!(slot.scheduling(), SchedulingContract::None);
	assert_eq!(
		slot.input_admission(false, true, false),
		InputAdmission::Accept
	);
	// Non-mutually-exclusive resolvers for AuthorityPause on conducted child.
	let progress = slot.progress(ProgressContext {
		conducted_child: true,
		identity_refresh_scheduled: false,
		account_recovery_scheduled: false,
	});
	assert_eq!(
		progress.resolvers(),
		&[
			intervention::Resolver::RunControl,
			intervention::Resolver::DeclineCall,
			intervention::Resolver::Conductor,
		]
	);
	assert_eq!(slot.settlement(), SettlementContract::None);
	assert_eq!(
		slot.handoff_readiness(HandoffContext {
			external_operation_pending: false,
			authority_allows: true,
			human_parent: false,
		}),
		HandoffReadiness::Ready
	);

	// ADR 0060: Tenant Deletion excludes Run from Interventions and blocks handoff.
	let deletion_id = Uuid::new_v4();
	slot.tenant_deletion = Some(deletion_id);
	assert_eq!(
		slot.progress(ProgressContext::default()),
		ProgressContract::TenantDeletionOwned { deletion_id }
	);
	assert_eq!(
		slot.handoff_readiness(HandoffContext {
			external_operation_pending: false,
			authority_allows: true,
			human_parent: false,
		}),
		HandoffReadiness::Blocked(HandoffBlock::TenantDeletion)
	);

	// Only the decision about this completion may release the saved draft.
	let review_id = Uuid::new_v4();
	let mut review = initial_slot();
	review.lease_owner = None;
	review.state = RunState::Waiting(Box::new(WaitingState::CompletionReview {
		review_id,
		resume: ResumeState::ToolCall(Box::default()),
	}));
	assert_eq!(
		review.scheduling(),
		SchedulingContract::Activation(ActivationTrigger::CompletionReview { review_id })
	);
	assert_eq!(
		review.handoff_readiness(HandoffContext {
			external_operation_pending: false,
			authority_allows: true,
			human_parent: false,
		}),
		HandoffReadiness::Blocked(HandoffBlock::UnsupportedWaitState)
	);

	// Settle Wait preserves resume state on handback and ignores causes.
	let request_id = Uuid::new_v4();
	let mut active = initial_slot();
	active.state = RunState::Thinking(ThinkingState {
		force_thread_read_compaction: true,
		..Default::default()
	});
	let entered = next(
		active,
		RunEvent::EnterSettle {
			request_id,
			task_id: Uuid::new_v4(),
			card_id: Uuid::new_v4(),
		},
		now(),
	)
	.unwrap();
	assert_eq!(entered.effects.lease, LeaseEffect::Release);
	assert_eq!(entered.effects.event_kind, RunEventKind::SettleWaiting);
	assert_eq!(
		entered.slot.scheduling(),
		SchedulingContract::CardWriter { request_id }
	);
	assert_eq!(
		entered.slot.settlement(),
		SettlementContract::AwaitingSettle {
			request_id,
			terminal_cause: None,
		}
	);
	let mut tampered = entered.slot;
	tampered.causes.current_wait = None;
	assert_eq!(
		tampered.input_admission(false, true, false),
		InputAdmission::Refuse(InputRefusal::SettleWait),
		"Settle gating never reads diagnostic causes"
	);
	let restored = next(tampered, RunEvent::HandBackSettle { request_id }, now()).unwrap();
	assert!(matches!(
		restored.slot.state,
		RunState::Thinking(ThinkingState {
			force_thread_read_compaction: true,
			..
		})
	));
	assert_eq!(restored.slot.scheduling(), SchedulingContract::WorkerNow);
}

/// A worker ends an External Agent seat from the wait that woke it, for example
/// when a person declined the sign-in. Settle Wait keeps the turn of that wait.
#[rstest::rstest]
#[case::operation(json!({"reason":"operation","operation_id":Uuid::from_u128(7),"wake_at":now()}))]
#[case::allowance(json!({"reason":"external_agent_allowance","resets_at":null}))]
#[case::profile_hold(json!({"reason":"profile_hold","hold_id":Uuid::from_u128(7),"hold_generation":2,"hold":"sign_in"}))]
#[case::reconciliation(json!({"reason":"reconciliation","request_id":Uuid::from_u128(7),"key":"operation"}))]
fn a_seat_settles_from_its_wait_and_gets_its_turn_back(#[case] wait: serde_json::Value) {
	let turn = ToolCallState {
		response_epoch: 9,
		included_input_seq: 4,
		..Default::default()
	};
	let mut wait = wait;
	wait["resume"] = json!(turn);
	let request_id = Uuid::new_v4();
	let mut slot = initial_slot();
	slot.state = RunState::Waiting(Box::new(serde_json::from_value(wait).unwrap()));
	let entered = next(
		slot,
		RunEvent::EnterSettle {
			request_id,
			task_id: Uuid::new_v4(),
			card_id: Uuid::new_v4(),
		},
		now(),
	)
	.unwrap();
	assert_eq!(entered.slot.lease_owner, None);
	assert_eq!(
		entered.slot.state.settle_wait().map(|(id, _)| id),
		Some(request_id)
	);
	let back = next(entered.slot, RunEvent::HandBackSettle { request_id }, now()).unwrap();
	assert_eq!(json!(back.slot.state.tool().unwrap()), json!(turn));
	assert_eq!(back.slot.scheduling(), SchedulingContract::WorkerNow);
}

/// The hand-back of a cancelled Run drops only the cause of the completion it
/// drops. The end of the Run then records what the Agent declared, or the cancel.
#[rstest::rstest]
#[case::no_earlier_cause(None, Some(TerminalKind::Cancelled))]
#[case::of_the_dropped_completion(Some(Some(Uuid::from_u128(30))), None)]
#[case::of_its_own(Some(None), Some(TerminalKind::CouldNot))]
fn a_hand_back_keeps_the_cause_of_a_cancelled_run(
	#[case] earlier: Option<Option<Uuid>>,
	#[case] expected: Option<TerminalKind>,
) {
	let request_id = Uuid::from_u128(42);
	let mut slot = initial_slot();
	if let Some(message) = earlier {
		slot.causes.end(TerminalCause {
			message,
			..TerminalCause::new(TerminalKind::CouldNot)
		});
	}
	let entered = next(
		slot,
		RunEvent::EnterSettle {
			request_id,
			task_id: Uuid::from_u128(10),
			card_id: Uuid::from_u128(20),
		},
		now(),
	)
	.unwrap();
	let cancelled = next(
		entered.slot,
		RunEvent::ControlApplied {
			action: RunControlAction::Cancel,
			source: ControlSource::Tenant,
			detail: None,
		},
		now(),
	)
	.unwrap()
	.slot;
	let back = next(cancelled, RunEvent::HandBackSettle { request_id }, now()).unwrap();
	assert_eq!(back.slot.control, RunControl::Cancelled);
	assert_eq!(
		back.slot.causes.terminal_cause,
		expected.map(TerminalCause::new)
	);
}

/// A seat that was parked with its team, or never started, keeps that state too.
#[rstest::rstest]
#[case::parked(json!({"reason":"task_wait","wake_at":now(),"cursor":3,"resume":{"phase":"TOOL_CALL","data":ToolCallState::default()}}), RunPhase::ToolCall)]
#[case::never_asked(json!({"reason":"task_wait","wake_at":now(),"cursor":3,"resume":{"phase":"READY","data":{}}}), RunPhase::Ready)]
#[case::backed_off(json!({"reason":"timer","wake_at":now(),"resume":{"phase":"TOOL_CALL","data":ToolCallState::default()}}), RunPhase::ToolCall)]
#[case::dependencies(json!({"reason":"dependencies","wake_at":now(),"resume":{}}), RunPhase::Ready)]
fn a_seat_settles_from_a_wait_for_others(
	#[case] wait: serde_json::Value,
	#[case] expected: RunPhase,
) {
	let state = RunState::Waiting(Box::new(serde_json::from_value(wait).unwrap()));
	assert_eq!(
		state.before_settle().unwrap().into_state().phase(),
		expected
	);
}

/// A call that waits for its approval is not an end of the Run.
#[test]
fn a_call_that_waits_for_approval_cannot_settle() {
	let state = RunState::Waiting(Box::new(
		serde_json::from_value(json!({
			"reason": "approval",
			"approval": {"source": "capability", "approval_id": Uuid::from_u128(7)},
			"resume": ToolCallState::default(),
		}))
		.unwrap(),
	));
	assert!(state.before_settle().is_err());
}

#[test]
fn account_suspended_and_identity_unavailable_are_independently_gated() {
	let mut suspended = initial_slot();
	suspended.control = RunControl::Paused;
	suspended.control_source = ControlSource::System;
	suspended.recovery.account_suspension_epoch = Some(1);
	suspended.active_intervention = Some(intervention::Kind::AccountSuspended);

	// An identity status refresher does not mark AccountSuspended as auto-recovering.
	let progress = suspended.progress(ProgressContext {
		conducted_child: false,
		identity_refresh_scheduled: true,
		account_recovery_scheduled: false,
	});
	assert_eq!(
		progress.intervention_kind(),
		Some(intervention::Kind::AccountSuspended)
	);
	assert!(!progress.has_active_auto_recovery());

	let auto = suspended.progress(ProgressContext {
		conducted_child: false,
		identity_refresh_scheduled: false,
		account_recovery_scheduled: true,
	});
	assert_eq!(
		auto,
		ProgressContract::AutoRecovering(AutoRecovery::AccountRecoveryScheduled)
	);

	let mut identity = initial_slot();
	identity.control = RunControl::Paused;
	identity.control_source = ControlSource::System;
	identity.active_intervention = Some(intervention::Kind::IdentityStatusUnavailable);
	assert!(
		!identity
			.progress(ProgressContext::default())
			.has_active_auto_recovery()
	);
	assert_eq!(
		identity.progress(ProgressContext {
			conducted_child: false,
			identity_refresh_scheduled: true,
			account_recovery_scheduled: false,
		}),
		ProgressContract::AutoRecovering(AutoRecovery::IdentityRefreshScheduled)
	);
}

#[test]
fn safety_stop_supersedes_system_pause_and_preserves_generation_transition() {
	let mut slot = initial_slot();
	slot.lease_owner = None;
	let system = next(
		slot,
		RunEvent::Observed(StepObservation::PauseRequested {
			kind: intervention::Kind::ContextUnreducible,
			event_kind: RunEventKind::ContextBlocked,
			source: ControlSource::System,
			detail: "unreducible".into(),
			identity_refresh_scheduled: false,
			account_suspension_epoch: None,
			semantic_reason: None,
			context_reason: Some(crate::context::recovery::Failure::ContextUnreducible),
		}),
		now(),
	)
	.unwrap();
	assert_eq!(
		system.effects.intervention,
		InterventionEffect::Open {
			kind: intervention::Kind::ContextUnreducible,
			detail: "unreducible".into(),
		}
	);
	let safety = next(
		system.slot,
		RunEvent::ControlApplied {
			action: RunControlAction::Pause,
			source: ControlSource::DeploymentAdministrator,
			detail: Some("stop now".into()),
		},
		now(),
	)
	.unwrap();
	assert_eq!(
		safety.effects.intervention,
		InterventionEffect::Supersede {
			kind: intervention::Kind::SafetyStop,
			detail: "stop now".into(),
		}
	);
	assert_eq!(
		safety.slot.handoff_readiness(HandoffContext {
			external_operation_pending: false,
			authority_allows: true,
			human_parent: true,
		}),
		HandoffReadiness::Blocked(HandoffBlock::ProtectedStop(
			intervention::Protection::Safety
		))
	);
}

#[test]
fn resume_drops_only_the_released_wait_and_retains_live_resolvers() {
	let resume = |mut slot: RunSlot| {
		slot.control = RunControl::Paused;
		slot.lease_owner = None;
		next(
			slot,
			RunEvent::ControlApplied {
				action: RunControlAction::Resume,
				source: ControlSource::Tenant,
				detail: None,
			},
			now(),
		)
		.unwrap()
	};
	let mut slot = initial_slot();
	slot.causes
		.wait(WaitKind::Person, "route unavailable", None);
	slot.causes.last_transient_error = Some(TransientError::Provider);
	slot.causes.terminal_cause = Some(TerminalCause::new(TerminalKind::CouldNot));
	let resumed = resume(slot.clone());
	assert!(resumed.effects.clear_current_wait);
	assert!(resumed.slot.causes.current_wait.is_none());
	assert_eq!(
		resumed.slot.causes.last_transient_error,
		slot.causes.last_transient_error
	);
	assert_eq!(
		resumed.slot.causes.terminal_cause,
		slot.causes.terminal_cause
	);

	let mut retry = initial_slot();
	retry
		.causes
		.wait(WaitKind::Provider, "retry", Some(TransientError::Provider));
	retry.recovery.retry = Some(RetryState {
		count: 1,
		at: now(),
		waits: 0,
	});
	let resumed = resume(retry.clone());
	assert!(!resumed.effects.clear_current_wait);
	assert!(!resumed.effects.clear_retry);
	assert_eq!(resumed.slot.causes, retry.causes);
	assert!(resumed.slot.recovery.retry.is_some());

	for wait in [
		WaitingState::Human {
			request_id: Uuid::from_u128(2),
			answer_by: None,
			resume: ResumeState::Ready(Default::default()),
		},
		WaitingState::CompletionReview {
			review_id: Uuid::from_u128(4),
			resume: ResumeState::ToolCall(Box::default()),
		},
		WaitingState::Approval {
			approval: crate::run_state::ApprovalRef::Capability {
				approval_id: Uuid::from_u128(3),
			},
			resume: Default::default(),
		},
		WaitingState::Timer {
			wake_at: now(),
			resume: ResumeState::Ready(Default::default()),
		},
	] {
		let mut held = initial_slot();
		let (kind, detail) = match &wait {
			WaitingState::Human { .. } => (WaitKind::Person, "Waiting for an answer"),
			WaitingState::CompletionReview { .. } => {
				(WaitKind::Person, "Waiting for completion review")
			}
			WaitingState::Approval { .. } => (WaitKind::Person, "Waiting for approval"),
			_ => (WaitKind::Service, wait.reason()),
		};
		held.causes.wait(kind, detail, None);
		held.state = RunState::Waiting(Box::new(wait));
		let resumed = resume(held.clone());
		assert!(!resumed.effects.clear_current_wait);
		assert_eq!(resumed.slot.causes, held.causes);
	}
}

#[test]
fn authority_pause_releases_its_diagnostic_before_the_next_worker_step() {
	let mut delivery = initial_slot();
	delivery.state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: now(),
		last_delivery_error: Some("unreachable".into()),
	}));
	delivery.causes.wait(
		WaitKind::Delivery,
		"delivering failure",
		Some(TransientError::Delivery),
	);
	delivery.causes.terminal_cause = Some(TerminalCause::new(TerminalKind::CouldNot));
	let mut retry = initial_slot();
	retry.recovery.retry = Some(RetryState {
		count: 3,
		at: now(),
		waits: 1,
	});
	retry.causes.wait(
		WaitKind::Provider,
		"backoff",
		Some(TransientError::ProviderThrottle),
	);
	let mut timer = initial_slot();
	timer.state = RunState::Waiting(Box::new(WaitingState::Timer {
		wake_at: now(),
		resume: ResumeState::Ready(Default::default()),
	}));
	timer.causes.wait(WaitKind::Service, "timer", None);
	for original in [delivery, retry, timer] {
		let paused = next(
			original.clone(),
			RunEvent::Observed(StepObservation::PauseRequested {
				kind: intervention::Kind::AuthorityPause,
				event_kind: RunEventKind::AuthorizationBlocked,
				source: ControlSource::System,
				detail: "authority withdrawn".into(),
				identity_refresh_scheduled: false,
				account_suspension_epoch: None,
				semantic_reason: None,
				context_reason: None,
			}),
			now(),
		)
		.unwrap()
		.slot;
		assert_eq!(paused.causes.wait_detail(), Some("authority withdrawn"));
		let resumed = next(
			paused,
			RunEvent::ControlApplied {
				action: RunControlAction::Resume,
				source: ControlSource::Tenant,
				detail: None,
			},
			now(),
		)
		.unwrap()
		.slot;
		assert_eq!(resumed.control, RunControl::Active);
		assert_eq!(
			resumed.causes.current_wait.unwrap().kind,
			original.causes.current_wait.unwrap().kind
		);
		assert_eq!(
			resumed.causes.last_transient_error,
			original.causes.last_transient_error
		);
		assert_eq!(
			resumed.causes.terminal_cause,
			original.causes.terminal_cause
		);
		assert_eq!(
			json!(resumed.recovery.retry),
			json!(original.recovery.retry)
		);
		assert_eq!(json!(resumed.state), json!(original.state));
	}
}

#[test]
fn a_second_pause_cannot_turn_a_system_diagnostic_into_an_answer_wait() {
	let mut slot = initial_slot();
	slot.state = RunState::Waiting(Box::new(WaitingState::Human {
		request_id: Uuid::from_u128(42),
		answer_by: None,
		resume: ResumeState::Ready(Default::default()),
	}));
	let pending = json!(slot.state);
	let system = next(
		slot,
		RunEvent::Observed(StepObservation::PauseRequested {
			kind: intervention::Kind::AuthorityPause,
			event_kind: RunEventKind::AuthorizationBlocked,
			source: ControlSource::System,
			detail: "authority withdrawn".into(),
			identity_refresh_scheduled: false,
			account_suspension_epoch: None,
			semantic_reason: None,
			context_reason: None,
		}),
		now(),
	)
	.unwrap()
	.slot;
	let control = |slot, action| {
		next(
			slot,
			RunEvent::ControlApplied {
				action,
				source: ControlSource::Tenant,
				detail: None,
			},
			now(),
		)
		.unwrap()
		.slot
	};
	let held = control(system, RunControlAction::Pause);
	assert_eq!(held.control_source, ControlSource::Tenant);
	assert_eq!(held.causes.wait_detail(), Some("authority withdrawn"));
	let resumed = control(held, RunControlAction::Resume);
	assert_eq!(resumed.control, RunControl::Active);
	assert_eq!(json!(resumed.state), pending);
	assert_eq!(resumed.causes.wait_detail(), Some("Waiting for an answer"));
}

#[test]
fn only_tenant_authority_lifts_a_safety_stop() {
	let control = |slot: &RunSlot, action, source| {
		next(
			slot.clone(),
			RunEvent::ControlApplied {
				action,
				source,
				detail: None,
			},
			now(),
		)
	};
	let stopped = control(
		&initial_slot(),
		RunControlAction::Pause,
		ControlSource::DeploymentAdministrator,
	)
	.unwrap()
	.slot;
	for source in [
		ControlSource::System,
		ControlSource::DeploymentAdministrator,
	] {
		assert!(
			control(&stopped, RunControlAction::Resume, source).is_err(),
			"{source:?}"
		);
	}
	// A weaker Pause must not become the way around the Safety Stop.
	for source in [ControlSource::System, ControlSource::Tenant] {
		assert!(
			control(&stopped, RunControlAction::Pause, source).is_err(),
			"{source:?}"
		);
	}
	let resumed = control(&stopped, RunControlAction::Resume, ControlSource::Tenant).unwrap();
	assert_eq!(resumed.slot.control, RunControl::Active);
	assert_eq!(resumed.slot.active_intervention, None);
	assert!(
		control(&stopped, RunControlAction::Cancel, ControlSource::Tenant).is_ok(),
		"a cancel still ends a stopped Run"
	);
}

#[test]
fn a_step_save_never_pauses_a_run_without_an_owner() {
	for kind in [
		RunEventKind::AuthorizationBlocked,
		RunEventKind::BudgetExhausted,
		RunEventKind::MediaRouteBlocked,
		RunEventKind::ServiceUnavailable,
		RunEventKind::PlanAllowanceExhausted,
		RunEventKind::ThrottleExhausted,
		RunEventKind::NodeUnreachable,
		RunEventKind::SemanticBlocked,
		RunEventKind::ContextBlocked,
	] {
		assert!(
			next(thinking_slot(), RunEvent::StepSaved { kind }, now()).is_err(),
			"{kind}"
		);
	}
	// The pauses a step may save open the Intervention that owns them.
	for (kind, owner) in [
		(RunEventKind::RepeatPaused, intervention::Kind::RepeatPause),
		(
			RunEventKind::FoldVerificationFailed,
			intervention::Kind::FoldVerificationFailed,
		),
		(
			RunEventKind::ConductorRequestsStalled,
			intervention::Kind::ConductorRequestsUnresolved,
		),
	] {
		let saved = next(thinking_slot(), RunEvent::StepSaved { kind }, now()).unwrap();
		assert_eq!(saved.slot.control, RunControl::Paused, "{kind}");
		assert_eq!(saved.slot.active_intervention, Some(owner), "{kind}");
	}
}

#[test]
fn event_names_format_one_way_without_duplicating_settle_stint_end() {
	assert_eq!(RunEventKind::ModelCompleted.as_str(), "model.completed");
	assert_eq!(
		RunEventKind::RepeatPaused.as_str(),
		"execution.repeat_paused"
	);
	assert_eq!(
		RunEventKind::SettleWaiting.as_str(),
		"execution.settle_waiting"
	);
	assert_eq!(
		RunEventKind::ConductorRequestsStalled.as_str(),
		"execution.conductor_requests_stalled"
	);
	assert_eq!(
		RunEventKind::WaitingForConductor.as_str(),
		"execution.waiting_for_conductor"
	);
	assert_eq!(
		RunEventKind::ConductorWaitRefused.as_str(),
		"execution.conductor_wait_refused"
	);
	assert_eq!(
		RunEventKind::FailureDeferredForConnection.as_str(),
		"execution.failure_deferred_for_connection"
	);
	let settle = WaitingState::Settle {
		request_id: Uuid::new_v4(),
		resume: ResumeState::Ready(Default::default()),
	};
	assert!(!settle.ends_stint());
	assert_eq!(settle.reason(), "settle");
	assert_eq!(
		StateRequirements::of(
			&RunState::Waiting(Box::new(settle)),
			&RecoveryState::default()
		)
		.names(),
		&["settle_wait"]
	);
}

fn task_wait_causes() -> Vec<TaskWaitCause> {
	vec![
		TaskWaitCause::HeldForChildren,
		TaskWaitCause::ConductorAnswered,
		TaskWaitCause::TaskPlanRunning {
			wait_tasks: vec![Uuid::from_u128(7), Uuid::from_u128(8)],
		},
		TaskWaitCause::ThreadActivity,
		TaskWaitCause::TeamStillOut,
		TaskWaitCause::HandoffStillOut,
		TaskWaitCause::NothingChanged,
		TaskWaitCause::ChildrenStillRunning,
		TaskWaitCause::NextPage,
	]
}

/// A slot in the middle of a step, with state the save of a wait clears.
fn thinking_slot() -> RunSlot {
	let mut slot = initial_slot();
	slot.state = RunState::Thinking(ThinkingState::default());
	slot.step = 4;
	slot.recovery.thread_event_cursor = Some(11);
	// Everything a saved step clears is set, so each clearing is observed.
	slot.recovery.retry = Some(RetryState {
		count: 2,
		at: now(),
		waits: 1,
	});
	slot.recovery.decider_retry = 2;
	slot.recovery.node_retry = 1;
	slot.recovery.outage = Some(OutageTracking {
		service: "Search".into(),
		started_at: now(),
		short_retries_exhausted: false,
	});
	slot.recovery.lease_recoveries = 3;
	slot.recovery.placement = Some(crate::run_state::PlacementWait {
		space: Uuid::from_u128(0x5a),
		operation: "start".into(),
		ticket: Uuid::from_u128(0x5b),
		since: now(),
		retry_at: now(),
		collisions: 1,
		warned_at: None,
		released_at: None,
	});
	slot.causes.wait(WaitKind::Database, "busy", None);
	slot
}

fn same_slot(left: &RunSlot, right: &RunSlot) {
	assert_eq!(
		serde_json::to_value(&left.state).unwrap(),
		serde_json::to_value(&right.state).unwrap()
	);
	assert_eq!(
		serde_json::to_value(&left.recovery).unwrap(),
		serde_json::to_value(&right.recovery).unwrap()
	);
	assert_eq!(
		serde_json::to_value(&left.causes).unwrap(),
		serde_json::to_value(&right.causes).unwrap()
	);
	assert_eq!(left.control, right.control);
	assert_eq!(left.step, right.step);
	assert_eq!(left.observed_input_seq, right.observed_input_seq);
	assert_eq!(left.lease_owner, right.lease_owner);
}

#[test]
fn entering_a_task_wait_matches_assigning_it_and_saving_its_event() {
	let expected_kinds = [
		RunEventKind::Waiting,
		RunEventKind::WaitingForHandoff,
		RunEventKind::WaitingForTeam,
		RunEventKind::WaitingForThread,
		RunEventKind::WaitingForTeam,
		RunEventKind::WaitingForHandoff,
		RunEventKind::WaitingForThread,
		RunEventKind::WaitingForThread,
		RunEventKind::Resumed,
	];
	for (cause, kind) in task_wait_causes().into_iter().zip(expected_kinds) {
		assert_eq!(cause.event_kind(), kind, "{cause:?}");
		let resume = ResumeState::Thinking(ThinkingState::default());
		let wake_at = now() + chrono::Duration::hours(1);
		let entered = next(
			thinking_slot(),
			RunEvent::EnterTaskWait(TaskWaitEntry {
				wake_at,
				cursor: 11,
				resume: resume.clone(),
				cause: cause.clone(),
			}),
			now(),
		)
		.unwrap();

		// The harness's former direct assignment, then the save of the event.
		let mut assigned = thinking_slot();
		if let TaskWaitCause::TaskPlanRunning { wait_tasks } = &cause {
			assigned.recovery.team_wait = true;
			assigned.recovery.team_tasks = wait_tasks.clone();
		}
		assigned.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at,
			cursor: 11,
			resume,
		}));
		let saved = next(assigned, RunEvent::StepSaved { kind }, now()).unwrap();

		same_slot(&entered.slot, &saved.slot);
		assert_eq!(entered.effects, saved.effects, "{cause:?}");
		assert_eq!(entered.effects.event_kind, kind);
		let fresh = thinking_slot();
		assert!(fresh.recovery.retry.is_some() && fresh.recovery.outage.is_some());
		assert!(fresh.recovery.placement.is_some() && fresh.causes.current_wait.is_some());
		assert!(fresh.lease_owner.is_some());
		assert!(saved.slot.recovery.retry.is_none());
		assert!(saved.slot.recovery.outage.is_none());
		assert!(saved.slot.recovery.placement.is_none());
		assert!(saved.slot.causes.current_wait.is_none());
		assert_eq!(saved.slot.lease_owner, None);

		// The store saves the entered Run under the same event, so applying
		// the step save again changes nothing: the harness and the store
		// together act exactly like the former assignment and one save.
		let resaved = next(entered.slot.clone(), RunEvent::StepSaved { kind }, now()).unwrap();
		same_slot(&resaved.slot, &saved.slot);
		assert_eq!(resaved.effects, saved.effects, "{cause:?}");
		assert!(matches!(
			&entered.slot.state,
			RunState::Waiting(wait) if matches!(
				wait.as_ref(),
				WaitingState::TaskWait { wake_at: at, cursor: 11, .. } if *at == wake_at
			)
		));
	}
}

#[test]
fn a_task_plan_wait_records_its_team_tasks() {
	let wait_tasks = vec![Uuid::from_u128(7)];
	let entered = next(
		thinking_slot(),
		RunEvent::EnterTaskWait(TaskWaitEntry {
			wake_at: now(),
			cursor: 0,
			resume: ResumeState::Thinking(ThinkingState::default()),
			cause: TaskWaitCause::TaskPlanRunning {
				wait_tasks: wait_tasks.clone(),
			},
		}),
		now(),
	)
	.unwrap();
	assert!(entered.slot.recovery.team_wait);
	assert_eq!(entered.slot.recovery.team_tasks, wait_tasks);
	// Other causes leave the team wait as the harness installed it.
	let entered = next(
		thinking_slot(),
		RunEvent::EnterTaskWait(TaskWaitEntry {
			wake_at: now(),
			cursor: 0,
			resume: ResumeState::Thinking(ThinkingState::default()),
			cause: TaskWaitCause::ThreadActivity,
		}),
		now(),
	)
	.unwrap();
	assert!(!entered.slot.recovery.team_wait);
	assert!(entered.slot.recovery.team_tasks.is_empty());
}

#[test]
fn an_ended_run_never_enters_a_task_wait() {
	let mut slot = thinking_slot();
	slot.state = RunState::Completed(TerminalState {});
	assert!(
		next(
			slot,
			RunEvent::EnterTaskWait(TaskWaitEntry {
				wake_at: now(),
				cursor: 0,
				resume: ResumeState::Thinking(ThinkingState::default()),
				cause: TaskWaitCause::ThreadActivity,
			}),
			now(),
		)
		.is_err()
	);
}

#[test]
fn conductor_requests_stalled_step_saved_opens_intervention_and_pauses() {
	let detail = "Conductor Requests still need a decision: creq-1.".to_owned();
	let observed = next(
		thinking_slot(),
		RunEvent::Observed(StepObservation::ConductorRequestsUnresolved {
			detail: detail.clone(),
		}),
		now(),
	)
	.unwrap();
	// Mirror save_run_fenced: RunSlot::from_run does not carry active_intervention.
	let mut reloaded = observed.slot;
	reloaded.active_intervention = None;
	let saved = next(
		reloaded,
		RunEvent::StepSaved {
			kind: RunEventKind::ConductorRequestsStalled,
		},
		now(),
	)
	.unwrap();
	assert_eq!(saved.slot.control, RunControl::Paused);
	assert_eq!(saved.slot.control_source, ControlSource::System);
	assert_eq!(
		saved.slot.active_intervention,
		Some(intervention::Kind::ConductorRequestsUnresolved)
	);
	assert_eq!(
		saved.effects.control,
		ControlEffect::Change {
			to: RunControl::Paused,
			source: ControlSource::System,
			require_active: true,
		}
	);
	assert_eq!(
		saved.effects.intervention,
		InterventionEffect::Open {
			kind: intervention::Kind::ConductorRequestsUnresolved,
			detail,
		}
	);
}
