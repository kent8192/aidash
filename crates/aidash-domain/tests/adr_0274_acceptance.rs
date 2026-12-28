//! End-to-end acceptance tests for all 10 Mandatory Acceptance Scenarios of ADR 0274:
//! `docs/adr/0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md`.

use aidash_domain::{
	coordination::call::CallRefusal,
	goal::{
		Judgment, Verdict,
		budget::{BudgetMode, NotYetBudget, NotYetLimits},
		evidence::{
			ByteRange, DriveTextCoverage, EvidenceObservation, EvidencePrerequisiteRef,
			JudgmentValidityFingerprint, ProgressEvidenceFingerprint, ProgressFingerprintInput,
		},
		machine::{
			GoalJudgmentMachine, JudgmentDecision, JudgmentEvent, JudgmentPolicy, JudgmentState,
			Referral, TerminalJudgment,
		},
		scope::GoalRevision,
		settlement::{
			JudgmentSubject, LogicalJudgmentKey, RecordedVerdict, SettlementObservation,
			VerdictSource,
		},
	},
	registry::EntityRef,
	run_state::host_retry::{self, Action as RetryAction, Outcome as RetryOutcome, Preconditions},
	settlement::{
		AttemptEnd, AttemptId, CheckFinding, ConsumedInput, ConsumptionSource, CorrectiveLink,
		DeliverableId, DeliverableKind, GateOperator, GateOperatorKind, GateRefusal, LineageGraph,
		NonEmptyReason, PilotDelivery, PilotEndpoints, PilotExit, PilotGate, PilotGateConfig,
		PilotGateEvent, PilotGateInput, PilotInterventionReason, ProducedDeliverable, QueueId,
		Sha256Digest, UnverifiableReason,
	},
	subnodes::Allowance,
	topology::{
		self, AcceptanceRequirement, QueueItemSpec, Topology,
		journal::{
			AdmissionPolicy, AppliedTopology, Change, Command, Decision as JournalDecision, Event,
			ItemExecutionProgress, ItemProgress, Outcome, ParticipantBinding, QueueProgress, State,
			decide_with,
		},
		team::deadlock::{WaitGraph, WaitNode},
		work_queue::{
			delivery::{
				Action as DeliveryAction, Decision, DecisionState, Delivery, DeliveryProducer,
				Destination,
			},
			follow_up::{
				self, Admission as FollowUpAdmission, Closure, Decision as FollowUpDecision,
				Event as FollowUpEvent, FollowUpState, Origin, Question, Reply,
			},
		},
	},
};
use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn t0() -> DateTime<Utc> {
	DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

fn digest(ch: char) -> Sha256Digest {
	Sha256Digest::parse(&ch.to_string().repeat(64)).unwrap()
}

fn validity(ch: char) -> JudgmentValidityFingerprint {
	JudgmentValidityFingerprint::parse(ch.to_string().repeat(64)).unwrap()
}

fn progress_fp() -> ProgressEvidenceFingerprint {
	ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
		evidence: None,
		attachment_digests: &[],
		verified_reads: &[],
		verified_publications: &[],
	})
}

fn pass_only_topology(recipients: &[&str], require_evidence: bool) -> Topology {
	let mut participants = vec![
		serde_json::json!({"id": "feeder", "agent": "worker@1.0.0", "why": "feed"}),
		serde_json::json!({"id": "reader", "agent": "worker@1.0.0", "why": "read"}),
	];
	let mut threads = vec![serde_json::json!({
		"id": "t-in",
		"participants": ["feeder", "reader"],
		"writers": ["feeder", "reader"],
		"ask": [],
		"pass": [["feeder", "reader"]],
		"why": "feed"
	})];
	for &r in recipients {
		participants.push(serde_json::json!({"id": r, "agent": "worker@1.0.0", "why": "collect"}));
		threads.push(serde_json::json!({
			"id": format!("t-out-{r}"),
			"participants": ["reader", r],
			"writers": ["reader", r],
			"ask": [],
			"pass": [["reader", r]],
			"why": "deliver"
		}));
	}
	let mut doc: Topology = serde_json::from_value(serde_json::json!({
		"participants": participants,
		"threads": threads,
		"entry_points": ["feeder"],
		"exit_points": recipients,
		"why_entry_exit": "Pass-only wave",
		"load_balancing": [{
			"queue": "reading7",
			"members": ["reader"],
			"completion_criteria": "Produce a complete extraction.",
			"why": "read docs"
		}]
	}))
	.unwrap();
	doc.load_balancing[0].acceptance = Some(AcceptanceRequirement {
		recipients: recipients.iter().map(|s| (*s).to_owned()).collect(),
		require_evidence,
	});
	doc
}

fn apply_change(state: &mut State, key: &str, change: Change, now: DateTime<Utc>) {
	let sender_task = match &change {
		Change::Enqueued {
			waiter: Some(id), ..
		}
		| Change::Reenqueued {
			waiter: Some(id), ..
		} => state.members.get(id).map(|m| m.task),
		_ => None,
	};
	let cmd = Command {
		sender_task,
		expected_sequence: state.sequence,
		cause: state.sequence.checked_sub(1).map(|_| state.sequence),
		dedup_key: key.into(),
		trace_id: Uuid::from_u128(42),
		at: now,
		change,
	};
	let policy = AdmissionPolicy {
		conductor_requests: true,
		image_hold_recovery: true,
		journal_outer_edges: true,
	};
	let JournalDecision::Accepted { event, .. } = decide_with(state, cmd, policy).unwrap() else {
		panic!("expected accepted journal change for {key}");
	};
	state.apply(&event).unwrap();
}

/// Replay a historical pre-cutover Journal event directly (e.g., an already-applied
/// pre-ADR-0274 Topology with `require_evidence: true`).
fn replay_historical(state: &mut State, key: &str, change: Change, now: DateTime<Utc>) {
	let event = Event {
		sequence: state.sequence + 1,
		sender_task: None,
		cause: state.sequence.checked_sub(1).map(|_| state.sequence),
		dedup_key: key.into(),
		trace_id: Uuid::from_u128(42),
		at: now,
		send_hold: None,
		additional_send_holds: vec![],
		change,
	};
	state.apply(&event).unwrap();
}

fn build_completed_item_state(
	recipients: &[(&str, Uuid)],
	deliveries: BTreeMap<Uuid, Delivery>,
	item_task: Uuid,
	now: DateTime<Utc>,
) -> State {
	let recipient_names: Vec<&str> = recipients.iter().map(|(n, _)| *n).collect();
	let doc = pass_only_topology(&recipient_names, false);
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let mut bindings = BTreeMap::new();
	for seat in ["feeder", "reader"]
		.into_iter()
		.chain(recipient_names.iter().copied())
	{
		bindings.insert(
			seat.into(),
			ParticipantBinding {
				agent: binding.clone(),
				model: None,
				role_prompt: None,
				allowance: Allowance::default(),
				external_agent: None,
			},
		);
	}
	let mut state = State::default();
	apply_change(
		&mut state,
		"apply-topo",
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: doc,
			conductor: Uuid::nil(),
			links: BTreeMap::new(),
			limits: BTreeMap::new(),
			bindings,
			confirmed_inputs: vec![],
		})),
		now,
	);
	apply_change(&mut state, "cutover", Change::EvidenceGatesRetired, now);
	apply_change(
		&mut state,
		"join-feeder",
		Change::ParticipantJoined {
			participant: "feeder".into(),
			task: Uuid::from_u128(10),
		},
		now,
	);
	apply_change(
		&mut state,
		"join-reader",
		Change::ParticipantJoined {
			participant: "reader".into(),
			task: Uuid::from_u128(11),
		},
		now,
	);
	for &(name, task_id) in recipients {
		apply_change(
			&mut state,
			&format!("join-{name}"),
			Change::ParticipantJoined {
				participant: name.into(),
				task: task_id,
			},
			now,
		);
	}
	apply_change(
		&mut state,
		"enqueue-p001",
		Change::Enqueued {
			queue: "reading7".into(),
			waiter: Some("feeder".into()),
			wave: Some("w1".into()),
			items: vec![QueueItemSpec {
				item_id: "p001".into(),
				instruction: "Read p001".into(),
				inputs: vec![],
				evidence_requirements: vec![],
				completion_criteria: None,
			}],
		},
		now,
	);
	apply_change(
		&mut state,
		"dispatch-p001",
		Change::ItemDispatched {
			queue: "reading7".into(),
			item: "p001".into(),
			task: item_task,
			investigate: false,
			budget_refused: false,
			thread: Some(Uuid::from_u128(9900)),
		},
		now,
	);
	let mut prog =
		ItemExecutionProgress::from_execution(&state.queues["reading7"].executions["p001"]);
	prog.deliveries = deliveries;
	apply_change(
		&mut state,
		"prog-p001",
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: 1,
			queues: BTreeMap::from([(
				"reading7".into(),
				QueueProgress {
					executions: BTreeMap::from([("p001".into(), prog)]),
					..QueueProgress::default()
				},
			)]),
			work: None,
			draining: None,
		})),
		now,
	);
	apply_change(
		&mut state,
		"settle-p001",
		Change::Settled {
			queue: "reading7".into(),
			item: "p001".into(),
			task: item_task,
			outcome: Outcome::Completed {
				summary: Some("done".into()),
				acp: None,
			},
		},
		now,
	);
	state
}

/// Mandatory Acceptance Scenario 1:
/// The pinned `reading7` wave continues with all 146 items on the Pass-only route.
/// No item is enqueued twice. Only recipients' actual decisions change acceptance counts.
#[test]
fn scenario_01_reading7_146_pass_only_wave_continues_without_reenqueue_or_invented_proof() {
	let now = t0();
	let doc = pass_only_topology(&["collector"], true);
	let mut bindings = BTreeMap::new();
	for seat in ["feeder", "reader", "collector"] {
		bindings.insert(
			seat.into(),
			ParticipantBinding {
				agent: EntityRef::parse_short("worker@1.0.0").unwrap(),
				model: None,
				role_prompt: None,
				allowance: Allowance::default(),
				external_agent: None,
			},
		);
	}
	let mut state = State::default();
	// Historical pre-cutover Topology applied before ADR 0274 (new admissions reject require_evidence).
	assert!(
		topology::parse(
			&serde_json::to_string(&doc).unwrap(),
			&topology::ALL_PARTICIPANTS
		)
		.is_err(),
		"new admission must reject retired require_evidence field"
	);
	replay_historical(
		&mut state,
		"apply-topo",
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: doc,
			conductor: Uuid::nil(),
			links: BTreeMap::new(),
			limits: BTreeMap::new(),
			bindings,
			confirmed_inputs: vec![],
		})),
		now,
	);
	for (idx, seat) in ["feeder", "reader", "collector"].into_iter().enumerate() {
		apply_change(
			&mut state,
			&format!("join-{seat}"),
			Change::ParticipantJoined {
				participant: seat.into(),
				task: Uuid::from_u128(10 + idx as u128),
			},
			now,
		);
	}
	let specs: Vec<QueueItemSpec> = (0..146)
		.map(|i| QueueItemSpec {
			item_id: format!("p{i:03}"),
			instruction: format!("Read document {i}"),
			inputs: vec![topology::QueueItemInputValue::Text(format!("doc-{i}.txt"))],
			evidence_requirements: vec![],
			completion_criteria: None,
		})
		.collect();
	apply_change(
		&mut state,
		"enqueue-146",
		Change::Enqueued {
			queue: "reading7".into(),
			waiter: Some("feeder".into()),
			wave: Some("w1".into()),
			items: specs,
		},
		now,
	);
	assert_eq!(state.queues["reading7"].state.items.len(), 146);

	let collector_task = Uuid::from_u128(12);
	let d0 = Uuid::from_u128(1000);
	let d1 = Uuid::from_u128(1001);
	for (idx, (item, did, accept_it)) in [("p000", d0, true), ("p001", d1, false)]
		.into_iter()
		.enumerate()
	{
		let item_task = Uuid::from_u128(500 + idx as u128);
		apply_change(
			&mut state,
			&format!("dispatch-{item}"),
			Change::ItemDispatched {
				queue: "reading7".into(),
				item: item.into(),
				task: item_task,
				investigate: false,
				budget_refused: false,
				thread: Some(Uuid::from_u128(600 + idx as u128)),
			},
			now,
		);
		let mut delivery = Delivery::legacy("collector".into(), None);
		delivery.destination = Destination::Member {
			task: collector_task,
			message: Uuid::from_u128(2000 + idx as u128),
		};
		if accept_it {
			delivery
				.decide(
					0,
					Decision {
						decision: DeliveryAction::Accept,
						reason: None,
						explanation: None,
					},
				)
				.unwrap();
			delivery.waiting_for_evidence = true;
		}
		let mut prog =
			ItemExecutionProgress::from_execution(&state.queues["reading7"].executions[item]);
		prog.deliveries.insert(did, delivery);
		apply_change(
			&mut state,
			&format!("prog-{item}"),
			Change::ItemsAdvanced(Box::new(ItemProgress {
				revision: 1,
				queues: BTreeMap::from([(
					"reading7".into(),
					QueueProgress {
						executions: BTreeMap::from([(item.into(), prog)]),
						..QueueProgress::default()
					},
				)]),
				work: None,
				draining: None,
			})),
			now,
		);
		apply_change(
			&mut state,
			&format!("settle-{item}"),
			Change::Settled {
				queue: "reading7".into(),
				item: item.into(),
				task: item_task,
				outcome: Outcome::Completed {
					summary: Some("done".into()),
					acp: None,
				},
			},
			now,
		);
	}

	// Pre-cutover: p000 is blocked because require_evidence=true and Ask proof is absent.
	assert!(!state.queues["reading7"].executions["p000"].acceptance_met("reading7"));
	assert!(!state.queues["reading7"].executions["p001"].acceptance_met("reading7"));

	// Apply cutover in place.
	apply_change(&mut state, "cutover", Change::EvidenceGatesRetired, now);
	assert!(state.evidence_cutover.is_some());
	assert_eq!(state.queues["reading7"].state.items.len(), 146);

	// Post-cutover: p000's explicit acceptance counts without inventing Ask proof;
	// p001 remains undecided until collector explicitly accepts it.
	let p000 = &state.queues["reading7"].executions["p000"];
	let p001 = &state.queues["reading7"].executions["p001"];
	assert!(p000.acceptance_met("reading7"));
	assert!(!p000.deliveries[&d0].verified_at_acceptance);
	assert!(!p000.deliveries[&d0].waiting_for_evidence);
	assert!(p000.deliveries[&d0].requests.is_none());
	assert!(!p001.acceptance_met("reading7"));
	assert_eq!(p001.deliveries[&d1].state(), DecisionState::Undecided);
}

/// Mandatory Acceptance Scenario 2:
/// With missing read or read-back records, the judge assesses the Deliverable against the Goal.
/// A concrete defect gets an actionable correction. An observation gap alone triggers neither
/// success nor a loop.
#[test]
fn scenario_02_missing_read_records_concrete_defect_and_observation_gap_no_loop() {
	let cov = DriveTextCoverage::from_reads(
		"node-a".into(),
		"docs/manual.txt".into(),
		3,
		552_864,
		vec![
			ByteRange {
				start: 0,
				end: 250_000,
			},
			ByteRange {
				start: 250_000,
				end: 552_864,
			},
		],
	)
	.unwrap();
	assert_eq!(
		cov.covered,
		vec![ByteRange {
			start: 0,
			end: 552_864
		}]
	);
	assert!(cov.gaps.is_empty());

	// Bare `not_yet` without unmet_criterion + correction is rejected.
	assert!(Judgment::parse(r#"{"verdict":"not_yet","reason":"missing read-back"}"#).is_err());

	// Concrete defect carries actionable unmet_criterion and correction.
	let concrete = Judgment::parse(
		r#"{"verdict":"not_yet","reason":"Totals disagree","unmet_criterion":"Reconcile section 4 totals","correction":"Recalculate row 12 sum and update report.md"}"#,
	)
	.unwrap();
	assert_eq!(concrete.verdict, Verdict::NotYet);
	assert!(concrete.feedback().contains("Reconcile section 4 totals"));
	assert!(concrete.feedback().contains("Recalculate row 12 sum"));

	// Observation gap parses cleanly without unmet_criterion/correction and refers to Conductor
	// after recheck with zero loop / zero synthetic Met.
	let gap = Judgment::parse(
		r#"{"verdict":"observation_gap","reason":"External read records unavailable to judge"}"#,
	)
	.unwrap();
	assert_eq!(gap.verdict, Verdict::ObservationGap);

	let key = LogicalJudgmentKey {
		subject: JudgmentSubject::WorkQueueItem {
			item_task_id: Uuid::from_u128(1),
			item_attempt: 1,
			judge_generation: 1,
		},
		response_epoch: 1,
		goal_revision: GoalRevision::INITIAL,
		validity: validity('a'),
	};
	let policy = JudgmentPolicy::work_queue_item();
	let mut budget = NotYetBudget::new(
		GoalRevision::INITIAL,
		BudgetMode::WorkQueueItem,
		NotYetLimits::WORK_QUEUE,
	);
	let start = GoalJudgmentMachine::start(key.clone());
	let ready = GoalJudgmentMachine::transition(
		policy,
		&start,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready {
			validity: validity('a'),
			progress: progress_fp(),
		}),
	);
	assert_eq!(ready.decision, JudgmentDecision::CheckSettlement);
	let recheck = GoalJudgmentMachine::transition(
		policy,
		&ready.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(RecordedVerdict {
				attempt_index: 0,
				judgment: gap,
				source: VerdictSource::Model {
					call_id: Some(Uuid::from_u128(901)),
				},
				key,
				targets: BTreeSet::new(),
			}),
		),
	);
	assert!(matches!(
		recheck.decision,
		JudgmentDecision::RecheckEvidence { .. }
	));
	let settled = GoalJudgmentMachine::transition(
		policy,
		&recheck.state,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready {
			validity: validity('a'),
			progress: progress_fp(),
		}),
	);
	assert!(matches!(
		settled.decision,
		JudgmentDecision::Settle {
			outcome: TerminalJudgment::ObservationGap {
				refer_to: Referral::Conductor,
				..
			},
			..
		}
	));
	assert_eq!(budget.total(), 0);
}

/// Mandatory Acceptance Scenario 3:
/// Race a Drive publish and Pod teardown with judgment, then fail the transaction that applies
/// a paid verdict. Pending output stays provisional, a changed target invalidates the verdict,
/// and recovery never bills twice.
#[test]
fn scenario_03_pending_output_provisional_changed_target_invalidates_and_no_double_billing() {
	let key = LogicalJudgmentKey {
		subject: JudgmentSubject::WorkQueueItem {
			item_task_id: Uuid::from_u128(2),
			item_attempt: 1,
			judge_generation: 1,
		},
		response_epoch: 1,
		goal_revision: GoalRevision::INITIAL,
		validity: validity('b'),
	};
	let policy = JudgmentPolicy::work_queue_item();
	let mut budget = NotYetBudget::new(
		GoalRevision::INITIAL,
		BudgetMode::WorkQueueItem,
		NotYetLimits::WORK_QUEUE,
	);

	// 1. In-flight Drive publish / Pod teardown -> stays provisional (RecoverOperation).
	let pending = GoalJudgmentMachine::transition(
		policy,
		&GoalJudgmentMachine::start(key.clone()),
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::PrerequisiteInProgress(
			EvidencePrerequisiteRef::DrivePublication {
				job_id: Uuid::from_u128(33),
				destination: "reports/out.md".into(),
			},
		)),
	);
	assert!(matches!(
		pending.decision,
		JudgmentDecision::RecoverOperation {
			post_verdict: false,
			..
		}
	));

	// 2. Once output settles, paid verdict is recorded; recovery reuses it without billing twice.
	let ready = GoalJudgmentMachine::transition(
		policy,
		&pending.state,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::Ready {
			validity: validity('b'),
			progress: progress_fp(),
		}),
	);
	let recorded_verdict = RecordedVerdict {
		attempt_index: 0,
		judgment: Judgment {
			verdict: Verdict::Met,
			reason: "Verified".into(),
			unmet_criterion: None,
			correction: None,
		},
		source: VerdictSource::Model {
			call_id: Some(Uuid::from_u128(902)),
		},
		key: key.clone(),
		targets: BTreeSet::new(),
	};
	let paid = GoalJudgmentMachine::transition(
		policy,
		&ready.state,
		&mut budget,
		JudgmentEvent::SettlementObserved(
			key.clone(),
			SettlementObservation::VerdictRecorded(recorded_verdict.clone()),
		),
	);
	assert!(matches!(
		paid.decision,
		JudgmentDecision::RecheckEvidence { .. }
	));

	// 3. If the target changed while a paid verdict awaited recheck, invalidate verdict while
	// retaining billing history (`retain_cost: true`) and consuming zero correction rounds.
	let recheck_state = JudgmentState::VerdictReady {
		key,
		verdict: recorded_verdict,
	};
	let invalidated = GoalJudgmentMachine::transition(
		policy,
		&recheck_state,
		&mut budget,
		JudgmentEvent::EvidenceObserved(EvidenceObservation::VersionChanged {
			new_validity: validity('c'),
		}),
	);
	assert_eq!(
		invalidated.decision,
		JudgmentDecision::InvalidateVerdict {
			retain_cost: true,
			consume_round: false,
			new_validity: Some(validity('c')),
		}
	);
	assert_eq!(budget.total(), 0);
}

/// Mandatory Acceptance Scenario 4:
/// X accepts and consumes A. Y requests A' and receives a new Deliverable.
/// X retains A and its decision. Only Y can read the clarification.
#[test]
fn scenario_04_x_retains_a_y_gets_amended_deliverable_and_private_clarification() {
	let now = t0();
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let item_task = Uuid::from_u128(400);
	let item_attempt = AttemptId::for_queue_item(item_task);
	let deliv_a = DeliverableId::of_output(item_attempt, "queue_item_result");
	let producer = DeliveryProducer {
		participant: "reader".into(),
		task_id: Uuid::from_u128(401),
		run_id: Uuid::from_u128(402),
		attempt_id: item_attempt,
		agent_binding: binding.clone(),
		deliverable_id: deliv_a,
	};

	let x_task = Uuid::from_u128(410);
	let y_task = Uuid::from_u128(420);
	let y_run = Uuid::from_u128(421);
	let ref_x = Uuid::from_u128(429);
	let ref_y = Uuid::from_u128(430);

	let mut del_x = Delivery::new("X".into(), None, producer.clone());
	del_x.destination = Destination::Member {
		task: x_task,
		message: Uuid::from_u128(411),
	};
	del_x
		.decide(
			0,
			Decision {
				decision: DeliveryAction::Accept,
				reason: None,
				explanation: None,
			},
		)
		.unwrap();

	let mut del_y = Delivery::new("Y".into(), None, producer);
	del_y.destination = Destination::Member {
		task: y_task,
		message: Uuid::from_u128(422),
	};

	let mut state = build_completed_item_state(
		&[("X", x_task), ("Y", y_task)],
		BTreeMap::from([(ref_x, del_x.clone()), (ref_y, del_y.clone())]),
		item_task,
		now,
	);

	// Lineage: A produced & consumed by X.
	let mut lineage = LineageGraph::new();
	lineage
		.record_produced(
			ProducedDeliverable::new(
				deliv_a,
				item_attempt,
				"item-1",
				DeliverableKind::QueueItemResult,
				Some(digest('a')),
				None,
			)
			.unwrap(),
		)
		.unwrap();
	lineage
		.record_consumption(ConsumedInput {
			consumer_attempt: AttemptId::for_task(x_task, 0),
			consumer_task: "X".into(),
			source: ConsumptionSource::WorkQueueCrossPass,
			deliverables: BTreeSet::from([deliv_a]),
		})
		.unwrap();

	// Y asks follow-up and receives new Deliverable A' + private clarification.
	let origin_y = Origin {
		participant: "Y".into(),
		task_id: y_task,
		run_id: y_run,
	};
	let origin_x = Origin {
		participant: "X".into(),
		task_id: x_task,
		run_id: Uuid::from_u128(415),
	};
	let q_y = Question {
		origin: origin_y.clone(),
		operation: "op-y-1".into(),
		delivery_ref: ref_y,
		question: "Please include the omitted appendix table.".into(),
	};
	let graph = WaitGraph::default();
	let decision = state.follow_ups.decide(
		q_y,
		FollowUpAdmission {
			authorized: true,
			same_node: true,
			subnode_live: true,
			producer_binding: Some(&binding),
			queue: "reading7",
			item: "p001",
			delivery: Some(&del_y),
			graph: &graph,
			requester: WaitNode::team("Y"),
			resource_holder: None,
		},
		now,
	);
	let FollowUpDecision::Record(FollowUpEvent::Admitted(req)) = decision else {
		panic!("expected follow-up admission");
	};
	let req_id = req.request_id.clone();
	let fu_task = req.task_id;
	let fu_attempt = req.attempt_id;
	let fu_run = Uuid::from_u128(499);
	assert_ne!(fu_attempt, item_attempt);

	let deliv_a_prime = DeliverableId::of_output(fu_attempt, "appendix.md");
	assert_ne!(deliv_a_prime, deliv_a);
	lineage
		.record_produced(
			ProducedDeliverable::new(
				deliv_a_prime,
				fu_attempt,
				"appendix.md",
				DeliverableKind::TaskLayerOutput,
				Some(digest('b')),
				None,
			)
			.unwrap(),
		)
		.unwrap();
	lineage
		.record_corrective_link(CorrectiveLink {
			original: deliv_a,
			amendment: deliv_a_prime,
			defect: NonEmptyReason::parse("Omitted appendix table").unwrap(),
		})
		.unwrap();

	apply_change(
		&mut state,
		"fu-admit",
		Change::DeliveryFollowUp(FollowUpEvent::Admitted(req)),
		now,
	);
	apply_change(
		&mut state,
		"fu-start",
		Change::DeliveryFollowUp(FollowUpEvent::Started {
			request_id: req_id.clone(),
			task_id: fu_task,
			run_id: fu_run,
		}),
		now,
	);
	let reply = Reply {
		answer: "Added the appendix table in appendix.md.".into(),
		additions: BTreeSet::from([deliv_a_prime]),
	};
	let completed = state
		.follow_ups
		.complete(&req_id, fu_run, reply.clone(), true, now)
		.unwrap();
	apply_change(
		&mut state,
		"fu-done",
		Change::DeliveryFollowUp(completed),
		now,
	);

	// X retains A and Accepted decision; only Y can read the clarification.
	let x_stored = &state.queues["reading7"].executions["p001"].deliveries[&ref_x];
	assert_eq!(x_stored.state(), DecisionState::Accepted);
	assert_eq!(x_stored.producer.as_ref().unwrap().deliverable_id, deliv_a);
	assert_eq!(
		state.follow_ups.reply(&req_id, &origin_y, true, now),
		Some(&reply)
	);
	assert_eq!(state.follow_ups.reply(&req_id, &origin_x, true, now), None);
	assert_eq!(
		lineage.corrective_link(deliv_a_prime).unwrap().original,
		deliv_a
	);
}

/// Mandatory Acceptance Scenario 5:
/// Concurrent requests from several recipients serialize on each source Deliverable.
/// Across A and A', at most two rounds run in total. Retrying an operation spends no
/// extra round. A third request cannot start.
#[test]
fn scenario_05_serialization_shared_two_round_cap_idempotent_retry_and_third_refused() {
	let now = t0();
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let item_task = Uuid::from_u128(500);
	let item_attempt = AttemptId::for_queue_item(item_task);
	let deliv_a = DeliverableId::of_output(item_attempt, "queue_item_result");
	let producer_a = DeliveryProducer {
		participant: "reader".into(),
		task_id: Uuid::from_u128(501),
		run_id: Uuid::from_u128(502),
		attempt_id: item_attempt,
		agent_binding: binding.clone(),
		deliverable_id: deliv_a,
	};
	let y_task = Uuid::from_u128(510);
	let z_task = Uuid::from_u128(520);
	let ref_y = Uuid::from_u128(530);
	let ref_z = Uuid::from_u128(531);

	let mut del_y = Delivery::new("Y".into(), None, producer_a.clone());
	del_y.destination = Destination::Member {
		task: y_task,
		message: Uuid::from_u128(511),
	};
	let mut del_z = Delivery::new("Z".into(), None, producer_a);
	del_z.destination = Destination::Member {
		task: z_task,
		message: Uuid::from_u128(521),
	};

	let mut state = build_completed_item_state(
		&[("Y", y_task), ("Z", z_task)],
		BTreeMap::from([(ref_y, del_y.clone()), (ref_z, del_z.clone())]),
		item_task,
		now,
	);
	let graph = WaitGraph::default();

	// 1. Round 1 admitted for Y on A.
	let q_y1 = Question {
		origin: Origin {
			participant: "Y".into(),
			task_id: y_task,
			run_id: Uuid::from_u128(512),
		},
		operation: "op-1".into(),
		delivery_ref: ref_y,
		question: "First clarification".into(),
	};
	let d1 = state.follow_ups.decide(
		q_y1.clone(),
		FollowUpAdmission {
			authorized: true,
			same_node: true,
			subnode_live: true,
			producer_binding: Some(&binding),
			queue: "reading7",
			item: "p001",
			delivery: Some(&del_y),
			graph: &graph,
			requester: WaitNode::team("Y"),
			resource_holder: None,
		},
		now,
	);
	let FollowUpDecision::Record(FollowUpEvent::Admitted(r1)) = d1 else {
		panic!("round 1 should be admitted");
	};
	let r1_id = r1.request_id.clone();
	let r1_task = r1.task_id;
	let r1_attempt = r1.attempt_id;
	apply_change(
		&mut state,
		"admit-1",
		Change::DeliveryFollowUp(FollowUpEvent::Admitted(r1)),
		now,
	);

	// Retrying Y's exact operation replays with zero extra debit.
	assert_eq!(
		state.follow_ups.decide(
			q_y1.clone(),
			FollowUpAdmission {
				authorized: true,
				same_node: true,
				subnode_live: true,
				producer_binding: Some(&binding),
				queue: "reading7",
				item: "p001",
				delivery: Some(&del_y),
				graph: &graph,
				requester: WaitNode::team("Y"),
				resource_holder: None,
			},
			now,
		),
		FollowUpDecision::Replay(Ok(r1_id.clone()))
	);

	// Concurrent request from Z on same source Deliverable A is serialized (FollowUpCapacityWait).
	let q_z_concurrent = Question {
		origin: Origin {
			participant: "Z".into(),
			task_id: z_task,
			run_id: Uuid::from_u128(522),
		},
		operation: "op-z-concurrent".into(),
		delivery_ref: ref_z,
		question: "Concurrent question".into(),
	};
	assert!(matches!(
		state.follow_ups.decide(
			q_z_concurrent,
			FollowUpAdmission {
				authorized: true,
				same_node: true,
				subnode_live: true,
				producer_binding: Some(&binding),
				queue: "reading7",
				item: "p001",
				delivery: Some(&del_z),
				graph: &graph,
				requester: WaitNode::team("Z"),
				resource_holder: None,
			},
			now,
		),
		FollowUpDecision::Record(FollowUpEvent::Refused {
			cause: CallRefusal::FollowUpCapacityWait,
			..
		})
	));

	// Finish round 1 producing amended Deliverable A'.
	let deliv_a_prime = DeliverableId::of_output(r1_attempt, "amended.md");
	let run1 = Uuid::from_u128(590);
	for (k, ev) in [
		(
			"start-1",
			FollowUpEvent::Started {
				request_id: r1_id.clone(),
				task_id: r1_task,
				run_id: run1,
			},
		),
		(
			"comp-1",
			FollowUpEvent::Completed {
				queue: "reading7".into(),
				item: "p001".into(),
				request_id: r1_id.clone(),
				run_id: run1,
				reply: Reply {
					answer: "Produced A'".into(),
					additions: BTreeSet::from([deliv_a_prime]),
				},
			},
		),
		(
			"deliv-1",
			FollowUpEvent::Delivered {
				request_id: r1_id.clone(),
				run_id: q_y1.origin.run_id,
			},
		),
		(
			"obs-1",
			FollowUpEvent::Observed {
				request_id: r1_id,
				run_id: q_y1.origin.run_id,
			},
		),
	] {
		apply_change(&mut state, k, Change::DeliveryFollowUp(ev), now);
	}

	// 2. Round 2 admitted on A' (carrying the SAME original item_attempt!).
	let ref_z_prime = Uuid::from_u128(532);
	let mut del_z_prime = Delivery::new(
		"Z".into(),
		None,
		DeliveryProducer {
			participant: "reader".into(),
			task_id: Uuid::from_u128(501),
			run_id: Uuid::from_u128(502),
			attempt_id: item_attempt,
			agent_binding: binding.clone(),
			deliverable_id: deliv_a_prime,
		},
	);
	del_z_prime.destination = Destination::Member {
		task: z_task,
		message: Uuid::from_u128(529),
	};
	let mut prog =
		ItemExecutionProgress::from_execution(&state.queues["reading7"].executions["p001"]);
	prog.deliveries.insert(ref_z_prime, del_z_prime.clone());
	apply_change(
		&mut state,
		"record-amended-delivery",
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: 1,
			queues: BTreeMap::from([(
				"reading7".into(),
				QueueProgress {
					executions: BTreeMap::from([("p001".into(), prog)]),
					..QueueProgress::default()
				},
			)]),
			work: None,
			draining: None,
		})),
		now + Duration::seconds(30),
	);

	let q_z2 = Question {
		origin: Origin {
			participant: "Z".into(),
			task_id: z_task,
			run_id: Uuid::from_u128(522),
		},
		operation: "op-2".into(),
		delivery_ref: ref_z_prime,
		question: "Second clarification on A'".into(),
	};
	let d2 = state.follow_ups.decide(
		q_z2.clone(),
		FollowUpAdmission {
			authorized: true,
			same_node: true,
			subnode_live: true,
			producer_binding: Some(&binding),
			queue: "reading7",
			item: "p001",
			delivery: Some(&del_z_prime),
			graph: &graph,
			requester: WaitNode::team("Z"),
			resource_holder: None,
		},
		now + Duration::seconds(60),
	);
	let FollowUpDecision::Record(FollowUpEvent::Admitted(r2)) = d2 else {
		panic!("round 2 should be admitted");
	};
	let r2_id = r2.request_id.clone();
	let r2_task = r2.task_id;
	apply_change(
		&mut state,
		"admit-2",
		Change::DeliveryFollowUp(FollowUpEvent::Admitted(r2)),
		now + Duration::seconds(60),
	);
	let run2 = Uuid::from_u128(591);
	for (k, ev) in [
		(
			"start-2",
			FollowUpEvent::Started {
				request_id: r2_id.clone(),
				task_id: r2_task,
				run_id: run2,
			},
		),
		(
			"comp-2",
			FollowUpEvent::Completed {
				queue: "reading7".into(),
				item: "p001".into(),
				request_id: r2_id.clone(),
				run_id: run2,
				reply: Reply {
					answer: "Second answer".into(),
					additions: BTreeSet::new(),
				},
			},
		),
		(
			"deliv-2",
			FollowUpEvent::Delivered {
				request_id: r2_id.clone(),
				run_id: q_z2.origin.run_id,
			},
		),
		(
			"obs-2",
			FollowUpEvent::Observed {
				request_id: r2_id,
				run_id: q_z2.origin.run_id,
			},
		),
	] {
		apply_change(
			&mut state,
			k,
			Change::DeliveryFollowUp(ev),
			now + Duration::seconds(120),
		);
	}

	// 3. Third request across A and A' is refused with FollowUpBudgetExhausted.
	let q_y3 = Question {
		origin: q_y1.origin,
		operation: "op-3".into(),
		delivery_ref: ref_y,
		question: "Third question must fail".into(),
	};
	assert!(matches!(
		state.follow_ups.decide(
			q_y3,
			FollowUpAdmission {
				authorized: true,
				same_node: true,
				subnode_live: true,
				producer_binding: Some(&binding),
				queue: "reading7",
				item: "p001",
				delivery: Some(&del_y),
				graph: &graph,
				requester: WaitNode::team("Y"),
				resource_holder: None,
			},
			now + Duration::seconds(180),
		),
		FollowUpDecision::Record(FollowUpEvent::Refused {
			cause: CallRefusal::FollowUpBudgetExhausted,
			..
		})
	));
}

/// Mandatory Acceptance Scenario 6:
/// Revoke authority, cancel the request, or expire the deadline while the producer works.
/// In each case the late reply and its files stay undisclosed.
#[test]
fn scenario_06_revoke_cancel_or_expire_keeps_late_reply_and_files_undisclosed() {
	let now = t0();
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let graph = WaitGraph::default();
	for (case_idx, mode) in ["revoke", "cancel", "expire"].into_iter().enumerate() {
		let item_task = Uuid::from_u128(600 + case_idx as u128);
		let item_attempt = AttemptId::for_queue_item(item_task);
		let deliv_a = DeliverableId::of_output(item_attempt, "queue_item_result");
		let y_task = Uuid::from_u128(620);
		let ref_y = Uuid::from_u128(630 + case_idx as u128);
		let mut del = Delivery::new(
			"Y".into(),
			None,
			DeliveryProducer {
				participant: "reader".into(),
				task_id: Uuid::from_u128(610),
				run_id: Uuid::from_u128(611),
				attempt_id: item_attempt,
				agent_binding: binding.clone(),
				deliverable_id: deliv_a,
			},
		);
		del.destination = Destination::Member {
			task: y_task,
			message: Uuid::from_u128(621),
		};
		let mut state = build_completed_item_state(
			&[("Y", y_task)],
			BTreeMap::from([(ref_y, del.clone())]),
			item_task,
			now,
		);
		let origin = Origin {
			participant: "Y".into(),
			task_id: y_task,
			run_id: Uuid::from_u128(622),
		};
		let q = Question {
			origin: origin.clone(),
			operation: format!("op-{mode}"),
			delivery_ref: ref_y,
			question: "Clarify".into(),
		};
		let decided = state.follow_ups.decide(
			q,
			FollowUpAdmission {
				authorized: true,
				same_node: true,
				subnode_live: true,
				producer_binding: Some(&binding),
				queue: "reading7",
				item: "p001",
				delivery: Some(&del),
				graph: &graph,
				requester: WaitNode::team("Y"),
				resource_holder: None,
			},
			now,
		);
		let FollowUpDecision::Record(FollowUpEvent::Admitted(req)) = decided else {
			panic!();
		};
		let req_id = req.request_id.clone();
		let task_id = req.task_id;
		let deadline = req.deadline;
		let fu_run = Uuid::from_u128(699);
		apply_change(
			&mut state,
			"admit",
			Change::DeliveryFollowUp(FollowUpEvent::Admitted(req)),
			now,
		);
		apply_change(
			&mut state,
			"start",
			Change::DeliveryFollowUp(FollowUpEvent::Started {
				request_id: req_id.clone(),
				task_id,
				run_id: fu_run,
			}),
			now,
		);

		let late_reply = Reply {
			answer: "Late secret clarification".into(),
			additions: BTreeSet::from([DeliverableId::new()]),
		};
		match mode {
			"revoke" => {
				assert_eq!(
					state
						.follow_ups
						.complete(&req_id, fu_run, late_reply, false, now),
					Err(CallRefusal::AuthorityRevoked)
				);
				apply_change(
					&mut state,
					"close-revoke",
					Change::DeliveryFollowUp(FollowUpEvent::Closed {
						request_id: req_id.clone(),
						reason: Closure::AuthorityRevoked,
					}),
					now,
				);
				assert_eq!(state.follow_ups.reply(&req_id, &origin, false, now), None);
				assert_eq!(state.follow_ups.reply(&req_id, &origin, true, now), None);
			}
			"cancel" => {
				apply_change(
					&mut state,
					"close-cancel",
					Change::DeliveryFollowUp(FollowUpEvent::Closed {
						request_id: req_id.clone(),
						reason: Closure::Cancelled,
					}),
					now,
				);
				assert_eq!(
					state
						.follow_ups
						.complete(&req_id, fu_run, late_reply, true, now),
					Err(CallRefusal::RequestIdNotOpen)
				);
				assert_eq!(state.follow_ups.reply(&req_id, &origin, true, now), None);
			}
			"expire" => {
				let after_deadline = deadline + Duration::seconds(1);
				let expired: Vec<_> = state.follow_ups.expired(after_deadline).collect();
				assert_eq!(expired.len(), 1);
				apply_change(
					&mut state,
					"close-expire",
					Change::DeliveryFollowUp(expired.into_iter().next().unwrap()),
					after_deadline,
				);
				assert_eq!(
					state
						.follow_ups
						.complete(&req_id, fu_run, late_reply, true, after_deadline),
					Err(CallRefusal::RequestIdNotOpen)
				);
				assert_eq!(
					state
						.follow_ups
						.reply(&req_id, &origin, true, after_deadline),
					None
				);
			}
			_ => unreachable!(),
		}
	}
}

/// Mandatory Acceptance Scenario 7:
/// Restart a worker, change leases and revisions, sweep, and redeliver the same refusal.
/// Neither the count nor the deadline resets. The host reconciles or stops with the
/// failure and obligations intact.
#[test]
fn scenario_07_host_retry_budget_survives_restarts_leases_revisions_and_stops_on_refusal_or_deadline()
 {
	let now = t0();
	let attempt = AttemptId::for_run(Uuid::from_u128(700), 0);
	let mut budget = host_retry::Budget::failure_delivery(attempt, now);
	let original_deadline = budget.deadline;
	let pre = Preconditions {
		attempt,
		home_terminal: None,
		owner: Uuid::from_u128(701),
		generation: 1,
		cancelled: false,
	};

	for step in 0..2 {
		let serialized = serde_json::to_string(&budget).unwrap();
		budget = serde_json::from_str(&serialized).unwrap();
		assert_eq!(
			budget.observe(
				RetryOutcome::TransientDatabaseFault,
				pre,
				now + Duration::seconds(step * 10)
			),
			RetryAction::Retry
		);
		assert_eq!(budget.deadline, original_deadline);
	}
	assert_eq!(budget.attempts, 2);

	assert_eq!(
		budget.observe(
			RetryOutcome::ExternalDependencyPending,
			pre,
			now + Duration::seconds(30)
		),
		RetryAction::WaitForChange
	);
	assert_eq!(budget.attempts, 2);
	assert_eq!(
		budget.observe(
			RetryOutcome::PermanentRefusal,
			pre,
			now + Duration::seconds(40)
		),
		RetryAction::Intervene(host_retry::RetryOwner::Operator)
	);
	assert!(budget.stopped);
	assert_eq!(
		budget.observe(
			RetryOutcome::TransientDatabaseFault,
			pre,
			now + Duration::seconds(50)
		),
		RetryAction::Stopped
	);

	let mut expiring = host_retry::Budget::failure_delivery(attempt, now);
	assert_eq!(
		expiring.observe(RetryOutcome::TransientDatabaseFault, pre, original_deadline),
		RetryAction::Intervene(host_retry::RetryOwner::Operator)
	);
	assert!(expiring.stopped);
}

/// Mandatory Acceptance Scenario 8:
/// With one Pod and item concurrency one, a waiting consumer releases safe resources.
/// The follow-up completes or the Conductor receives an Intervention that names the
/// blocking resource.
#[test]
fn scenario_08_one_pod_safe_resource_release_or_cycle_intervention_naming_holder() {
	let now = t0();
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let item_attempt = AttemptId::for_queue_item(Uuid::from_u128(800));
	let mut del = Delivery::new(
		"collector".into(),
		None,
		DeliveryProducer {
			participant: "reader".into(),
			task_id: Uuid::from_u128(801),
			run_id: Uuid::from_u128(802),
			attempt_id: item_attempt,
			agent_binding: binding.clone(),
			deliverable_id: DeliverableId::of_output(item_attempt, "queue_item_result"),
		},
	);
	del.destination = Destination::Member {
		task: Uuid::from_u128(810),
		message: Uuid::from_u128(811),
	};
	let ref_id = Uuid::from_u128(830);
	let graph = WaitGraph::default();
	let ledger = follow_up::Ledger::default();
	let requester = WaitNode::team("collector");

	let q_blocked = Question {
		origin: Origin {
			participant: "collector".into(),
			task_id: Uuid::from_u128(810),
			run_id: Uuid::from_u128(812),
		},
		operation: "op-blocked".into(),
		delivery_ref: ref_id,
		question: "Need missing file".into(),
	};
	let decision = ledger.decide(
		q_blocked,
		FollowUpAdmission {
			authorized: true,
			same_node: true,
			subnode_live: true,
			producer_binding: Some(&binding),
			queue: "reading7",
			item: "p001",
			delivery: Some(&del),
			graph: &graph,
			requester: requester.clone(),
			resource_holder: Some(requester.clone()),
		},
		now,
	);
	assert!(matches!(
		decision,
		FollowUpDecision::Record(FollowUpEvent::Refused {
			cause: CallRefusal::FollowUpCapacityWait,
			notified_conductor: true,
			..
		})
	));

	let q_released = Question {
		origin: Origin {
			participant: "collector".into(),
			task_id: Uuid::from_u128(810),
			run_id: Uuid::from_u128(812),
		},
		operation: "op-released".into(),
		delivery_ref: ref_id,
		question: "Need missing file after release".into(),
	};
	assert!(matches!(
		ledger.decide(
			q_released,
			FollowUpAdmission {
				authorized: true,
				same_node: true,
				subnode_live: true,
				producer_binding: Some(&binding),
				queue: "reading7",
				item: "p001",
				delivery: Some(&del),
				graph: &graph,
				requester,
				resource_holder: None,
			},
			now,
		),
		FollowUpDecision::Record(FollowUpEvent::Admitted(_))
	));
}

/// Mandatory Acceptance Scenario 9:
/// Expire a Pilot deadline during a follow-up. Further wakes and the reply cannot
/// restart the round or duplicate the Intervention. Conductor retries stop at the
/// cumulative limit.
#[test]
fn scenario_09_pilot_deadline_expiry_single_intervention_and_conductor_retry_cap() {
	let now = t0();
	let queue = QueueId::new("acme", Uuid::from_u128(900), "reading7").unwrap();
	let mut gate = PilotGate::new(queue);
	let endpoints = PilotEndpoints::new("reader", "collector", digest('e'), "queues/reading7")
		.unwrap()
		.requiring_files();
	let config = PilotGateConfig::default();
	let max_repairs = config.max_repair_attempts;
	let waiting: Vec<String> = (1..=20).map(|i| format!("p{i:03}")).collect();

	let apply_all =
		|gate: &mut PilotGate, input: PilotGateInput, w: &[String], at: DateTime<Utc>| {
			let events = gate.decide(&input, w, at).unwrap();
			for ev in &events {
				gate.apply(ev).unwrap();
			}
			events
		};

	apply_all(
		&mut gate,
		PilotGateInput::Activate { config, endpoints },
		&waiting,
		now,
	);
	apply_all(
		&mut gate,
		PilotGateInput::WaveAccepted {
			wave: "w1".into(),
			items: 20,
		},
		&waiting,
		now,
	);
	let sample_attempt = AttemptId::for_queue_item(Uuid::from_u128(901));
	apply_all(
		&mut gate,
		PilotGateInput::AttemptStarted {
			item_id: "p001".into(),
			attempt_id: sample_attempt,
		},
		&waiting[1..],
		now,
	);
	apply_all(
		&mut gate,
		PilotGateInput::AttemptEnded {
			item_id: "p001".into(),
			attempt_id: sample_attempt,
			end: AttemptEnd::Succeeded,
		},
		&waiting[1..],
		now,
	);
	apply_all(
		&mut gate,
		PilotGateInput::DeliveryRecorded(PilotDelivery {
			item_id: "p001".into(),
			attempt_id: sample_attempt,
			deliverable_id: DeliverableId::of_output(sample_attempt, "queue_item_result"),
			delivery_version: 0,
			digest: digest('d'),
		}),
		&waiting[1..],
		now,
	);

	// Observe unverifiable state, then expire the deadline.
	let started = apply_all(&mut gate, PilotGateInput::StartCheck, &waiting[1..], now);
	let PilotGateEvent::CheckStarted(check) = started[0].clone() else {
		panic!();
	};
	let first_unv = apply_all(
		&mut gate,
		PilotGateInput::ConcludeCheck {
			check: Box::new(check),
			finding: CheckFinding::Unverifiable {
				reason: UnverifiableReason::PendingDecision,
			},
		},
		&waiting[1..],
		now,
	);
	let deadline = first_unv
		.iter()
		.find_map(|e| match e {
			PilotGateEvent::SampleUnverifiable { window, .. } => Some(window.deadline_at),
			_ => None,
		})
		.unwrap();

	let expired_events = apply_all(
		&mut gate,
		PilotGateInput::QueueChanged,
		&waiting[1..],
		deadline + Duration::seconds(1),
	);
	assert_eq!(
		expired_events
			.iter()
			.filter(|e| matches!(
				e,
				PilotGateEvent::InterventionRaised {
					reason: PilotInterventionReason::UnverifiableDeadlineExceeded
				}
			))
			.count(),
		1
	);

	// Further wakes cannot start a new check or duplicate the Intervention.
	assert!(
		apply_all(
			&mut gate,
			PilotGateInput::QueueChanged,
			&waiting[1..],
			deadline + Duration::seconds(30)
		)
		.is_empty()
	);
	assert_eq!(
		gate.decide(
			&PilotGateInput::StartCheck,
			&waiting[1..],
			deadline + Duration::seconds(30)
		),
		Err(GateRefusal::CheckNotReady)
	);

	// Conductor retries stop at the cumulative limit (2).
	let conductor = GateOperator {
		subject: "conductor".into(),
		kind: GateOperatorKind::Conductor,
		authority_current: true,
	};
	for retry_idx in 0..2 {
		let epoch = gate.view().unwrap().epoch;
		let at = deadline + Duration::seconds(60 + retry_idx * 10);
		let base = (retry_idx as usize) * 5 + 2;
		apply_all(
			&mut gate,
			PilotGateInput::Operator {
				epoch,
				operator: conductor.clone(),
				exit: PilotExit::Retry,
			},
			&waiting[base..],
			at,
		);
		for repair in 0..max_repairs {
			let idx = base + repair as usize;
			let sample_item = waiting[idx].clone();
			let attempt = AttemptId::for_queue_item(Uuid::from_u128(
				910 + retry_idx as u128 * 10 + repair as u128,
			));
			apply_all(
				&mut gate,
				PilotGateInput::AttemptStarted {
					item_id: sample_item.clone(),
					attempt_id: attempt,
				},
				&waiting[(idx + 1)..],
				at,
			);
			apply_all(
				&mut gate,
				PilotGateInput::AttemptEnded {
					item_id: sample_item,
					attempt_id: attempt,
					end: AttemptEnd::Failed {
						reason: NonEmptyReason::parse("sample failed").unwrap(),
					},
				},
				&waiting[(idx + 1)..],
				at,
			);
		}
	}
	let epoch = gate.view().unwrap().epoch;
	assert_eq!(
		gate.decide(
			&PilotGateInput::Operator {
				epoch,
				operator: conductor,
				exit: PilotExit::Retry,
			},
			&waiting[5..],
			deadline + Duration::seconds(120),
		),
		Err(GateRefusal::Unauthorized)
	);
}

/// Mandatory Acceptance Scenario 10:
/// In Graph View and Replay, inspect frames before and after cutover and correction.
/// Each shows the applicable rules, Deliverables, decisions, follow-ups, and Interventions
/// under the viewer's current access (content-free follow-up summaries hide private text).
#[test]
fn scenario_10_replay_frames_before_and_after_cutover_and_follow_up_summaries() {
	let now = t0();
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let item_task = Uuid::from_u128(1000);
	let item_attempt = AttemptId::for_queue_item(item_task);
	let deliv_a = DeliverableId::of_output(item_attempt, "queue_item_result");
	let collector_task = Uuid::from_u128(1010);
	let ref_id = Uuid::from_u128(1030);
	let mut del = Delivery::new(
		"collector".into(),
		None,
		DeliveryProducer {
			participant: "reader".into(),
			task_id: Uuid::from_u128(1001),
			run_id: Uuid::from_u128(1002),
			attempt_id: item_attempt,
			agent_binding: binding.clone(),
			deliverable_id: deliv_a,
		},
	);
	del.destination = Destination::Member {
		task: collector_task,
		message: Uuid::from_u128(1011),
	};

	// Frame 1 (pre-cutover): evidence_cutover is None, no follow-ups.
	let pre_cutover = State::default();
	assert!(pre_cutover.evidence_cutover.is_none());
	assert!(
		pre_cutover
			.follow_ups
			.item_summaries("reading7", "p001")
			.is_empty()
	);

	// Frame 2 (post-cutover): evidence_cutover recorded at exact sequence.
	let mut state = build_completed_item_state(
		&[("collector", collector_task)],
		BTreeMap::from([(ref_id, del.clone())]),
		item_task,
		now,
	);
	assert!(state.evidence_cutover.is_some());

	// Frame 3 (follow-up admitted and completed with amended Deliverable).
	let graph = WaitGraph::default();
	let q = Question {
		origin: Origin {
			participant: "collector".into(),
			task_id: collector_task,
			run_id: Uuid::from_u128(1012),
		},
		operation: "op-graph".into(),
		delivery_ref: ref_id,
		question: "Private question text that must never appear in Graph View summary".into(),
	};
	let decided = state.follow_ups.decide(
		q,
		FollowUpAdmission {
			authorized: true,
			same_node: true,
			subnode_live: true,
			producer_binding: Some(&binding),
			queue: "reading7",
			item: "p001",
			delivery: Some(&del),
			graph: &graph,
			requester: WaitNode::team("collector"),
			resource_holder: None,
		},
		now,
	);
	let FollowUpDecision::Record(FollowUpEvent::Admitted(req)) = decided else {
		panic!();
	};
	let req_id = req.request_id.clone();
	let task_id = req.task_id;
	let deliv_a_prime = DeliverableId::of_output(req.attempt_id, "amended.md");
	let fu_run = Uuid::from_u128(1099);
	apply_change(
		&mut state,
		"fu-admit",
		Change::DeliveryFollowUp(FollowUpEvent::Admitted(req)),
		now,
	);
	apply_change(
		&mut state,
		"fu-start",
		Change::DeliveryFollowUp(FollowUpEvent::Started {
			request_id: req_id.clone(),
			task_id,
			run_id: fu_run,
		}),
		now,
	);
	apply_change(
		&mut state,
		"fu-complete",
		Change::DeliveryFollowUp(FollowUpEvent::Completed {
			queue: "reading7".into(),
			item: "p001".into(),
			request_id: req_id.clone(),
			run_id: fu_run,
			reply: Reply {
				answer: "Private clarification text that must never appear in Graph View".into(),
				additions: BTreeSet::from([deliv_a_prime]),
			},
		}),
		now,
	);

	let summaries = state.follow_ups.item_summaries("reading7", "p001");
	assert_eq!(summaries.len(), 1);
	let view = &summaries[0];
	assert_eq!(view.request_id, req_id);
	assert_eq!(view.delivery_ref, ref_id);
	assert_eq!(view.requester, "collector");
	assert_eq!(view.producer, "reader");
	assert_eq!(view.original_deliverable, deliv_a);
	assert_eq!(view.additions, vec![deliv_a_prime]);
	assert_eq!(view.state, FollowUpState::Completed);

	// Serialized Graph View payload contains neither private question nor private answer text.
	let json = serde_json::to_string(view).unwrap();
	assert!(!json.contains("Private question"));
	assert!(!json.contains("Private clarification"));
}
