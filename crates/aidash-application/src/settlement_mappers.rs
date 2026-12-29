//! Exhaustive boundary error mappers into [`BoundaryFailure`] (ADR 0196, ADR 0253, #1736).
//!
//! No catch-all wildcard (`_ =>`) arms are permitted in this module; every new
//! source variant forces an explicit mapping decision at compile time.

use crate::{
	Error,
	ports::{
		capabilities::execution_pod::{ExecutionPodErrorCode, PodOutage},
		tools::ListFailure,
	},
	recovery::{AuthorityFailure, ExecutionFailure},
	upstream::Service,
};
use aidash_domain::{
	context::recovery::Failure as ContextRecoveryFailure,
	plan_connections::Failure as PlanFailure,
	semantic::Failure as SemanticFailure,
	settlement::{
		ApplicationFailureCode, BoundaryFailure, BudgetFailureCode, ContextFailureCode,
		DatabaseFailureCode, DriveFailureCode, FoldFailureCode, ForbiddenReason,
		GoalJudgeFailureCode, IdentityServiceFailureCode, PlacementFailureCode, ProtocolBoundary,
		ProviderFailureCode, RedactedCode, RunnerFailureCode, ToolFailureCode,
	},
};

const FALLBACK_REDACTED_CODE: &str = "unreadable_code";

fn sanitize_unknown(raw: &str) -> RedactedCode {
	RedactedCode::sanitize(raw)
		.unwrap_or_else(|_| RedactedCode::sanitize(FALLBACK_REDACTED_CODE).expect("valid literal"))
}

pub fn map_runner_error_code(code: &ExecutionPodErrorCode) -> BoundaryFailure {
	match code {
		ExecutionPodErrorCode::TerminationUnconfirmed
		| ExecutionPodErrorCode::PodUnavailable
		| ExecutionPodErrorCode::LayerGone
		| ExecutionPodErrorCode::LayerPresent
		| ExecutionPodErrorCode::UnconfirmedLayerVolume
		| ExecutionPodErrorCode::SpaceBaseStaging
		| ExecutionPodErrorCode::SpaceBaseStagingStalled
		| ExecutionPodErrorCode::AdmissionFailed
		| ExecutionPodErrorCode::AdmissionUnverified
		| ExecutionPodErrorCode::VolumeAttachFailed
		| ExecutionPodErrorCode::VolumeMountFailed
		| ExecutionPodErrorCode::CrashLoop
		| ExecutionPodErrorCode::NodeLost
		| ExecutionPodErrorCode::StopFailed
		| ExecutionPodErrorCode::StartupFailed
		| ExecutionPodErrorCode::PodIdentityMissing
		| ExecutionPodErrorCode::PodInterrupted
		| ExecutionPodErrorCode::PurgeUnconfirmed
		| ExecutionPodErrorCode::PurgeUnsupported
		| ExecutionPodErrorCode::PurgeInProgress
		| ExecutionPodErrorCode::PodUpdating
		| ExecutionPodErrorCode::RunnerInternalError => {
			BoundaryFailure::Runner(RunnerFailureCode::PodOutage)
		}
		ExecutionPodErrorCode::StaleGeneration => {
			BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration)
		}
		ExecutionPodErrorCode::Unschedulable
		| ExecutionPodErrorCode::QueueFull
		| ExecutionPodErrorCode::CapacityMismatch
		| ExecutionPodErrorCode::VolumeUnprovisionable
		| ExecutionPodErrorCode::SettingsMismatch => {
			BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted)
		}
		ExecutionPodErrorCode::NodeCacheFull
		| ExecutionPodErrorCode::WheelDiskFull
		| ExecutionPodErrorCode::RunnerDiskFull
		| ExecutionPodErrorCode::ScratchDiskFull => BoundaryFailure::Runner(RunnerFailureCode::DiskFull),
		ExecutionPodErrorCode::Timeout
		| ExecutionPodErrorCode::StartupTimeout
		| ExecutionPodErrorCode::FileTimeLimit => {
			BoundaryFailure::Runner(RunnerFailureCode::CommandTimeout)
		}
		ExecutionPodErrorCode::Interrupted
		| ExecutionPodErrorCode::CommandInterrupted
		| ExecutionPodErrorCode::SessionReset
		| ExecutionPodErrorCode::SessionInterrupted
		| ExecutionPodErrorCode::ChangeLogUnavailable
		| ExecutionPodErrorCode::ImageMissing
		| ExecutionPodErrorCode::ImageUnauthorized
		| ExecutionPodErrorCode::ImagePull
		| ExecutionPodErrorCode::ImageStatusUnavailable
		| ExecutionPodErrorCode::RunnerUnavailable
		| ExecutionPodErrorCode::LogUnavailable
		| ExecutionPodErrorCode::PatchReceiptUnavailable
		| ExecutionPodErrorCode::PatchReceiptIncomplete
		| ExecutionPodErrorCode::FileIoUnavailable
		| ExecutionPodErrorCode::BrowserBusy
		| ExecutionPodErrorCode::BrowserUnavailable
		| ExecutionPodErrorCode::McpBusy
		| ExecutionPodErrorCode::McpUnavailable
		| ExecutionPodErrorCode::PythonUnavailable => {
			BoundaryFailure::Runner(RunnerFailureCode::SandboxUnavailable)
		}
		ExecutionPodErrorCode::FileProtocolMismatch
		| ExecutionPodErrorCode::RunnerProtocolMismatch
		| ExecutionPodErrorCode::RouteNotFound => {
			BoundaryFailure::Runner(RunnerFailureCode::TransportError)
		}
		ExecutionPodErrorCode::PreviewStartFailed
		| ExecutionPodErrorCode::WatcherStartFailed
		| ExecutionPodErrorCode::BrowserStartFailed
		| ExecutionPodErrorCode::BrowserStarting
		| ExecutionPodErrorCode::BrowserStateFailed
		| ExecutionPodErrorCode::BrowserCallFailed
		| ExecutionPodErrorCode::BrowserNotStarted
		| ExecutionPodErrorCode::McpStartFailed
		| ExecutionPodErrorCode::McpCallFailed
		| ExecutionPodErrorCode::FileHelperFailed
		| ExecutionPodErrorCode::PythonResultInvalid => {
			BoundaryFailure::Runner(RunnerFailureCode::RenderFailed)
		}
		ExecutionPodErrorCode::CommandConflict
		| ExecutionPodErrorCode::OperationNotFound
		| ExecutionPodErrorCode::OperationConflict
		| ExecutionPodErrorCode::InputChanged
		| ExecutionPodErrorCode::RequestTooLarge
		| ExecutionPodErrorCode::InvalidRequest
		| ExecutionPodErrorCode::CommandNotFound
		| ExecutionPodErrorCode::NotBackground
		| ExecutionPodErrorCode::RequestRejected
		| ExecutionPodErrorCode::InvalidPath
		| ExecutionPodErrorCode::PodProcessLimit
		| ExecutionPodErrorCode::CommandRefused
		| ExecutionPodErrorCode::FileNotFound
		| ExecutionPodErrorCode::InvalidFileRequest => {
			BoundaryFailure::Tool(ToolFailureCode::ExecutionFailed)
		}
		ExecutionPodErrorCode::Unknown(raw) => BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::Runner,
			redacted_code: sanitize_unknown(raw),
		},
	}
}

pub fn map_pod_outage(outage: &PodOutage) -> BoundaryFailure {
	map_runner_error_code(&outage.code)
}

pub fn map_upstream_service(service: Service) -> BoundaryFailure {
	match service {
		Service::ModelProvider => {
			BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable)
		}
		Service::Mcp | Service::Plugin | Service::Web | Service::Browser => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		Service::OAuth | Service::Oidc | Service::IdentityPlatform => {
			BoundaryFailure::IdentityService(IdentityServiceFailureCode::SignInUnavailable)
		}
		Service::Federation => BoundaryFailure::UnknownProtocol {
			boundary: ProtocolBoundary::Federation,
			redacted_code: sanitize_unknown("federation_upstream"),
		},
		Service::Nats
		| Service::Runner
		| Service::Egress
		| Service::Kubernetes
		| Service::Cloud
		| Service::Subprocess => BoundaryFailure::Runner(RunnerFailureCode::TransportError),
		Service::Semantic | Service::Git | Service::Marketplace => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		Service::SecretStore | Service::Broker => {
			BoundaryFailure::IdentityService(IdentityServiceFailureCode::CredentialStoreUnavailable)
		}
		Service::Mail => BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable),
		Service::BlobStore => {
			BoundaryFailure::DrivePublication(DriveFailureCode::StorageUnavailable)
		}
	}
}

pub fn map_list_failure(failure: &ListFailure) -> BoundaryFailure {
	match failure {
		ListFailure::Unreachable | ListFailure::InitializeFailed => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		ListFailure::ListingTimeout => BoundaryFailure::Tool(ToolFailureCode::Timeout),
		ListFailure::InvalidResponse | ListFailure::ListingTooLarge => {
			BoundaryFailure::Tool(ToolFailureCode::ExecutionFailed)
		}
	}
}

pub fn map_context_failure(failure: ContextRecoveryFailure) -> BoundaryFailure {
	match failure {
		ContextRecoveryFailure::SourceSelectionUnavailable
		| ContextRecoveryFailure::DeciderUnavailable => {
			BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable)
		}
		ContextRecoveryFailure::SourceSelectionForbidden => {
			BoundaryFailure::Authority(ForbiddenReason::ThreadVisibilityDenied)
		}
		ContextRecoveryFailure::SourceSelectionUnapproved
		| ContextRecoveryFailure::DeciderUnapproved => {
			BoundaryFailure::Authority(ForbiddenReason::CapabilityUnapproved)
		}
		ContextRecoveryFailure::SourceSelectionCallsExhausted
		| ContextRecoveryFailure::DeciderCallsExhausted
		| ContextRecoveryFailure::SummaryAllowanceExhausted => {
			BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)
		}
		ContextRecoveryFailure::ContextUnreducible => {
			BoundaryFailure::Context(ContextFailureCode::ContextUnreducible)
		}
		ContextRecoveryFailure::OverflowRetriesExhausted
		| ContextRecoveryFailure::ContextRetryExhausted => {
			BoundaryFailure::Context(ContextFailureCode::RetryExhausted)
		}
		ContextRecoveryFailure::ModelContextWindowExceeded => {
			BoundaryFailure::Context(ContextFailureCode::WindowExhausted)
		}
		ContextRecoveryFailure::SourceTooLarge => {
			BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit)
		}
		ContextRecoveryFailure::SummaryUnavailable => {
			BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable)
		}
		ContextRecoveryFailure::SummaryInvalid => {
			BoundaryFailure::Provider(ProviderFailureCode::SummaryStageRejected)
		}
		ContextRecoveryFailure::OutputTruncated => {
			BoundaryFailure::Provider(ProviderFailureCode::StreamInterrupted)
		}
		ContextRecoveryFailure::Refused => {
			BoundaryFailure::Provider(ProviderFailureCode::MalformedResponse)
		}
	}
}

pub fn map_plan_failure(failure: &PlanFailure) -> BoundaryFailure {
	match failure {
		PlanFailure::UsageLimit => {
			BoundaryFailure::Budget(BudgetFailureCode::PlanAllowanceExhausted)
		}
		PlanFailure::Unsupported(_) | PlanFailure::Misconfigured => {
			BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable)
		}
		PlanFailure::Unavailable(_) => {
			BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable)
		}
		PlanFailure::NotConnected
		| PlanFailure::NotAdmitted
		| PlanFailure::NeedsReconnection
		| PlanFailure::Ineligible
		| PlanFailure::Restricted => BoundaryFailure::Authority(ForbiddenReason::CapabilityUnapproved),
	}
}

pub fn map_authority_reason(reason: ForbiddenReason) -> BoundaryFailure {
	BoundaryFailure::Authority(reason)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalJudgeBoundaryError {
	ProviderUnavailable,
	EvidenceUnavailable,
	ParseFailureExhausted,
	TaskLayerCheckpointing,
}

pub fn map_goal_judge_error(error: GoalJudgeBoundaryError) -> BoundaryFailure {
	match error {
		GoalJudgeBoundaryError::ProviderUnavailable => {
			BoundaryFailure::GoalJudge(GoalJudgeFailureCode::ProviderUnavailable)
		}
		GoalJudgeBoundaryError::EvidenceUnavailable => {
			BoundaryFailure::GoalJudge(GoalJudgeFailureCode::EvidenceUnavailable)
		}
		GoalJudgeBoundaryError::ParseFailureExhausted => {
			BoundaryFailure::GoalJudge(GoalJudgeFailureCode::ParseFailureExhausted)
		}
		GoalJudgeBoundaryError::TaskLayerCheckpointing => {
			BoundaryFailure::GoalJudge(GoalJudgeFailureCode::TaskLayerCheckpointing)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolBoundaryError {
	EndpointUnavailable,
	Timeout,
	InvalidReceiptAuthority,
	ExecutionFailed,
}

pub fn map_tool_error(error: ToolBoundaryError) -> BoundaryFailure {
	match error {
		ToolBoundaryError::EndpointUnavailable => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		ToolBoundaryError::Timeout => BoundaryFailure::Tool(ToolFailureCode::Timeout),
		ToolBoundaryError::InvalidReceiptAuthority => {
			BoundaryFailure::Tool(ToolFailureCode::InvalidReceiptAuthority)
		}
		ToolBoundaryError::ExecutionFailed => {
			BoundaryFailure::Tool(ToolFailureCode::ExecutionFailed)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementBoundaryError {
	StaleGeneration,
	CapacityExhausted,
	PodReclaimed,
	ContentionExhausted,
}

pub fn map_placement_error(error: PlacementBoundaryError) -> BoundaryFailure {
	match error {
		PlacementBoundaryError::StaleGeneration => {
			BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration)
		}
		PlacementBoundaryError::CapacityExhausted => {
			BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted)
		}
		PlacementBoundaryError::PodReclaimed => {
			BoundaryFailure::Placement(PlacementFailureCode::PodReclaimed)
		}
		PlacementBoundaryError::ContentionExhausted => {
			BoundaryFailure::Placement(PlacementFailureCode::ContentionExhausted)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldBoundaryError {
	Conflict,
	VolumeUnavailable,
	DigestMismatch,
	ScopeViolation,
}

pub fn map_fold_error(error: FoldBoundaryError) -> BoundaryFailure {
	match error {
		FoldBoundaryError::Conflict => BoundaryFailure::Fold(FoldFailureCode::Conflict),
		FoldBoundaryError::VolumeUnavailable => {
			BoundaryFailure::Fold(FoldFailureCode::VolumeUnavailable)
		}
		FoldBoundaryError::DigestMismatch => BoundaryFailure::Fold(FoldFailureCode::DigestMismatch),
		FoldBoundaryError::ScopeViolation => BoundaryFailure::Fold(FoldFailureCode::ScopeViolation),
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveBoundaryError {
	VersionConflict,
	QuotaExceeded,
	StorageUnavailable,
	DigestMismatch,
}

pub fn map_drive_error(error: DriveBoundaryError) -> BoundaryFailure {
	match error {
		DriveBoundaryError::VersionConflict => {
			BoundaryFailure::DrivePublication(DriveFailureCode::VersionConflict)
		}
		DriveBoundaryError::QuotaExceeded => {
			BoundaryFailure::DrivePublication(DriveFailureCode::QuotaExceeded)
		}
		DriveBoundaryError::StorageUnavailable => {
			BoundaryFailure::DrivePublication(DriveFailureCode::StorageUnavailable)
		}
		DriveBoundaryError::DigestMismatch => {
			BoundaryFailure::DrivePublication(DriveFailureCode::DigestMismatch)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetBoundaryError {
	HardLimitReached,
	PlanAllowanceExhausted,
}

pub fn map_budget_error(error: BudgetBoundaryError) -> BoundaryFailure {
	match error {
		BudgetBoundaryError::HardLimitReached => {
			BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)
		}
		BudgetBoundaryError::PlanAllowanceExhausted => {
			BoundaryFailure::Budget(BudgetFailureCode::PlanAllowanceExhausted)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextBoundaryError {
	RecipientInputLimit,
	ContextUnreducible,
	TranscriptUnavailable,
}

pub fn map_context_boundary_error(error: ContextBoundaryError) -> BoundaryFailure {
	match error {
		ContextBoundaryError::RecipientInputLimit => {
			BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit)
		}
		ContextBoundaryError::ContextUnreducible => {
			BoundaryFailure::Context(ContextFailureCode::ContextUnreducible)
		}
		ContextBoundaryError::TranscriptUnavailable => {
			BoundaryFailure::Context(ContextFailureCode::TranscriptUnavailable)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseBoundaryError {
	Unavailable,
	SerializationConflict,
	LockTimeout,
	InvariantViolation,
}

pub fn map_database_error(error: DatabaseBoundaryError) -> BoundaryFailure {
	match error {
		DatabaseBoundaryError::Unavailable => {
			BoundaryFailure::Database(DatabaseFailureCode::Unavailable)
		}
		DatabaseBoundaryError::SerializationConflict => {
			BoundaryFailure::Database(DatabaseFailureCode::SerializationConflict)
		}
		DatabaseBoundaryError::LockTimeout => {
			BoundaryFailure::Database(DatabaseFailureCode::LockTimeout)
		}
		DatabaseBoundaryError::InvariantViolation => {
			BoundaryFailure::Database(DatabaseFailureCode::InvariantViolation)
		}
	}
}

pub fn map_semantic_failure(failure: SemanticFailure) -> BoundaryFailure {
	match failure {
		SemanticFailure::Unavailable
		| SemanticFailure::IndexRepair
		| SemanticFailure::RetriesExhausted
		| SemanticFailure::Pending => BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable),
		SemanticFailure::ProviderContract => {
			BoundaryFailure::Provider(ProviderFailureCode::MalformedResponse)
		}
		SemanticFailure::EmbeddingModelNotFound | SemanticFailure::DataProtection => {
			BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable)
		}
		SemanticFailure::Authority => BoundaryFailure::Authority(ForbiddenReason::PolicyDenied),
		SemanticFailure::ContextBudget => {
			BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit)
		}
		SemanticFailure::DurableMemoryBudget | SemanticFailure::Allowance => {
			BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)
		}
		SemanticFailure::Configuration | SemanticFailure::Invalidated | SemanticFailure::Stale => {
			BoundaryFailure::Application(ApplicationFailureCode::Conflict)
		}
	}
}

/// Map a step failure whose original [`Error`] is gone. A worker that still
/// holds the error uses [`map_application_error`], which knows more.
pub fn map_execution_failure(failure: &ExecutionFailure) -> BoundaryFailure {
	match failure {
		ExecutionFailure::Semantic(reason) => map_semantic_failure(*reason),
		ExecutionFailure::Context(reason) => map_context_failure(*reason),
		ExecutionFailure::SummaryExhausted(_) | ExecutionFailure::Budget { .. } => {
			BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)
		}
		ExecutionFailure::DeciderOutage => {
			BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable)
		}
		ExecutionFailure::Authority(AuthorityFailure::IdentityUnavailable) => {
			BoundaryFailure::IdentityService(IdentityServiceFailureCode::SignInUnavailable)
		}
		ExecutionFailure::Authority(AuthorityFailure::AccountSuspended { .. }) => {
			BoundaryFailure::Authority(ForbiddenReason::AccountSuspended)
		}
		ExecutionFailure::Authority(AuthorityFailure::Denied(_)) => {
			BoundaryFailure::Authority(ForbiddenReason::PolicyDenied)
		}
		ExecutionFailure::NodeUnreachable { .. } => federation_unavailable(),
		ExecutionFailure::MediaRoute(_) => {
			BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable)
		}
		ExecutionFailure::ServiceOutage(_)
		| ExecutionFailure::OperatorNeeded(_)
		| ExecutionFailure::DependencyWait(_) => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		ExecutionFailure::PlanAllowance(_) => {
			BoundaryFailure::Budget(BudgetFailureCode::PlanAllowanceExhausted)
		}
		ExecutionFailure::QueueLimit => {
			BoundaryFailure::Application(ApplicationFailureCode::QueueLimit)
		}
		ExecutionFailure::TaskPodCapacityPending(_)
		| ExecutionFailure::TaskPodCapacityExhausted(_) => {
			BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted)
		}
		ExecutionFailure::Deferred | ExecutionFailure::DatabaseUnavailable => {
			BoundaryFailure::Database(DatabaseFailureCode::Unavailable)
		}
		ExecutionFailure::ToolRetry { .. } => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		ExecutionFailure::Throttle { .. } => {
			BoundaryFailure::Provider(ProviderFailureCode::RateLimited)
		}
		ExecutionFailure::Inference {
			status: Some(429), ..
		} => BoundaryFailure::Provider(ProviderFailureCode::RateLimited),
		ExecutionFailure::Inference {
			transport: true, ..
		} => BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		ExecutionFailure::Inference {
			transport: false,
			status: Some(408 | 500..=599),
			..
		} => BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		ExecutionFailure::Inference {
			transport: false, ..
		} => BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable),
		ExecutionFailure::ProjectionRetired(_) | ExecutionFailure::ExposureRetired(_) => {
			BoundaryFailure::Application(ApplicationFailureCode::InvalidRequest)
		}
		ExecutionFailure::Database(_) => {
			BoundaryFailure::Database(DatabaseFailureCode::InvariantViolation)
		}
		ExecutionFailure::Boundary { failure, .. } => failure.clone(),
		ExecutionFailure::Other(_) => {
			BoundaryFailure::Application(ApplicationFailureCode::Unclassified)
		}
	}
}

fn federation_unavailable() -> BoundaryFailure {
	BoundaryFailure::UnknownProtocol {
		boundary: ProtocolBoundary::Federation,
		redacted_code: sanitize_unknown("node_unreachable"),
	}
}

/// Exhaustively map an application-layer [`Error`] into a [`BoundaryFailure`].
pub fn map_application_error(error: &Error) -> BoundaryFailure {
	match error {
		Error::ForbiddenBecause(reason) => map_authority_reason(*reason),
		// An unauthenticated caller is refused by policy.
		Error::Unauthorized => BoundaryFailure::Authority(ForbiddenReason::PolicyDenied),
		Error::IdentityDisabled | Error::AccountSuspended { .. } => {
			BoundaryFailure::Authority(ForbiddenReason::AccountSuspended)
		}
		Error::ScratchAccessDenied(_) | Error::RunHidden(_) | Error::ResumeBlocked(_) => {
			BoundaryFailure::Authority(ForbiddenReason::ThreadVisibilityDenied)
		}
		Error::AuthorityRefused(_) => {
			BoundaryFailure::Authority(ForbiddenReason::CapabilityUnapproved)
		}
		Error::RemoteExecutionRefused(_) => {
			BoundaryFailure::Authority(ForbiddenReason::CrossNodeGrantRevoked)
		}
		Error::ProviderRejected { status: 429, .. } => {
			BoundaryFailure::Provider(ProviderFailureCode::RateLimited)
		}
		Error::ProviderRejected {
			status: 408 | 500..=599,
			..
		} => BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		Error::ProviderRejected { .. }
		| Error::ProviderRouteUnavailable { .. }
		| Error::MediaRouteUnavailable { .. }
		| Error::ProviderUnbound { .. }
		| Error::DataProtectionRoute { .. } => {
			BoundaryFailure::Provider(ProviderFailureCode::ModelUnavailable)
		}
		Error::InferenceStalled => {
			BoundaryFailure::Provider(ProviderFailureCode::StreamInterrupted)
		}
		Error::DeciderOutage => BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		Error::Context(failure) | Error::TerminalResponse(failure, _) => {
			map_context_failure(*failure)
		}
		Error::SummaryExhausted(_) | Error::BudgetExhausted { .. } => {
			BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached)
		}
		Error::ContextOverflow => BoundaryFailure::Context(ContextFailureCode::ContextUnreducible),
		Error::RecipientInputLimit(_)
		| Error::BrokerRequestBodyTooLarge
		| Error::ProviderInputTooLarge { .. } => {
			BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit)
		}
		Error::JournalExpired => {
			BoundaryFailure::Context(ContextFailureCode::TranscriptUnavailable)
		}
		Error::StaleTaskPodRead => {
			BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration)
		}
		Error::Plan(failure) => map_plan_failure(failure),
		Error::Runner(refusal) => map_runner_error_code(&refusal.code),
		Error::Connection(_) | Error::ToolNotDelivered { .. } | Error::ToolRetry { .. } => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		Error::ToolServiceStatus { .. } => BoundaryFailure::Tool(ToolFailureCode::ExecutionFailed),
		Error::Upstream(failure) => map_upstream_service(failure.service),
		Error::TaskPodCapacityPending(_) => {
			BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted)
		}
		Error::TemporaryDatabase(_)
		| Error::TransactionPending
		| Error::ActivationObligationBusy
		| Error::PolicyBusy { .. } => BoundaryFailure::Database(DatabaseFailureCode::Unavailable),
		Error::RunLockContended => BoundaryFailure::Database(DatabaseFailureCode::LockTimeout),
		Error::VisibilityChanged => {
			BoundaryFailure::Database(DatabaseFailureCode::SerializationConflict)
		}
		Error::Invalid(_)
		| Error::InvalidDocument(_)
		| Error::Unprocessable(_)
		| Error::TaskModel(_)
		| Error::Refused(_)
		| Error::ToolRefused(_)
		| Error::ProjectionRetired(_)
		| Error::ExposureRetired(_) => {
			BoundaryFailure::Application(ApplicationFailureCode::InvalidRequest)
		}
		// The harness turns a denied wait into Goal Feedback. One that escapes it
		// conflicts with what the Conductor waits for.
		Error::Conflict(_)
		| Error::UnresolvedChildren
		| Error::ApprovalDecided { .. }
		| Error::ConductorWaitDenied(_) => BoundaryFailure::Application(ApplicationFailureCode::Conflict),
		Error::NotFound(_) => BoundaryFailure::Application(ApplicationFailureCode::NotFound),
		Error::Json(_) => BoundaryFailure::Application(ApplicationFailureCode::MalformedData),
		Error::QueueLimit => BoundaryFailure::Application(ApplicationFailureCode::QueueLimit),
		Error::Internal(_) => BoundaryFailure::Application(ApplicationFailureCode::Internal),
		// The Card Writer owns the Run from here, so this is not how it ended.
		Error::Settling => BoundaryFailure::Application(ApplicationFailureCode::Unclassified),
		Error::Domain(error) => map_domain_error(error),
		Error::OAuthClientSecretsUnavailable
		| Error::ConnectionStoreUnavailable
		| Error::BrokerUnavailable { .. }
		| Error::BrokerRejected { .. } => {
			BoundaryFailure::IdentityService(IdentityServiceFailureCode::CredentialStoreUnavailable)
		}
		Error::IdentityStatusUnavailable => {
			BoundaryFailure::IdentityService(IdentityServiceFailureCode::SignInUnavailable)
		}
		Error::SemanticUnavailable | Error::MemoryClosed => {
			BoundaryFailure::Tool(ToolFailureCode::EndpointUnavailable)
		}
		Error::RemoteSemantic(failure) => map_semantic_failure(*failure),
		Error::FederationDisabled | Error::NodeUnreachable { .. } => federation_unavailable(),
		Error::Unavailable(_) | Error::OrchestrationUnavailable => {
			BoundaryFailure::Runner(RunnerFailureCode::SandboxUnavailable)
		}
		Error::Port(source) => {
			if let Some(outage) = source.downcast_ref::<PodOutage>() {
				map_pod_outage(outage)
			} else if let Some(list) = source.downcast_ref::<ListFailure>() {
				map_list_failure(list)
			} else if source.is::<crate::ports::capabilities::execution_pod::RunnerTimeout>() {
				BoundaryFailure::Runner(RunnerFailureCode::CommandTimeout)
			} else if source.is::<crate::recovery::ProviderThrottle>() {
				BoundaryFailure::Provider(ProviderFailureCode::RateLimited)
			} else if source.is::<crate::ports::tools::McpSessionMemoryShort>() {
				BoundaryFailure::Placement(PlacementFailureCode::CapacityExhausted)
			} else {
				BoundaryFailure::UnknownProtocol {
					boundary: ProtocolBoundary::ToolReceipt,
					redacted_code: sanitize_unknown("opaque_port_error"),
				}
			}
		}
	}
}

fn map_domain_error(error: &aidash_domain::Error) -> BoundaryFailure {
	match error {
		aidash_domain::Error::ScratchSettings(_)
		| aidash_domain::Error::Invalid(_)
		| aidash_domain::Error::ToolRefused(_) => {
			BoundaryFailure::Application(ApplicationFailureCode::InvalidRequest)
		}
		aidash_domain::Error::ExposureRetired(_) | aidash_domain::Error::Conflict(_) => {
			BoundaryFailure::Application(ApplicationFailureCode::Conflict)
		}
		aidash_domain::Error::UnsupportedState(_) => {
			BoundaryFailure::Application(ApplicationFailureCode::MalformedData)
		}
		aidash_domain::Error::ForbiddenBecause(reason) => map_authority_reason(*reason),
	}
}

#[cfg(test)]
mod tests;
