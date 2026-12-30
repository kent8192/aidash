use super::{
	pilot::{ActiveGateInput, QueueAdmissionInput, evaluate_queue_admission},
	*,
};
use crate::{entities::TaskStatus, topology::work_queue::QueueItemStatus};
use chrono::{Duration, Utc};
use proptest::prelude::*;
use rstest::rstest;
use serde_json::json;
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
		BoundaryFailure::Context(ContextFailureCode::RetryExhausted),
		BoundaryFailure::Context(ContextFailureCode::WindowExhausted),
		BoundaryFailure::Context(ContextFailureCode::TranscriptUnavailable),
		BoundaryFailure::Database(DatabaseFailureCode::Unavailable),
		BoundaryFailure::Database(DatabaseFailureCode::SerializationConflict),
		BoundaryFailure::Database(DatabaseFailureCode::LockTimeout),
		BoundaryFailure::Database(DatabaseFailureCode::InvariantViolation),
		BoundaryFailure::IdentityService(IdentityServiceFailureCode::SignInUnavailable),
		BoundaryFailure::IdentityService(IdentityServiceFailureCode::CredentialStoreUnavailable),
		BoundaryFailure::Application(ApplicationFailureCode::InvalidRequest),
		BoundaryFailure::Application(ApplicationFailureCode::Conflict),
		BoundaryFailure::Application(ApplicationFailureCode::NotFound),
		BoundaryFailure::Application(ApplicationFailureCode::MalformedData),
		BoundaryFailure::Application(ApplicationFailureCode::QueueLimit),
		BoundaryFailure::Application(ApplicationFailureCode::SettlementFailed),
		BoundaryFailure::Application(ApplicationFailureCode::Internal),
		BoundaryFailure::Application(ApplicationFailureCode::Unclassified),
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
	assert_eq!(hidden.public_code(), "authority.denied");
	assert!(hidden.same_node_failure().is_none());
	assert!(hidden.scoped_detail().is_none());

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

/// The Home and the executing Node ask the same record the same question.
#[rstest]
#[case::outage(RunDisposition::Failed { failure: BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable) }, Ok(()), Ok(()))]
#[case::unusable_request(RunDisposition::Failed { failure: BoundaryFailure::Application(ApplicationFailureCode::InvalidRequest) }, Err(ResumeDenied::RequiresGoalChange), Ok(()))]
#[case::unclassified(RunDisposition::Failed { failure: BoundaryFailure::Application(ApplicationFailureCode::Unclassified) }, Err(ResumeDenied::RequiresHumanIntervention), Err(ResumeDenied::RequiresHumanIntervention))]
#[case::cancelled(RunDisposition::Cancelled { reason: CancelReason::RequesterCancelled }, Err(ResumeDenied::NeverRetryable), Err(ResumeDenied::NeverRetryable))]
fn a_record_permits_a_resume_by_its_retry_class_once_its_calls_are_answered(
	#[case] disposition: RunDisposition,
	#[case] same_goal: Result<(), ResumeDenied>,
	#[case] rewritten: Result<(), ResumeDenied>,
) {
	let run_id = Uuid::new_v4();
	let attempt_id = AttemptId::for_run(run_id, 0);
	let call = Uuid::new_v4();
	let never = matches!(disposition, RunDisposition::Cancelled { .. });
	let record = SettlementRecord::new(
		SettlementId::for_attempt(attempt_id),
		SettlementOutcome::RunAttempt {
			task_id: Uuid::new_v4(),
			run_id,
			attempt_id,
			disposition,
		},
		vec![],
		vec![],
		vec![UnrecordedCallRecord {
			invocation_id: call,
			tool: "http_post".into(),
			moved_on: true,
		}],
		None,
		Utc::now(),
	)
	.unwrap();
	let answered = BTreeSet::from([call]);
	assert_eq!(record.permits_resume(&answered, false), same_goal);
	assert_eq!(record.permits_resume(&answered, true), rewritten);
	// A rewritten Goal does not answer for a call, nor does another call.
	for acknowledged in [BTreeSet::new(), BTreeSet::from([Uuid::new_v4()])] {
		assert_eq!(
			record.permits_resume(&acknowledged, true),
			Err(if never {
				ResumeDenied::NeverRetryable
			} else {
				ResumeDenied::UnacknowledgedExternalCalls
			})
		);
	}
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
			end: PreStartTermination::Task {
				task_id,
				disposition: PreStartDisposition::Abandoned {
					reason: reason("Unassigned child abandoned"),
				},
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
			end: PreStartTermination::Task {
				task_id,
				disposition: PreStartDisposition::Abandoned {
					reason: reason("Unassigned child abandoned"),
				},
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
			published_by: attempt_a,
			drive_id,
			version: 3,
			normalized_path: "reports/a.csv".into(),
			digest: sample_digest('a'),
		})
		.unwrap();
	graph
		.record_binding(DeliverableBinding::DriveVersion {
			deliverable_id: del_b,
			published_by: attempt_a,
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
			taint_id: TaintId::from_source_event(corr_event, del_a),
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

/// One live gate situation, changed field by field to show what admission needs.
struct GateCase {
	queue: QueueId,
	endpoints: PilotEndpoints,
	config_generation: u64,
	delivery: PilotDelivery,
	submitted: u32,
	role: DispatchRole,
	conditions: QueueConditions,
}

impl GateCase {
	fn new() -> Self {
		Self {
			queue: QueueId::new("tenant-1", Uuid::from_u128(1), "ocr").unwrap(),
			endpoints: PilotEndpoints::new("ocr-reader", "ocr-writer", "tools-v1", "drive/results")
				.unwrap(),
			config_generation: 1,
			delivery: PilotDelivery {
				item_id: "page-1".into(),
				attempt_id: AttemptId::from_uuid(Uuid::from_u128(2)),
				deliverable_id: DeliverableId::from_uuid(Uuid::from_u128(3)),
				delivery_version: 1,
				digest: sample_digest('c'),
			},
			submitted: 948,
			role: DispatchRole::BulkItem,
			conditions: QueueConditions::default(),
		}
	}

	fn receipt(&self) -> ConsumerReceipt {
		ConsumerReceipt::new(
			PilotBinding {
				route: PilotRoute {
					queue: self.queue.clone(),
					endpoints: self.endpoints.clone(),
					config_generation: self.config_generation,
				},
				delivery: self.delivery.clone(),
			},
			VerificationAuthority::IntendedConsumerRole {
				role: "ocr-writer".into(),
			},
			Utc::now(),
		)
		.unwrap()
	}

	fn decide(&self, verification: &PilotVerificationOutcome) -> QueueAdmissionDecision {
		evaluate_queue_admission(
			&QueueAdmissionInput {
				queue: &self.queue,
				item_id: "page-2",
				role: self.role,
				conditions: self.conditions,
				cumulative_submitted_items: self.submitted,
				gate: Some(ActiveGateInput {
					config: PilotGateConfig {
						bulk_threshold: 10,
						max_repair_attempts: 2,
						unverifiable_deadline_secs: 600,
					},
					endpoints: &self.endpoints,
					config_generation: self.config_generation,
					delivery: Some(&self.delivery),
					verification,
				}),
			},
			Utc::now(),
		)
	}

	fn basis(&self, verification: &PilotVerificationOutcome) -> Option<PilotClearanceBasis> {
		match self.decide(verification) {
			QueueAdmissionDecision::Admit(clearance) => Some(clearance.basis().clone()),
			_ => None,
		}
	}
}

#[test]
fn admission_orders_queue_holds_before_the_pilot_and_escalates_finitely() {
	let pending = PilotVerificationOutcome::PendingPilot;
	let mut case = GateCase::new();
	for role in [
		DispatchRole::PilotSample,
		DispatchRole::PilotVerifierConsumer,
	] {
		case.role = role;
		assert_eq!(case.basis(&pending), Some(PilotClearanceBasis::PilotPath));
	}
	// A Breaker Hold and a taint stop the sample too, and closing beats both.
	case.role = DispatchRole::PilotSample;
	case.conditions.item_tainted = true;
	assert_eq!(case.decide(&pending), QueueAdmissionDecision::HeldByTaint);
	case.conditions.breaker_held = true;
	assert_eq!(case.decide(&pending), QueueAdmissionDecision::HeldByBreaker);
	case.conditions.closed = true;
	assert_eq!(case.decide(&pending), QueueAdmissionDecision::QueueClosed);

	let mut case = GateCase::new();
	let wait = QueueAdmissionDecision::HoldWaitingForPilot {
		wake_conductor_on_pilot_end: true,
	};
	assert_eq!(case.decide(&pending), wait);
	case.submitted = 11;
	assert_eq!(case.decide(&pending), wait);
	case.submitted = 10;
	assert_eq!(
		case.basis(&pending),
		Some(PilotClearanceBasis::WithinCumulativeThreshold { threshold: 10 })
	);

	case.submitted = 948;
	let failed = |attempts| PilotVerificationOutcome::RepairableFailure {
		attempts,
		reason: reason("Missing expected output file"),
	};
	assert_eq!(
		case.decide(&failed(1)),
		QueueAdmissionDecision::HoldForPilotRepair {
			attempt: 1,
			max_attempts: 2,
		}
	);
	assert_eq!(
		case.decide(&failed(2)),
		QueueAdmissionDecision::RequireIntervention {
			reason: PilotInterventionReason::RepairBudgetExhausted,
		}
	);
	let observed = Utc::now() - Duration::seconds(601);
	assert_eq!(
		case.decide(&PilotVerificationOutcome::Unverifiable {
			first_observed_at: observed,
			deadline_at: observed + Duration::seconds(600),
			reason: UnverifiableReason::SilentNode,
		}),
		QueueAdmissionDecision::RequireIntervention {
			reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
		}
	);
}

/// A receipt admits bulk items only while every fact it names is still live.
#[rstest]
#[case::another_queue(|case: &mut GateCase| {
	case.queue = QueueId::new("tenant-1", Uuid::from_u128(9), "ocr").unwrap();
})]
#[case::another_item(|case: &mut GateCase| case.delivery.item_id = "page-3".into())]
#[case::another_attempt(|case: &mut GateCase| case.delivery.attempt_id = AttemptId::new())]
#[case::another_deliverable(|case: &mut GateCase| {
	case.delivery.deliverable_id = DeliverableId::new();
})]
#[case::another_version(|case: &mut GateCase| case.delivery.delivery_version = 2)]
#[case::another_content(|case: &mut GateCase| case.delivery.digest = sample_digest('d'))]
#[case::another_producer(|case: &mut GateCase| {
	case.endpoints = PilotEndpoints::new("a", "ocr-writer", "tools-v1", "drive/results").unwrap();
})]
#[case::another_consumer(|case: &mut GateCase| {
	case.endpoints = PilotEndpoints::new("ocr-reader", "b", "tools-v1", "drive/results").unwrap();
})]
#[case::other_tools(|case: &mut GateCase| {
	case.endpoints =
		PilotEndpoints::new("ocr-reader", "ocr-writer", "tools-v2", "drive/results").unwrap();
})]
#[case::another_destination(|case: &mut GateCase| {
	case.endpoints = PilotEndpoints::new("ocr-reader", "ocr-writer", "tools-v1", "c").unwrap();
})]
#[case::another_configuration(|case: &mut GateCase| case.config_generation = 2)]
fn a_receipt_is_bound_to_every_live_fact(#[case] change: fn(&mut GateCase)) {
	let mut case = GateCase::new();
	let receipt = case.receipt();
	let verified = PilotVerificationOutcome::Verified {
		receipt: Box::new(receipt.clone()),
	};
	assert_eq!(
		case.basis(&verified),
		Some(PilotClearanceBasis::Verified(Box::new(receipt)))
	);
	change(&mut case);
	assert_eq!(
		case.decide(&verified),
		QueueAdmissionDecision::HoldWaitingForPilot {
			wake_conductor_on_pilot_end: true,
		}
	);
}

/// Change one field of a valid payload. Reading it must fail, while the valid
/// payload still reads back to the same value.
fn assert_wire_refuses<T>(valid: &T, change: impl FnOnce(&mut serde_json::Value))
where
	T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
	let mut payload = serde_json::to_value(valid).unwrap();
	assert_eq!(
		&serde_json::from_value::<T>(payload.clone()).unwrap(),
		valid
	);
	change(&mut payload);
	assert!(
		serde_json::from_value::<T>(payload.clone()).is_err(),
		"accepted {payload}"
	);
}

fn produced(attempt: AttemptId, digest: char) -> ProducedDeliverable {
	ProducedDeliverable::new(
		DeliverableId::new(),
		attempt,
		"task-a",
		DeliverableKind::DriveFile,
		Some(sample_digest(digest)),
		Some(10),
	)
	.unwrap()
}

fn verdict_for(attempt: AttemptId) -> AdoptedVerdictRef {
	AdoptedVerdictRef::new(
		Uuid::from_u128(7),
		attempt,
		2,
		EvidenceFingerprint::new(sample_digest('f')),
	)
	.unwrap()
}

#[test]
fn adopted_verdict_ref_defaults_and_roundtrips_same_family_judge() {
	let attempt = AttemptId::new();
	let v = verdict_for(attempt).with_same_family_judge(true);
	assert!(v.same_family_judge());
	let mut raw = serde_json::to_value(&v).unwrap();
	assert_eq!(raw["same_family_judge"], true);
	raw.as_object_mut().unwrap().remove("same_family_judge");
	let legacy: AdoptedVerdictRef = serde_json::from_value(raw).unwrap();
	assert!(!legacy.same_family_judge());
}

fn completed_record() -> SettlementRecord {
	let attempt_id = AttemptId::new();
	SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			attempt_id,
			disposition: RunDisposition::Completed {
				verdict_ref: Some(verdict_for(attempt_id)),
			},
		},
		vec![produced(attempt_id, 'a')],
		vec![],
		vec![UnrecordedCallRecord {
			invocation_id: Uuid::new_v4(),
			tool: "http_post".into(),
			moved_on: false,
		}],
		None,
		Utc::now(),
	)
	.unwrap()
}

/// Reading a record runs the same checks as making one, so a stored row or a
/// peer cannot bring in what the constructors refuse.
#[test]
fn stored_payloads_cannot_bypass_the_constructors() {
	use serde_json::json;

	let record = completed_record();
	let other_attempt = json!(Uuid::new_v4());
	assert_wire_refuses(&record, |payload| {
		payload["produced_deliverables"][0]["producer_attempt"] = other_attempt.clone();
	});
	assert_wire_refuses(&record, |payload| {
		payload["outcome"]["disposition"]["verdict_ref"]["attempt_id"] = other_attempt.clone();
	});
	assert_wire_refuses(&record, |payload| {
		let call = payload["unrecorded_calls"][0].clone();
		payload["unrecorded_calls"] = json!([call, call]);
	});
	assert_wire_refuses(&record, |payload| {
		payload["outcome"] = json!({
			"subject": "pre_start_termination",
			"end": {
				"kind": "task",
				"task_id": Uuid::new_v4(),
				"disposition": {
					"disposition": "cancelled",
					"reason": { "kind": "requester_cancelled" },
				},
			},
		});
	});

	let attempt = AttemptId::new();
	assert_wire_refuses(&produced(attempt, 'a'), |payload| {
		payload["digest"] = serde_json::Value::Null;
	});
	assert_wire_refuses(&produced(attempt, 'a'), |payload| {
		payload["producer_task"] = json!("  ");
	});
	assert_wire_refuses(&verdict_for(attempt), |payload| {
		payload["verdict_id"] = json!(Uuid::nil());
	});

	let receipt = GateCase::new().receipt();
	assert_wire_refuses(&receipt, |payload| {
		payload["authority"]["role"] = json!("ocr-reader");
	});
	assert_wire_refuses(&receipt, |payload| {
		payload["binding"]["route"]["endpoints"]["tools_fingerprint"] = json!("");
	});
	assert_wire_refuses(&receipt, |payload| {
		payload["binding"]["route"]["queue"]["queue"] = json!(" ");
	});

	let failure = BoundaryFailure::Fold(FoldFailureCode::Conflict);
	let detailed = failure.disclose_same_node_authorized(None, Some("a.csv".into()), true);
	assert_wire_refuses(&detailed, |payload| {
		payload["public_code"] = json!("runner.disk_full");
	});
	assert_wire_refuses(&failure.disclose_external_or_model(), |payload| {
		payload["scoped_detail"] = json!("a.csv");
	});
	assert_wire_refuses(&failure.disclose_external_or_model(), |payload| {
		payload["public_code"] = json!("The fold of a.csv failed");
	});
	// The outermost tier is the code alone.
	assert_eq!(
		json!(failure.disclose_external_or_model()),
		json!({"public_code": "fold.conflict"})
	);
	assert_wire_refuses(&failure.disclose_external_or_model(), |payload| {
		payload["retry_class"] = json!(RetryClass::SameGoalEligible);
	});
	let denied = BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed)
		.disclose_same_node_authorized(None, None, false);
	assert_wire_refuses(&denied, |payload| {
		payload["retry_class"] = json!(RetryClass::SameGoalEligible);
	});
	// Without the failure itself only a denial is a valid view.
	assert_wire_refuses(&denied, |payload| {
		payload["public_code"] = json!("runner.new_code");
	});
	assert_wire_refuses(&detailed, |payload| {
		payload["retry_class"] = json!(RetryClass::SameGoalEligible);
	});
}

#[test]
fn a_verdict_of_another_attempt_settles_nothing() {
	let result = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::QueueItemAttempt {
			queue: "ocr".into(),
			item_id: "page-1".into(),
			attempt_id: AttemptId::new(),
			disposition: QueueItemDisposition::GoalImpossible {
				verdict_ref: verdict_for(AttemptId::new()),
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		Utc::now(),
	);
	assert!(result.is_err());
}

/// One Replace taints two inputs of the same consumer. The waiver of one leaves
/// the other in force, also after the event is delivered again.
#[test]
fn a_waiver_covers_one_of_two_taints_from_one_event() {
	let now = Utc::now();
	let attempt = AttemptId::new();
	let (first, second, derived, unrelated) = (
		produced(attempt, 'a'),
		produced(attempt, 'b'),
		produced(attempt, 'c'),
		produced(attempt, 'd'),
	);
	let ids = [first.id(), second.id()];
	let (pinned, unrelated_id) = (derived.id(), unrelated.id());
	let mut graph = LineageGraph::new();
	for deliverable in [first, second, derived, unrelated] {
		graph.record_produced(deliverable).unwrap();
	}
	graph
		.record_derivation(pinned, BTreeSet::from(ids))
		.unwrap();
	let event = Uuid::new_v4();
	let replace = |graph: &mut LineageGraph| {
		graph
			.apply_replace("task-a", &ids, event, reason("Wrong source"), now)
			.unwrap()
	};
	let taints = replace(&mut graph);
	assert_ne!(taints[0].taint_id, taints[1].taint_id);

	let target = TaintTarget::Task {
		task_id: "task-b".into(),
	};
	let waiver = |taint_id, pinned_input| TaintWaiver {
		taint_id,
		target: target.clone(),
		operation: WaiverOperation::Dispatch,
		pinned_input,
		reason: reason("The difference does not matter here"),
		waived_by: "conductor".into(),
		waived_at: now,
	};
	assert!(
		graph
			.record_waiver(waiver(taints[0].taint_id, unrelated_id))
			.is_err()
	);
	graph
		.record_waiver(waiver(taints[0].taint_id, pinned))
		.unwrap();
	for _ in 0..2 {
		assert_eq!(
			graph.evaluate_taint(
				&target,
				WaiverOperation::Dispatch,
				&BTreeSet::from([pinned])
			),
			TaintEvaluation::Blocked {
				unresolved_taints: vec![taints[1].clone()],
			}
		);
		assert_eq!(replace(&mut graph), taints);
	}
	graph
		.record_waiver(waiver(taints[1].taint_id, pinned))
		.unwrap();
	assert!(
		graph
			.evaluate_taint(
				&target,
				WaiverOperation::Dispatch,
				&BTreeSet::from([pinned])
			)
			.is_clear()
	);

	assert_wire_refuses(&taints[0], |payload| {
		payload["taint_id"] = serde_json::json!(taints[1].taint_id);
	});
}

/// A graph with two unrelated outputs, and a third made from the first.
fn small_lineage() -> (LineageGraph, [DeliverableId; 3]) {
	let attempt = AttemptId::new();
	let outputs = [
		produced(attempt, 'a'),
		produced(attempt, 'b'),
		produced(attempt, 'c'),
	];
	let ids = [outputs[0].id(), outputs[1].id(), outputs[2].id()];
	let mut graph = LineageGraph::new();
	for output in outputs {
		graph.record_produced(output).unwrap();
	}
	graph
		.record_derivation(ids[2], BTreeSet::from([ids[0]]))
		.unwrap();
	(graph, ids)
}

fn taint(graph: &mut LineageGraph, id: DeliverableId) -> TaintId {
	graph
		.apply_replace(
			"task-a",
			&[id],
			Uuid::new_v4(),
			reason("Wrong source"),
			Utc::now(),
		)
		.unwrap()[0]
		.taint_id
}

#[test]
fn an_attempt_that_took_new_inputs_leaves_the_old_taint_behind() {
	let (mut graph, [old, new, _]) = small_lineage();
	let pin = |id| ConsumedInput {
		consumer_attempt: AttemptId::for_item_inputs("task-b", &BTreeSet::from([id])),
		consumer_task: "task-b".into(),
		source: ConsumptionSource::WorkQueueCrossPass,
		deliverables: BTreeSet::from([id]),
	};
	graph.record_consumption(pin(old)).unwrap();
	taint(&mut graph, old);
	assert_eq!(
		graph.affected_consumers(),
		BTreeSet::from(["task-b".to_owned()])
	);

	graph.record_consumption(pin(new)).unwrap();
	assert_eq!(graph.current_inputs("task-b"), BTreeSet::from([new]));
	assert!(graph.affected_consumers().is_empty());
	assert_eq!(graph.consumptions().len(), 2);
}

#[test]
fn a_confirmed_message_never_changes_what_it_handed_over() {
	let (mut graph, [first, second, _]) = small_lineage();
	let confirmed = |deliverables| ConfirmedResult {
		message_id: Uuid::from_u128(1),
		confirmed_by: "conductor".into(),
		deliverables,
	};
	let original = confirmed(BTreeSet::from([first]));
	graph.record_confirmed_result(original.clone()).unwrap();
	graph.record_confirmed_result(original.clone()).unwrap();
	assert!(
		graph
			.record_confirmed_result(confirmed(BTreeSet::from([second])))
			.is_err()
	);
	assert_eq!(graph.confirmed_result(original.message_id), Some(&original));

	// The Fold of a completion can land after its confirmation. Its files belong
	// to that Message and to no other.
	graph.record_handover(original.message_id, second).unwrap();
	assert_eq!(
		graph.confirmed_deliverables(original.message_id),
		Some(BTreeSet::from([first, second]))
	);
	let unconfirmed = Uuid::from_u128(2);
	graph.record_handover(unconfirmed, first).unwrap();
	assert_eq!(graph.handed_over(unconfirmed), BTreeSet::from([first]));
	assert_eq!(graph.confirmed_deliverables(unconfirmed), None);
	assert!(
		graph
			.record_handover(unconfirmed, DeliverableId::new())
			.is_err()
	);
}

#[test]
fn a_repeated_dispute_is_one_report_and_its_id_cannot_name_another() {
	let (mut graph, [first, second, _]) = small_lineage();
	let report = TaintDispute {
		dispute_id: Uuid::new_v4(),
		deliverable_id: first,
		reported_by_task: "task-b".into(),
		reported_by_attempt: AttemptId::new(),
		reason: reason("The total looks stale"),
		reported_at: Utc::now(),
	};
	graph.record_dispute(report.clone()).unwrap();
	let mut again = report.clone();
	again.reported_at += Duration::seconds(5);
	graph.record_dispute(again).unwrap();
	assert_eq!(graph.disputes().values().collect::<Vec<_>>(), vec![&report]);

	let mut other = report;
	other.deliverable_id = second;
	assert!(graph.record_dispute(other).is_err());
}

#[test]
fn a_taint_reaches_what_was_made_from_its_deliverable_and_nothing_else() {
	let (mut graph, [source, unrelated, derived]) = small_lineage();
	let taint_id = taint(&mut graph, source);
	assert!(graph.reaches(taint_id, source));
	assert!(graph.reaches(taint_id, derived));
	assert!(!graph.reaches(taint_id, unrelated));
}

/// One wrong source came in through two inputs, one of them passed to the item
/// and one taken in by the Task Plan entry of its team.
#[test]
fn a_taint_is_accepted_for_each_input_it_comes_in_through() {
	let attempt = AttemptId::new();
	let outputs = ['a', 'b', 'c', 'd'].map(|digest| produced(attempt, digest));
	let [source, passed, planned, result] = [0, 1, 2, 3].map(|n: usize| outputs[n].id());
	let mut graph = LineageGraph::new();
	for output in outputs {
		graph.record_produced(output).unwrap();
	}
	for (derived, inputs) in [
		(passed, BTreeSet::from([source])),
		(planned, BTreeSet::from([source])),
		(result, BTreeSet::from([passed, planned])),
	] {
		graph.record_derivation(derived, inputs).unwrap();
	}
	for (consumer, input) in [("item", passed), ("entry", planned)] {
		graph
			.record_consumption(ConsumedInput {
				consumer_attempt: AttemptId::for_item_inputs(consumer, &BTreeSet::from([input])),
				consumer_task: consumer.into(),
				source: ConsumptionSource::WorkQueueCrossPass,
				deliverables: BTreeSet::from([input]),
			})
			.unwrap();
	}
	let wrong = taint(&mut graph, source);
	let of = |graph: &LineageGraph, item: &str| {
		let inputs = graph.work_inputs(&[item.to_owned(), "entry".to_owned()]);
		(
			graph
				.unresolved_taints(&inputs, WaiverOperation::Dispatch)
				.len(),
			graph.has_unaccepted_taint(result, &inputs),
		)
	};
	let waive = |graph: &mut LineageGraph, consumer: &str, pinned_input| {
		graph
			.record_waiver(TaintWaiver {
				taint_id: wrong,
				target: TaintTarget::Task {
					task_id: consumer.into(),
				},
				operation: WaiverOperation::Dispatch,
				pinned_input,
				reason: reason("Close enough"),
				waived_by: "conductor".into(),
				waived_at: Utc::now(),
			})
			.unwrap();
	};
	assert_eq!(of(&graph, "item"), (1, true));
	waive(&mut graph, "item", passed);
	assert_eq!(
		of(&graph, "item"),
		(1, true),
		"the other input still brings it"
	);
	// The item may accept what came from the plan, for itself only.
	waive(&mut graph, "item", planned);
	assert_eq!(of(&graph, "item"), (0, false));
	assert_eq!(of(&graph, "sibling").0, 1);
	// The entry accepts it for all of its items.
	waive(&mut graph, "entry", planned);
	assert_eq!(of(&graph, "sibling").0, 0);
	// Nobody accepted a result that is wrong itself.
	taint(&mut graph, result);
	assert_eq!(of(&graph, "item"), (0, true));
}

#[test]
fn a_waiver_needs_the_operation_that_holds_its_target() {
	let (mut graph, [source, _, _]) = small_lineage();
	let taint_id = taint(&mut graph, source);
	assert!(
		graph
			.record_waiver(TaintWaiver {
				taint_id,
				target: TaintTarget::Task {
					task_id: "task-b".into(),
				},
				operation: WaiverOperation::CompleteParent,
				pinned_input: source,
				reason: reason("The difference does not matter here"),
				waived_by: "conductor".into(),
				waived_at: Utc::now(),
			})
			.is_err()
	);
}

#[test]
fn a_settled_reference_shows_the_taint_of_its_source_until_its_reader_may_reuse_it() {
	let (mut graph, [source, unrelated, derived]) = small_lineage();
	let taint_id = taint(&mut graph, source);
	let tainted = |graph: &LineageGraph, reader| {
		graph
			.resolve_settled_deliverable_references(&[derived, unrelated], reader)
			.into_iter()
			.map(|reference| reference.tainted)
			.collect::<Vec<_>>()
	};
	assert_eq!(tainted(&graph, None), [true, false]);

	graph
		.record_waiver(TaintWaiver {
			taint_id,
			target: TaintTarget::DeliverableReuse {
				consumer_task_id: "task-b".into(),
			},
			operation: WaiverOperation::ReuseDeliverable,
			pinned_input: derived,
			reason: reason("The difference does not matter here"),
			waived_by: "conductor".into(),
			waived_at: Utc::now(),
		})
		.unwrap();
	assert_eq!(tainted(&graph, Some("task-b")), [false, false]);
	assert_eq!(tainted(&graph, Some("task-c")), [true, false]);
}

#[test]
fn a_replace_with_an_unknown_target_taints_nothing() {
	let known = produced(AttemptId::new(), 'a');
	let id = known.id();
	let mut graph = LineageGraph::new();
	graph.record_produced(known).unwrap();
	let result = graph.apply_replace(
		"task-a",
		&[id, DeliverableId::new()],
		Uuid::new_v4(),
		reason("Wrong source"),
		Utc::now(),
	);
	assert!(result.is_err());
	assert!(graph.taints().is_empty());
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
			end: PreStartTermination::Task {
				task_id: Uuid::new_v4(),
				disposition: PreStartDisposition::Abandoned {
					reason: reason("Unassigned child abandoned"),
				},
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

	// A Task is abandoned, a Queue Item never is, not even in a stored record.
	let unstarted_item = |disposition: serde_json::Value| {
		serde_json::from_value::<SettlementOutcome>(json!({
			"subject": "pre_start_termination",
			"end": {
				"kind": "queue_item",
				"queue": "ocr",
				"item_id": "item-2",
				"disposition": disposition,
			},
		}))
	};
	assert!(unstarted_item(json!({"disposition": "abandoned", "reason": "given up"})).is_err());
	let cancelled = SettlementRecord::new(
		SettlementId::new(),
		unstarted_item(json!({"disposition": "cancelled", "reason": {"kind": "parent_ended"}}))
			.unwrap(),
		vec![],
		vec![],
		vec![],
		None,
		now,
	)
	.unwrap();
	assert_eq!(
		TerminalTransition::from_settlement(cancelled)
			.unwrap()
			.next_state(),
		TerminalTargetState::QueueItem {
			status: QueueItemStatus::Cancelled,
		}
	);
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
	// A digest that did not change and a dispute nobody reported confirm nothing.
	for trigger in [
		TaintTrigger::ConfirmedDigestMismatch {
			expected: sample_digest('e'),
			observed: sample_digest('e'),
		},
		TaintTrigger::ConfirmedDigestMismatch {
			expected: sample_digest('a'),
			observed: sample_digest('b'),
		},
		TaintTrigger::ConductorConfirmedDispute {
			dispute_id: Uuid::new_v4(),
			confirmed_by: "conductor".into(),
		},
	] {
		assert!(
			graph
				.record_taint(TaintEvent {
					source_event_id,
					deliverable_id: del,
					trigger,
					reason: reason("Unsupported"),
					recorded_at: now,
				})
				.is_err()
		);
	}
	assert!(graph.taints().is_empty());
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
			taint_id: TaintId::from_source_event(source_event_id, del),
			target: target.clone(),
			operation: WaiverOperation::Dispatch,
			pinned_input: del,
			reason: reason("First valid waiver"),
			waived_by: "conductor".into(),
			waived_at: now,
		},
		TaintWaiver {
			taint_id: TaintId::from_source_event(source_event_id, del),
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
		QueueItemStatus::WaitingSignIn,
		QueueItemStatus::WaitingApiKey,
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
			left: 5,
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
	let impossible_attempt = AttemptId::new();
	let impossible_outcome = SettlementOutcome::RunAttempt {
		task_id: Uuid::new_v4(),
		run_id: Uuid::new_v4(),
		attempt_id: impossible_attempt,
		disposition: RunDisposition::GoalImpossible {
			verdict_ref: verdict_for(impossible_attempt),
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
	for held in [
		QueueItemStatus::WaitingSignIn,
		QueueItemStatus::WaitingApiKey,
	] {
		assert_eq!(
			current_state_from_queue_item(held),
			CurrentWorkState::WaitingOnPerson
		);
	}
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

#[rstest]
#[case::one_call_open(1, RetryClass::RequiresHuman)]
#[case::every_call_answered(2, RetryClass::SameGoalEligible)]
fn a_report_gives_the_retry_class_that_holds_now(
	#[case] answered: usize,
	#[case] expected: RetryClass,
) {
	let calls: Vec<_> = (0..2)
		.map(|_| UnrecordedCallRecord {
			invocation_id: Uuid::new_v4(),
			tool: "send".into(),
			moved_on: false,
		})
		.collect();
	let record = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			attempt_id: AttemptId::new(),
			disposition: RunDisposition::Failed {
				failure: BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
			},
		},
		vec![],
		vec![],
		calls.clone(),
		None,
		Utc::now(),
	)
	.unwrap();
	let answers: Vec<_> = calls[..answered]
		.iter()
		.map(|call| ExternalEffectAcknowledgement {
			invocation_id: call.invocation_id,
			acknowledged_by: "alice".into(),
			acknowledged_at: Utc::now(),
			note: reason("Checked by hand"),
		})
		.collect();
	let facts = SettlementFacts::new(&record, &answers);
	assert_eq!(facts.retry_class, expected);
	assert_eq!(facts.retry_class, record.effective_retry_class(&answers));
	assert_eq!(facts.disposition, SettledDisposition::Failed);
	// The report names the category and nothing of the call.
	let text = serde_json::to_string(&facts).unwrap();
	assert!(
		!text.contains("send") && !text.contains("Checked"),
		"{text}"
	);
}

#[test]
fn settled_outcomes_tell_a_judged_completion_from_an_unjudged_one() {
	let mut counts = SettledOutcomeCounts::default();
	let mut facts = SettlementFacts::new(&completed_record(), &[]);
	facts.judgment = Some(JudgmentRef {
		verdict_id: Uuid::new_v4(),
		goal_revision: 2,
	});
	counts.record(&facts);
	facts.judgment = None;
	counts.record(&facts);
	facts.disposition = SettledDisposition::GoalImpossible;
	counts.record(&facts);
	assert_eq!(
		counts,
		SettledOutcomeCounts {
			judged_complete: 1,
			completed_unjudged: 1,
			goal_impossible: 1,
			..Default::default()
		}
	);
}

#[rstest]
#[case::a_paused_retry_has_not_failed(true, TaskStatus::Failed, StopReason::Paused)]
#[case::failed(false, TaskStatus::Failed, StopReason::Failed)]
#[case::blocked(false, TaskStatus::Blocked, StopReason::Blocked)]
fn a_stuck_card_names_what_holds_it(
	#[case] paused: bool,
	#[case] root: TaskStatus,
	#[case] expected: StopReason,
) {
	assert_eq!(StopReason::of_stuck(paused, root), expected);
}

#[rstest]
#[case(
	QueueItemStatus::Running,
	true,
	true,
	CurrentWorkState::WaitingOnPerson
)]
#[case(
	QueueItemStatus::Running,
	false,
	true,
	CurrentWorkState::WaitingOnSystem
)]
#[case(QueueItemStatus::Running, false, false, CurrentWorkState::Running)]
#[case::an_ended_item_waits_for_nobody(
	QueueItemStatus::Cancelled,
	true,
	true,
	CurrentWorkState::Cancelled
)]
fn a_running_item_shows_what_holds_its_attempt(
	#[case] status: QueueItemStatus,
	#[case] person: bool,
	#[case] paused: bool,
	#[case] expected: CurrentWorkState,
) {
	assert_eq!(
		current_state_of_running_item(status, person, paused),
		expected
	);
}

#[test]
fn a_report_marks_exactly_the_work_a_taint_reaches() {
	let (attempt, other) = (AttemptId::new(), AttemptId::new());
	let made = |task: &str, attempt, digest| {
		ProducedDeliverable::new(
			DeliverableId::new(),
			attempt,
			task,
			DeliverableKind::DriveFile,
			Some(sample_digest(digest)),
			Some(1),
		)
		.unwrap()
	};
	let source = made("source", attempt, 'a');
	let sibling = made("sibling", other, 'b');
	let derived = made("derived", AttemptId::new(), 'c');
	let ids = [source.id(), sibling.id(), derived.id()];
	let mut graph = LineageGraph::new();
	for output in [source, sibling, derived] {
		graph.record_produced(output).unwrap();
	}
	graph
		.record_derivation(ids[2], BTreeSet::from([ids[0]]))
		.unwrap();
	for (consumer, input) in [("reads-derived", ids[2]), ("reads-sibling", ids[1])] {
		graph
			.record_consumption(ConsumedInput {
				consumer_attempt: AttemptId::new(),
				consumer_task: consumer.into(),
				source: ConsumptionSource::WorkQueueCrossPass,
				deliverables: BTreeSet::from([input]),
			})
			.unwrap();
	}
	assert!(graph.tainted_work().is_empty());

	let taint_id = taint(&mut graph, ids[0]);
	let marked = |names: &[&str]| -> BTreeSet<String> {
		names.iter().map(|name| (*name).to_owned()).collect()
	};
	assert_eq!(
		graph.tainted_work(),
		marked(&["source", "derived", "reads-derived"])
	);
	assert!(graph.is_tainted(ids[2]) && !graph.is_tainted(ids[1]));

	// A waiver frees the reader it names and nobody else.
	graph
		.record_waiver(TaintWaiver {
			taint_id,
			target: TaintTarget::Task {
				task_id: "reads-derived".into(),
			},
			operation: WaiverOperation::Dispatch,
			pinned_input: ids[2],
			waived_by: "alice".into(),
			reason: reason("The total is still right"),
			waived_at: Utc::now(),
		})
		.unwrap();
	assert_eq!(graph.tainted_work(), marked(&["source", "derived"]));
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
					taint_id: TaintId::from_source_event(source_event_id, target_id),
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

mod attempt_ends {
	use super::*;
	use crate::{
		RunPhase, TaskStatus,
		goal::{Judgment, Verdict, VerdictRecord, scope::GoalRevision},
		run_state::{RunCauses, TerminalCause, TerminalKind},
	};

	fn verdict(run_id: Uuid, verdict: Verdict) -> VerdictRecord {
		VerdictRecord {
			run_id,
			response_epoch: 1,
			goal: "Ship the report".into(),
			judgment: Judgment {
				unmet_criterion: None,
				correction: None,
				verdict,
				reason: "checked".into(),
			},
			model: None,
			same_family_judge: false,
			cost_nanocredits: None,
			judged_at: "2030-01-01T00:00:00Z".parse().unwrap(),
			input_digest: Some(sample_digest('a')),
			identity: None,
		}
	}

	fn ended(cause: TerminalCause) -> RunCauses {
		RunCauses {
			terminal_cause: Some(cause),
			..Default::default()
		}
	}

	#[test]
	fn attempt_ids_repeat_for_one_attempt_and_never_across_subjects() {
		let id = Uuid::from_u128(7);
		assert_eq!(AttemptId::for_run(id, 0), AttemptId::for_run(id, 0));
		let ids = BTreeSet::from([
			AttemptId::for_run(id, 0),
			AttemptId::for_run(id, 1),
			AttemptId::for_queue_item(id),
			AttemptId::for_task(id, 0),
			AttemptId::for_task(id, 1),
		]);
		assert_eq!(ids.len(), 5);
		assert_eq!(
			ids.iter()
				.map(|attempt| SettlementId::for_attempt(*attempt))
				.collect::<BTreeSet<_>>()
				.len(),
			5
		);
	}

	#[rstest]
	#[case::unknown(
		TerminalCause::failed(TerminalKind::HarnessFailure, "stopped"),
		RunDisposition::Failed {
			failure: BoundaryFailure::Application(ApplicationFailureCode::Unclassified),
		},
		RetryClass::RequiresHuman
	)]
	#[case::typed(
		TerminalCause::failed(TerminalKind::HarnessFailure, "the Pod was lost")
			.from_boundary(BoundaryFailure::Runner(RunnerFailureCode::PodOutage)),
		RunDisposition::Failed {
			failure: BoundaryFailure::Runner(RunnerFailureCode::PodOutage),
		},
		RetryClass::SameGoalEligible
	)]
	#[case::could_not(
		TerminalCause::failed(TerminalKind::CouldNot, "the page is private"),
		RunDisposition::CouldNot { reason: reason("the page is private") },
		RetryClass::RequiresGoalOrPlanChange
	)]
	#[case::budget_stop(
		TerminalCause::new(TerminalKind::BudgetStop),
		RunDisposition::BudgetStop,
		RetryClass::RequiresHuman
	)]
	#[case::hard_limit(
		TerminalCause::new(TerminalKind::HarnessFailure)
			.from_boundary(BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)),
		RunDisposition::BudgetStop,
		RetryClass::RequiresHuman
	)]
	#[case::settle_failed(
		TerminalCause::new(TerminalKind::SettleFailed),
		RunDisposition::Failed {
			failure: BoundaryFailure::Application(ApplicationFailureCode::SettlementFailed),
		},
		RetryClass::RequiresHuman
	)]
	fn a_failed_attempt_keeps_its_recorded_cause(
		#[case] cause: TerminalCause,
		#[case] expected: RunDisposition,
		#[case] retry: RetryClass,
	) {
		let causes = ended(cause);
		let disposition = AttemptEvidence {
			causes: Some(&causes),
			..Default::default()
		}
		.run(RunPhase::Failed)
		.unwrap();
		assert_eq!(disposition, expected);
		assert_eq!(disposition.retry_class(), retry);
	}

	/// Both Nodes read the same completion, so they have to reach the same end:
	/// a declaration left on the Run does not turn a failure into a decision.
	#[test]
	fn a_completion_that_failed_is_not_what_the_agent_declared_before() {
		let declared = crate::goal::OutcomeDeclaration {
			outcome: crate::goal::TaskOutcome::CouldNot,
			reason: None,
		};
		let mut completion = crate::deliverable::Completion::new(
			Uuid::from_u128(2),
			"run:complete",
			"Done.".into(),
			None,
		);
		completion.outcome = Some(declared.outcome);
		completion.harness_failure = Some("The report was never published.".into());
		let mut evidence = AttemptEvidence {
			completion: Some(&completion),
			declared: Some(&declared),
			..Default::default()
		};
		let failed = evidence.run(RunPhase::Failed).unwrap();
		assert!(matches!(failed, RunDisposition::Failed { .. }));
		let plain = crate::deliverable::Completion {
			harness_failure: None,
			..completion.clone()
		};
		evidence.completion = Some(&plain);
		assert!(matches!(
			evidence.run(RunPhase::Failed).unwrap(),
			RunDisposition::CouldNot { .. }
		));
	}

	#[test]
	fn a_cancel_reports_who_stopped_it_and_an_open_phase_settles_nothing() {
		let evidence = AttemptEvidence {
			cancelled: Some(CancelReason::ParentEnded),
			..Default::default()
		};
		assert_eq!(
			evidence.run(RunPhase::Cancelled).unwrap(),
			RunDisposition::Cancelled {
				reason: CancelReason::ParentEnded
			}
		);
		assert!(evidence.run(RunPhase::Waiting).is_err());
	}

	#[test]
	fn a_verdict_is_adopted_only_for_its_attempt_and_goal_revision() {
		let run = Uuid::from_u128(3);
		let attempt = AttemptId::for_run(run, 0);
		let first = GoalRevision::INITIAL;
		let stored = verdict(run, Verdict::Met)
			.identified(Uuid::from_u128(9), attempt, first)
			.unwrap();

		let adopted = stored.adopt(attempt, first).unwrap();
		assert_eq!(adopted.verdict_id(), Uuid::from_u128(9));
		assert_eq!(adopted.attempt_id(), attempt);

		assert!(stored.adopt(AttemptId::for_run(run, 1), first).is_err());
		assert!(stored.adopt(attempt, GoalRevision(2)).is_err());
		assert!(verdict(run, Verdict::Met).adopt(attempt, first).is_err());
		let open = verdict(run, Verdict::NotYet)
			.identified(Uuid::from_u128(9), attempt, first)
			.unwrap();
		assert!(open.adopt(attempt, first).is_err());
	}

	#[test]
	fn the_fingerprint_changes_with_the_goal_revision_and_the_input() {
		let run = Uuid::from_u128(3);
		let attempt = AttemptId::for_run(run, 0);
		let fingerprint = |record: &VerdictRecord, revision| {
			record
				.identified(Uuid::from_u128(9), attempt, revision)
				.unwrap()
				.identity
				.unwrap()
				.evidence_fingerprint
		};
		let first = verdict(run, Verdict::Met);
		let mut other = first.clone();
		other.input_digest = Some(sample_digest('b'));
		assert_ne!(
			fingerprint(&first, GoalRevision(1)),
			fingerprint(&first, GoalRevision(2))
		);
		assert_ne!(
			fingerprint(&first, GoalRevision(1)),
			fingerprint(&other, GoalRevision(1))
		);
	}

	#[test]
	fn an_impossible_goal_does_not_settle_without_its_verdict() {
		let causes = ended(TerminalCause::new(TerminalKind::GoalImpossible));
		let evidence = AttemptEvidence {
			causes: Some(&causes),
			..Default::default()
		};
		assert!(evidence.run(RunPhase::Failed).is_err());
		// A Home before Federation v3 names no verdict, so the Node quotes it.
		assert!(matches!(
			AttemptEvidence {
				unidentified_verdict: true,
				..evidence
			}
			.run(RunPhase::Failed)
			.unwrap(),
			RunDisposition::CouldNot { .. }
		));
	}

	#[test]
	fn a_queue_item_whose_fold_conflicts_does_not_settle_as_completed() {
		let evidence = AttemptEvidence {
			fold_conflict: true,
			..Default::default()
		};
		assert_eq!(
			evidence.queue_item(RunPhase::Completed).unwrap(),
			QueueItemDisposition::Failed {
				failure: BoundaryFailure::Fold(FoldFailureCode::Conflict)
			}
		);
	}

	#[test]
	fn a_task_without_its_own_run_ends_as_a_task_only() {
		let task_id = Uuid::from_u128(5);
		let attempt_id = AttemptId::for_task(task_id, 0);
		let record = |settled_at: &str| {
			SettlementRecord::new(
				SettlementId::for_attempt(attempt_id),
				SettlementOutcome::TaskAttempt {
					task_id,
					attempt_id,
					disposition: RunDisposition::Completed { verdict_ref: None },
				},
				vec![],
				vec![],
				vec![],
				None,
				settled_at.parse().unwrap(),
			)
			.unwrap()
		};
		let first = record("2030-01-01T00:00:00Z");
		assert!(first.same_settlement(&record("2030-01-02T00:00:00Z")));
		assert_eq!(
			TerminalTransition::from_settlement(first)
				.unwrap()
				.next_state(),
			TerminalTargetState::TaskOnly {
				task_status: TaskStatus::Completed
			}
		);
	}

	#[test]
	fn a_run_reader_sees_every_refusal_alike() {
		let cause = TerminalCause::new(TerminalKind::HarnessFailure).from_boundary(
			BoundaryFailure::Authority(ForbiddenReason::CrossNodeGrantRevoked),
		);
		assert_eq!(
			cause.failure,
			Some(BoundaryFailure::Authority(ForbiddenReason::PolicyDenied))
		);
	}
}

#[test]
fn inspecting_a_defect_does_not_exempt_reuse_or_taint_a_clean_replacement() {
	let (mut graph, [source, clean, _]) = small_lineage();
	let tainted = taint(&mut graph, source);
	let new = produced(AttemptId::new(), 'd');
	let amendment = new.id();
	graph.record_produced(new).unwrap();
	let link = super::CorrectiveLink {
		original: source,
		amendment,
		defect: reason("March is missing"),
	};
	graph.record_corrective_link(link.clone()).unwrap();
	graph
		.record_derivation(amendment, BTreeSet::from([clean]))
		.unwrap();
	assert_eq!(graph.corrective_link(amendment), Some(&link));
	assert!(graph.reaches(tainted, source));
	assert!(!graph.reaches(tainted, amendment));
	graph
		.record_derivation(amendment, BTreeSet::from([source]))
		.unwrap();
	assert!(graph.reaches(tainted, amendment));
}
