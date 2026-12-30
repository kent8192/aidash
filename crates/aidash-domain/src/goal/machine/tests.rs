use super::*;
use crate::{
	goal::{
		JudgingProgress, Judgment, VerdictRecord,
		budget::{HandoffOutcome, HandoffReRequestKind, HandoffRetryBudget, WorkLineageId},
		evidence::{
			Attachment, AttachmentDigest, Evidence, ProgressFingerprintInput, PublishedFile,
			ValidityFingerprintInput, observe_layer_state,
		},
		scope::{GoalRevision, GoalScope},
		settlement::VerdictSource,
	},
	scratch::lifecycle::{CheckpointState, Layer, LayerState, Outcome},
	topology::journal::Change,
};
use chrono::Utc;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn validity(tag: &str) -> JudgmentValidityFingerprint {
	JudgmentValidityFingerprint::parse(tag).unwrap()
}

fn progress(tag: &str) -> ProgressEvidenceFingerprint {
	ProgressEvidenceFingerprint::parse(tag).unwrap()
}

fn standalone_key(run_id: Uuid, epoch: i64, rev: u64, v: &str) -> LogicalJudgmentKey {
	LogicalJudgmentKey {
		subject: JudgmentSubject::StandaloneRun { run_id },
		response_epoch: epoch,
		goal_revision: GoalRevision(rev),
		validity: validity(v),
	}
}

fn queue_key(
	item_task_id: Uuid,
	item_attempt: u32,
	judge_generation: u64,
	epoch: i64,
	rev: u64,
	v: &str,
) -> LogicalJudgmentKey {
	LogicalJudgmentKey {
		subject: JudgmentSubject::WorkQueueItem {
			item_task_id,
			item_attempt,
			judge_generation,
		},
		response_epoch: epoch,
		goal_revision: GoalRevision(rev),
		validity: validity(v),
	}
}

fn recorded(
	verdict: Verdict,
	reason: &str,
	key: &LogicalJudgmentKey,
	attempt_index: u8,
) -> RecordedVerdict {
	RecordedVerdict {
		attempt_index,
		judgment: Judgment {
			unmet_criterion: None,
			correction: None,
			verdict,
			reason: reason.into(),
		},
		source: VerdictSource::Model {
			call_id: Some(Uuid::from_u128(900 + u128::from(attempt_index))),
		},
		key: key.clone(),
		targets: BTreeSet::new(),
	}
}

fn layer_with(state: LayerState, outcome: Option<Outcome>) -> Layer {
	let mut layer = Layer::new(Uuid::from_u128(40), Uuid::from_u128(41));
	layer.state = state;
	layer.outcome = outcome;
	layer
}

fn ready_evidence(v: &str, p: &str) -> JudgmentEvent {
	JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready {
		validity: validity(v),
		progress: progress(p),
	})
}

/// Minimal host-side slot scheduler exercising ADR 0238's two-layer boundary:
/// `GoalJudgmentMachine` owns logical transitions while the host owns admission slots.
struct SlotScheduler {
	limit: usize,
	admitted: BTreeSet<Uuid>,
}

impl SlotScheduler {
	fn new(limit: usize) -> Self {
		Self {
			limit,
			admitted: BTreeSet::new(),
		}
	}

	fn admit(&mut self, item_id: Uuid) -> bool {
		if self.admitted.contains(&item_id) || self.admitted.len() >= self.limit {
			return false;
		}
		self.admitted.insert(item_id)
	}

	fn release(&mut self, item_id: Uuid) -> bool {
		self.admitted.remove(&item_id)
	}

	fn apply_decision(&mut self, item_id: Uuid, decision: &JudgmentDecision) {
		if matches!(
			decision,
			JudgmentDecision::EnterHold { .. } | JudgmentDecision::Settle { .. }
		) {
			self.release(item_id);
		}
	}
}

#[test]
fn inv01_crash_between_provider_response_and_receipt_prevents_auto_resend_and_requires_intervention()
 {
	let run_id = Uuid::from_u128(1);
	let key = standalone_key(run_id, 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let state = GoalJudgmentMachine::start(key.clone());

	let t1 = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(t1.decision, JudgmentDecision::CheckSettlement);

	// First check proves no dispatch occurred, authorizing attempt 0.
	let t2 = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&t1.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(key.clone(), SettlementObservation::NotStarted),
	);
	assert_eq!(
		t2.decision,
		JudgmentDecision::AuthorizeDispatch {
			next_attempt_index: 0
		}
	);

	// Crash after dispatch / before receipt storage leaves settlement ambiguous.
	let t3 = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&t2.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::InFlightUnknown { attempt_index: 0 },
		),
	);
	assert_eq!(
		t3.decision,
		JudgmentDecision::EnterHold {
			cause: HoldCause::SettlementAmbiguous { attempt_index: 0 },
			owner: RecoveryOwner::RunIntervention { run_id },
		}
	);
	assert_eq!(budget.total(), 0);

	// Work Queue items route the same ambiguity to a Journal-owned Item Hold.
	let q_key = queue_key(Uuid::from_u128(2), 1, 1, 1, 1, "v1");
	let mut q_budget = NotYetBudget::work_queue_item(GoalRevision(1));
	let q_state = GoalJudgmentMachine::start(q_key);
	let q1 = GoalJudgmentMachine::transition(
		JudgmentPolicy::work_queue_item(),
		&q_state,
		&mut q_budget,
		ready_evidence("v1", "p1"),
	);
	let q2 = GoalJudgmentMachine::transition(
		JudgmentPolicy::work_queue_item(),
		&q1.state,
		&mut q_budget,
		JudgmentEvent::SettlementObserved(
			q1.state.key().clone(),
			SettlementObservation::InFlightUnknown { attempt_index: 0 },
		),
	);
	assert_eq!(
		q2.decision,
		JudgmentDecision::EnterHold {
			cause: HoldCause::SettlementAmbiguous { attempt_index: 0 },
			owner: RecoveryOwner::ItemJournalHold {
				cause: HoldCause::SettlementAmbiguous { attempt_index: 0 },
			},
		}
	);

	// Re-checking with the same key while held never authorizes an automatic resend.
	let retry = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&t3.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(key.clone(), SettlementObservation::NotStarted),
	);
	assert_eq!(retry.decision, JudgmentDecision::NoOp);
}

#[test]
fn ambiguous_hold_reconciles_only_confirmed_outcomes_for_the_held_attempt() {
	let policy = JudgmentPolicy::standalone();
	let key = standalone_key(Uuid::from_u128(7), 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let awaiting = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key.clone()),
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	let mut observe = |state: &JudgmentState, obs| {
		GoalJudgmentMachine::transition(
			policy,
			state,
			&mut budget,
			JudgmentEvent::SettlementObserved(key.clone(), obs),
		)
	};
	let held = observe(
		&awaiting.state,
		SettlementObservation::InFlightUnknown { attempt_index: 0 },
	)
	.state;
	for stale in [
		SettlementObservation::NotStarted,
		SettlementObservation::InFlightUnknown { attempt_index: 0 },
		SettlementObservation::MalformedResponse {
			attempt_index: 1,
			parse_attempts: 2,
			detail: "unrelated".into(),
		},
	] {
		let ignored = observe(&held, stale);
		assert_eq!(ignored.state, held);
		assert_eq!(ignored.decision, JudgmentDecision::NoOp);
	}
	let malformed = SettlementObservation::MalformedResponse {
		attempt_index: 0,
		parse_attempts: 1,
		detail: "missing JSON".into(),
	};
	let retry = observe(&held, malformed.clone());
	assert!(matches!(
		retry.decision,
		JudgmentDecision::RetryParse {
			next_attempt_index: 1,
			..
		}
	));
	assert_eq!(
		observe(&retry.state, malformed).decision,
		JudgmentDecision::NoOp
	);
	assert_eq!(
		observe(&retry.state, SettlementObservation::NotStarted).decision,
		JudgmentDecision::NoOp
	);
	let provider = |kind| SettlementObservation::ProviderFailure {
		attempt_index: 0,
		kind,
		retryable: true,
	};
	assert!(matches!(
		observe(&held, provider(ProviderFailureKind::Outage)).decision,
		JudgmentDecision::RetryProviderFailure {
			next_attempt_index: 1,
			..
		}
	));
	assert!(matches!(
		observe(&held, provider(ProviderFailureKind::Refused)).decision,
		JudgmentDecision::Settle {
			outcome: TerminalJudgment::Failed { .. },
			..
		}
	));
	assert!(matches!(
		observe(
			&held,
			SettlementObservation::ContextOverflow { attempt_index: 0 }
		)
		.decision,
		JudgmentDecision::EnterHold {
			cause: HoldCause::ContextOverflow,
			..
		}
	));
	assert!(matches!(
		observe(
			&held,
			SettlementObservation::VerdictRecorded(recorded(Verdict::Met, "ok", &key, 0))
		)
		.decision,
		JudgmentDecision::RecheckEvidence { .. }
	));
	assert_eq!(budget.total(), 0);
}

#[test]
fn operation_recovery_and_hold_preserve_the_physical_retry_index() {
	let key = standalone_key(Uuid::from_u128(8), 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let mut state = GoalJudgmentMachine::start(key.clone());
	let mut step = |event| {
		let transition = GoalJudgmentMachine::transition(
			JudgmentPolicy::standalone(),
			&state,
			&mut budget,
			event,
		);
		state = transition.state;
		transition.decision
	};
	let malformed = |attempt_index: u8| {
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::MalformedResponse {
				attempt_index,
				parse_attempts: attempt_index.saturating_add(1),
				detail: "bad".into(),
			},
		)
	};
	assert_eq!(
		step(ready_evidence("v1", "p1")),
		JudgmentDecision::CheckSettlement
	);
	assert!(matches!(
		step(malformed(0)),
		JudgmentDecision::RetryParse {
			next_attempt_index: 1,
			..
		}
	));
	assert!(matches!(
		step(JudgmentEvent::EvidenceObserved(
			EvidenceObservation::PrerequisiteInProgress(EvidencePrerequisiteRef::PodTeardown {
				participant_task_id: Uuid::from_u128(80),
				generation: 1
			})
		)),
		JudgmentDecision::RecoverOperation { .. }
	));
	assert_eq!(
		step(JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(recorded(Verdict::Met, "stale", &key, 0))
		)),
		JudgmentDecision::NoOp
	);
	step(JudgmentEvent::PrerequisiteSettled);
	assert_eq!(
		step(ready_evidence("v1", "p1")),
		JudgmentDecision::CheckSettlement
	);
	assert_eq!(
		step(JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::NotStarted
		)),
		JudgmentDecision::NoOp
	);
	assert_eq!(
		step(JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(recorded(Verdict::Met, "stale", &key, 0))
		)),
		JudgmentDecision::NoOp
	);
	assert_eq!(step(malformed(0)), JudgmentDecision::NoOp);
	assert!(matches!(
		step(JudgmentEvent::EvidenceObserved(
			EvidenceObservation::Unverifiable(UnverifiableCause::ContextOverflow)
		)),
		JudgmentDecision::EnterHold { .. }
	));
	step(JudgmentEvent::Reevaluate {
		new_key: key.clone(),
	});
	assert_eq!(
		step(ready_evidence("v1", "p1")),
		JudgmentDecision::CheckSettlement
	);
	assert_eq!(step(malformed(0)), JudgmentDecision::NoOp);
	assert!(matches!(
		step(malformed(1)),
		JudgmentDecision::Settle {
			outcome: TerminalJudgment::Failed { .. },
			..
		}
	));
}

#[test]
fn delayed_settlement_results_cannot_dispatch_or_retry_another_epoch() {
	let policy = JudgmentPolicy::standalone();
	let previous = standalone_key(Uuid::from_u128(9), 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let ready = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(previous.clone()),
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	let current = standalone_key(Uuid::from_u128(9), 2, 1, "v1");
	let next = GoalJudgmentMachine::transition(
		policy,
		&ready.state,
		&mut budget,
		JudgmentEvent::Reevaluate {
			new_key: current.clone(),
		},
	);
	let checking = GoalJudgmentMachine::transition(
		policy,
		&next.state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(checking.decision, JudgmentDecision::CheckSettlement);
	for stale in [
		SettlementObservation::NotStarted,
		SettlementObservation::InFlightUnknown { attempt_index: 0 },
		SettlementObservation::MalformedResponse {
			attempt_index: 0,
			parse_attempts: 1,
			detail: "stale".into(),
		},
		SettlementObservation::ProviderFailure {
			attempt_index: 0,
			kind: ProviderFailureKind::Refused,
			retryable: true,
		},
		SettlementObservation::ContextOverflow { attempt_index: 0 },
		SettlementObservation::VerdictRecorded(recorded(Verdict::Met, "old", &previous, 0)),
	] {
		let result = GoalJudgmentMachine::transition(
			policy,
			&checking.state,
			&mut budget,
			JudgmentEvent::SettlementObserved(previous.clone(), stale),
		);
		assert_eq!(result.state, checking.state);
		assert_eq!(result.decision, JudgmentDecision::NoOp);
	}
	let matched = GoalJudgmentMachine::transition(
		policy,
		&checking.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(current, SettlementObservation::NotStarted),
	);
	assert_eq!(
		matched.decision,
		JudgmentDecision::AuthorizeDispatch {
			next_attempt_index: 0
		}
	);
	assert_eq!(budget.total(), 0);
}

#[test]
fn inv02_crash_after_first_malformed_json_retries_parse_once_then_fails_judgment() {
	let key = standalone_key(Uuid::from_u128(20), 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let start = GoalJudgmentMachine::start(key.clone());
	let awaiting = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&start,
		&mut budget,
		ready_evidence("v1", "p1"),
	)
	.state;

	// Crash recovery after attempt 0's malformed JSON settled permits exactly one retry.
	let first = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&awaiting,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::MalformedResponse {
				attempt_index: 0,
				parse_attempts: 1,
				detail: "truncated json".into(),
			},
		),
	);
	assert_eq!(
		first.decision,
		JudgmentDecision::RetryParse {
			next_attempt_index: 1,
			detail: "truncated json".into(),
		}
	);
	assert!(matches!(
		first.state,
		JudgmentState::AwaitingSettlement { .. }
	));

	// Second malformed response exhausts max_parse_attempts = 2 and fails the judgment.
	let second = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&first.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::MalformedResponse {
				attempt_index: 1,
				parse_attempts: 2,
				detail: "still not json".into(),
			},
		),
	);
	assert!(matches!(
		second.decision,
		JudgmentDecision::Settle {
			outcome: TerminalJudgment::Failed { .. },
			..
		}
	));
	assert_eq!(budget.total(), 0);
}

#[test]
fn inv03_crash_after_receipt_storage_replays_apply_only_with_zero_repeat_model_calls() {
	let policy = JudgmentPolicy::work_queue_item();
	let key = queue_key(Uuid::from_u128(30), 1, 1, 1, 1, "v1");
	let mut budget = NotYetBudget::work_queue_item(GoalRevision(1));
	let mut model_calls = 0usize;

	let start = GoalJudgmentMachine::start(key.clone());
	let awaiting =
		GoalJudgmentMachine::transition(policy, &start, &mut budget, ready_evidence("v1", "p1"));
	let dispatch = GoalJudgmentMachine::transition(
		policy,
		&awaiting.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(key.clone(), SettlementObservation::NotStarted),
	);
	if matches!(
		dispatch.decision,
		JudgmentDecision::AuthorizeDispatch { .. }
	) {
		model_calls += 1;
	}
	assert_eq!(model_calls, 1);

	let receipt = recorded(Verdict::Met, "all requirements met", &key, 0);

	// Simulated crash after receipt storage and before Journal application:
	// restart reconstructs from PendingEvidence and observes the stored receipt.
	let recovered_start = GoalJudgmentMachine::start(key.clone());
	let recovered_awaiting = GoalJudgmentMachine::transition(
		policy,
		&recovered_start,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	let recovered_receipt = GoalJudgmentMachine::transition(
		policy,
		&recovered_awaiting.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(receipt.clone()),
		),
	);
	assert_eq!(
		recovered_receipt.decision,
		JudgmentDecision::RecheckEvidence { verdict: receipt }
	);
	assert_eq!(model_calls, 1);

	let settled = GoalJudgmentMachine::transition(
		policy,
		&recovered_receipt.state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(
		settled.decision,
		JudgmentDecision::Settle {
			receipt: Some(ReceiptId {
				key: key.clone(),
				attempt_index: 0
			}),
			outcome: TerminalJudgment::Met {
				requires_fold: true,
			},
		}
	);
	let mismatch = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&recovered_receipt.state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(mismatch.decision, JudgmentDecision::NoOp);
	let id = ReceiptId {
		key,
		attempt_index: 0,
	};
	let adopted = CommittedAdoption::FoldedItem(id.clone());
	assert!(recovered_receipt.state.completion(&adopted).is_none());
	assert!(
		settled
			.state
			.completion(&CommittedAdoption::Run(id.clone()))
			.is_none()
	);
	let mut wrong = id.clone();
	wrong.key.response_epoch += 1;
	assert!(
		settled
			.state
			.completion(&CommittedAdoption::FoldedItem(wrong))
			.is_none()
	);
	assert!(
		settled
			.state
			.completion(&CommittedAdoption::FoldedItem(ReceiptId {
				attempt_index: 1,
				..id.clone()
			}))
			.is_none()
	);
	for _ in 0..2 {
		assert_eq!(settled.state.completion(&adopted).unwrap().receipt(), &id);
	}
	assert_eq!(model_calls, 1);
}

#[test]
fn inv04_evidence_change_authority_revocation_or_cancellation_retains_cost_and_consumes_no_round() {
	let run_id = Uuid::from_u128(40);
	let key = standalone_key(run_id, 1, 1, "v1");
	let policy = JudgmentPolicy::standalone();

	// 1. Evidence version change during settlement.
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let awaiting = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key.clone()),
		&mut budget,
		ready_evidence("v1", "p1"),
	)
	.state;
	let changed = GoalJudgmentMachine::transition(
		policy,
		&awaiting,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged {
			new_validity: validity("v2"),
		}),
	);
	assert_eq!(
		changed.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			new_validity: Some(validity("v2")),
		}
	);
	assert_eq!(budget.total(), 0);

	// 2. Authority revocation during post-verdict re-verification.
	let verdict = recorded(Verdict::Met, "ok", &key, 0);
	let ready = GoalJudgmentMachine::transition(
		policy,
		&awaiting,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(verdict.clone()),
		),
	)
	.state;
	let revoked = GoalJudgmentMachine::transition(
		policy,
		&ready,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
			UnverifiableCause::AuthorityRevoked,
		)),
	);
	assert!(matches!(
		revoked.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			..
		}
	));
	assert!(matches!(revoked.state, JudgmentState::Invalidated { .. }));
	assert_eq!(budget.total(), 0);

	// 3. Cancellation during post-verdict wait.
	let teardown = EvidencePrerequisiteRef::PodTeardown {
		participant_task_id: Uuid::from_u128(41),
		generation: 2,
	};
	let post_wait = GoalJudgmentMachine::transition(
		policy,
		&ready,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(teardown)),
	)
	.state;
	let cancelled = GoalJudgmentMachine::transition(
		policy,
		&post_wait,
		&mut budget,
		JudgmentEvent::Cancelled { new_validity: None },
	);
	let retry = GoalJudgmentMachine::transition(
		policy,
		&cancelled.state,
		&mut budget,
		JudgmentEvent::Reevaluate { new_key: key },
	);
	assert_eq!(retry.state, cancelled.state);
	assert_eq!(
		cancelled.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			new_validity: None,
		}
	);
	assert_eq!(budget.total(), 0);
}

#[test]
fn inv05_pod_teardown_during_post_verdict_reverification_keeps_settled_receipt_in_wait() {
	let policy = JudgmentPolicy::work_queue_item();
	let key = queue_key(Uuid::from_u128(50), 1, 1, 1, 1, "v1");
	let mut budget = NotYetBudget::work_queue_item(GoalRevision(1));
	let receipt = recorded(Verdict::Met, "done", &key, 0);
	let teardown = EvidencePrerequisiteRef::PodTeardown {
		participant_task_id: Uuid::from_u128(51),
		generation: 3,
	};

	let awaiting = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key.clone()),
		&mut budget,
		ready_evidence("v1", "p1"),
	)
	.state;
	let verdict_ready = GoalJudgmentMachine::transition(
		policy,
		&awaiting,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(receipt.clone()),
		),
	)
	.state;

	let waiting = GoalJudgmentMachine::transition(
		policy,
		&verdict_ready,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			teardown.clone(),
		)),
	);
	assert_eq!(
		waiting.decision,
		JudgmentDecision::RecoverOperation {
			prerequisite: teardown.clone(),
			post_verdict: true,
		}
	);
	assert!(matches!(
		&waiting.state,
		JudgmentState::VerdictReady { verdict, .. } if verdict == &receipt
	));

	// Waking asks for current evidence, even with a durable receipt.
	let resumed = GoalJudgmentMachine::transition(
		policy,
		&waiting.state,
		&mut budget,
		JudgmentEvent::PrerequisiteSettled,
	);
	assert_eq!(
		resumed.decision,
		JudgmentDecision::RecheckEvidence {
			verdict: receipt.clone(),
		}
	);

	let stale = GoalJudgmentMachine::transition(
		policy,
		&resumed.state,
		&mut budget,
		ready_evidence("v2", "p1"),
	);
	assert!(matches!(
		stale.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			..
		}
	));
	let revoked = GoalJudgmentMachine::transition(
		policy,
		&resumed.state,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
			UnverifiableCause::AuthorityRevoked,
		)),
	);
	assert!(matches!(
		revoked.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			..
		}
	));
	assert_eq!(budget.total(), 0);
	let restored = GoalJudgmentMachine::transition(
		policy,
		&revoked.state,
		&mut budget,
		JudgmentEvent::Reevaluate {
			new_key: key.clone(),
		},
	);
	assert!(matches!(
		restored.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			..
		}
	));
	let replay = GoalJudgmentMachine::transition(
		policy,
		&restored.state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(replay.state, restored.state);
	let fresh = queue_key(Uuid::from_u128(50), 1, 2, 2, 1, "v1");
	let resumed = GoalJudgmentMachine::transition(
		policy,
		&restored.state,
		&mut budget,
		JudgmentEvent::Reevaluate {
			new_key: fresh.clone(),
		},
	);
	assert_eq!(resumed.state, GoalJudgmentMachine::start(fresh));
	// Also verify that a receipt arriving during a operation recovery is preserved immediately.
	let pre_wait = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key),
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			teardown.clone(),
		)),
	)
	.state;
	let promoted = GoalJudgmentMachine::transition(
		policy,
		&pre_wait,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			pre_wait.key().clone(),
			SettlementObservation::VerdictRecorded(receipt.clone()),
		),
	);
	assert!(matches!(
		&promoted.state,
		JudgmentState::VerdictReady { verdict, .. } if verdict == &receipt
	));
}

#[test]
fn inv06_checkpoint_completion_before_wait_registration_is_rediscovered_by_evaluator_sweep() {
	let policy = JudgmentPolicy::work_queue_item();
	let key = queue_key(Uuid::from_u128(60), 1, 1, 1, 1, "v1");
	let mut budget = NotYetBudget::work_queue_item(GoalRevision(1));
	let checkpoint_ref = EvidencePrerequisiteRef::LayerCheckpoint {
		layer_id: Uuid::from_u128(61),
		participant_task_id: Uuid::from_u128(62),
		generation: 1,
		target_path: Some("part.md".into()),
	};

	// Checkpoint completes during operation recovery; wakeup notification is lost.
	let checkpoint_live_state = LayerState::Stowed;
	let wait = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key),
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			checkpoint_ref,
		)),
	);
	assert!(matches!(wait.state, JudgmentState::PendingEvidence { .. }));

	// Evaluator sweep rediscovers that the checkpoint prerequisite is already settled.
	let layer = layer_with(checkpoint_live_state, None);
	assert!(
		observe_layer_state(&layer, Some(CheckpointState::Saved), Some("part.md".into())).is_none()
	);

	let rediscovered = GoalJudgmentMachine::transition(
		policy,
		&wait.state,
		&mut budget,
		JudgmentEvent::PrerequisiteSettled,
	);
	assert!(matches!(
		rediscovered.state,
		JudgmentState::PendingEvidence { .. }
	));
	let checked = GoalJudgmentMachine::transition(
		policy,
		&rediscovered.state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(checked.decision, JudgmentDecision::CheckSettlement);
	assert_eq!(budget.total(), 0);
}

#[test]
fn inv07_finalized_manifest_gap_never_forces_not_yet_and_missing_checkpoint_search_avoids_premature_hold()
 {
	// While recovering and searching alternate copies under CheckpointState::Missing, do not Hold.
	let recovering = layer_with(LayerState::Recovering, None);
	assert!(matches!(
		observe_layer_state(
			&recovering,
			Some(CheckpointState::Missing),
			Some("part.md".into())
		),
		Some(EvidenceObservation::PrerequisiteInProgress(
			EvidencePrerequisiteRef::LayerCheckpoint { .. }
		))
	));

	// Releasing with Missing checkpoint still waits for final Outcome instead of holding early.
	let releasing = layer_with(LayerState::Releasing, None);
	assert!(matches!(
		observe_layer_state(&releasing, Some(CheckpointState::Missing), None),
		Some(EvidenceObservation::PrerequisiteInProgress(
			EvidencePrerequisiteRef::LayerCheckpoint { .. }
		))
	));

	// Unsaved and lost released outcomes must enter Judgment Hold.
	let unsaved = layer_with(LayerState::Unsaved, None);
	assert_eq!(
		observe_layer_state(&unsaved, None, None),
		Some(EvidenceObservation::Unverifiable(
			UnverifiableCause::LayerUnsaved
		))
	);
	let discarded = layer_with(LayerState::Released, Some(Outcome::Discarded));
	assert_eq!(
		observe_layer_state(&discarded, None, None),
		Some(EvidenceObservation::Unverifiable(
			UnverifiableCause::LayerOutcomeLost
		))
	);
	let missing = layer_with(LayerState::Released, Some(Outcome::Missing));
	assert_eq!(
		observe_layer_state(&missing, None, None),
		Some(EvidenceObservation::Unverifiable(
			UnverifiableCause::LayerOutcomeLost
		))
	);

	// Finalized saved manifest missing required file returns not_yet (Reopen), not Hold.
	let saved = layer_with(LayerState::Stowed, None);
	assert!(
		observe_layer_state(&saved, Some(CheckpointState::Saved), Some("part.md".into())).is_none()
	);

	let policy = JudgmentPolicy::standalone();
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let targets = BTreeSet::from(["part.md".to_owned()]);
	let k1 = standalone_key(Uuid::from_u128(70), 1, 1, "v1");
	let gap1 = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(k1),
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::ConfirmedOutputGap {
			reason: "part.md absent (check 1)".into(),
			targets: targets.clone(),
		}),
	);
	assert_eq!(gap1.decision, JudgmentDecision::NoOp);
	assert_eq!(budget.total(), 0);
	let k2 = standalone_key(Uuid::from_u128(70), 2, 1, "v1");
	let _gap2 = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(k2),
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::ConfirmedOutputGap {
			reason: "part.md still absent (check 2)".into(),
			targets,
		}),
	);
	assert_eq!(budget.stalled(), 0);
	assert_eq!(budget.total(), 0);
}

#[test]
fn inv08_judgment_hold_at_concurrency_one_releases_slot_without_double_admission_on_resume() {
	let policy = JudgmentPolicy::work_queue_item();
	let mut scheduler = SlotScheduler::new(1);
	let item_a = Uuid::from_u128(81);
	let item_b = Uuid::from_u128(82);

	assert!(scheduler.admit(item_a));
	assert!(!scheduler.admit(item_b));

	let mut budget_a = NotYetBudget::work_queue_item(GoalRevision(1));
	let key_a1 = queue_key(item_a, 1, 1, 1, 1, "v1");
	let hold_a = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key_a1),
		&mut budget_a,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
			UnverifiableCause::ContextOverflow,
		)),
	);
	assert!(matches!(
		hold_a.decision,
		JudgmentDecision::EnterHold { .. }
	));
	scheduler.apply_decision(item_a, &hold_a.decision);

	// Slot is now free for Item B while Item A remains in Hold.
	assert!(scheduler.admit(item_b));
	assert!(!scheduler.admit(item_a));

	// Item B completes and releases the slot.
	let mut budget_b = NotYetBudget::work_queue_item(GoalRevision(1));
	let key_b = queue_key(item_b, 1, 1, 1, 1, "vb1");
	let awaiting_b = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key_b.clone()),
		&mut budget_b,
		ready_evidence("vb1", "pb1"),
	)
	.state;
	let ready_b = GoalJudgmentMachine::transition(
		policy,
		&awaiting_b,
		&mut budget_b,
		JudgmentEvent::SettlementObserved(
			key_b.clone(),
			SettlementObservation::VerdictRecorded(recorded(Verdict::Met, "ok", &key_b, 0)),
		),
	)
	.state;
	let settled_b = GoalJudgmentMachine::transition(
		policy,
		&ready_b,
		&mut budget_b,
		ready_evidence("vb1", "pb1"),
	);
	scheduler.apply_decision(item_b, &settled_b.decision);

	// Resuming Item A acquires the slot once; a duplicate admission attempt is rejected.
	let key_a2 = queue_key(item_a, 1, 2, 2, 1, "v2");
	let resumed_a = GoalJudgmentMachine::transition(
		policy,
		&hold_a.state,
		&mut budget_a,
		JudgmentEvent::Reevaluate { new_key: key_a2 },
	);
	assert!(matches!(
		resumed_a.state,
		JudgmentState::PendingEvidence { .. }
	));
	assert!(scheduler.admit(item_a));
	assert!(!scheduler.admit(item_a));
}

#[test]
fn inv09_duplicate_not_yet_counts_once_and_replayed_human_answer_grants_no_extra_cycle() {
	let policy = JudgmentPolicy::standalone();
	let run_id = Uuid::from_u128(90);
	let mut budget = NotYetBudget::standalone(GoalRevision(1));

	// Apply epoch 1 `not_yet`, then replay the exact same key from a reconstructed VerdictReady.
	let k1 = standalone_key(run_id, 1, 1, "v1");
	let v1 = recorded(Verdict::NotYet, "missing test", &k1, 0);
	let ready1 = JudgmentState::VerdictReady {
		key: k1.clone(),
		verdict: v1.clone(),
	};
	let first =
		GoalJudgmentMachine::transition(policy, &ready1, &mut budget, ready_evidence("v1", "p1"));
	assert!(matches!(
		first.decision,
		JudgmentDecision::Settle {
			outcome: TerminalJudgment::Reopen { .. },
			..
		}
	));
	assert_eq!(budget.stalled(), 1);
	assert_eq!(budget.total(), 1);

	let dup_from_settled = GoalJudgmentMachine::transition(
		policy,
		&first.state,
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	assert_eq!(dup_from_settled.decision, JudgmentDecision::NoOp);
	let dup_from_reconstructed =
		GoalJudgmentMachine::transition(policy, &ready1, &mut budget, ready_evidence("v1", "p1"));
	assert_eq!(dup_from_reconstructed.decision, JudgmentDecision::NoOp);
	assert_eq!(dup_from_reconstructed.state, ready1);
	assert_eq!(budget.total(), 1);

	// Exhaust total (6) with advancing progress each round.
	for epoch in 2..=6 {
		let k = standalone_key(run_id, epoch, 1, &format!("v{epoch}"));
		let v = recorded(Verdict::NotYet, "more work", &k, 0);
		let state = JudgmentState::VerdictReady { key: k, verdict: v };
		let out = GoalJudgmentMachine::transition(
			policy,
			&state,
			&mut budget,
			ready_evidence(&format!("v{epoch}"), &format!("p{epoch}")),
		);
		if epoch == 6 {
			assert_eq!(
				out.decision,
				JudgmentDecision::RequestHumanPause {
					reason: NotYetExhaustion::Total,
					key: standalone_key(run_id, 6, 1, "v6"),
				}
			);
			let req1 = HumanRequestId(Uuid::from_u128(901));
			let pending = GoalJudgmentMachine::transition(
				policy,
				&out.state,
				&mut budget,
				JudgmentEvent::HumanRequestOpened {
					key: out.state.key().clone(),
					request_id: req1,
				},
			)
			.state;
			let bypass = GoalJudgmentMachine::transition(
				policy,
				&pending,
				&mut budget,
				JudgmentEvent::Reevaluate {
					new_key: standalone_key(run_id, 7, 1, "v6"),
				},
			);
			assert_eq!(bypass.state, pending);
			let wrong = GoalJudgmentMachine::transition(
				policy,
				&pending,
				&mut budget,
				JudgmentEvent::HumanAnswered {
					request_id: HumanRequestId(Uuid::from_u128(999)),
				},
			);
			assert_eq!(wrong.state, pending);
			assert_eq!(budget.effective_max_total(), 6);
			let resumed = GoalJudgmentMachine::transition(
				policy,
				&pending,
				&mut budget,
				JudgmentEvent::HumanAnswered { request_id: req1 },
			);
			assert!(matches!(
				resumed.state,
				JudgmentState::PendingEvidence { .. }
			));
			assert_eq!(budget.effective_max_total(), 7);

			// Replaying the same human answer grants zero extra cycles.
			let replay = GoalJudgmentMachine::transition(
				policy,
				&pending,
				&mut budget,
				JudgmentEvent::HumanAnswered { request_id: req1 },
			);
			assert_eq!(replay.decision, JudgmentDecision::NoOp);
			assert_eq!(budget.effective_max_total(), 7);

			// A distinct HumanRequestId before exhausting cycle 7 does not stack extra cycles.
			let req_early = HumanRequestId(Uuid::from_u128(902));
			let no_stack = GoalJudgmentMachine::transition(
				policy,
				&pending,
				&mut budget,
				JudgmentEvent::HumanAnswered {
					request_id: req_early,
				},
			);
			assert_eq!(no_stack.state, pending);
			assert_eq!(budget.effective_max_total(), 7);
			let k7 = standalone_key(run_id, 7, 1, "v6");
			assert_eq!(resumed.state.key(), &k7);
			let checking = GoalJudgmentMachine::transition(
				policy,
				&resumed.state,
				&mut budget,
				ready_evidence("v6", "p6"),
			);
			let stale = GoalJudgmentMachine::transition(
				policy,
				&checking.state,
				&mut budget,
				JudgmentEvent::SettlementObserved(
					pending.key().clone(),
					SettlementObservation::VerdictRecorded(recorded(
						Verdict::NotYet,
						"old",
						pending.key(),
						0,
					)),
				),
			);
			assert_eq!(stale.state, checking.state);
			let state7 = JudgmentState::VerdictReady {
				key: k7.clone(),
				verdict: recorded(Verdict::NotYet, "still missing", &k7, 0),
			};
			let out7 = GoalJudgmentMachine::transition(
				policy,
				&state7,
				&mut budget,
				ready_evidence("v6", "p7"),
			);
			assert_eq!(
				out7.decision,
				JudgmentDecision::RequestHumanPause {
					reason: NotYetExhaustion::Total,
					key: k7,
				}
			);
			let req2 = HumanRequestId(Uuid::from_u128(903));
			let pending2 = GoalJudgmentMachine::transition(
				policy,
				&out7.state,
				&mut budget,
				JudgmentEvent::HumanRequestOpened {
					key: out7.state.key().clone(),
					request_id: req2,
				},
			)
			.state;
			let resumed2 = GoalJudgmentMachine::transition(
				policy,
				&pending2,
				&mut budget,
				JudgmentEvent::HumanAnswered { request_id: req2 },
			);
			assert!(matches!(
				resumed2.state,
				JudgmentState::PendingEvidence { .. }
			));
			assert_eq!(budget.effective_max_total(), 8);
		}
	}
}

#[test]
fn inv10_goal_edit_a_b_a_prevents_stale_verdict_adoption_via_goal_revision() {
	let run_id = Uuid::from_u128(100);
	let scope_a1 = GoalScope::single_task("Ship report", GoalRevision(1)).unwrap();
	let scope_b2 = GoalScope::single_task("Ship summary", GoalRevision(2)).unwrap();
	let scope_a3 = GoalScope::single_task("Ship report", GoalRevision(3)).unwrap();
	assert_eq!(scope_a1.criteria(), scope_a3.criteria());
	assert_ne!(scope_a1.revision(), scope_a3.revision());

	let evidence = Evidence {
		files: vec![PublishedFile {
			path: "report.md".into(),
			bytes: 100,
			version: 1,
			digest: "sha-report".into(),
		}],
		attachments: vec![Attachment {
			name: "notes.txt".into(),
			bytes: 12,
		}],
		..Default::default()
	};
	let digests = [AttachmentDigest {
		name: "notes.txt".into(),
		bytes: 12,
		content_digest: "sha-notes".into(),
	}];
	let make_key = |rev: GoalRevision| {
		let val = JudgmentValidityFingerprint::compute(&ValidityFingerprintInput {
			goal_revision: rev,
			generation: 1,
			revision: 1,
			participant_run_id: Some(run_id),
			participant_attempt: Some(1),
			evidence: &evidence,
			attachment_digests: &digests,
			submitted_content: "report body",
		});
		LogicalJudgmentKey {
			subject: JudgmentSubject::StandaloneRun { run_id },
			response_epoch: 1,
			goal_revision: rev,
			validity: val,
		}
	};

	let key_a1 = make_key(scope_a1.revision());
	let key_b2 = make_key(scope_b2.revision());
	let key_a3 = make_key(scope_a3.revision());
	assert_ne!(key_a1.canonical_digest(), key_a3.canonical_digest());
	assert_ne!(key_a1.validity, key_a3.validity);
	assert_ne!(key_b2.canonical_digest(), key_a3.canonical_digest());

	// Simulate Home / Federation ledger keyed by LogicalJudgmentKey canonical digest.
	let mut ledger: BTreeMap<String, RecordedVerdict> = BTreeMap::new();
	ledger.insert(
		key_a1.canonical_digest(),
		recorded(Verdict::Met, "old A verdict", &key_a1, 0),
	);
	assert!(!ledger.contains_key(&key_a3.canonical_digest()));

	let mut budget = NotYetBudget::standalone(GoalRevision(3));
	let stale_state = JudgmentState::VerdictReady {
		key: key_a1.clone(),
		verdict: ledger[&key_a1.canonical_digest()].clone(),
	};
	let rejected = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&stale_state,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready {
			validity: key_a3.validity.clone(),
			progress: ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
				evidence: Some(&evidence),
				attachment_digests: &digests,
				..Default::default()
			}),
		}),
	);
	assert_eq!(
		rejected.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			new_validity: None,
		}
	);

	// Re-evaluating back to stale rev 1 from rev 3 is ignored.
	let current = GoalJudgmentMachine::start(key_a3);
	let stale_reeval = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&current,
		&mut budget,
		JudgmentEvent::Reevaluate { new_key: key_a1 },
	);
	assert_eq!(stale_reeval.decision, JudgmentDecision::NoOp);
	assert_eq!(stale_reeval.state, current);
}

#[test]
fn inv11_handoff_retry_budget_plan_replace_split_merge_and_internal_startup_follow_adr_0213() {
	let mut budget = HandoffRetryBudget::default();
	let root = WorkLineageId(Uuid::from_u128(110));
	let replaced = WorkLineageId(Uuid::from_u128(111));
	let split_a = WorkLineageId(Uuid::from_u128(112));
	let split_b = WorkLineageId(Uuid::from_u128(113));
	let merged = WorkLineageId(Uuid::from_u128(114));
	let unknown = WorkLineageId(Uuid::from_u128(115));

	assert_eq!(budget.register_initial(root), 3);
	for (op, kind) in [
		(1, HandoffReRequestKind::InternalStartup),
		(2, HandoffReRequestKind::QuestionReply),
		(3, HandoffReRequestKind::Resend),
		(4, HandoffReRequestKind::InfraRecovery),
	] {
		assert_eq!(
			budget
				.record_re_request(Uuid::from_u128(op), root, kind)
				.unwrap(),
			HandoffOutcome::Allowed {
				lineage: root,
				remaining: 3,
			}
		);
	}

	let biz_1 = Uuid::from_u128(10);
	assert_eq!(
		budget
			.record_re_request(biz_1, root, HandoffReRequestKind::BusinessReRequest)
			.unwrap(),
		HandoffOutcome::Allowed {
			lineage: root,
			remaining: 2,
		}
	);
	// Duplicate delivery of the same business operation does not double-count.
	assert_eq!(
		budget
			.record_re_request(biz_1, root, HandoffReRequestKind::BusinessReRequest)
			.unwrap(),
		HandoffOutcome::Allowed {
			lineage: root,
			remaining: 2,
		}
	);

	// Task Plan replace (1 -> 1) and split (1 -> 2) inherit remaining allowance.
	assert_eq!(budget.split(root, &[replaced]).unwrap(), 2);
	assert_eq!(budget.split(replaced, &[split_a, split_b]).unwrap(), 2);

	assert_eq!(
		budget
			.record_re_request(
				Uuid::from_u128(11),
				split_a,
				HandoffReRequestKind::BusinessReRequest
			)
			.unwrap(),
		HandoffOutcome::Allowed {
			lineage: split_a,
			remaining: 1,
		}
	);

	// Merge adopts minimum remaining across parents (min(1, 2) = 1).
	assert_eq!(budget.merge(&[split_a, split_b], merged).unwrap(), 1);
	assert_eq!(budget.predecessors_of(merged), &[split_a, split_b]);

	// Unknown lineage cannot spend fresh budget and must conservatively inherit.
	assert!(
		budget
			.record_re_request(
				Uuid::from_u128(12),
				unknown,
				HandoffReRequestKind::BusinessReRequest
			)
			.is_err()
	);
	assert_eq!(
		budget
			.inherit_unknown_lineage(unknown, &[merged, split_b])
			.unwrap(),
		1
	);

	assert_eq!(
		budget
			.record_re_request(
				Uuid::from_u128(13),
				unknown,
				HandoffReRequestKind::BusinessReRequest
			)
			.unwrap(),
		HandoffOutcome::Allowed {
			lineage: unknown,
			remaining: 0,
		}
	);
	assert_eq!(
		budget
			.record_re_request(
				Uuid::from_u128(14),
				unknown,
				HandoffReRequestKind::BusinessReRequest
			)
			.unwrap(),
		HandoffOutcome::ExhaustedRequireHumanRequest {
			lineage: unknown,
			limit: 3,
		}
	);
}

#[test]
fn inv12_historical_journal_replay_and_mixed_version_reads_preserve_outcomes_and_reject_unproven_verdicts()
 {
	// Legacy Subnode Journal `JudgmentHold` event without a `cause` field still parses.
	let completed = serde_json::json!({"settled":{"queue":"reports","item":"ch-01","task":Uuid::from_u128(120),"outcome":{"completed":{"summary":"done","acp":null}}}});
	let change: Change = serde_json::from_value(completed).unwrap();
	assert!(
		matches!(change,Change::Settled{outcome:crate::topology::journal::Outcome::Completed{summary:Some(ref text),..},..} if text=="done")
	);
	let legacy_hold_json = serde_json::json!({
		"judgment_hold": {
			"queue": "reports",
			"item": "ch-01",
			"task": Uuid::from_u128(120),
			"held": true,
		}
	});
	let legacy_hold: Change = serde_json::from_value(legacy_hold_json).unwrap();
	assert!(matches!(
		legacy_hold,
		Change::JudgmentHold { held: true, .. }
	));

	// Legacy Standalone `JudgingProgress` migrates `consecutive_not_yet` as lower bound
	// without adopting its revision-less `VerdictRecord`.
	let legacy_record = VerdictRecord {
		run_id: Uuid::from_u128(121),
		response_epoch: 1,
		goal: "Ship report".into(),
		judgment: Judgment {
			unmet_criterion: None,
			correction: None,
			verdict: Verdict::Met,
			reason: "legacy met".into(),
		},
		model: None,
		same_family_judge: false,
		cost_nanocredits: Some(500),
		judged_at: Utc::now(),
		input_digest: None,
		identity: None,
	};
	let legacy_progress = JudgingProgress {
		pending: None,
		consecutive_not_yet: 4,
		budget: None,
		pending_goal_request: None,
		last: Some(Box::new(legacy_record)),
	};
	let mut migrated = NotYetBudget::from_legacy_progress(&legacy_progress, GoalRevision(2));
	assert_eq!(migrated.total(), 4);
	assert_eq!(migrated.stalled(), 0);

	// An unproven verdict whose validity fingerprint does not match the current key is rejected.
	let current_key = standalone_key(Uuid::from_u128(121), 2, 2, "current-validity");
	let unproven = recorded(
		Verdict::Met,
		"unproven legacy",
		&LogicalJudgmentKey {
			validity: validity("stale-validity"),
			..current_key.clone()
		},
		0,
	);
	let awaiting = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&GoalJudgmentMachine::start(current_key.clone()),
		&mut migrated,
		ready_evidence("current-validity", "p1"),
	)
	.state;
	let out = GoalJudgmentMachine::transition(
		JudgmentPolicy::standalone(),
		&awaiting,
		&mut migrated,
		JudgmentEvent::SettlementObserved(
			current_key.clone(),
			SettlementObservation::VerdictRecorded(unproven),
		),
	);
	assert_eq!(
		out.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			new_validity: Some(validity("stale-validity")),
		}
	);
	assert_eq!(migrated.total(), 4);

	// New domain state types round-trip cleanly through serde JSON.
	let round_tripped_budget: NotYetBudget =
		serde_json::from_str(&serde_json::to_string(&migrated).unwrap()).unwrap();
	assert_eq!(round_tripped_budget, migrated);
	let round_tripped_state: JudgmentState =
		serde_json::from_str(&serde_json::to_string(&out.state).unwrap()).unwrap();
	assert_eq!(round_tripped_state, out.state);
}

#[derive(Debug, Clone)]
enum Step {
	ObserveReady {
		validity_tag: u8,
		progress_tag: u8,
	},
	ObserveWait,
	ObserveVersionChange {
		new_validity: u8,
	},
	ObserveUnverifiable,
	ObserveGap {
		target: u8,
	},
	SettleNotStarted,
	SettleUnknown,
	SettleMalformed {
		attempt_index: u8,
	},
	SettleVerdict {
		verdict: u8,
		validity_tag: u8,
	},
	SettleOverflow,
	PrerequisiteSettled,
	Apply {
		progress_tag: u8,
	},
	Cancel,
	HumanAnswer {
		req: u8,
	},
	Reevaluate {
		epoch: i64,
		rev_delta: u64,
		validity_tag: u8,
	},
}

fn step_strategy() -> impl Strategy<Value = Step> {
	prop_oneof![
		(0u8..3, 0u8..3).prop_map(|(validity_tag, progress_tag)| Step::ObserveReady {
			validity_tag,
			progress_tag,
		}),
		Just(Step::ObserveWait),
		(0u8..3).prop_map(|new_validity| Step::ObserveVersionChange { new_validity }),
		Just(Step::ObserveUnverifiable),
		(0u8..2).prop_map(|target| Step::ObserveGap { target }),
		Just(Step::SettleNotStarted),
		Just(Step::SettleUnknown),
		(0u8..3).prop_map(|attempt_index| Step::SettleMalformed { attempt_index }),
		(0u8..3, 0u8..3).prop_map(|(verdict, validity_tag)| Step::SettleVerdict {
			verdict,
			validity_tag,
		}),
		Just(Step::SettleOverflow),
		Just(Step::PrerequisiteSettled),
		(0u8..3).prop_map(|progress_tag| Step::Apply { progress_tag }),
		Just(Step::Cancel),
		(0u8..3).prop_map(|req| Step::HumanAnswer { req }),
		(1i64..4, 0u64..2, 0u8..3).prop_map(|(epoch, rev_delta, validity_tag)| Step::Reevaluate {
			epoch,
			rev_delta,
			validity_tag,
		}),
	]
}

proptest! {
	#[test]
	fn model_safety_invariants_hold_across_arbitrary_event_sequences(
		is_work_queue in any::<bool>(),
		steps in prop::collection::vec(step_strategy(), 1..60),
	) {
		let policy = if is_work_queue {
			JudgmentPolicy::work_queue_item()
		} else {
			JudgmentPolicy::standalone()
		};
		let subject_id = Uuid::from_u128(500);
		let make_key = |epoch: i64, rev: u64, v: u8| {
			let v_tag = format!("v{v}");
			if is_work_queue {
				queue_key(subject_id, 1, 1, epoch, rev, &v_tag)
			} else {
				standalone_key(subject_id, epoch, rev, &v_tag)
			}
		};

		let mut budget = if is_work_queue {
			NotYetBudget::work_queue_item(GoalRevision(1))
		} else {
			NotYetBudget::standalone(GoalRevision(1))
		};
		let mut state = GoalJudgmentMachine::start(make_key(1, 1, 0));
		let mut consumed_answers = BTreeSet::new();
		let mut locked_keys = BTreeSet::new();

		for step in steps {
			let prev_rev = budget.goal_revision();
			let prev_total = budget.total();
			let prev_max_total = budget.effective_max_total();
			let prev_state = state.clone();

			let mut is_replay_answer = false;
			let mut is_reevaluate = false;
			let event = match step {
				Step::ObserveReady { validity_tag, progress_tag } => {
					ready_evidence(&format!("v{validity_tag}"), &format!("p{progress_tag}"))
				}
				Step::ObserveWait => {
					JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
						EvidencePrerequisiteRef::PodTeardown {
							participant_task_id: subject_id,
							generation: 1,
						},
					))
				}
				Step::ObserveVersionChange { new_validity } => {
					JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged {
						new_validity: validity(&format!("v{new_validity}")),
					})
				}
				Step::ObserveUnverifiable => {
					JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
						UnverifiableCause::AuthorityRevoked,
					))
				}
				Step::ObserveGap { target } => {
					JudgmentEvent::EvidenceObserved(EvidenceObservation::ConfirmedOutputGap {
						reason: "missing".into(),
						targets: BTreeSet::from([format!("part-{target}.md")]),
					})
				}
				Step::SettleNotStarted => {
					JudgmentEvent::SettlementObserved(state.key().clone(), SettlementObservation::NotStarted)
				}
				Step::SettleUnknown => {
					JudgmentEvent::SettlementObserved(state.key().clone(), SettlementObservation::InFlightUnknown {
						attempt_index: 0,
					})
				}
				Step::SettleMalformed { attempt_index } => {
					JudgmentEvent::SettlementObserved(
						state.key().clone(),
						SettlementObservation::MalformedResponse {
							attempt_index,
							parse_attempts: attempt_index.saturating_add(1),
							detail: "bad".into(),
						},
					)
				}
				Step::SettleVerdict { verdict, validity_tag } => {
					let v = match verdict {
						0 => Verdict::Met,
						1 => Verdict::NotYet,
						_ => Verdict::Impossible,
					};
					JudgmentEvent::SettlementObserved(state.key().clone(), SettlementObservation::VerdictRecorded(
						recorded(v, "reason", &LogicalJudgmentKey {
	   validity: validity(&format!("v{validity_tag}")),
	   ..state.key().clone()
	   }, 0),
					))
				}
				Step::SettleOverflow => {
					JudgmentEvent::SettlementObserved(state.key().clone(), SettlementObservation::ContextOverflow {
						attempt_index: 0,
					})
				}
				Step::PrerequisiteSettled => JudgmentEvent::PrerequisiteSettled,
				Step::Apply { progress_tag } => ready_evidence(state.key().validity.as_str(),&format!("p{progress_tag}")),
				Step::Cancel => JudgmentEvent::Cancelled { new_validity: None },
				Step::HumanAnswer { req } => {
					let id = HumanRequestId(Uuid::from_u128(1000 + u128::from(req)));
					is_replay_answer = consumed_answers.contains(&id);
					JudgmentEvent::HumanAnswered { request_id: id }
				}
				Step::Reevaluate { epoch, rev_delta, validity_tag } => {
					is_reevaluate = true;
					let next_rev = prev_rev.get().saturating_add(rev_delta);
					JudgmentEvent::Reevaluate {
						new_key: make_key(epoch, next_rev, validity_tag),
					}
				}
			};

			if let JudgmentEvent::HumanAnswered { request_id } = &event
				&& matches!(prev_state, JudgmentState::AwaitingHuman { .. })
			{
				consumed_answers.insert(*request_id);
			}

			let tr = GoalJudgmentMachine::transition(policy, &state, &mut budget, event.clone());
			let key_digest = state.key().canonical_digest();
			let locked_now = matches!(
				(&prev_state, &event),
				(
					JudgmentState::AwaitingSettlement { .. },
					JudgmentEvent::SettlementObserved(_,
						SettlementObservation::InFlightUnknown { .. }
							| SettlementObservation::VerdictRecorded(_),
					),
				) | (
					JudgmentState::PendingEvidence { .. },
					JudgmentEvent::SettlementObserved(_, SettlementObservation::VerdictRecorded(_)),
				)
			);
			if locked_now {
				locked_keys.insert(key_digest.clone());
			}
			if matches!(tr.decision, JudgmentDecision::AuthorizeDispatch { .. }) {
				prop_assert!(!locked_keys.contains(&key_digest));
			}
			state = tr.state;

			if budget.goal_revision() > prev_rev {
				consumed_answers.clear();
			}

			// Revision never moves backwards.
			prop_assert!(budget.goal_revision() >= prev_rev);

			// Parse retries never exceed max_parse_attempts.
			if let JudgmentDecision::RetryParse { next_attempt_index, .. } = tr.decision {
				prop_assert!(next_attempt_index < policy.max_parse_attempts);
			}

			// Fold requirement strictly follows mode.
			if let JudgmentDecision::Settle {
				outcome: TerminalJudgment::Met { requires_fold },..
			} = tr.decision
			{
				prop_assert_eq!(requires_fold, is_work_queue);
			}

			// Invalidation and waits never consume a correction round.
			if matches!(
				tr.decision,
				JudgmentDecision::RecoverOperation { .. }
					| JudgmentDecision::InvalidateVerdict { .. }
					| JudgmentDecision::EnterHold { .. }
			) {
				prop_assert_eq!(budget.total(), prev_total);
			}
			if let JudgmentDecision::InvalidateVerdict {
				retain_cost,
				consume_round,
				..
			} = tr.decision
			{
				prop_assert!(retain_cost);
				prop_assert!(!consume_round);
			}

			// Recovery ownership always matches the aggregate.
			if let JudgmentState::Hold { owner, .. } = &state {
				if is_work_queue {
					let is_item_hold = matches!(owner, RecoveryOwner::ItemJournalHold { .. });
					prop_assert!(is_item_hold);
				} else {
					let is_run_intervention = matches!(
						owner,
						RecoveryOwner::RunIntervention { run_id } if *run_id == subject_id
					);
					prop_assert!(is_run_intervention);
				}
			}

			// Replaying an already-consumed human answer never grants extra cycles.
			if is_replay_answer && !is_reevaluate && budget.goal_revision() == prev_rev {
				prop_assert_eq!(budget.effective_max_total(), prev_max_total);
			}

			// Work Queue mode never activates stalled tracking.
			if is_work_queue {
				prop_assert_eq!(budget.stalled(), 0);
			}
		}
	}

	#[test]
	fn handoff_budget_preserves_adr_0213_monotonicity_across_operations(
		ops in prop::collection::vec((0u8..5, 0u8..4, 0u8..4, 0u8..25), 1..50),
	) {
		let mut budget = HandoffRetryBudget::default();
		let ids: Vec<WorkLineageId> = (0u128..6)
			.map(|i| WorkLineageId(Uuid::from_u128(2000 + i)))
			.collect();
		budget.register_initial(ids[0]);
		budget.register_initial(ids[1]);

		for (kind_tag, a, b, op_tag) in ops {
			let lineage_a = ids[usize::from(a)];
			let lineage_b = ids[usize::from(b)];
			let op_id = Uuid::from_u128(3000 + u128::from(op_tag));
			match kind_tag {
				0 => {
					let _ = budget.record_re_request(
						op_id,
						lineage_a,
						HandoffReRequestKind::BusinessReRequest,
					);
				}
				1 => {
					let before = budget.remaining(lineage_a);
					let _ = budget.record_re_request(
						op_id,
						lineage_a,
						HandoffReRequestKind::InternalStartup,
					);
					prop_assert_eq!(budget.remaining(lineage_a), before);
				}
				2 => {
					let before = budget.remaining(lineage_a);
					let _ = budget.record_re_request(
						op_id,
						lineage_a,
						HandoffReRequestKind::QuestionReply,
					);
					prop_assert_eq!(budget.remaining(lineage_a), before);
				}
				3 => {
					let parent_rem = budget.remaining(lineage_a);
					let child = ids[usize::from(b).max(2)];
					if let Ok(rem) = budget.split(lineage_a, &[child]) {
						prop_assert_eq!(Some(rem), parent_rem);
						prop_assert!(budget.remaining(child).unwrap() <= parent_rem.unwrap());
					}
				}
				_ => {
					let child = ids[4];
					if let (Some(ra), Some(rb)) =
						(budget.remaining(lineage_a), budget.remaining(lineage_b))
						&& let Ok(rem) = budget.merge(&[lineage_a, lineage_b], child)
					{
						prop_assert!(rem <= ra.min(rb));
					}
				}
			}

			for &id in &ids {
				if let Some(rem) = budget.remaining(id) {
					prop_assert!(rem <= budget.limit());
				}
			}
		}
	}
}

#[test]
fn nested_evidence_round_trips() {
	for observation in [
		EvidenceObservation::PrerequisiteInProgress(EvidencePrerequisiteRef::PodTeardown {
			participant_task_id: Uuid::from_u128(7),
			generation: 2,
		}),
		EvidenceObservation::Unverifiable(UnverifiableCause::ContextOverflow),
	] {
		let encoded = serde_json::to_string(&observation).unwrap();
		assert_eq!(
			serde_json::from_str::<EvidenceObservation>(&encoded).unwrap(),
			observation
		);
	}
}

#[test]
fn republishing_the_same_artifact_is_not_progress() {
	let file = |version, digest: &str| PublishedFile {
		path: "a".into(),
		bytes: 3,
		version,
		digest: digest.into(),
	};
	let compute = |files| {
		ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&Evidence {
				files,
				..Default::default()
			}),
			..Default::default()
		})
	};
	let first = compute(vec![file(1, "abc")]);
	assert_eq!(first, compute(vec![file(2, "abc"), file(1, "abc")]));
	assert_ne!(first, compute(vec![file(1, "abc"), file(2, "xyz")]));
}

#[test]
fn hold_recovery_and_finalized_post_verdict_evidence() {
	let policy = JudgmentPolicy::standalone();
	let key = standalone_key(Uuid::from_u128(40), 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let ready = JudgmentState::VerdictReady {
		key: key.clone(),
		verdict: recorded(Verdict::Met, "ok", &key, 0),
	};
	let blocked = GoalJudgmentMachine::transition(
		policy,
		&ready,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
			UnverifiableCause::ContextOverflow,
		)),
	);
	let recovered = GoalJudgmentMachine::transition(
		policy,
		&blocked.state,
		&mut budget,
		JudgmentEvent::Reevaluate {
			new_key: key.clone(),
		},
	);
	assert_eq!(recovered.state, ready);
	let wait = GoalJudgmentMachine::transition(
		policy,
		&ready,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			EvidencePrerequisiteRef::PodTeardown {
				participant_task_id: Uuid::from_u128(7),
				generation: 2,
			},
		)),
	);
	for state in [&ready, &wait.state] {
		let missing = GoalJudgmentMachine::transition(
			policy,
			state,
			&mut budget,
			JudgmentEvent::EvidenceObserved(EvidenceObservation::ConfirmedIrrecoverableInput {
				reason: "removed".into(),
			}),
		);
		assert_eq!(missing.state, *state);
	}
	let gap = GoalJudgmentMachine::transition(
		policy,
		&wait.state,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::ConfirmedOutputGap {
			reason: "missing".into(),
			targets: BTreeSet::new(),
		}),
	);
	assert_eq!(gap.state, ready);
	assert_eq!(budget.total(), 0);
}

#[test]
fn authority_revocation_while_in_recoverable_hold_discards_preserved_verdict_for_run_and_item() {
	for (policy, key) in [
		(
			JudgmentPolicy::standalone(),
			standalone_key(Uuid::from_u128(901), 1, 1, "v1"),
		),
		(
			JudgmentPolicy::work_queue_item(),
			queue_key(Uuid::from_u128(902), 1, 1, 1, 1, "v1"),
		),
	] {
		let mut budget = match policy.mode {
			JudgmentMode::Standalone => NotYetBudget::standalone(GoalRevision(1)),
			JudgmentMode::WorkQueueItem => NotYetBudget::work_queue_item(GoalRevision(1)),
		};
		let start = GoalJudgmentMachine::start(key.clone());
		let checking = GoalJudgmentMachine::transition(
			policy,
			&start,
			&mut budget,
			ready_evidence("v1", "p1"),
		);
		let met = recorded(Verdict::Met, "passed", &key, 0);
		let rechecking = GoalJudgmentMachine::transition(
			policy,
			&checking.state,
			&mut budget,
			JudgmentEvent::SettlementObserved(
				key.clone(),
				SettlementObservation::VerdictRecorded(met),
			),
		);
		assert!(matches!(
			rechecking.state,
			JudgmentState::VerdictReady { .. }
		));
		// Enter a recoverable Hold while preserving the Met verdict.
		let held = GoalJudgmentMachine::transition(
			policy,
			&rechecking.state,
			&mut budget,
			JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
				UnverifiableCause::ContextOverflow,
			)),
		);
		assert!(matches!(
			held.state,
			JudgmentState::Hold {
				cause: HoldCause::ContextOverflow,
				preserved_verdict: Some(_),
				..
			}
		));
		// Revoke authority while already in Hold: must discard the preserved verdict.
		let revoked = GoalJudgmentMachine::transition(
			policy,
			&held.state,
			&mut budget,
			JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
				UnverifiableCause::AuthorityRevoked,
			)),
		);
		assert!(matches!(revoked.state, JudgmentState::Invalidated { .. }));
		// Even if identical evidence returns and the same key is reevaluated,
		// the pre-revocation receipt must be invalidated, never rechecked or adopted.
		let reevaluated = GoalJudgmentMachine::transition(
			policy,
			&revoked.state,
			&mut budget,
			JudgmentEvent::Reevaluate {
				new_key: key.clone(),
			},
		);
		assert!(matches!(
			reevaluated.state,
			JudgmentState::Invalidated {
				retain_cost: true,
				..
			}
		));
		assert_eq!(
			reevaluated.decision,
			JudgmentDecision::InvalidateVerdict {
				retain_cost: true,
				consume_round: false,
				new_validity: None,
			}
		);
		// A fresh response epoch may start a new judgment.
		let fresh_key = LogicalJudgmentKey {
			response_epoch: key.response_epoch + 1,
			..key.clone()
		};
		let fresh = GoalJudgmentMachine::transition(
			policy,
			&revoked.state,
			&mut budget,
			JudgmentEvent::Reevaluate {
				new_key: fresh_key.clone(),
			},
		);
		assert!(matches!(
			fresh.state,
			JudgmentState::PendingEvidence { ref key, .. } if *key == fresh_key
		));

		// Ambiguous settlement keeps auto-resend forbidden when authority is
		// revoked, and invalidates any late verdict for that attempt instead of
		// adopting it.
		let mut amb_budget = match policy.mode {
			JudgmentMode::Standalone => NotYetBudget::standalone(GoalRevision(1)),
			JudgmentMode::WorkQueueItem => NotYetBudget::work_queue_item(GoalRevision(1)),
		};
		let amb_checking = GoalJudgmentMachine::transition(
			policy,
			&GoalJudgmentMachine::start(key.clone()),
			&mut amb_budget,
			ready_evidence("v1", "p1"),
		);
		let ambiguous = GoalJudgmentMachine::transition(
			policy,
			&amb_checking.state,
			&mut amb_budget,
			JudgmentEvent::SettlementObserved(
				key.clone(),
				SettlementObservation::InFlightUnknown { attempt_index: 0 },
			),
		);
		let after_revoke = GoalJudgmentMachine::transition(
			policy,
			&ambiguous.state,
			&mut amb_budget,
			JudgmentEvent::EvidenceObserved(EvidenceObservation::Unverifiable(
				UnverifiableCause::AuthorityRevoked,
			)),
		);
		assert!(matches!(
			after_revoke.state,
			JudgmentState::Hold {
				cause: HoldCause::SettlementAmbiguousRevoked { attempt_index: 0 },
				preserved_verdict: None,
				..
			}
		));
		let recheck_same = GoalJudgmentMachine::transition(
			policy,
			&after_revoke.state,
			&mut amb_budget,
			JudgmentEvent::Reevaluate {
				new_key: key.clone(),
			},
		);
		assert_eq!(recheck_same.decision, JudgmentDecision::CheckSettlement);
		let late_met = recorded(Verdict::Met, "passed", &key, 0);
		let settled_late = GoalJudgmentMachine::transition(
			policy,
			&after_revoke.state,
			&mut amb_budget,
			JudgmentEvent::SettlementObserved(
				key.clone(),
				SettlementObservation::VerdictRecorded(late_met),
			),
		);
		assert!(matches!(
			settled_late.state,
			JudgmentState::Invalidated {
				retain_cost: true,
				..
			}
		));
		assert_eq!(
			settled_late.decision,
			JudgmentDecision::InvalidateVerdict {
				retain_cost: true,
				consume_round: false,
				new_validity: None,
			}
		);
	}
}

#[test]
fn provider_outage_does_not_exhaust_malformed_response_parse_retry_budget() {
	let policy = JudgmentPolicy::standalone();
	let key = standalone_key(Uuid::from_u128(904), 1, 1, "v1");
	let mut budget = NotYetBudget::standalone(GoalRevision(1));
	let checking = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key.clone()),
		&mut budget,
		ready_evidence("v1", "p1"),
	);
	let after_outage = GoalJudgmentMachine::transition(
		policy,
		&checking.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::ProviderFailure {
				attempt_index: 0,
				kind: ProviderFailureKind::Outage,
				retryable: true,
			},
		),
	);
	assert_eq!(
		after_outage.decision,
		JudgmentDecision::RetryProviderFailure {
			next_attempt_index: 1,
			kind: ProviderFailureKind::Outage,
		}
	);
	let first_malformed = GoalJudgmentMachine::transition(
		policy,
		&after_outage.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::MalformedResponse {
				attempt_index: 1,
				parse_attempts: 1,
				detail: "truncated json".into(),
			},
		),
	);
	assert_eq!(
		first_malformed.decision,
		JudgmentDecision::RetryParse {
			next_attempt_index: 2,
			detail: "truncated json".into(),
		}
	);
	let second_malformed = GoalJudgmentMachine::transition(
		policy,
		&first_malformed.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::MalformedResponse {
				attempt_index: 2,
				parse_attempts: 2,
				detail: "still invalid".into(),
			},
		),
	);
	assert!(matches!(
		second_malformed.decision,
		JudgmentDecision::Settle {
			outcome: TerminalJudgment::Failed { .. },
			..
		}
	));
}

#[test]
fn observation_only_refers_the_paid_decision_once_without_a_correction() {
	for (policy, key, mut budget, expected) in [
		(
			JudgmentPolicy::standalone(),
			standalone_key(Uuid::new_v4(), 1, 1, "v"),
			NotYetBudget::standalone(GoalRevision(1)),
			Referral::Requester,
		),
		(
			JudgmentPolicy::work_queue_item(),
			queue_key(Uuid::new_v4(), 1, 1, 1, 1, "v"),
			NotYetBudget::work_queue_item(GoalRevision(1)),
			Referral::Conductor,
		),
	] {
		let state = JudgmentState::VerdictReady {
			verdict: recorded(
				Verdict::ObservationGap,
				"Read coverage unavailable",
				&key,
				0,
			),
			key,
		};
		let step =
			GoalJudgmentMachine::transition(policy, &state, &mut budget, ready_evidence("v", "p"));
		assert!(
			matches!(step.decision,JudgmentDecision::Settle { receipt:Some(_), outcome:TerminalJudgment::ObservationGap {refer_to,..} } if refer_to==expected)
		);
		assert_eq!(
			GoalJudgmentMachine::transition(
				policy,
				&step.state,
				&mut budget,
				ready_evidence("v", "p")
			)
			.decision,
			JudgmentDecision::NoOp
		);
		assert_eq!(budget.total(), 0);
	}
}

#[test]
fn historical_holds_recheck_the_target_and_retain_the_paid_attempt() {
	use serde_json::{from_value, json};
	let key = standalone_key(Uuid::new_v4(), 1, 1, "original");
	let verdict = recorded(Verdict::Met, "complete", &key, 2);
	for cause in [
		"layer_unsaved",
		"layer_outcome_lost",
		"missing_recovery_owner",
		"capability_mismatch",
		"authority_revoked",
	] {
		assert!(from_value::<HoldCause>(json!(cause)).is_err());
		let wire = json!({"state":"hold","key":key,"cause":cause,"owner":{"owner":"item_journal_hold","cause":cause},"preserved_verdict":verdict});
		let state = from_value::<JudgmentState>(wire).unwrap();
		if cause == "authority_revoked" {
			assert!(matches!(
				state,
				JudgmentState::Invalidated {
					retain_cost: true,
					..
				}
			));
		} else {
			assert_eq!(
				state,
				JudgmentState::VerdictReady {
					key: key.clone(),
					verdict: verdict.clone()
				}
			);
		}
	}
	for cause in [
		HoldCause::ContextOverflow,
		HoldCause::JudgeFailureLimitReached,
		HoldCause::NoDistinctJudgeFamily,
		HoldCause::InvestigationAllowanceExhausted,
		HoldCause::SettlementAmbiguous { attempt_index: 2 },
		HoldCause::SettlementAmbiguousRevoked { attempt_index: 2 },
	] {
		let state = enter_hold(key.clone(), cause, None, Some(2)).state;
		assert_eq!(from_value::<JudgmentState>(json!(state)).unwrap(), state);
	}
}
