use super::*;
use chrono::{Duration, Utc};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn sample_digest(ch: char) -> Sha256Digest {
	let hex: String = std::iter::repeat_n(ch, 64).collect();
	Sha256Digest::parse(&hex).expect("valid 64-char hex digest")
}

fn reason(text: &str) -> NonEmptyReason {
	NonEmptyReason::parse(text).expect("valid non-empty reason")
}

#[test]
fn boundary_failure_codes_stay_distinct_and_collapse_authority_outwardly() {
	let all_non_authority = vec![
		BoundaryFailure::Runner(RunnerFailureCode::PodOutage),
		BoundaryFailure::Runner(RunnerFailureCode::DiskFull),
		BoundaryFailure::Runner(RunnerFailureCode::RenderFailed),
		BoundaryFailure::Runner(RunnerFailureCode::CommandTimeout),
		BoundaryFailure::Runner(RunnerFailureCode::SandboxUnavailable),
		BoundaryFailure::Runner(RunnerFailureCode::TransportError),
		BoundaryFailure::Provider(ProviderFailureCode::RateLimited),
		BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		BoundaryFailure::Provider(ProviderFailureCode::SummaryStageRejected),
		BoundaryFailure::Provider(ProviderFailureCode::StreamInterrupted),
		BoundaryFailure::Provider(ProviderFailureCode::MalformedResponse),
		BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable),
		BoundaryFailure::GoalJudge(GoalJudgeFailureCode::ProviderUnavailable),
		BoundaryFailure::GoalJudge(GoalJudgeFailureCode::EvidenceUnavailable),
		BoundaryFailure::GoalJudge(GoalJudgeFailureCode::ParseFailureExhausted),
		BoundaryFailure::GoalJudge(GoalJudgeFailureCode::TaskLayerCheckpointing),
		BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable),
		BoundaryFailure::Tool(ToolFailureCode::Timeout),
		BoundaryFailure::Tool(ToolFailureCode::InvalidReceiptAuthority),
		BoundaryFailure::Tool(ToolFailureCode::ExecutionFailed),
		BoundaryFailure::Fold(FoldFailureCode::Conflict),
		BoundaryFailure::Fold(FoldFailureCode::VolumeUnavailable),
		BoundaryFailure::Fold(FoldFailureCode::DigestMismatch),
		BoundaryFailure::Fold(FoldFailureCode::ScopeViolation),
		BoundaryFailure::DrivePublication(DriveFailureCode::VersionConflict),
		BoundaryFailure::DrivePublication(DriveFailureCode::QuotaExceeded),
		BoundaryFailure::DrivePublication(DriveFailureCode::StorageUnavailable),
		BoundaryFailure::DrivePublication(DriveFailureCode::DigestMismatch),
		BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration),
		BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted),
		BoundaryFailure::Placement(PlacementFailureCode::PodReclaimed),
		BoundaryFailure::Placement(PlacementFailureCode::ContentionExhausted),
		BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached),
		BoundaryFailure::Budget(BudgetFailureCode::PlanAllowanceExhausted),
		BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit),
		BoundaryFailure::Context(ContextFailureCode::ContextUnreducible),
		BoundaryFailure::Context(ContextFailureCode::TranscriptUnavailable),
		BoundaryFailure::Database(DatabaseFailureCode::Unavailable),
		BoundaryFailure::Database(DatabaseFailureCode::SerializationConflict),
		BoundaryFailure::Database(DatabaseFailureCode::LockTimeout),
		BoundaryFailure::Database(DatabaseFailureCode::InvariantViolation),
		BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::Runner,
			redacted_code: RedactedCode::sanitize("ERR_X").unwrap(),
		},
		BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::Provider,
			redacted_code: RedactedCode::sanitize("ERR_Y").unwrap(),
		},
		BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::Federation,
			redacted_code: RedactedCode::sanitize("ERR_Z").unwrap(),
		},
		BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::ToolReceipt,
			redacted_code: RedactedCode::sanitize("ERR_W").unwrap(),
		},
	];

	let mut seen = BTreeSet::new();
	for failure in &all_non_authority {
		assert!(
			seen.insert(failure.public_code()),
			"duplicate public_code: {}",
			failure.public_code()
		);
	}

	let auth = BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed);
	assert_eq!(auth.public_code(), "authority.denied");
	assert_eq!(auth.retry_class(), RetryClass::RequiresHuman);
	let hidden =
		auth.disclose_same_node_authorized(Some(Uuid::new_v4()), Some("secret".into()), false);
	assert_eq!(hidden.public_code, "authority.denied");
	assert!(hidden.same_node_failure.is_none());
	assert!(hidden.scoped_detail.is_none());

	let unknown = BoundaryFailure::UnknownProtocol {
		boundary: ProtocolBoundary::Runner,
		redacted_code: RedactedCode::sanitize("Weird Code!! 123").unwrap(),
	};
	assert_eq!(unknown.retry_class(), RetryClass::RequiresHuman);
}

#[test]
fn authorized_resume_allows_prose_free_technical_failure_and_blocks_unrecorded_calls() {
	let task_id = Uuid::new_v4();
	let run_id = Uuid::new_v4();
	let attempt_id = AttemptId::new();
	let invocation_id = Uuid::new_v4();
	let now = Utc::now();

	// Summary Stage failure with zero Completion Messages (#1621) and one unrecorded call (#1195).
	let settlement = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id,
			run_id,
			attempt_id,
			disposition: RunDisposition::Failed {
				failure: BoundaryFailure::Provider(ProviderFailureCode::SummaryStageRejected),
			},
		},
		vec![],
		vec![],
		vec![UnrecordedCallRecord {
			invocation_id,
			tool: "http_post".into(),
			moved_on: false,
		}],
		None,
		now,
	)
	.unwrap();

	let eval_check = |acks: &[ExternalEffectAcknowledgement], pre_dispatch_safe: bool| {
		AuthorizedResume::evaluate(
			&settlement,
			LiveResumeCheck {
				requester: "user-1".into(),
				tenant: "tenant-1".into(),
				task_id,
				run_id,
				expected_task_revision: 3,
				expected_run_revision: 7,
				operation_id: Uuid::new_v4(),
				goal_change: GoalChange::KeepSame {
					goal: "Finish OCR summary".into(),
				},
				acknowledgements: acks,
				pre_dispatch_safe,
				authority_current: true,
				budget_available: true,
				resources_ready: true,
				has_unresolved_taint: false,
			},
		)
	};

	// Unacknowledged external call blocks same-Goal retry.
	assert_eq!(
		eval_check(&[], true),
		Err(ResumeDenied::UnacknowledgedExternalCalls)
	);

	// Separate append-only acknowledgement clears unrecorded_calls without mutating the record.
	let acks = vec![ExternalEffectAcknowledgement {
		invocation_id,
		acknowledged_by: "user-1".into(),
		acknowledged_at: now,
		note: reason("Confirmed remote endpoint did not apply the POST"),
	}];

	// ADR 0233 pre-dispatch safety must also hold.
	assert_eq!(
		eval_check(&acks, false),
		Err(ResumeDenied::UnsafeExternalDispatchState)
	);

	let resume = eval_check(&acks, true).unwrap();
	assert_eq!(resume.failed_attempt_id(), attempt_id);
	assert!(resume.reset_task_to_running());
}

#[test]
fn pre_start_termination_rejects_produced_deliverables_and_supports_abandoned() {
	let task_id = Uuid::new_v4();
	let now = Utc::now();
	let bad_deliverable = ProducedDeliverable::new(
		DeliverableId::new(),
		AttemptId::new(),
		"task-a",
		DeliverableKind::TaskLayerOutput,
		Some(sample_digest('a')),
		Some(42),
	)
	.unwrap();

	let err = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::PreStartTermination {
			target: PreStartTarget::Task { task_id },
			disposition: PreStartDisposition::Abandoned {
				reason: reason("Unassigned child abandoned"),
			},
		},
		vec![bad_deliverable],
		vec![],
		vec![],
		None,
		now,
	);
	assert!(err.is_err());

	let ok = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::PreStartTermination {
			target: PreStartTarget::Task { task_id },
			disposition: PreStartDisposition::Abandoned {
				reason: reason("Unassigned child abandoned"),
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	assert_eq!(ok.effective_retry_class(&[]), RetryClass::Never);
}

#[test]
fn same_message_two_deliverables_taint_only_invalidated_output_and_ordinary_replace_stays_clean() {
	let mut graph = LineageGraph::new();
	let now = Utc::now();
	let attempt_a = AttemptId::new();
	let drive_id = Uuid::new_v4();
	let del_a = DeliverableId::new();
	let del_b = DeliverableId::new();

	graph
		.record_produced(
			ProducedDeliverable::new(
				del_a,
				attempt_a,
				"task-a",
				DeliverableKind::DriveFile,
				Some(sample_digest('a')),
				Some(100),
			)
			.unwrap(),
		)
		.unwrap();
	graph
		.record_produced(
			ProducedDeliverable::new(
				del_b,
				attempt_a,
				"task-a",
				DeliverableKind::DriveFile,
				Some(sample_digest('b')),
				Some(200),
			)
			.unwrap(),
		)
		.unwrap();

	// Post-settlement Drive version bindings attach to the generation-time DeliverableIds.
	graph
		.record_binding(DeliverableBinding::DriveVersion {
			deliverable_id: del_a,
			drive_id,
			version: 3,
			normalized_path: "reports/a.csv".into(),
			digest: sample_digest('a'),
		})
		.unwrap();
	graph
		.record_binding(DeliverableBinding::DriveVersion {
			deliverable_id: del_b,
			drive_id,
			version: 3,
			normalized_path: "reports/b.csv".into(),
			digest: sample_digest('b'),
		})
		.unwrap();

	// One Thread Message confirms both deliverables simultaneously.
	let msg_id = Uuid::new_v4();
	graph
		.record_confirmed_result(ConfirmedResult {
			message_id: msg_id,
			confirmed_by: "conductor".into(),
			deliverables: BTreeSet::from([del_a, del_b]),
		})
		.unwrap();

	graph
		.record_consumption(ConsumedInput {
			consumer_attempt: AttemptId::new(),
			consumer_task: "task-b".into(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([del_a]),
		})
		.unwrap();
	graph
		.record_consumption(ConsumedInput {
			consumer_attempt: AttemptId::new(),
			consumer_task: "task-c".into(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([del_b]),
		})
		.unwrap();

	// Ordinary Conductor Replace without invalidate_deliverables creates zero taints.
	let ordinary_replace = graph
		.apply_replace(
			"task-a",
			&[],
			Uuid::new_v4(),
			reason("Split remaining work"),
			now,
		)
		.unwrap();
	assert!(ordinary_replace.is_empty());
	assert!(graph.affected_consumers().is_empty());

	// Downstream agent dispute is non-blocking until Conductor confirms it.
	let dispute_id = Uuid::new_v4();
	graph
		.record_dispute(TaintDispute {
			dispute_id,
			deliverable_id: del_a,
			reported_by_task: "task-b".into(),
			reported_by_attempt: AttemptId::new(),
			reason: reason("Column total looks stale"),
			reported_at: now,
		})
		.unwrap();
	assert!(graph.affected_consumers().is_empty());

	// Human Correction Request targeting only reports/a.csv taints task-b, never task-c.
	let corr_event = Uuid::new_v4();
	let created = graph
		.apply_correction_request(
			corr_event,
			Uuid::new_v4(),
			drive_id,
			3,
			"reports/a.csv",
			reason("Fix row 12 in a.csv"),
			now,
		)
		.unwrap();
	assert_eq!(created.len(), 1);
	assert_eq!(
		graph.affected_consumers(),
		BTreeSet::from(["task-b".to_owned()])
	);

	// Redelivering the exact same Correction Request event is idempotent.
	let redelivered = graph
		.apply_correction_request(
			corr_event,
			Uuid::new_v4(),
			drive_id,
			3,
			"reports/a.csv",
			reason("Fix row 12 in a.csv"),
			now,
		)
		.unwrap();
	assert_eq!(redelivered[0].taint_id, created[0].taint_id);
	assert_eq!(graph.taints().len(), 1);

	// Scoped waiver clears task-b for Dispatch on del_a, without clearing ReuseDeliverable.
	graph
		.record_waiver(TaintWaiver {
			taint_source_event_id: corr_event,
			target: TaintTarget::Task {
				task_id: "task-b".into(),
			},
			operation: WaiverOperation::Dispatch,
			pinned_input: del_a,
			reason: reason("Typo fix does not affect task-b"),
			waived_by: "conductor".into(),
			waived_at: now,
		})
		.unwrap();
	assert!(graph.affected_consumers().is_empty());
	assert!(
		!graph
			.evaluate_taint(
				&TaintTarget::Task {
					task_id: "task-b".into(),
				},
				WaiverOperation::ReuseDeliverable,
				&BTreeSet::from([del_a]),
			)
			.is_clear()
	);

	// Confirming the separate dispute raises a second taint that the first waiver does not hide.
	graph
		.confirm_dispute(
			Uuid::new_v4(),
			dispute_id,
			"conductor",
			reason("Confirmed stale column total"),
			now,
		)
		.unwrap();
	assert_eq!(
		graph.affected_consumers(),
		BTreeSet::from(["task-b".to_owned()])
	);
}

#[test]
fn pilot_gate_avoids_wave_deadlock_blocks_small_wave_bypass_and_escalates_finitely() {
	let now = Utc::now();
	let mut input = QueueAdmissionInput {
		breaker_held: false,
		config: PilotGateConfig {
			bulk_threshold: 10,
			max_repair_attempts: 2,
			unverifiable_deadline_secs: 600,
		},
		cumulative_submitted_items: 948,
		producer: "ocr-reader".into(),
		consumer: "ocr-writer".into(),
		tools_fingerprint: "tools-v1".into(),
		destination: "drive/results".into(),
		config_generation: 1,
		verification: PilotVerificationOutcome::PendingPilot,
		role: DispatchRole::PilotSample,
	};

	// Pilot and verifying consumer always pass even in a 948-item wave.
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::Admit(PilotClearance::PilotPath)
	);
	input.role = DispatchRole::PilotVerifierConsumer;
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::Admit(PilotClearance::PilotPath)
	);

	// Bulk items wait until pilot clears.
	input.role = DispatchRole::BulkItem;
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::HoldWaitingForPilot {
			wake_conductor_on_pilot_end: true,
		}
	);

	// Small waves stay admitted only while cumulative submissions remain <= threshold.
	input.cumulative_submitted_items = 5;
	assert!(matches!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::Admit(PilotClearance::WithinCumulativeThreshold { .. })
	));
	input.cumulative_submitted_items = 11;
	assert!(matches!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::HoldWaitingForPilot { .. }
	));

	// ConsumerReceipt clears bulk items for matching binding, and invalidates on config_generation bump.
	let receipt = ConsumerReceipt::new(
		DeliverableId::new(),
		"ocr-reader",
		"ocr-writer",
		"tools-v1",
		"drive/results",
		1,
		sample_digest('c'),
		VerificationAuthority::IntendedConsumerRole {
			role: "ocr-writer".into(),
		},
		now,
	)
	.unwrap();
	input.verification = PilotVerificationOutcome::Verified {
		receipt: receipt.clone(),
	};
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::Admit(PilotClearance::Verified(receipt))
	);
	input.config_generation = 2;
	assert!(matches!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::HoldWaitingForPilot { .. }
	));

	// RepairableFailure and Unverifiable both reach explicit Intervention finitely.
	input.verification = PilotVerificationOutcome::RepairableFailure {
		attempts: 2,
		reason: reason("Missing expected output file"),
	};
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::RequireIntervention {
			reason: PilotInterventionReason::RepairBudgetExhausted,
		}
	);

	let observed = now - Duration::seconds(601);
	input.verification = PilotVerificationOutcome::Unverifiable {
		attempts: 4,
		first_observed_at: observed,
		reason: UnverifiableReason::SilentNode,
	};
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::RequireIntervention {
			reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
		}
	);

	// BreakerHold takes precedence across unified queue admission.
	input.breaker_held = true;
	assert_eq!(
		evaluate_queue_admission(&input, now),
		QueueAdmissionDecision::HeldByBreaker
	);
}

#[test]
fn reporting_rollup_separates_current_state_from_historical_failed_attempts() {
	let scope = ViewerProjectionScope {
		viewer_id: "person-1".into(),
		placement_scope: "node-a".into(),
		policy_revision: 42,
		silent_nodes: BTreeMap::from([("node-b".into(), 3)]),
	};
	// Item 1 failed once before succeeding on retry: completed=1, failed=0, historical_failed=1.
	let projection = ScopedWorkProjection::new(
		scope,
		vec![
			WorkItemRollupInput {
				current_state: CurrentWorkState::Completed,
				tainted: false,
				historical_failed_attempts: 1,
			},
			WorkItemRollupInput {
				current_state: CurrentWorkState::WaitingOnPerson,
				tainted: true,
				historical_failed_attempts: 0,
			},
			WorkItemRollupInput {
				current_state: CurrentWorkState::Cancelled,
				tainted: false,
				historical_failed_attempts: 2,
			},
		],
	)
	.unwrap();

	let rollup = build_rollup(&projection);
	assert_eq!(rollup.total, 3);
	assert_eq!(rollup.completed, 1);
	assert_eq!(rollup.failed, 0);
	assert_eq!(rollup.cancelled, 1);
	assert_eq!(rollup.waiting_on_person, 1);
	assert_eq!(rollup.tainted, 1);
	assert_eq!(rollup.historical_failed_attempts, 3);
	assert_eq!(rollup.silent_nodes.get("node-b"), Some(&3));
}

#[test]
fn terminal_transition_derives_matching_states_and_rejects_queue_abandonment() {
	use crate::{
		entities::{RunPhase, TaskStatus},
		topology::work_queue::QueueItemStatus,
	};

	let now = Utc::now();
	let run_completed = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			attempt_id: AttemptId::new(),
			disposition: RunDisposition::Completed { verdict_ref: None },
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	let run_tx = TerminalTransition::from_settlement(run_completed).unwrap();
	assert_eq!(
		run_tx.next_state(),
		TerminalTargetState::RunAndTask {
			run_phase: RunPhase::Completed,
			task_status: TaskStatus::Completed,
		}
	);

	let run_budget_stop = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			attempt_id: AttemptId::new(),
			disposition: RunDisposition::BudgetStop,
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	assert_eq!(
		TerminalTransition::from_settlement(run_budget_stop)
			.unwrap()
			.next_state(),
		TerminalTargetState::RunAndTask {
			run_phase: RunPhase::Failed,
			task_status: TaskStatus::Failed,
		}
	);

	let queue_fold_conflict = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::QueueItemAttempt {
			queue: "ocr".into(),
			item_id: "item-1".into(),
			attempt_id: AttemptId::new(),
			disposition: QueueItemDisposition::Failed {
				failure: BoundaryFailure::Fold(FoldFailureCode::Conflict),
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	assert_eq!(
		TerminalTransition::from_settlement(queue_fold_conflict)
			.unwrap()
			.next_state(),
		TerminalTargetState::QueueItem {
			status: QueueItemStatus::FoldConflict,
		}
	);

	let prestart_task_abandoned = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::PreStartTermination {
			target: PreStartTarget::Task {
				task_id: Uuid::new_v4(),
			},
			disposition: PreStartDisposition::Abandoned {
				reason: reason("Unassigned child abandoned"),
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	assert_eq!(
		TerminalTransition::from_settlement(prestart_task_abandoned)
			.unwrap()
			.next_state(),
		TerminalTargetState::TaskOnly {
			task_status: TaskStatus::Abandoned,
		}
	);

	let prestart_queue_abandoned = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::PreStartTermination {
			target: PreStartTarget::QueueItem {
				queue: "ocr".into(),
				item_id: "item-2".into(),
			},
			disposition: PreStartDisposition::Abandoned {
				reason: reason("Not valid for QueueItemStatus"),
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	assert!(TerminalTransition::from_settlement(prestart_queue_abandoned).is_err());
}

#[test]
fn batch_waivers_are_atomic_and_goal_rewrite_rejects_whitespace_only_change() {
	let now = Utc::now();
	let mut graph = LineageGraph::new();
	let del = DeliverableId::new();
	graph
		.record_produced(
			ProducedDeliverable::new(
				del,
				AttemptId::new(),
				"task-a",
				DeliverableKind::DriveFile,
				Some(sample_digest('e')),
				Some(10),
			)
			.unwrap(),
		)
		.unwrap();
	let source_event_id = Uuid::new_v4();
	graph
		.record_taint(TaintEvent {
			source_event_id,
			deliverable_id: del,
			trigger: TaintTrigger::ConductorReplaceInvalidation {
				replaced_task_id: "task-a".into(),
			},
			reason: reason("Updated spec"),
			recorded_at: now,
		})
		.unwrap();

	let target = TaintTarget::Task {
		task_id: "task-b".into(),
	};
	// Second waiver has an unknown DeliverableId, so the first must not be persisted.
	let err = graph.record_batch_waivers(vec![
		TaintWaiver {
			taint_source_event_id: source_event_id,
			target: target.clone(),
			operation: WaiverOperation::Dispatch,
			pinned_input: del,
			reason: reason("First valid waiver"),
			waived_by: "conductor".into(),
			waived_at: now,
		},
		TaintWaiver {
			taint_source_event_id: source_event_id,
			target: target.clone(),
			operation: WaiverOperation::ReuseDeliverable,
			pinned_input: DeliverableId::new(),
			reason: reason("Invalid waiver"),
			waived_by: "conductor".into(),
			waived_at: now,
		},
	]);
	assert!(err.is_err());
	assert!(
		!graph
			.evaluate_taint(&target, WaiverOperation::Dispatch, &BTreeSet::from([del]))
			.is_clear()
	);

	let task_id = Uuid::new_v4();
	let run_id = Uuid::new_v4();
	let settlement = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id,
			run_id,
			attempt_id: AttemptId::new(),
			disposition: RunDisposition::CouldNot {
				reason: reason("Missing input"),
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	let res = AuthorizedResume::evaluate(
		&settlement,
		LiveResumeCheck {
			requester: "user-1".into(),
			tenant: "tenant-1".into(),
			task_id,
			run_id,
			expected_task_revision: 1,
			expected_run_revision: 1,
			operation_id: Uuid::new_v4(),
			goal_change: GoalChange::Rewritten {
				previous: "Finish task".into(),
				next: "  Finish task  ".into(),
			},
			acknowledgements: &[],
			pre_dispatch_safe: true,
			authority_current: true,
			budget_available: true,
			resources_ready: true,
			has_unresolved_taint: false,
		},
	);
	assert_eq!(res, Err(ResumeDenied::InvalidGoalRewrite));
}

#[test]
fn queue_outcome_counts_separate_failed_fold_conflict_and_cancelled() {
	use crate::topology::work_queue::QueueItemStatus;

	// #1902 acceptance check: 4 failed + 1 fold conflict + 1 cancelled = 6 done, 5 failed, 1 cancelled, 0 completed.
	let counts = summarize_queue_items([
		QueueItemStatus::Failed,
		QueueItemStatus::Failed,
		QueueItemStatus::Failed,
		QueueItemStatus::Failed,
		QueueItemStatus::FoldConflict,
		QueueItemStatus::Cancelled,
	]);
	assert_eq!(
		counts,
		QueueOutcomeCounts {
			done: 6,
			completed: 0,
			failed: 5,
			cancelled: 1,
			running: 0,
			left: 0,
		}
	);
	assert_eq!(
		counts.done,
		counts.completed + counts.failed + counts.cancelled
	);

	let mixed = summarize_queue_items([
		QueueItemStatus::Completed,
		QueueItemStatus::Failed,
		QueueItemStatus::FoldConflict,
		QueueItemStatus::Cancelled,
		QueueItemStatus::Running,
		QueueItemStatus::Pending,
		QueueItemStatus::WaitingOutage,
		QueueItemStatus::NeedsReconciliation,
	]);
	assert_eq!(
		mixed,
		QueueOutcomeCounts {
			done: 4,
			completed: 1,
			failed: 2,
			cancelled: 1,
			running: 1,
			left: 3,
		}
	);

	// Legacy JSON payloads omitting completed/failed/cancelled still deserialize cleanly.
	let legacy: QueueOutcomeCounts =
		serde_json::from_str(r#"{"done": 2, "running": 1, "left": 3}"#).unwrap();
	assert_eq!(legacy.done, 2);
	assert_eq!(legacy.completed, 0);
	assert_eq!(legacy.failed, 0);
	assert_eq!(legacy.cancelled, 0);
	assert_eq!(legacy.running, 1);
	assert_eq!(legacy.left, 3);
}

#[test]
fn task_and_queue_classifiers_preserve_retried_success_and_logical_failures() {
	use crate::{entities::TaskStatus, topology::work_queue::QueueItemStatus};

	let completed_outcome = SettlementOutcome::RunAttempt {
		task_id: Uuid::new_v4(),
		run_id: Uuid::new_v4(),
		attempt_id: AttemptId::new(),
		disposition: RunDisposition::Completed { verdict_ref: None },
	};
	let failed_auth_outcome = SettlementOutcome::RunAttempt {
		task_id: Uuid::new_v4(),
		run_id: Uuid::new_v4(),
		attempt_id: AttemptId::new(),
		disposition: RunDisposition::Failed {
			failure: BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed),
		},
	};
	let could_not_outcome = SettlementOutcome::RunAttempt {
		task_id: Uuid::new_v4(),
		run_id: Uuid::new_v4(),
		attempt_id: AttemptId::new(),
		disposition: RunDisposition::CouldNot {
			reason: reason("Missing prerequisite"),
		},
	};
	let impossible_outcome = SettlementOutcome::RunAttempt {
		task_id: Uuid::new_v4(),
		run_id: Uuid::new_v4(),
		attempt_id: AttemptId::new(),
		disposition: RunDisposition::GoalImpossible {
			verdict_ref: Uuid::new_v4(),
		},
	};
	let cancelled_outcome = SettlementOutcome::RunAttempt {
		task_id: Uuid::new_v4(),
		run_id: Uuid::new_v4(),
		attempt_id: AttemptId::new(),
		disposition: RunDisposition::Cancelled {
			reason: CancelReason::RequesterCancelled,
		},
	};

	assert_eq!(
		current_state_from_task_and_settlement(
			TaskStatus::Completed,
			false,
			false,
			Some(&completed_outcome)
		),
		CurrentWorkState::Completed
	);
	assert_eq!(
		current_state_from_task_and_settlement(
			TaskStatus::Running,
			false,
			false,
			Some(&failed_auth_outcome)
		),
		CurrentWorkState::Running
	);
	assert_eq!(
		current_state_from_task_and_settlement(TaskStatus::Running, true, true, None),
		CurrentWorkState::WaitingOnPerson
	);
	assert_eq!(
		current_state_from_task_and_settlement(TaskStatus::Running, false, true, None),
		CurrentWorkState::WaitingOnSystem
	);
	assert_eq!(
		current_state_from_task_and_settlement(TaskStatus::Blocked, false, false, None),
		CurrentWorkState::WaitingOnSystem
	);
	assert_eq!(
		current_state_from_task_and_settlement(
			TaskStatus::Completed,
			false,
			false,
			Some(&could_not_outcome)
		),
		CurrentWorkState::Failed
	);
	assert_eq!(
		current_state_from_task_and_settlement(
			TaskStatus::Completed,
			false,
			false,
			Some(&impossible_outcome)
		),
		CurrentWorkState::Failed
	);
	assert_eq!(
		current_state_from_task_and_settlement(
			TaskStatus::Completed,
			false,
			false,
			Some(&cancelled_outcome)
		),
		CurrentWorkState::Cancelled
	);
	assert_eq!(
		current_state_from_task_and_settlement(TaskStatus::Abandoned, false, false, None),
		CurrentWorkState::Abandoned
	);

	assert!(is_failed_settlement(&failed_auth_outcome));
	assert!(is_failed_settlement(&could_not_outcome));
	assert!(is_failed_settlement(&impossible_outcome));
	assert!(!is_failed_settlement(&completed_outcome));
	assert!(!is_failed_settlement(&cancelled_outcome));
	assert_eq!(
		settlement_failure_public_code(&failed_auth_outcome),
		Some("authority.denied")
	);
	assert_eq!(settlement_failure_public_code(&could_not_outcome), None);
	assert_eq!(settlement_failure_public_code(&completed_outcome), None);

	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::FoldConflict),
		CurrentWorkState::Failed
	);
	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::NeedsReconciliation),
		CurrentWorkState::WaitingOnSystem
	);
	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::WaitingOutage),
		CurrentWorkState::WaitingOnSystem
	);
	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::Pending),
		CurrentWorkState::WaitingOnSystem
	);
	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::Running),
		CurrentWorkState::Running
	);
	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::Completed),
		CurrentWorkState::Completed
	);
	assert_eq!(
		current_state_from_queue_item(QueueItemStatus::Cancelled),
		CurrentWorkState::Cancelled
	);
}

#[test]
fn report_snapshot_reuses_kanban_card_column_precedence() {
	use crate::{entities::TaskStatus, threads::kanban::CardState};

	let cards = [
		CardState {
			conducted: true,
			closed: false,
			root: TaskStatus::Open,
			root_paused: false,
			waiting_for_person: false,
			has_team: false,
		}, // Planning
		CardState {
			conducted: true,
			closed: false,
			root: TaskStatus::Failed,
			root_paused: true,
			waiting_for_person: true,
			has_team: true,
		}, // YourTurn beats Stuck
		CardState {
			conducted: false,
			closed: false,
			root: TaskStatus::Running,
			root_paused: false,
			waiting_for_person: false,
			has_team: false,
		}, // Doing
		CardState {
			conducted: true,
			closed: false,
			root: TaskStatus::Running,
			root_paused: true,
			waiting_for_person: false,
			has_team: true,
		}, // Stuck
		CardState {
			conducted: true,
			closed: true,
			root: TaskStatus::Failed,
			root_paused: true,
			waiting_for_person: true,
			has_team: true,
		}, // Ended beats YourTurn and Stuck
	];
	let scope = ViewerProjectionScope {
		viewer_id: "alice".into(),
		placement_scope: "node:default".into(),
		policy_revision: 7,
		silent_nodes: BTreeMap::from([("peer-b".into(), 1)]),
	};
	let projection = ScopedWorkProjection::new(
		scope.clone(),
		vec![WorkItemRollupInput {
			current_state: CurrentWorkState::Completed,
			tainted: false,
			historical_failed_attempts: 1,
		}],
	)
	.unwrap();
	let stopped = vec![StoppedWorkSummary {
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		failure_public_code: Some("authority.denied".into()),
		retry_class: RetryClass::RequiresHuman,
		tainted: true,
	}];
	let queue_counts = Some(QueueOutcomeCounts {
		done: 6,
		completed: 0,
		failed: 5,
		cancelled: 1,
		running: 0,
		left: 0,
	});
	let snapshot = build_report_snapshot(&projection, &cards, stopped.clone(), queue_counts);
	assert_eq!(snapshot.scope, scope);
	assert_eq!(snapshot.rollup.completed, 1);
	assert_eq!(snapshot.rollup.failed, 0);
	assert_eq!(snapshot.rollup.historical_failed_attempts, 1);
	assert_eq!(
		snapshot.kanban_columns,
		KanbanColumnCounts {
			planning: 1,
			your_turn: 1,
			doing: 1,
			stuck: 1,
			ended: 1,
		}
	);
	assert_eq!(snapshot.stopped, stopped);
	assert_eq!(snapshot.queue_counts, queue_counts);
}

proptest! {
	/// Arbitrary derivation chains (including Back Passes revisiting the same
	/// logical task name) stay strictly acyclic and propagate confirmed taint
	/// transitively to every descendant.
	#[test]
	fn lineage_dag_stays_acyclic_and_propagates_taint_transitively(
		node_count in 2usize..12,
		taint_index in 0usize..12,
		waive_leaf in any::<bool>(),
	) {
		let taint_index = taint_index % node_count;
		let now = Utc::now();
		let mut graph = LineageGraph::new();
		let mut ids = Vec::with_capacity(node_count);

		for i in 0..node_count {
			let id = DeliverableId::new();
			// Reuse logical task name on even/odd indices to model Work Queue Back Passes.
			let logical_task = if i % 2 == 0 { "reader" } else { "writer" };
			graph
				.record_produced(
					ProducedDeliverable::new(
						id,
						AttemptId::new(),
						logical_task,
						DeliverableKind::TaskLayerOutput,
						Some(sample_digest('d')),
						Some((i as u64) + 1),
					)
					.unwrap(),
				)
				.unwrap();
			if i > 0 {
				graph
					.record_derivation(id, BTreeSet::from([ids[i - 1]]))
					.unwrap();
				// Attempting to point an older deliverable back to a newer one must fail.
				prop_assert!(
					graph
						.record_derivation(ids[i - 1], BTreeSet::from([id]))
						.is_err()
				);
			}
			ids.push(id);
		}

		let source_event_id = Uuid::new_v4();
		let target_id = ids[taint_index];
		graph
			.record_taint(TaintEvent {
				source_event_id,
				deliverable_id: target_id,
				trigger: TaintTrigger::ConductorReplaceInvalidation {
					replaced_task_id: "reader".into(),
				},
				reason: reason("Invalidated upstream"),
				recorded_at: now,
			})
			.unwrap();

		let leaf = *ids.last().unwrap();
		let target = TaintTarget::ParentCompletion {
			parent_task_id: "root".into(),
		};
		if waive_leaf {
			graph
				.record_waiver(TaintWaiver {
					taint_source_event_id: source_event_id,
					target: target.clone(),
					operation: WaiverOperation::CompleteParent,
					pinned_input: leaf,
					reason: reason("Accepted minor difference"),
					waived_by: "conductor".into(),
					waived_at: now,
				})
				.unwrap();
			prop_assert!(
				graph
					.evaluate_taint(&target, WaiverOperation::CompleteParent, &BTreeSet::from([leaf]))
					.is_clear()
			);
		} else {
			// Because the chain is linear 0 -> 1 -> ... -> leaf, tainting any node <= leaf blocks leaf.
			prop_assert!(
				!graph
					.evaluate_taint(&target, WaiverOperation::CompleteParent, &BTreeSet::from([leaf]))
					.is_clear()
			);
		}
	}
}
