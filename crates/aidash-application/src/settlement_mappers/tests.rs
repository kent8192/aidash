use super::*;
use std::collections::BTreeSet;

#[test]
fn runner_error_code_mapping_covers_distinct_targets_and_unknown_protocol() {
	let cases = vec![
		(
			ExecutionPodErrorCode::PodUnavailable,
			BoundaryFailure::Runner(RunnerFailureCode::PodOutage),
			"runner.pod_outage",
		),
		(
			ExecutionPodErrorCode::RunnerDiskFull,
			BoundaryFailure::Runner(RunnerFailureCode::DiskFull),
			"runner.disk_full",
		),
		(
			ExecutionPodErrorCode::FileHelperFailed,
			BoundaryFailure::Runner(RunnerFailureCode::RenderFailed),
			"runner.render_failed",
		),
		(
			ExecutionPodErrorCode::Timeout,
			BoundaryFailure::Runner(RunnerFailureCode::CommandTimeout),
			"runner.command_timeout",
		),
		(
			ExecutionPodErrorCode::RunnerUnavailable,
			BoundaryFailure::Runner(RunnerFailureCode::SandboxUnavailable),
			"runner.sandbox_unavailable",
		),
		(
			ExecutionPodErrorCode::RunnerProtocolMismatch,
			BoundaryFailure::Runner(RunnerFailureCode::TransportError),
			"runner.transport_error",
		),
		(
			ExecutionPodErrorCode::StaleGeneration,
			BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration),
			"placement.stale_generation",
		),
		(
			ExecutionPodErrorCode::Unschedulable,
			BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted),
			"placement.capacity_exhausted",
		),
		(
			ExecutionPodErrorCode::InvalidPath,
			BoundaryFailure::Tool(ToolFailureCode::ExecutionFailed),
			"tool.execution_failed",
		),
	];
	for (source, expected, code) in cases {
		let mapped = map_runner_error_code(&source);
		assert_eq!(mapped, expected, "source={source:?}");
		assert_eq!(mapped.public_code(), code);
	}

	let unknown = map_runner_error_code(&ExecutionPodErrorCode::Unknown("vendor/NEW_ERR".into()));
	assert_eq!(
		unknown,
		BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::Runner,
			redacted_code: RedactedCode::sanitize("vendor_new_err").unwrap(),
		}
	);
	assert_eq!(unknown.public_code(), "runner.unknown_protocol");
	assert_eq!(
		unknown.retry_class(),
		aidash_domain::settlement::RetryClass::RequiresHuman
	);

	// Empty or punctuation-only raw unknown codes sanitize to a bounded placeholder.
	let blank = map_runner_error_code(&ExecutionPodErrorCode::Unknown("!!!".into()));
	assert_eq!(blank.public_code(), "runner.unknown_protocol");
}

#[test]
fn non_authority_domain_mappers_preserve_distinct_public_codes() {
	let mut codes = BTreeSet::new();
	let all = vec![
		map_goal_judge_error(GoalJudgeBoundaryError::ProviderUnavailable),
		map_goal_judge_error(GoalJudgeBoundaryError::EvidenceUnavailable),
		map_goal_judge_error(GoalJudgeBoundaryError::ParseFailureExhausted),
		map_goal_judge_error(GoalJudgeBoundaryError::TaskLayerCheckpointing),
		map_tool_error(ToolBoundaryError::EndpointUnavailable),
		map_tool_error(ToolBoundaryError::Timeout),
		map_tool_error(ToolBoundaryError::InvalidReceiptAuthority),
		map_tool_error(ToolBoundaryError::ExecutionFailed),
		map_placement_error(PlacementBoundaryError::StaleGeneration),
		map_placement_error(PlacementBoundaryError::CapacityExhausted),
		map_placement_error(PlacementBoundaryError::PodReclaimed),
		map_placement_error(PlacementBoundaryError::ContentionExhausted),
		map_fold_error(FoldBoundaryError::Conflict),
		map_fold_error(FoldBoundaryError::VolumeUnavailable),
		map_fold_error(FoldBoundaryError::DigestMismatch),
		map_fold_error(FoldBoundaryError::ScopeViolation),
		map_drive_error(DriveBoundaryError::VersionConflict),
		map_drive_error(DriveBoundaryError::QuotaExceeded),
		map_drive_error(DriveBoundaryError::StorageUnavailable),
		map_drive_error(DriveBoundaryError::DigestMismatch),
		map_budget_error(BudgetBoundaryError::HardLimitReached),
		map_budget_error(BudgetBoundaryError::PlanAllowanceExhausted),
		map_context_boundary_error(ContextBoundaryError::RecipientInputLimit),
		map_context_boundary_error(ContextBoundaryError::ContextUnreducible),
		map_context_boundary_error(ContextBoundaryError::TranscriptUnavailable),
		map_database_error(DatabaseBoundaryError::Unavailable),
		map_database_error(DatabaseBoundaryError::SerializationConflict),
		map_database_error(DatabaseBoundaryError::LockTimeout),
		map_database_error(DatabaseBoundaryError::InvariantViolation),
	];
	for failure in &all {
		assert!(
			codes.insert(failure.public_code()),
			"duplicate public code {} for {failure:?}",
			failure.public_code()
		);
	}
}

#[test]
fn all_authority_reasons_collapse_to_authority_denied_public_code() {
	let reasons = [
		ForbiddenReason::Unspecified,
		ForbiddenReason::PolicyDenied,
		ForbiddenReason::ReadRecheckFailed,
		ForbiddenReason::CrossNodeGrantRevoked,
		ForbiddenReason::CapabilityUnapproved,
		ForbiddenReason::ThreadVisibilityDenied,
		ForbiddenReason::DriveAccessDenied,
		ForbiddenReason::AccountSuspended,
		ForbiddenReason::HandoffProvenanceDenied,
	];
	for reason in reasons {
		let failure = map_authority_reason(reason);
		assert_eq!(failure, BoundaryFailure::Authority(reason));
		assert_eq!(failure.public_code(), "authority.denied");
		assert_eq!(
			failure.retry_class(),
			aidash_domain::settlement::RetryClass::RequiresHuman
		);
	}
}

#[test]
fn context_and_upstream_and_list_mappers_preserve_origins() {
	assert_eq!(
		map_context_failure(ContextRecoveryFailure::SummaryInvalid),
		BoundaryFailure::Provider(ProviderFailureCode::SummaryStageRejected)
	);
	assert_eq!(
		map_context_failure(ContextRecoveryFailure::SummaryUnavailable),
		BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable)
	);
	assert_eq!(
		map_context_failure(ContextRecoveryFailure::SummaryAllowanceExhausted),
		BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)
	);
	assert_eq!(
		map_upstream_service(Service::ModelProvider),
		BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable)
	);
	assert_eq!(
		map_upstream_service(Service::BlobStore),
		BoundaryFailure::DrivePublication(DriveFailureCode::StorageUnavailable)
	);
	assert_eq!(
		map_list_failure(&ListFailure::ListingTimeout),
		BoundaryFailure::Tool(ToolFailureCode::Timeout)
	);
	assert_eq!(
		map_application_error(&Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed)),
		BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed)
	);
	assert_eq!(
		map_application_error(&Error::InferenceStalled),
		BoundaryFailure::Provider(ProviderFailureCode::StreamInterrupted)
	);
	assert_eq!(
		map_application_error(&Error::StaleTaskPodRead),
		BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration)
	);
	assert_eq!(
		map_application_error(&Error::RecipientInputLimit("too small".into())),
		BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit)
	);
	assert_eq!(
		Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed).to_string(),
		"forbidden"
	);
}
