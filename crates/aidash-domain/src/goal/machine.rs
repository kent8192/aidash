//! Pure logical state machine for unified Goal judgment (ADR 0238).

use super::{
	Verdict,
	budget::{HumanRequestId, NotYetBudget, NotYetExhaustion, NotYetLimits, NotYetOutcome},
	evidence::{
		EvidenceObservation, EvidencePrerequisiteRef, JudgmentValidityFingerprint,
		ProgressEvidenceFingerprint, UnverifiableCause,
	},
	settlement::{
		DEFAULT_MAX_PARSE_ATTEMPTS, JudgmentSubject, LogicalJudgmentKey, ProviderFailureKind,
		RecordedVerdict, SettlementDirective, SettlementObservation, reconcile_settlement,
	},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Typed cause explaining why a Goal judgment entered Hold.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HoldCause {
	AuthorityRevoked,
	LayerUnsaved,
	LayerOutcomeLost,
	MissingRecoveryOwner,
	CapabilityMismatch,
	ContextOverflow,
	SettlementAmbiguous,
	JudgeFailureLimitReached,
}

impl From<UnverifiableCause> for HoldCause {
	fn from(cause: UnverifiableCause) -> Self {
		match cause {
			UnverifiableCause::AuthorityRevoked => Self::AuthorityRevoked,
			UnverifiableCause::LayerUnsaved => Self::LayerUnsaved,
			UnverifiableCause::LayerOutcomeLost => Self::LayerOutcomeLost,
			UnverifiableCause::MissingRecoveryOwner => Self::MissingRecoveryOwner,
			UnverifiableCause::CapabilityMismatch => Self::CapabilityMismatch,
			UnverifiableCause::ContextOverflow => Self::ContextOverflow,
		}
	}
}

/// Aggregate that owns recovery for a Judgment Hold (no bare string resolvers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "owner", rename_all = "snake_case")]
pub enum RecoveryOwner {
	RunIntervention { run_id: Uuid },
	ItemJournalHold { cause: HoldCause },
	HumanRequest { request_id: HumanRequestId },
}

/// Execution mode determining exhaustion routing and Fold requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentMode {
	Standalone,
	WorkQueueItem,
}

/// Static policy parameters for [`GoalJudgmentMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JudgmentPolicy {
	pub mode: JudgmentMode,
	pub max_parse_attempts: u8,
	pub budget_limits: NotYetLimits,
}

impl JudgmentPolicy {
	pub const fn standalone() -> Self {
		Self {
			mode: JudgmentMode::Standalone,
			max_parse_attempts: DEFAULT_MAX_PARSE_ATTEMPTS,
			budget_limits: NotYetLimits::STANDALONE,
		}
	}

	pub const fn work_queue_item() -> Self {
		Self {
			mode: JudgmentMode::WorkQueueItem,
			max_parse_attempts: DEFAULT_MAX_PARSE_ATTEMPTS,
			budget_limits: NotYetLimits::WORK_QUEUE,
		}
	}
}

/// Logical outcome emitted once a judgment key settles.
/// For Work Queue items, `Met { requires_fold: true }` authorizes entry to Fold
/// and never marks item completion before Fold succeeds (ADR 0209).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "terminal", rename_all = "snake_case")]
pub enum TerminalJudgment {
	Met {
		requires_fold: bool,
	},
	Reopen {
		reason: String,
		#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
		targets: BTreeSet<String>,
	},
	Failed {
		reason: String,
	},
	Impossible {
		reason: String,
	},
}

/// Pure logical state of one Goal judgment cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JudgmentState {
	PendingEvidence {
		key: LogicalJudgmentKey,
	},
	EvidenceWait {
		key: LogicalJudgmentKey,
		prerequisite: EvidencePrerequisiteRef,
	},
	AwaitingSettlement {
		key: LogicalJudgmentKey,
	},
	VerdictReady {
		key: LogicalJudgmentKey,
		verdict: RecordedVerdict,
	},
	PostVerdictEvidenceWait {
		key: LogicalJudgmentKey,
		verdict: RecordedVerdict,
		prerequisite: EvidencePrerequisiteRef,
	},
	Hold {
		key: LogicalJudgmentKey,
		cause: HoldCause,
		owner: RecoveryOwner,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		preserved_verdict: Option<RecordedVerdict>,
	},
	AwaitingHuman {
		key: LogicalJudgmentKey,
		reason: NotYetExhaustion,
	},
	Invalidated {
		key: LogicalJudgmentKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		new_validity: Option<JudgmentValidityFingerprint>,
		retain_cost: bool,
	},
	Settled {
		key: LogicalJudgmentKey,
		outcome: TerminalJudgment,
	},
}

impl JudgmentState {
	pub const fn key(&self) -> &LogicalJudgmentKey {
		match self {
			Self::PendingEvidence { key }
			| Self::EvidenceWait { key, .. }
			| Self::AwaitingSettlement { key }
			| Self::VerdictReady { key, .. }
			| Self::PostVerdictEvidenceWait { key, .. }
			| Self::Hold { key, .. }
			| Self::AwaitingHuman { key, .. }
			| Self::Invalidated { key, .. }
			| Self::Settled { key, .. } => key,
		}
	}
}

/// Events accepted by [`GoalJudgmentMachine::transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgmentEvent {
	EvidenceObserved(EvidenceObservation),
	SettlementObserved(SettlementObservation),
	/// Evaluator sweep rediscovery signaling an awaited prerequisite settled.
	PrerequisiteSettled,
	Cancelled {
		new_validity: Option<JudgmentValidityFingerprint>,
	},
	ApplyVerdict {
		progress: ProgressEvidenceFingerprint,
	},
	HumanAnswered {
		request_id: HumanRequestId,
	},
	Reevaluate {
		new_key: LogicalJudgmentKey,
	},
}

/// Directive returned to the owning aggregate (Run FSM, Subnode Journal, or Card Writer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgmentDecision {
	NoOp,
	WaitForPrerequisite {
		prerequisite: EvidencePrerequisiteRef,
		post_verdict: bool,
	},
	CheckSettlement,
	AuthorizeDispatch {
		next_attempt_index: u8,
	},
	RetryParse {
		next_attempt_index: u8,
		detail: String,
	},
	RetryProviderFailure {
		next_attempt_index: u8,
		kind: ProviderFailureKind,
	},
	ApplyRecordedVerdict {
		verdict: RecordedVerdict,
	},
	EnterHold {
		cause: HoldCause,
		owner: RecoveryOwner,
	},
	InvalidateVerdict {
		retain_cost: bool,
		consume_round: bool,
		new_validity: Option<JudgmentValidityFingerprint>,
	},
	RequestHumanPause {
		reason: NotYetExhaustion,
		key: LogicalJudgmentKey,
	},
	Settle {
		outcome: TerminalJudgment,
	},
}

/// Combined next state and logical directive returned by [`GoalJudgmentMachine::transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgmentTransition {
	pub state: JudgmentState,
	pub decision: JudgmentDecision,
}

/// Pure, side-effect-free Goal judgment state machine.
pub struct GoalJudgmentMachine;

impl GoalJudgmentMachine {
	pub fn start(key: LogicalJudgmentKey) -> JudgmentState {
		JudgmentState::PendingEvidence { key }
	}

	pub fn transition(
		policy: JudgmentPolicy,
		state: &JudgmentState,
		budget: &mut NotYetBudget,
		event: JudgmentEvent,
	) -> JudgmentTransition {
		match event {
			JudgmentEvent::Reevaluate { new_key } => {
				return handle_reevaluate(state, budget, new_key);
			}
			JudgmentEvent::Cancelled { new_validity } => {
				return if matches!(
					state,
					JudgmentState::Settled { .. } | JudgmentState::Invalidated { .. }
				) {
					noop(state)
				} else {
					invalidate(state.key().clone(), new_validity)
				};
			}
			_ => {}
		}

		match state {
			JudgmentState::PendingEvidence { key } => {
				handle_pending_evidence(policy, key, budget, event)
			}
			JudgmentState::EvidenceWait { key, prerequisite } => {
				handle_evidence_wait(policy, key, prerequisite, budget, event)
			}
			JudgmentState::AwaitingSettlement { key } => {
				handle_awaiting_settlement(policy, key, budget, event)
			}
			JudgmentState::VerdictReady { key, verdict } => {
				handle_verdict_ready(policy, key, verdict, budget, event)
			}
			JudgmentState::PostVerdictEvidenceWait {
				key,
				verdict,
				prerequisite,
			} => handle_post_verdict_wait(policy, key, verdict, prerequisite, budget, event),
			JudgmentState::Hold { key, owner, .. } => match event {
				JudgmentEvent::HumanAnswered { request_id }
					if matches!(
						owner,
						RecoveryOwner::HumanRequest {
							request_id: expected
						} if *expected == request_id
					) =>
				{
					if budget.resume_after_human_answer(request_id) {
						JudgmentTransition {
							state: JudgmentState::PendingEvidence { key: key.clone() },
							decision: JudgmentDecision::NoOp,
						}
					} else {
						noop(state)
					}
				}
				_ => noop(state),
			},
			JudgmentState::AwaitingHuman { key, .. } => match event {
				JudgmentEvent::HumanAnswered { request_id } => {
					if budget.resume_after_human_answer(request_id) {
						JudgmentTransition {
							state: JudgmentState::PendingEvidence { key: key.clone() },
							decision: JudgmentDecision::NoOp,
						}
					} else {
						noop(state)
					}
				}
				_ => noop(state),
			},
			JudgmentState::Invalidated { .. } | JudgmentState::Settled { .. } => noop(state),
		}
	}
}

fn handle_reevaluate(
	state: &JudgmentState,
	budget: &mut NotYetBudget,
	new_key: LogicalJudgmentKey,
) -> JudgmentTransition {
	let same_key = new_key.canonical_digest() == state.key().canonical_digest();
	if same_key && !matches!(state, JudgmentState::Invalidated { .. }) {
		return noop(state);
	}
	if new_key.goal_revision < budget.goal_revision() {
		return noop(state);
	}
	if new_key.goal_revision > budget.goal_revision() {
		let _ = budget.advance_goal_revision(new_key.goal_revision);
	}
	JudgmentTransition {
		state: JudgmentState::PendingEvidence { key: new_key },
		decision: JudgmentDecision::NoOp,
	}
}

fn handle_pending_evidence(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	let current = JudgmentState::PendingEvidence { key: key.clone() };
	match event {
		JudgmentEvent::EvidenceObserved(obs) => {
			apply_evidence_before_verdict(policy, &current, key, budget, obs)
		}
		_ => noop(&current),
	}
}

fn handle_evidence_wait(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	prerequisite: &EvidencePrerequisiteRef,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	let current = JudgmentState::EvidenceWait {
		key: key.clone(),
		prerequisite: prerequisite.clone(),
	};
	match event {
		JudgmentEvent::PrerequisiteSettled => JudgmentTransition {
			state: JudgmentState::PendingEvidence { key: key.clone() },
			decision: JudgmentDecision::NoOp,
		},
		JudgmentEvent::EvidenceObserved(obs) => {
			apply_evidence_before_verdict(policy, &current, key, budget, obs)
		}
		// Preserve a receipt that settles while waiting for an upstream prerequisite.
		JudgmentEvent::SettlementObserved(SettlementObservation::VerdictRecorded(verdict)) => {
			if verdict.validity != key.validity {
				invalidate(key.clone(), Some(verdict.validity))
			} else {
				JudgmentTransition {
					state: JudgmentState::PostVerdictEvidenceWait {
						key: key.clone(),
						verdict,
						prerequisite: prerequisite.clone(),
					},
					decision: JudgmentDecision::NoOp,
				}
			}
		}
		_ => noop(&current),
	}
}

fn apply_evidence_before_verdict(
	policy: JudgmentPolicy,
	current: &JudgmentState,
	key: &LogicalJudgmentKey,
	budget: &mut NotYetBudget,
	obs: EvidenceObservation,
) -> JudgmentTransition {
	match obs {
		EvidenceObservation::PrerequisiteInProgress(prerequisite) => JudgmentTransition {
			state: JudgmentState::EvidenceWait {
				key: key.clone(),
				prerequisite: prerequisite.clone(),
			},
			decision: JudgmentDecision::WaitForPrerequisite {
				prerequisite,
				post_verdict: false,
			},
		},
		EvidenceObservation::ConfirmedOutputGap { reason, targets } => {
			let progress = ProgressEvidenceFingerprint::for_confirmed_output_gap(&reason, &targets);
			apply_not_yet(policy, current, budget, key, progress, reason, targets)
		}
		EvidenceObservation::ConfirmedIrrecoverableInput { reason } => {
			let outcome = TerminalJudgment::Impossible { reason };
			JudgmentTransition {
				state: JudgmentState::Settled {
					key: key.clone(),
					outcome: outcome.clone(),
				},
				decision: JudgmentDecision::Settle { outcome },
			}
		}
		EvidenceObservation::Unverifiable(cause) => enter_hold(key.clone(), cause.into(), None),
		EvidenceObservation::VersionChanged { new_validity } => {
			invalidate(key.clone(), Some(new_validity))
		}
		EvidenceObservation::Ready { validity, .. } => {
			if validity != key.validity {
				invalidate(key.clone(), Some(validity))
			} else {
				JudgmentTransition {
					state: JudgmentState::AwaitingSettlement { key: key.clone() },
					decision: JudgmentDecision::CheckSettlement,
				}
			}
		}
	}
}

fn handle_awaiting_settlement(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	match event {
		JudgmentEvent::SettlementObserved(obs) => {
			if let SettlementObservation::VerdictRecorded(verdict) = &obs
				&& verdict.validity != key.validity
			{
				return invalidate(key.clone(), Some(verdict.validity.clone()));
			}
			match reconcile_settlement(&obs, policy.max_parse_attempts) {
				SettlementDirective::AuthorizeDispatch { next_attempt_index } => {
					JudgmentTransition {
						state: JudgmentState::AwaitingSettlement { key: key.clone() },
						decision: JudgmentDecision::AuthorizeDispatch { next_attempt_index },
					}
				}
				SettlementDirective::RequireIntervention { .. } => {
					enter_hold(key.clone(), HoldCause::SettlementAmbiguous, None)
				}
				SettlementDirective::RetryParse {
					next_attempt_index,
					detail,
				} => JudgmentTransition {
					state: JudgmentState::AwaitingSettlement { key: key.clone() },
					decision: JudgmentDecision::RetryParse {
						next_attempt_index,
						detail,
					},
				},
				SettlementDirective::RetryProviderFailure {
					next_attempt_index,
					kind,
				} => JudgmentTransition {
					state: JudgmentState::AwaitingSettlement { key: key.clone() },
					decision: JudgmentDecision::RetryProviderFailure {
						next_attempt_index,
						kind,
					},
				},
				SettlementDirective::HoldForContextOverflow { .. } => {
					enter_hold(key.clone(), HoldCause::ContextOverflow, None)
				}
				SettlementDirective::FailJudgment { reason, .. } => {
					let outcome = TerminalJudgment::Failed { reason };
					JudgmentTransition {
						state: JudgmentState::Settled {
							key: key.clone(),
							outcome: outcome.clone(),
						},
						decision: JudgmentDecision::Settle { outcome },
					}
				}
				SettlementDirective::ApplyRecorded(verdict) => JudgmentTransition {
					state: JudgmentState::VerdictReady {
						key: key.clone(),
						verdict: verdict.clone(),
					},
					decision: JudgmentDecision::ApplyRecordedVerdict { verdict },
				},
			}
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged { new_validity }) => {
			invalidate(key.clone(), Some(new_validity))
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(cause)) => {
			enter_hold(key.clone(), cause.into(), None)
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			prerequisite,
		)) => JudgmentTransition {
			state: JudgmentState::EvidenceWait {
				key: key.clone(),
				prerequisite: prerequisite.clone(),
			},
			decision: JudgmentDecision::WaitForPrerequisite {
				prerequisite,
				post_verdict: false,
			},
		},
		_ => noop(&JudgmentState::AwaitingSettlement { key: key.clone() }),
	}
}

fn handle_verdict_ready(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	verdict: &RecordedVerdict,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	let current = JudgmentState::VerdictReady {
		key: key.clone(),
		verdict: verdict.clone(),
	};
	match event {
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			prerequisite,
		)) => JudgmentTransition {
			state: JudgmentState::PostVerdictEvidenceWait {
				key: key.clone(),
				verdict: verdict.clone(),
				prerequisite: prerequisite.clone(),
			},
			decision: JudgmentDecision::WaitForPrerequisite {
				prerequisite,
				post_verdict: true,
			},
		},
		JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged { new_validity }) => {
			invalidate(key.clone(), Some(new_validity))
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(cause)) => {
			enter_hold(key.clone(), cause.into(), Some(verdict.clone()))
		}
		JudgmentEvent::SettlementObserved(SettlementObservation::VerdictRecorded(dup)) => {
			if dup.validity != key.validity {
				invalidate(key.clone(), Some(dup.validity))
			} else {
				noop(&current)
			}
		}
		JudgmentEvent::ApplyVerdict { progress } => {
			apply_recorded_verdict(policy, &current, key, verdict, budget, progress)
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready { validity, progress }) => {
			if validity != key.validity {
				invalidate(key.clone(), Some(validity))
			} else {
				apply_recorded_verdict(policy, &current, key, verdict, budget, progress)
			}
		}
		_ => noop(&current),
	}
}

fn handle_post_verdict_wait(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	verdict: &RecordedVerdict,
	prerequisite: &EvidencePrerequisiteRef,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	let current = JudgmentState::PostVerdictEvidenceWait {
		key: key.clone(),
		verdict: verdict.clone(),
		prerequisite: prerequisite.clone(),
	};
	match event {
		JudgmentEvent::PrerequisiteSettled => JudgmentTransition {
			state: JudgmentState::VerdictReady {
				key: key.clone(),
				verdict: verdict.clone(),
			},
			decision: JudgmentDecision::ApplyRecordedVerdict {
				verdict: verdict.clone(),
			},
		},
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(next)) => {
			JudgmentTransition {
				state: JudgmentState::PostVerdictEvidenceWait {
					key: key.clone(),
					verdict: verdict.clone(),
					prerequisite: next.clone(),
				},
				decision: JudgmentDecision::WaitForPrerequisite {
					prerequisite: next,
					post_verdict: true,
				},
			}
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready { validity, progress }) => {
			if validity != key.validity {
				invalidate(key.clone(), Some(validity))
			} else {
				apply_recorded_verdict(policy, &current, key, verdict, budget, progress)
			}
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged { new_validity }) => {
			invalidate(key.clone(), Some(new_validity))
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(cause)) => {
			enter_hold(key.clone(), cause.into(), Some(verdict.clone()))
		}
		JudgmentEvent::SettlementObserved(SettlementObservation::VerdictRecorded(dup)) => {
			if dup.validity != key.validity {
				invalidate(key.clone(), Some(dup.validity))
			} else {
				noop(&current)
			}
		}
		_ => noop(&current),
	}
}

fn apply_recorded_verdict(
	policy: JudgmentPolicy,
	current: &JudgmentState,
	key: &LogicalJudgmentKey,
	verdict: &RecordedVerdict,
	budget: &mut NotYetBudget,
	progress: ProgressEvidenceFingerprint,
) -> JudgmentTransition {
	if verdict.validity != key.validity {
		return invalidate(key.clone(), Some(verdict.validity.clone()));
	}
	match verdict.judgment.verdict {
		Verdict::Met => {
			let outcome = TerminalJudgment::Met {
				requires_fold: policy.mode == JudgmentMode::WorkQueueItem,
			};
			JudgmentTransition {
				state: JudgmentState::Settled {
					key: key.clone(),
					outcome: outcome.clone(),
				},
				decision: JudgmentDecision::Settle { outcome },
			}
		}
		Verdict::Impossible => {
			let outcome = TerminalJudgment::Impossible {
				reason: verdict.judgment.reason.clone(),
			};
			JudgmentTransition {
				state: JudgmentState::Settled {
					key: key.clone(),
					outcome: outcome.clone(),
				},
				decision: JudgmentDecision::Settle { outcome },
			}
		}
		Verdict::NotYet => apply_not_yet(
			policy,
			current,
			budget,
			key,
			progress,
			verdict.judgment.reason.clone(),
			verdict.targets.clone(),
		),
	}
}

fn apply_not_yet(
	policy: JudgmentPolicy,
	current: &JudgmentState,
	budget: &mut NotYetBudget,
	key: &LogicalJudgmentKey,
	progress: ProgressEvidenceFingerprint,
	reason: String,
	targets: BTreeSet<String>,
) -> JudgmentTransition {
	match budget.record_not_yet(key, progress) {
		Ok(NotYetOutcome::Continue { .. }) => {
			let outcome = TerminalJudgment::Reopen { reason, targets };
			JudgmentTransition {
				state: JudgmentState::Settled {
					key: key.clone(),
					outcome: outcome.clone(),
				},
				decision: JudgmentDecision::Settle { outcome },
			}
		}
		Ok(NotYetOutcome::DuplicateIgnored) => noop(current),
		Ok(NotYetOutcome::Exhausted { reason: exhausted }) => match policy.mode {
			JudgmentMode::Standalone => JudgmentTransition {
				state: JudgmentState::AwaitingHuman {
					key: key.clone(),
					reason: exhausted,
				},
				decision: JudgmentDecision::RequestHumanPause {
					reason: exhausted,
					key: key.clone(),
				},
			},
			JudgmentMode::WorkQueueItem => {
				let outcome = TerminalJudgment::Failed {
					reason: format!(
						"Work queue item exhausted not_yet budget ({exhausted:?}): {reason}"
					),
				};
				JudgmentTransition {
					state: JudgmentState::Settled {
						key: key.clone(),
						outcome: outcome.clone(),
					},
					decision: JudgmentDecision::Settle { outcome },
				}
			}
		},
		Err(_) => invalidate(key.clone(), None),
	}
}

fn enter_hold(
	key: LogicalJudgmentKey,
	cause: HoldCause,
	preserved_verdict: Option<RecordedVerdict>,
) -> JudgmentTransition {
	let owner = match &key.subject {
		JudgmentSubject::StandaloneRun { run_id } => {
			RecoveryOwner::RunIntervention { run_id: *run_id }
		}
		JudgmentSubject::WorkQueueItem { .. } => RecoveryOwner::ItemJournalHold { cause },
	};
	JudgmentTransition {
		state: JudgmentState::Hold {
			key,
			cause,
			owner: owner.clone(),
			preserved_verdict,
		},
		decision: JudgmentDecision::EnterHold { cause, owner },
	}
}

fn invalidate(
	key: LogicalJudgmentKey,
	new_validity: Option<JudgmentValidityFingerprint>,
) -> JudgmentTransition {
	JudgmentTransition {
		state: JudgmentState::Invalidated {
			key,
			new_validity: new_validity.clone(),
			retain_cost: true,
		},
		decision: JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			new_validity,
		},
	}
}

fn noop(state: &JudgmentState) -> JudgmentTransition {
	JudgmentTransition {
		state: state.clone(),
		decision: JudgmentDecision::NoOp,
	}
}
