use super::*;
use crate::run_state::{
	OutageCadence, PlacementWait, ReadyState, ResumeState, RetryState, TerminalState,
	ThinkingState, ToolCallState,
};
use chrono::Duration;

fn now() -> DateTime<Utc> {
	DateTime::from_timestamp(1_800_000_000, 0).expect("fixed timestamp")
}

fn all_intervention_kinds() -> [intervention::Kind; 16] {
	use intervention::Kind::*;
	[
		ContextUnreducible,
		SummaryAllowanceExhausted,
		ContextRecovery,
		RepeatPause,
		AuthorityPause,
		MediaRoute,
		OutageExhausted,
		ExternalAgentAllowance,
		SemanticRecovery,
		ManualPause,
		SafetyStop,
		BudgetStop,
		AccountSuspended,
		IdentityStatusUnavailable,
		IdentityDisabled,
		FoldVerificationFailed,
	]
}

fn all_waiting_states(t: DateTime<Utc>) -> Vec<WaitingState> {
	let id = Uuid::from_u128(1);
	let tool = Box::new(ToolCallState::default());
	let resume = ResumeState::Thinking(ThinkingState::default());
	vec![
		WaitingState::Outage {
			service: "provider".into(),
			started_at: t,
			wake_at: t + Duration::minutes(5),
			cadence: OutageCadence::Service,
			cause: None,
			asked: None,
			outage_id: None,
			resume: resume.clone(),
		},
		WaitingState::TaskWait {
			wake_at: t + Duration::hours(1),
			cursor: 7,
			resume: resume.clone(),
		},
		WaitingState::Operation {
			operation_id: id,
			wake_at: t + Duration::minutes(1),
			resume: tool.clone(),
		},
		WaitingState::ExternalAgentAllowance {
			resets_at: Some(t + Duration::hours(2)),
			resume: tool.clone(),
		},
		WaitingState::ExternalAgentAllowance {
			resets_at: None,
			resume: tool.clone(),
		},
		WaitingState::ProfileHold {
			hold_id: id,
			hold_generation: 3,
			hold: ProfileHoldKind::SignIn,
			resume: tool.clone(),
		},
		WaitingState::Dependencies {
			wake_at: t + Duration::minutes(10),
			resume: ReadyState {},
		},
		WaitingState::Timer {
			wake_at: t + Duration::seconds(30),
			resume: resume.clone(),
		},
		WaitingState::Human {
			request_id: id,
			answer_by: None,
			resume: resume.clone(),
		},
		WaitingState::Human {
			request_id: id,
			answer_by: Some(t + Duration::minutes(15)),
			resume: resume.clone(),
		},
		WaitingState::Approval {
			approval: ApprovalRef::Capability { approval_id: id },
			resume: tool.clone(),
		},
		WaitingState::Approval {
			approval: ApprovalRef::Home {
				request_id: id,
				key: "k".into(),
				call: crate::provider::ToolCall {
					id: "c1".into(),
					name: "shell".into(),
					arguments: serde_json::json!({}),
				},
				expires_at: t + Duration::minutes(5),
			},
			resume: tool.clone(),
		},
		WaitingState::Reconciliation {
			request_id: id,
			key: "k".into(),
			resume: tool,
		},
		WaitingState::CompletionReview {
			review_id: id,
			resume: resume.clone(),
		},
		WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: t + Duration::seconds(5),
			last_delivery_error: None,
		},
	]
}

#[test]
fn paused_without_owner_is_unrepresentable() {
	assert!(matches!(
		RunControlState::from_parts(RunControl::Paused, None),
		Err(Error::Invalid(_))
	));
	let owner = PauseOwner::Intervention {
		kind: intervention::Kind::ContextUnreducible,
	};
	assert!(matches!(
		RunControlState::from_parts(RunControl::Active, Some(owner)),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		RunControlState::from_parts(RunControl::Cancelled, Some(owner)),
		Err(Error::Invalid(_))
	));
	assert_eq!(
		RunControlState::from_parts(RunControl::Paused, Some(owner)).unwrap(),
		RunControlState::Paused(owner)
	);
}

#[test]
fn every_waiting_and_paused_combination_has_a_typed_resolver() {
	let t = now();
	let base_states: Vec<RunState> = std::iter::once(RunState::Ready(ReadyState {}))
		.chain(std::iter::once(
			RunState::Thinking(ThinkingState::default()),
		))
		.chain(std::iter::once(RunState::ToolCall(Box::default())))
		.chain(
			all_waiting_states(t)
				.into_iter()
				.map(|w| RunState::Waiting(Box::new(w))),
		)
		.collect();

	let mut pause_owners = vec![
		PauseOwner::IdentityAutoRecovery {
			kind: IdentityAutoRecoveryKind::IdentityRefresh,
		},
		PauseOwner::IdentityAutoRecovery {
			kind: IdentityAutoRecoveryKind::AccountRecovery,
		},
		PauseOwner::TenantDeletion {
			deletion_id: Uuid::from_u128(99),
		},
	];
	for kind in all_intervention_kinds() {
		pause_owners.push(PauseOwner::Intervention { kind });
	}

	for state in &base_states {
		// Active without retry/placement: Waiting => Suspended, non-Waiting => Runnable.
		let active = RunActivity::derive(
			state,
			&RecoveryState::default(),
			RunControlState::Active,
			None,
		);
		match state {
			RunState::Waiting(_) => assert!(
				active.resolver().is_some(),
				"missing resolver for {state:?}"
			),
			_ => assert_eq!(active, RunActivity::Runnable),
		}
		// Only a person's answer or approval is not a wait for the system.
		let person = matches!(
			state,
			RunState::Waiting(wait) if matches!(
				**wait,
				WaitingState::Human { .. }
					| WaitingState::Approval { .. }
					| WaitingState::Reconciliation { .. }
					| WaitingState::CompletionReview { .. }
			)
		);
		assert_eq!(
			active.waits_on_system(),
			matches!(state, RunState::Waiting(_)) && !person,
			"{state:?}"
		);

		// Every Paused(owner) is Suspended with matching owner resolver.
		for &owner in &pause_owners {
			let paused = RunActivity::derive(
				state,
				&RecoveryState::default(),
				RunControlState::Paused(owner),
				None,
			);
			assert_eq!(
				paused,
				RunActivity::Suspended(WaitResolver::from_pause_owner(owner))
			);
		}

		// Settle Wait dominates even Paused and Cancelled.
		let settle = RunActivity::derive(
			state,
			&RecoveryState::default(),
			RunControlState::Paused(pause_owners[0]),
			Some(Some(Uuid::from_u128(42))),
		);
		assert_eq!(
			settle,
			RunActivity::Suspended(WaitResolver::CardSettle {
				request_id: Some(Uuid::from_u128(42)),
			})
		);
	}

	// Terminal always dominates Settle, Paused and Waiting.
	for terminal in [
		RunState::Completed(TerminalState {}),
		RunState::Failed(TerminalState {}),
		RunState::Cancelled(TerminalState {}),
	] {
		let activity = RunActivity::derive(
			&terminal,
			&RecoveryState::default(),
			RunControlState::Paused(pause_owners[0]),
			Some(Some(Uuid::from_u128(42))),
		);
		assert_eq!(
			activity,
			RunActivity::Terminal {
				phase: terminal.phase()
			}
		);
	}
}

#[test]
fn retry_and_placement_capacity_waits_produce_timer_resolvers() {
	let t = now();
	let state = RunState::Thinking(ThinkingState::default());

	let retry_recovery = RecoveryState {
		retry: Some(RetryState {
			count: 1,
			at: t + Duration::seconds(10),
			waits: 0,
		}),
		..Default::default()
	};
	assert_eq!(
		RunActivity::derive(&state, &retry_recovery, RunControlState::Active, None),
		RunActivity::Suspended(WaitResolver::Timer {
			wake_at: t + Duration::seconds(10),
			timer: TimerWaitKind::Retry,
		})
	);

	let mut placement_recovery = retry_recovery.clone();
	placement_recovery.placement = Some(PlacementWait::blocked(
		None,
		"op".into(),
		Uuid::from_u128(7),
		Uuid::from_u128(8),
		t,
	));
	let expected_due = placement_recovery.placement.as_ref().unwrap().due();
	assert_eq!(
		RunActivity::derive(&state, &placement_recovery, RunControlState::Active, None),
		RunActivity::Suspended(WaitResolver::Timer {
			wake_at: expected_due,
			timer: TimerWaitKind::PlacementCapacity,
		})
	);
}

#[test]
fn external_agent_allowance_without_reset_requires_intervention() {
	let wait = WaitingState::ExternalAgentAllowance {
		resets_at: None,
		resume: Box::new(ToolCallState::default()),
	};
	assert_eq!(
		wait.allowance_wait(),
		Some(AllowanceWait::AwaitingIntervention)
	);
	assert_eq!(
		wait.resolver(false),
		WaitResolver::Intervention {
			intervention: intervention::Kind::ExternalAgentAllowance,
		}
	);
	assert_eq!(
		intervention::Recovery::waiting(&RunState::Waiting(Box::new(wait))),
		intervention::Recovery::NeedsDecision(intervention::Kind::ExternalAgentAllowance)
	);
}

/// Layer 1 liveness model witness: every reachable Suspended(WaitResolver)
/// state has a concrete resolution action that advances or terminates the Run.
#[derive(Debug, Clone)]
struct ModelRun {
	state: RunState,
	recovery: RecoveryState,
	control: RunControlState,
	settle: Option<Option<Uuid>>,
}

impl ModelRun {
	fn activity(&self) -> RunActivity {
		RunActivity::derive(&self.state, &self.recovery, self.control, self.settle)
	}

	/// Apply the resolution event owned by the current [`WaitResolver`].
	fn resolve_once(&mut self) {
		let RunActivity::Suspended(resolver) = self.activity() else {
			return;
		};
		match (&resolver, self.control, &self.state) {
			(WaitResolver::CardSettle { request_id }, _, _) => {
				assert_eq!(self.settle, Some(*request_id))
			}
			(
				WaitResolver::TenantDeletion { deletion_id },
				RunControlState::Paused(PauseOwner::TenantDeletion { deletion_id: id }),
				_,
			) => assert_eq!(*deletion_id, id),
			(
				WaitResolver::IdentityAutoRecovery { recovery },
				RunControlState::Paused(PauseOwner::IdentityAutoRecovery { kind }),
				_,
			) => assert_eq!(*recovery, kind),
			(
				WaitResolver::Intervention { intervention },
				RunControlState::Paused(PauseOwner::Intervention { kind }),
				_,
			) => assert_eq!(*intervention, kind),
			(
				WaitResolver::Timer {
					timer: TimerWaitKind::PlacementCapacity,
					wake_at,
				},
				RunControlState::Active,
				_,
			) => assert_eq!(*wake_at, self.recovery.placement.as_ref().unwrap().due()),
			(
				WaitResolver::Timer {
					timer: TimerWaitKind::Retry,
					wake_at,
				},
				RunControlState::Active,
				_,
			) => assert_eq!(*wake_at, self.recovery.retry.as_ref().unwrap().at),
			(trigger, RunControlState::Active, RunState::Waiting(wait)) => {
				match (trigger, wait.as_ref()) {
					(
						WaitResolver::HumanRequest { request_id, .. },
						WaitingState::Human { request_id: id, .. }
						| WaitingState::Reconciliation { request_id: id, .. }
						| WaitingState::Approval {
							approval: ApprovalRef::Home { request_id: id, .. },
							..
						},
					) => assert_eq!(request_id, id),
					(
						WaitResolver::CompletionReview { review_id },
						WaitingState::CompletionReview { review_id: id, .. },
					) => assert_eq!(review_id, id),
					(
						WaitResolver::CapabilityApproval { approval_id },
						WaitingState::Approval {
							approval: ApprovalRef::Capability { approval_id: id },
							..
						},
					) => assert_eq!(approval_id, id),
					(
						WaitResolver::Operation {
							operation_id,
							wake_at,
						},
						WaitingState::Operation {
							operation_id: id,
							wake_at: at,
							..
						},
					) => assert_eq!((operation_id, wake_at), (id, at)),
					(
						WaitResolver::ProfileHold {
							hold_id,
							hold_generation,
							hold,
						},
						WaitingState::ProfileHold {
							hold_id: id,
							hold_generation: generation,
							hold: kind,
							..
						},
					) => assert_eq!((hold_id, hold_generation, hold), (id, generation, kind)),
					(
						WaitResolver::ActivationWatch {
							wake_at,
							watch: ActivationWatchKind::TaskWait { cursor, .. },
						},
						WaitingState::TaskWait {
							wake_at: at,
							cursor: c,
							..
						},
					) => assert_eq!((wake_at, cursor), (at, c)),
					(
						WaitResolver::ActivationWatch {
							wake_at,
							watch: ActivationWatchKind::Dependencies,
						},
						WaitingState::Dependencies { wake_at: at, .. },
					)
					| (
						WaitResolver::Timer {
							timer: TimerWaitKind::Timer,
							wake_at,
						},
						WaitingState::Timer { wake_at: at, .. },
					)
					| (
						WaitResolver::Timer {
							timer: TimerWaitKind::Outage,
							wake_at,
						},
						WaitingState::Outage { wake_at: at, .. },
					)
					| (
						WaitResolver::Timer {
							timer: TimerWaitKind::ExternalAgentAllowance,
							wake_at,
						},
						WaitingState::ExternalAgentAllowance {
							resets_at: Some(at),
							..
						},
					) => assert_eq!(wake_at, at),
					(
						WaitResolver::Timer {
							timer: TimerWaitKind::FailureDelivery(t),
							wake_at,
						},
						WaitingState::FailureDelivery {
							target,
							wake_at: at,
							..
						},
					) => assert_eq!((t, wake_at), (target, at)),
					(
						WaitResolver::Intervention {
							intervention: intervention::Kind::ExternalAgentAllowance,
						},
						WaitingState::ExternalAgentAllowance {
							resets_at: None, ..
						},
					) => {}
					_ => panic!("trigger {trigger:?} cannot resolve {wait:?}"),
				}
			}
			_ => panic!("invalid control for {resolver:?}"),
		}
		match resolver {
			WaitResolver::CardSettle { .. } => {
				self.settle = None;
				self.state = RunState::Completed(TerminalState {});
			}
			WaitResolver::TenantDeletion { .. } => {
				self.control = RunControlState::Cancelled;
				self.state = RunState::Cancelled(TerminalState {});
			}
			WaitResolver::Intervention { .. } => match self.control {
				RunControlState::Paused(_) => {
					self.control = RunControlState::Active;
				}
				RunControlState::Active => {
					// ExternalAgentAllowance without reset_at wakes on human/Conductor input.
					if let RunState::Waiting(wait) = &self.state
						&& let WaitingState::ExternalAgentAllowance { resume, .. } = wait.as_ref()
					{
						self.state = RunState::ToolCall(resume.clone());
					}
				}
				RunControlState::Cancelled => {}
			},
			WaitResolver::IdentityAutoRecovery { .. } => {
				self.control = RunControlState::Active;
			}
			WaitResolver::Timer { timer, .. } => match timer {
				TimerWaitKind::FailureDelivery(target) => {
					self.state = target.into_state();
				}
				TimerWaitKind::PlacementCapacity => {
					self.recovery.placement = None;
				}
				TimerWaitKind::Retry => {
					self.recovery.retry = None;
				}
				TimerWaitKind::Outage
				| TimerWaitKind::Timer
				| TimerWaitKind::ExternalAgentAllowance => {
					self.state = RunState::Thinking(ThinkingState::default());
				}
			},
			// A Conductor Request resolver ends when the reply reaches the Run.
			WaitResolver::HumanRequest { .. }
			| WaitResolver::CompletionReview { .. }
			| WaitResolver::CapabilityApproval { .. }
			| WaitResolver::Operation { .. }
			| WaitResolver::ActivationWatch { .. }
			| WaitResolver::AwaitingConductorDecision { .. }
			| WaitResolver::PendingConductorDelivery { .. }
			| WaitResolver::ProfileHold { .. } => {
				self.state = RunState::Thinking(ThinkingState::default());
			}
		}
	}
}

#[test]
fn a_profile_hold_names_its_coordinator_hold_and_hides_it_from_other_nodes() {
	let hold_id = Uuid::from_u128(41);
	for (kind, needs_person) in [
		(ProfileHoldKind::SignIn, true),
		(ProfileHoldKind::ApiKey, true),
		(ProfileHoldKind::AllowanceOutage, false),
	] {
		let resolver = WaitResolver::from(&ProfileWaitSubscription {
			hold_id,
			profile: crate::external_agent::AcpProfileKey::new(
				"acme",
				"alice",
				crate::external_agent::Harness::ClaudeCode,
			)
			.unwrap(),
			kind,
			hold_generation: 3,
			credential_generation: 2,
		});
		assert_eq!(
			resolver,
			WaitResolver::ProfileHold {
				hold_id,
				hold_generation: 3,
				hold: kind,
			}
		);
		assert_eq!(resolver.requires_decision(), needs_person);
		assert_eq!(
			serde_json::to_value(resolver.summary()).unwrap(),
			serde_json::json!({"kind": "profile_hold", "hold": kind})
		);
	}
}

#[test]
fn liveness_every_suspended_state_advances_to_runnable_or_terminal() {
	let t = now();
	let mut samples = Vec::new();

	// All WaitingStates (Active and Paused-over-Waiting).
	for wait in all_waiting_states(t) {
		samples.push(ModelRun {
			state: RunState::Waiting(Box::new(wait.clone())),
			recovery: RecoveryState::default(),
			control: RunControlState::Active,
			settle: None,
		});
		samples.push(ModelRun {
			state: RunState::Waiting(Box::new(wait)),
			recovery: RecoveryState::default(),
			control: RunControlState::Paused(PauseOwner::Intervention {
				kind: intervention::Kind::SafetyStop,
			}),
			settle: None,
		});
	}

	// All PauseOwner variants on Thinking + Settle overlay.
	for kind in all_intervention_kinds() {
		samples.push(ModelRun {
			state: RunState::Thinking(ThinkingState::default()),
			recovery: RecoveryState::default(),
			control: RunControlState::Paused(PauseOwner::Intervention { kind }),
			settle: None,
		});
	}
	for kind in [
		IdentityAutoRecoveryKind::IdentityRefresh,
		IdentityAutoRecoveryKind::AccountRecovery,
	] {
		samples.push(ModelRun {
			state: RunState::Thinking(ThinkingState::default()),
			recovery: RecoveryState::default(),
			control: RunControlState::Paused(PauseOwner::IdentityAutoRecovery { kind }),
			settle: None,
		});
	}
	samples.push(ModelRun {
		state: RunState::Thinking(ThinkingState::default()),
		recovery: RecoveryState::default(),
		control: RunControlState::Paused(PauseOwner::TenantDeletion {
			deletion_id: Uuid::from_u128(11),
		}),
		settle: None,
	});
	samples.push(ModelRun {
		state: RunState::Thinking(ThinkingState::default()),
		recovery: RecoveryState::default(),
		control: RunControlState::Active,
		settle: Some(Some(Uuid::from_u128(12))),
	});
	let retry_and_placement = RecoveryState {
		retry: Some(RetryState {
			count: 2,
			at: t + Duration::seconds(15),
			waits: 1,
		}),
		placement: Some(PlacementWait::blocked(
			None,
			"op".into(),
			Uuid::from_u128(1),
			Uuid::from_u128(2),
			t,
		)),
		..Default::default()
	};
	samples.push(ModelRun {
		state: RunState::Thinking(ThinkingState::default()),
		recovery: retry_and_placement,
		control: RunControlState::Active,
		settle: None,
	});

	for mut sample in samples {
		let initial = sample.activity();
		assert!(
			matches!(initial, RunActivity::Suspended(_)),
			"expected Suspended sample, got {initial:?}"
		);
		let mut steps = 0;
		while let RunActivity::Suspended(before) = sample.activity() {
			sample.resolve_once();
			let after = sample.activity();
			assert_ne!(
				after,
				RunActivity::Suspended(before),
				"resolver failed to make progress from {initial:?}"
			);
			steps += 1;
			assert!(
				steps <= 4,
				"liveness resolution did not converge: {initial:?}"
			);
		}
		assert!(matches!(
			sample.activity(),
			RunActivity::Runnable | RunActivity::Terminal { .. }
		));
	}
}

fn paused_raw() -> crate::run_state::RawRun {
	use serde_json::json;
	let state = RunState::Thinking(ThinkingState::default());
	serde_json::from_value(json!({
		"id": Uuid::from_u128(1),
		"task_id": Uuid::from_u128(2),
		"thread_id": Uuid::from_u128(3),
		"node": "brave-otter-k3m9q2xa",
		"home_node": "aidash://home/brave-otter-k3m9q2xa",
		"agent_id": "producer",
		"agent_version": "1",
		"phase": "THINKING",
		"control": "PAUSED",
		"step": 3,
		"revision": 7,
		"observed_input_seq": 9,
		"ledger_worker_ready": true,
		"lease_owner": null,
		"updated_at": now(),
		"context": crate::context::Context::default(),
		"pending": crate::run_state::encode(&state, &RecoveryState::default()).unwrap()
	}))
	.unwrap()
}

#[test]
fn a_settle_wait_names_its_own_request_even_under_a_pause() {
	let request_id = Uuid::from_u128(0x5e);
	let mut run = paused_raw().decode().unwrap();
	run.state = RunState::Waiting(Box::new(WaitingState::Settle {
		request_id,
		resume: ResumeState::Ready(Default::default()),
	}));
	assert_eq!(
		run.activity(Some(PauseOwner::Intervention {
			kind: intervention::Kind::ManualPause,
		}))
		.unwrap(),
		RunActivity::Suspended(WaitResolver::CardSettle {
			request_id: Some(request_id),
		})
	);
}

#[test]
fn terminal_after_pause_needs_no_owner() {
	let mut run = paused_raw().decode().unwrap();
	run.state = RunState::Completed(TerminalState {});
	assert_eq!(
		run.activity(None).unwrap(),
		RunActivity::Terminal {
			phase: RunPhase::Completed
		}
	);
}

#[test]
fn deletion_supersedes_open_intervention() {
	let mut raw = paused_raw();
	let deletion_id = Uuid::from_u128(75);
	raw.pending["tenant_deletion"] = serde_json::json!(deletion_id);
	let (_, _, deletion) = crate::run_state::decode_with_deletion(raw.phase, raw.pending).unwrap();
	assert_eq!(
		PauseOwner::from_persisted(deletion, Some(intervention::Kind::ManualPause)),
		Some(PauseOwner::TenantDeletion { deletion_id })
	);
}

#[test]
fn resume_clears_egress_stop_even_without_other_recovery() {
	let mut raw = paused_raw();
	let original = raw.pending.clone();
	raw.pending["recovery"]["egress_budget_paused"] = true.into();
	assert!(raw.decode().unwrap().recovery.egress_budget_paused);
	assert_eq!(raw.resumed_pending(None).unwrap(), Some(original));
}

#[test]
fn cancelled_failure_delivery_is_claimable_immediately() {
	let wake_at = now() + Duration::seconds(5);
	let first = WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at,
		last_delivery_error: None,
	};
	assert_eq!(
		RunActivity::derive(
			&RunState::Waiting(Box::new(first)),
			&RecoveryState::default(),
			RunControlState::Cancelled,
			None
		),
		RunActivity::Runnable
	);
	let retried = WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at,
		last_delivery_error: Some("Home unavailable".into()),
	};
	assert_eq!(
		RunActivity::derive(
			&RunState::Waiting(Box::new(retried)),
			&RecoveryState::default(),
			RunControlState::Cancelled,
			None
		),
		RunActivity::Suspended(WaitResolver::Timer {
			wake_at,
			timer: TimerWaitKind::FailureDelivery(FailureTarget::Failed),
		})
	);
}

#[test]
fn only_a_registered_duty_observation_turns_a_task_wait_into_its_own_proof() {
	let observation = Uuid::from_u128(0x0b5);
	let watch = WaitResolver::ActivationWatch {
		wake_at: now(),
		watch: ActivationWatchKind::TaskWait {
			cursor: 42,
			team_wait: false,
		},
	};
	assert_eq!(
		watch.summary(),
		WaitResolverSummary::ActivationWatch {
			wake_at: now(),
			team_wait: false
		}
	);
	let observed = watch.observing_duty(observation);
	assert_eq!(
		observed,
		WaitResolver::ActivationWatch {
			wake_at: now(),
			watch: ActivationWatchKind::DutyObservation {
				observation,
				cursor: 42
			},
		}
	);
	assert_eq!(
		observed.summary(),
		WaitResolverSummary::DutyObservation { wake_at: now() }
	);
	assert!(!observed.requires_decision());
	// Plan dependencies and other resolvers are no Duty observation.
	for other in [
		WaitResolver::ActivationWatch {
			wake_at: now(),
			watch: ActivationWatchKind::Dependencies,
		},
		WaitResolver::CardSettle { request_id: None },
	] {
		assert_eq!(other.clone().observing_duty(observation), other);
	}
	// No persisted waiting state maps to a Duty observation on its own.
	for wait in all_waiting_states(now()) {
		for team_wait in [false, true] {
			assert!(
				!matches!(
					WaitResolver::from_waiting(&wait, team_wait),
					WaitResolver::ActivationWatch {
						watch: ActivationWatchKind::DutyObservation { .. },
						..
					}
				),
				"{wait:?}"
			);
		}
	}
}

#[test]
fn conductor_request_resolvers_are_content_free_and_only_a_decision_needs_one() {
	let request_id = crate::conductor_request::ConductorRequestId::mint(Uuid::from_u128(1), "q");
	let awaiting = WaitResolver::AwaitingConductorDecision { request_id };
	let pending = WaitResolver::PendingConductorDelivery { request_id };
	assert!(awaiting.requires_decision());
	assert!(!pending.requires_decision());
	assert_eq!(
		awaiting.summary(),
		WaitResolverSummary::AwaitingConductorDecision
	);
	assert_eq!(
		pending.summary(),
		WaitResolverSummary::PendingConductorDelivery
	);
	let wire = serde_json::to_value(awaiting.summary()).unwrap();
	assert!(
		!wire.to_string().contains(&request_id.to_string()),
		"{wire}"
	);
	assert_eq!(
		serde_json::from_value::<WaitResolver>(serde_json::to_value(&pending).unwrap()).unwrap(),
		pending
	);
}
