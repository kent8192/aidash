//! Pure logical state machine for unified Goal judgment (ADR 0238).

use super::{
	Verdict,
	budget::{
		BudgetMode, HumanRequestId, NotYetBudget, NotYetExhaustion, NotYetLimits, NotYetOutcome,
	},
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
	SettlementAmbiguous {
		attempt_index: u8,
	},
	/// Settlement remained in-flight when authority was revoked: auto-resend
	/// stays forbidden while awaiting billing settlement, and any late verdict
	/// for this key is invalidated rather than adopted (ADR 0238 §2).
	SettlementAmbiguousRevoked {
		attempt_index: u8,
	},
	JudgeFailureLimitReached,
	NoDistinctJudgeFamily,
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
		#[serde(default, skip_serializing_if = "Option::is_none")]
		expected_attempt: Option<u8>,
	},
	EvidenceWait {
		key: LogicalJudgmentKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		expected_attempt: Option<u8>,
		prerequisite: EvidencePrerequisiteRef,
	},
	AwaitingSettlement {
		key: LogicalJudgmentKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		expected_attempt: Option<u8>,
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
		#[serde(default, skip_serializing_if = "Option::is_none")]
		expected_attempt: Option<u8>,
		cause: HoldCause,
		owner: RecoveryOwner,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		preserved_verdict: Option<RecordedVerdict>,
	},
	AwaitingHuman {
		request_id: Option<HumanRequestId>,
		key: LogicalJudgmentKey,
		reason: NotYetExhaustion,
	},
	Invalidated {
		key: LogicalJudgmentKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		new_validity: Option<JudgmentValidityFingerprint>,
		retain_cost: bool,
	},
	Cancelled {
		key: LogicalJudgmentKey,
	},
	Settled {
		receipt_attempt: Option<u8>,
		key: LogicalJudgmentKey,
		outcome: TerminalJudgment,
	},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptId {
	pub key: LogicalJudgmentKey,
	pub attempt_index: u8,
}

/// A durable adoption reported by the owning aggregate after commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommittedAdoption {
	Run(ReceiptId),
	FoldedItem(ReceiptId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptedCompletion(ReceiptId);

impl AdoptedCompletion {
	pub fn receipt(&self) -> &ReceiptId {
		&self.0
	}
}

impl JudgmentState {
	fn expected_attempt(&self) -> Option<u8> {
		match self {
			Self::PendingEvidence {
				expected_attempt, ..
			}
			| Self::EvidenceWait {
				expected_attempt, ..
			}
			| Self::AwaitingSettlement {
				expected_attempt, ..
			}
			| Self::Hold {
				expected_attempt, ..
			} => *expected_attempt,
			_ => None,
		}
	}

	pub fn completion(&self, adoption: &CommittedAdoption) -> Option<AdoptedCompletion> {
		let Self::Settled {
			key,
			outcome: TerminalJudgment::Met { requires_fold },
			receipt_attempt: Some(attempt),
		} = self
		else {
			return None;
		};
		let receipt = match (&key.subject, adoption) {
			(JudgmentSubject::StandaloneRun { .. }, CommittedAdoption::Run(id))
				if !requires_fold =>
			{
				id
			}
			(JudgmentSubject::WorkQueueItem { .. }, CommittedAdoption::FoldedItem(id))
				if *requires_fold =>
			{
				id
			}
			_ => return None,
		};
		(receipt.key == *key && receipt.attempt_index == *attempt)
			.then(|| AdoptedCompletion(receipt.clone()))
	}

	pub const fn key(&self) -> &LogicalJudgmentKey {
		match self {
			Self::PendingEvidence { key, .. }
			| Self::EvidenceWait { key, .. }
			| Self::AwaitingSettlement { key, .. }
			| Self::VerdictReady { key, .. }
			| Self::PostVerdictEvidenceWait { key, .. }
			| Self::Hold { key, .. }
			| Self::AwaitingHuman { key, .. }
			| Self::Invalidated { key, .. }
			| Self::Cancelled { key }
			| Self::Settled { key, .. } => key,
		}
	}
}

/// Events accepted by [`GoalJudgmentMachine::transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgmentEvent {
	EvidenceObserved(EvidenceObservation),
	/// The key identifies the durable lookup, including proofs of absence.
	SettlementObserved(LogicalJudgmentKey, SettlementObservation),
	/// Evaluator sweep rediscovery signaling an awaited prerequisite settled.
	PrerequisiteSettled,
	Cancelled {
		new_validity: Option<JudgmentValidityFingerprint>,
	},
	HumanRequestOpened {
		key: LogicalJudgmentKey,
		request_id: HumanRequestId,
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
	RecheckEvidence {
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
		receipt: Option<ReceiptId>,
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
		JudgmentState::PendingEvidence {
			key,
			expected_attempt: None,
		}
	}

	pub fn transition(
		policy: JudgmentPolicy,
		state: &JudgmentState,
		budget: &mut NotYetBudget,
		event: JudgmentEvent,
	) -> JudgmentTransition {
		if let JudgmentEvent::SettlementObserved(lookup_key, observation) = &event {
			if lookup_key != state.key()
				|| state
					.expected_attempt()
					.is_some_and(|expected| observation.attempt_index() != Some(expected))
			{
				return noop(state);
			}
			if let SettlementObservation::VerdictRecorded(receipt) = observation
				&& (receipt.key.subject != lookup_key.subject
					|| receipt.key.response_epoch != lookup_key.response_epoch
					|| receipt.key.goal_revision != lookup_key.goal_revision)
			{
				return noop(state);
			}
		}
		if matches!(state, JudgmentState::Cancelled { .. }) {
			return noop(state);
		}
		let coherent = matches!(
			(&state.key().subject, policy.mode, budget.mode()),
			(
				JudgmentSubject::StandaloneRun { .. },
				JudgmentMode::Standalone,
				BudgetMode::Standalone
			) | (
				JudgmentSubject::WorkQueueItem { .. },
				JudgmentMode::WorkQueueItem,
				BudgetMode::WorkQueueItem
			)
		);
		if !coherent || policy.budget_limits != budget.limits() {
			return noop(state);
		}
		match event {
			JudgmentEvent::Reevaluate { new_key } => {
				return handle_reevaluate(state, budget, new_key);
			}
			JudgmentEvent::Cancelled { new_validity } => {
				return if matches!(state, JudgmentState::Settled { .. }) {
					noop(state)
				} else {
					JudgmentTransition {
						state: JudgmentState::Cancelled {
							key: state.key().clone(),
						},
						..invalidate(state.key().clone(), new_validity)
					}
				};
			}
			_ => {}
		}

		match state {
			JudgmentState::PendingEvidence { key, .. } => {
				handle_pending_evidence(policy, key, budget, event, state)
			}
			JudgmentState::EvidenceWait {
				key, prerequisite, ..
			} => handle_evidence_wait(policy, key, prerequisite, budget, event, state),
			JudgmentState::AwaitingSettlement { key, .. } => {
				handle_awaiting_settlement(policy, key, budget, event, state)
			}
			JudgmentState::VerdictReady { key, verdict } => {
				handle_verdict_ready(policy, key, verdict, budget, event)
			}
			JudgmentState::PostVerdictEvidenceWait {
				key,
				verdict,
				prerequisite,
			} => handle_post_verdict_wait(policy, key, verdict, prerequisite, budget, event),
			JudgmentState::Hold {
				key,
				cause: HoldCause::SettlementAmbiguous { attempt_index },
				..
			} => match &event {
				JudgmentEvent::SettlementObserved(_, observation)
					if observation.attempt_index() == Some(*attempt_index)
						&& !matches!(
							observation,
							SettlementObservation::InFlightUnknown { .. }
						) =>
				{
					handle_awaiting_settlement(policy, key, budget, event, state)
				}
				// Authority revocation during an ambiguous settlement keeps
				// auto-resend forbidden, but permanently records revocation so
				// a late verdict for this attempt can only reconcile billing
				// and invalidate, never be adopted (ADR 0238 §2).
				JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
					UnverifiableCause::AuthorityRevoked,
				)) => enter_hold(
					key.clone(),
					HoldCause::SettlementAmbiguousRevoked {
						attempt_index: *attempt_index,
					},
					None,
					Some(*attempt_index),
				),
				_ => noop(state),
			},
			JudgmentState::Hold {
				key,
				cause: HoldCause::SettlementAmbiguousRevoked { attempt_index },
				..
			} => match &event {
				JudgmentEvent::SettlementObserved(_, observation)
					if observation.attempt_index() == Some(*attempt_index)
						&& !matches!(
							observation,
							SettlementObservation::InFlightUnknown { .. }
						) =>
				{
					invalidate(key.clone(), None)
				}
				_ => noop(state),
			},
			JudgmentState::AwaitingHuman {
				key,
				reason,
				request_id: expected,
			} if key.goal_revision == budget.goal_revision() => match event {
				JudgmentEvent::HumanRequestOpened {
					key: for_key,
					request_id,
				} if expected.is_none() && for_key == *key && !budget.answered(request_id) => {
					JudgmentTransition {
						state: JudgmentState::AwaitingHuman {
							key: key.clone(),
							reason: *reason,
							request_id: Some(request_id),
						},
						decision: JudgmentDecision::NoOp,
					}
				}
				JudgmentEvent::HumanAnswered { request_id } if *expected == Some(request_id) => {
					let Some(response_epoch) = key.response_epoch.checked_add(1) else {
						return noop(state);
					};
					if !budget.resume_after_human_answer(request_id) {
						return noop(state);
					}
					JudgmentTransition {
						state: Self::start(LogicalJudgmentKey {
							response_epoch,
							..key.clone()
						}),
						decision: JudgmentDecision::NoOp,
					}
				}
				_ => noop(state),
			},
			JudgmentState::Hold {
				key,
				cause,
				expected_attempt,
				..
			} => match event {
				// Authority revocation while already in a recoverable Hold
				// discards any preserved verdict so later Reevaluate cannot
				// recheck or adopt a pre-revocation verdict (ADR 0238 §2).
				JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
					UnverifiableCause::AuthorityRevoked,
				)) if !matches!(
					cause,
					HoldCause::SettlementAmbiguous { .. }
						| HoldCause::SettlementAmbiguousRevoked { .. }
				) =>
				{
					enter_hold(
						key.clone(),
						HoldCause::AuthorityRevoked,
						None,
						*expected_attempt,
					)
				}
				_ => noop(state),
			},
			JudgmentState::AwaitingHuman { .. }
			| JudgmentState::Cancelled { .. }
			| JudgmentState::Invalidated { .. }
			| JudgmentState::Settled { .. } => noop(state),
		}
	}
}

fn handle_reevaluate(
	state: &JudgmentState,
	budget: &mut NotYetBudget,
	new_key: LogicalJudgmentKey,
) -> JudgmentTransition {
	let current = state.key();
	if new_key.goal_revision < current.goal_revision
		|| new_key.goal_revision < budget.goal_revision()
	{
		return noop(state);
	}
	let same_owner = match (&current.subject, &new_key.subject) {
		(
			JudgmentSubject::StandaloneRun { run_id: a },
			JudgmentSubject::StandaloneRun { run_id: b },
		) => a == b,
		(
			JudgmentSubject::WorkQueueItem {
				item_task_id: a,
				item_attempt: aa,
				judge_generation: ga,
			},
			JudgmentSubject::WorkQueueItem {
				item_task_id: b,
				item_attempt: ab,
				judge_generation: gb,
			},
		) => a == b && (ab, gb) >= (aa, ga),
		_ => false,
	};
	if !same_owner
		|| (new_key.goal_revision == current.goal_revision
			&& (new_key.response_epoch < current.response_epoch
				|| matches!(state, JudgmentState::AwaitingHuman { .. })))
	{
		return noop(state);
	}
	if new_key == *current {
		return match state {
			JudgmentState::Hold {
				cause: HoldCause::AuthorityRevoked,
				..
			} => invalidate(current.clone(), None),
			JudgmentState::Hold {
				preserved_verdict: Some(verdict),
				..
			} => recheck(current, verdict.clone()),
			JudgmentState::Hold {
				cause:
					HoldCause::SettlementAmbiguous { .. } | HoldCause::SettlementAmbiguousRevoked { .. },
				..
			} => JudgmentTransition {
				state: state.clone(),
				decision: JudgmentDecision::CheckSettlement,
			},
			JudgmentState::Hold { .. } => JudgmentTransition {
				state: JudgmentState::PendingEvidence {
					key: new_key,
					expected_attempt: state.expected_attempt(),
				},
				decision: JudgmentDecision::NoOp,
			},
			_ => noop(state),
		};
	}
	if new_key.goal_revision > budget.goal_revision() {
		let _ = budget.advance_goal_revision(new_key.goal_revision);
	}
	JudgmentTransition {
		state: GoalJudgmentMachine::start(new_key),
		decision: JudgmentDecision::NoOp,
	}
}

fn handle_pending_evidence(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
	current: &JudgmentState,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	match event {
		JudgmentEvent::EvidenceObserved(obs) => {
			apply_evidence_before_verdict(policy, current, key, budget, obs)
		}
		_ => noop(current),
	}
}

fn handle_evidence_wait(
	policy: JudgmentPolicy,
	key: &LogicalJudgmentKey,
	prerequisite: &EvidencePrerequisiteRef,
	budget: &mut NotYetBudget,
	event: JudgmentEvent,
	current: &JudgmentState,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	match event {
		JudgmentEvent::PrerequisiteSettled => JudgmentTransition {
			state: JudgmentState::PendingEvidence {
				key: key.clone(),
				expected_attempt: current.expected_attempt(),
			},
			decision: JudgmentDecision::NoOp,
		},
		JudgmentEvent::EvidenceObserved(obs) => {
			apply_evidence_before_verdict(policy, current, key, budget, obs)
		}
		// Preserve a receipt that settles while waiting for an upstream prerequisite.
		JudgmentEvent::SettlementObserved(_, SettlementObservation::VerdictRecorded(verdict)) => {
			if verdict.key != *key {
				invalidate(key.clone(), Some(verdict.key.validity))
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
		_ => noop(current),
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
				expected_attempt: current.expected_attempt(),
				key: key.clone(),
				prerequisite: prerequisite.clone(),
			},
			decision: JudgmentDecision::WaitForPrerequisite {
				prerequisite,
				post_verdict: false,
			},
		},
		EvidenceObservation::ConfirmedOutputGap { reason, targets } => {
			let progress = ProgressEvidenceFingerprint::for_confirmed_output_gap(&targets);
			apply_not_yet(policy, current, budget, key, progress, reason, targets)
		}
		EvidenceObservation::ConfirmedIrrecoverableInput { reason } => {
			let outcome = TerminalJudgment::Impossible { reason };
			settle(key, outcome, None)
		}
		EvidenceObservation::Unverifiable(cause) => {
			enter_hold(key.clone(), cause.into(), None, current.expected_attempt())
		}
		EvidenceObservation::VersionChanged { new_validity } => {
			invalidate(key.clone(), Some(new_validity))
		}
		EvidenceObservation::Ready { validity, .. } => {
			if validity != key.validity {
				invalidate(key.clone(), Some(validity))
			} else {
				JudgmentTransition {
					state: JudgmentState::AwaitingSettlement {
						key: key.clone(),
						expected_attempt: current.expected_attempt(),
					},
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
	current: &JudgmentState,
) -> JudgmentTransition {
	if key.goal_revision != budget.goal_revision() {
		return invalidate(key.clone(), None);
	}
	match event {
		JudgmentEvent::SettlementObserved(_, obs) => {
			if let SettlementObservation::VerdictRecorded(verdict) = &obs
				&& verdict.key != *key
			{
				return invalidate(key.clone(), Some(verdict.key.validity.clone()));
			}
			match reconcile_settlement(&obs, policy.max_parse_attempts) {
				SettlementDirective::AuthorizeDispatch { next_attempt_index } => {
					JudgmentTransition {
						state: JudgmentState::AwaitingSettlement {
							key: key.clone(),
							expected_attempt: Some(next_attempt_index),
						},
						decision: JudgmentDecision::AuthorizeDispatch { next_attempt_index },
					}
				}
				SettlementDirective::RequireIntervention { attempt_index } => enter_hold(
					key.clone(),
					HoldCause::SettlementAmbiguous { attempt_index },
					None,
					Some(attempt_index),
				),
				SettlementDirective::RetryParse {
					next_attempt_index,
					detail,
				} => JudgmentTransition {
					state: JudgmentState::AwaitingSettlement {
						key: key.clone(),
						expected_attempt: Some(next_attempt_index),
					},
					decision: JudgmentDecision::RetryParse {
						next_attempt_index,
						detail,
					},
				},
				SettlementDirective::RetryProviderFailure {
					next_attempt_index,
					kind,
				} => JudgmentTransition {
					state: JudgmentState::AwaitingSettlement {
						key: key.clone(),
						expected_attempt: Some(next_attempt_index),
					},
					decision: JudgmentDecision::RetryProviderFailure {
						next_attempt_index,
						kind,
					},
				},
				SettlementDirective::HoldForContextOverflow { .. } => enter_hold(
					key.clone(),
					HoldCause::ContextOverflow,
					None,
					current.expected_attempt(),
				),
				SettlementDirective::FailJudgment { reason, .. } => {
					let outcome = TerminalJudgment::Failed { reason };
					settle(key, outcome, None)
				}
				SettlementDirective::RecheckRecorded(verdict) => recheck(key, verdict),
			}
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged { new_validity }) => {
			invalidate(key.clone(), Some(new_validity))
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(cause)) => {
			enter_hold(key.clone(), cause.into(), None, current.expected_attempt())
		}
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			prerequisite,
		)) => JudgmentTransition {
			state: JudgmentState::EvidenceWait {
				expected_attempt: current.expected_attempt(),
				key: key.clone(),
				prerequisite: prerequisite.clone(),
			},
			decision: JudgmentDecision::WaitForPrerequisite {
				prerequisite,
				post_verdict: false,
			},
		},
		_ => noop(current),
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
			enter_hold(key.clone(), cause.into(), Some(verdict.clone()), None)
		}
		JudgmentEvent::EvidenceObserved(
			obs @ (EvidenceObservation::ConfirmedOutputGap { .. }
			| EvidenceObservation::ConfirmedIrrecoverableInput { .. }),
		) => apply_evidence_before_verdict(policy, &current, key, budget, obs),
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
	match event {
		JudgmentEvent::PrerequisiteSettled => recheck(key, verdict.clone()),
		JudgmentEvent::EvidenceObserved(_) => {
			handle_verdict_ready(policy, key, verdict, budget, event)
		}
		_ => noop(&JudgmentState::PostVerdictEvidenceWait {
			key: key.clone(),
			verdict: verdict.clone(),
			prerequisite: prerequisite.clone(),
		}),
	}
}

fn recheck(key: &LogicalJudgmentKey, verdict: RecordedVerdict) -> JudgmentTransition {
	JudgmentTransition {
		state: JudgmentState::VerdictReady {
			key: key.clone(),
			verdict: verdict.clone(),
		},
		decision: JudgmentDecision::RecheckEvidence { verdict },
	}
}

fn settle(
	key: &LogicalJudgmentKey,
	outcome: TerminalJudgment,
	receipt_attempt: Option<u8>,
) -> JudgmentTransition {
	JudgmentTransition {
		state: JudgmentState::Settled {
			key: key.clone(),
			outcome: outcome.clone(),
			receipt_attempt,
		},
		decision: JudgmentDecision::Settle {
			outcome,
			receipt: receipt_attempt.map(|attempt_index| ReceiptId {
				key: key.clone(),
				attempt_index,
			}),
		},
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
	if verdict.key != *key {
		return invalidate(key.clone(), Some(verdict.key.validity.clone()));
	}
	match verdict.judgment.verdict {
		Verdict::Met => {
			let outcome = TerminalJudgment::Met {
				requires_fold: matches!(key.subject, JudgmentSubject::WorkQueueItem { .. }),
			};
			settle(key, outcome, Some(verdict.attempt_index))
		}
		Verdict::Impossible => {
			let outcome = TerminalJudgment::Impossible {
				reason: verdict.judgment.reason.clone(),
			};
			settle(key, outcome, Some(verdict.attempt_index))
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
			settle(key, outcome, None)
		}
		Ok(NotYetOutcome::DuplicateIgnored) => noop(current),
		Ok(NotYetOutcome::Exhausted { reason: exhausted }) => match policy.mode {
			JudgmentMode::Standalone => JudgmentTransition {
				state: JudgmentState::AwaitingHuman {
					request_id: None,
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
				settle(key, outcome, None)
			}
		},
		Err(_) => invalidate(key.clone(), None),
	}
}

fn enter_hold(
	key: LogicalJudgmentKey,
	cause: HoldCause,
	preserved_verdict: Option<RecordedVerdict>,
	expected_attempt: Option<u8>,
) -> JudgmentTransition {
	// Revocation invalidates adoption even if access later returns (ADR 0211).
	let preserved_verdict = preserved_verdict.filter(|_| cause != HoldCause::AuthorityRevoked);
	let owner = match &key.subject {
		JudgmentSubject::StandaloneRun { run_id } => {
			RecoveryOwner::RunIntervention { run_id: *run_id }
		}
		JudgmentSubject::WorkQueueItem { .. } => RecoveryOwner::ItemJournalHold { cause },
	};
	JudgmentTransition {
		state: JudgmentState::Hold {
			expected_attempt,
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
