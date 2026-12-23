//! Origin-indexed nested technical failures, retry classification, and
//! three-tier disclosure boundaries (ADR 0196, ADR 0253, #1736).

pub use crate::forbidden::ForbiddenReason;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_REDACTED_CODE_LEN: usize = 64;
/// The one public code every authority denial collapses to (ADR 0120).
const AUTHORITY_DENIED: &str = "authority.denied";

/// Failure-time retry classification. Whether a retry is allowed *now* is still
/// computed at resume time into [`super::AuthorizedResume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetryClass {
	/// Transient technical failure eligible for same-Goal retry when live checks pass.
	SameGoalEligible,
	/// Logical outcome or taint requiring a Goal or Task Plan change.
	RequiresGoalOrPlanChange,
	/// Authorization denial, budget hard stop, unknown protocol code, or unacknowledged external effect.
	RequiresHuman,
	/// Completed, cancelled, or abandoned; never retried under the same attempt.
	Never,
}

/// Sanitized external protocol code carried only in [`BoundaryFailure::UnknownProtocol`].
///
/// ```compile_fail
/// use aidash_domain::settlement::RedactedCode;
/// // Direct construction bypasses sanitization and fails to compile.
/// let _ = RedactedCode("raw secret".to_string());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct RedactedCode(String);

impl RedactedCode {
	/// Sanitize an unknown external failure code into a bounded ASCII token.
	pub fn sanitize(raw: &str) -> Result<Self> {
		let trimmed = raw.trim();
		if trimmed.is_empty() {
			return Err(Error::Invalid(
				"Redacted failure code must not be empty".into(),
			));
		}
		let sanitized: String = trimmed
			.chars()
			.take(MAX_REDACTED_CODE_LEN)
			.map(|ch| {
				if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
					ch.to_ascii_lowercase()
				} else {
					'_'
				}
			})
			.collect();
		if sanitized.chars().all(|ch| ch == '_') {
			return Err(Error::Invalid(
				"Redacted failure code must contain at least one ASCII alphanumeric character"
					.into(),
			));
		}
		Ok(Self(sanitized))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for RedactedCode {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::sanitize(&value)
	}
}

impl From<RedactedCode> for String {
	fn from(value: RedactedCode) -> Self {
		value.0
	}
}

/// External protocol boundary that emitted an unrecognized failure code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolBoundary {
	Runner,
	Provider,
	Federation,
	ToolReceipt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunnerFailureCode {
	PodOutage,
	DiskFull,
	RenderFailed,
	CommandTimeout,
	SandboxUnavailable,
	TransportError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureCode {
	RateLimited,
	ServiceUnavailable,
	SummaryStageRejected,
	StreamInterrupted,
	MalformedResponse,
	ModelUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoalJudgeFailureCode {
	ProviderUnavailable,
	EvidenceUnavailable,
	ParseFailureExhausted,
	TaskLayerCheckpointing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolFailureCode {
	EndpointUnavailable,
	Timeout,
	InvalidReceiptAuthority,
	ExecutionFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FoldFailureCode {
	Conflict,
	VolumeUnavailable,
	DigestMismatch,
	ScopeViolation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DriveFailureCode {
	VersionConflict,
	QuotaExceeded,
	StorageUnavailable,
	DigestMismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlacementFailureCode {
	StaleGeneration,
	CapacityExhausted,
	PodReclaimed,
	ContentionExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetFailureCode {
	HardLimitReached,
	PlanAllowanceExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextFailureCode {
	RecipientInputLimit,
	/// The provider refused the minimal request. Nothing else is called this (ADR 0245).
	ContextUnreducible,
	/// The retries ended before the minimal request was refused.
	RetryExhausted,
	/// The answer filled the model's context window before it ended.
	WindowExhausted,
	TranscriptUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseFailureCode {
	Unavailable,
	SerializationConflict,
	LockTimeout,
	InvariantViolation,
}

/// A service that signs a person or a Run in, or holds what it signs in with.
/// Its outage is not a refusal, so it is never an `Authority` failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdentityServiceFailureCode {
	SignInUnavailable,
	CredentialStoreUnavailable,
}

/// A failure Aidash itself met, with no outside service involved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationFailureCode {
	InvalidRequest,
	Conflict,
	NotFound,
	MalformedData,
	QueueLimit,
	/// Settling the work the Run held kept failing.
	SettlementFailed,
	Internal,
	/// The end recorded no cause. Nobody may guess a retryable one for it.
	Unclassified,
}

/// Origin-indexed nested technical failure.
///
/// Pairing an origin with another origin's code fails to compile:
///
/// ```compile_fail
/// use aidash_domain::settlement::{BoundaryFailure, DriveFailureCode};
/// let _ = BoundaryFailure::Provider(DriveFailureCode::VersionConflict);
/// ```
///
/// Converting a bare string into `BoundaryFailure` fails to compile:
///
/// ```compile_fail
/// use aidash_domain::settlement::BoundaryFailure;
/// let _: BoundaryFailure = String::from("provider failed").into();
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "origin", content = "code", rename_all = "snake_case")]
pub enum BoundaryFailure {
	Runner(RunnerFailureCode),
	Provider(ProviderFailureCode),
	GoalJudge(GoalJudgeFailureCode),
	Tool(ToolFailureCode),
	Authority(ForbiddenReason),
	Fold(FoldFailureCode),
	DrivePublication(DriveFailureCode),
	Placement(PlacementFailureCode),
	Budget(BudgetFailureCode),
	Context(ContextFailureCode),
	Database(DatabaseFailureCode),
	IdentityService(IdentityServiceFailureCode),
	Application(ApplicationFailureCode),
	UnknownProtocol {
		boundary: ProtocolBoundary,
		redacted_code: RedactedCode,
	},
}

impl BoundaryFailure {
	/// Exhaustive failure-time retry classification. Unknown protocol codes and
	/// authorization or budget failures always default to [`RetryClass::RequiresHuman`].
	pub fn retry_class(&self) -> RetryClass {
		match self {
			Self::Runner(code) => match code {
				RunnerFailureCode::PodOutage
				| RunnerFailureCode::RenderFailed
				| RunnerFailureCode::CommandTimeout
				| RunnerFailureCode::SandboxUnavailable
				| RunnerFailureCode::TransportError => RetryClass::SameGoalEligible,
				RunnerFailureCode::DiskFull => RetryClass::RequiresHuman,
			},
			Self::Provider(code) => match code {
				ProviderFailureCode::RateLimited
				| ProviderFailureCode::ServiceUnavailable
				| ProviderFailureCode::SummaryStageRejected
				| ProviderFailureCode::StreamInterrupted
				| ProviderFailureCode::MalformedResponse
				| ProviderFailureCode::ModelUnavailable => RetryClass::SameGoalEligible,
			},
			Self::GoalJudge(code) => match code {
				GoalJudgeFailureCode::ProviderUnavailable
				| GoalJudgeFailureCode::EvidenceUnavailable
				| GoalJudgeFailureCode::ParseFailureExhausted
				| GoalJudgeFailureCode::TaskLayerCheckpointing => RetryClass::SameGoalEligible,
			},
			Self::Tool(code) => match code {
				ToolFailureCode::EndpointUnavailable | ToolFailureCode::Timeout => {
					RetryClass::SameGoalEligible
				}
				ToolFailureCode::InvalidReceiptAuthority => RetryClass::RequiresHuman,
				ToolFailureCode::ExecutionFailed => RetryClass::RequiresGoalOrPlanChange,
			},
			Self::Authority(_) => RetryClass::RequiresHuman,
			Self::Fold(code) => match code {
				FoldFailureCode::VolumeUnavailable => RetryClass::SameGoalEligible,
				FoldFailureCode::Conflict
				| FoldFailureCode::DigestMismatch
				| FoldFailureCode::ScopeViolation => RetryClass::RequiresGoalOrPlanChange,
			},
			Self::DrivePublication(code) => match code {
				DriveFailureCode::StorageUnavailable => RetryClass::SameGoalEligible,
				DriveFailureCode::VersionConflict | DriveFailureCode::DigestMismatch => {
					RetryClass::RequiresGoalOrPlanChange
				}
				DriveFailureCode::QuotaExceeded => RetryClass::RequiresHuman,
			},
			Self::Placement(code) => match code {
				PlacementFailureCode::StaleGeneration
				| PlacementFailureCode::CapacityExhausted
				| PlacementFailureCode::PodReclaimed
				| PlacementFailureCode::ContentionExhausted => RetryClass::SameGoalEligible,
			},
			Self::Budget(_) => RetryClass::RequiresHuman,
			Self::Context(code) => match code {
				ContextFailureCode::TranscriptUnavailable => RetryClass::SameGoalEligible,
				ContextFailureCode::RecipientInputLimit
				| ContextFailureCode::ContextUnreducible
				| ContextFailureCode::RetryExhausted
				| ContextFailureCode::WindowExhausted => RetryClass::RequiresGoalOrPlanChange,
			},
			Self::Database(code) => match code {
				DatabaseFailureCode::Unavailable
				| DatabaseFailureCode::SerializationConflict
				| DatabaseFailureCode::LockTimeout => RetryClass::SameGoalEligible,
				DatabaseFailureCode::InvariantViolation => RetryClass::RequiresHuman,
			},
			Self::IdentityService(code) => match code {
				IdentityServiceFailureCode::SignInUnavailable
				| IdentityServiceFailureCode::CredentialStoreUnavailable => RetryClass::SameGoalEligible,
			},
			Self::Application(code) => match code {
				ApplicationFailureCode::Conflict | ApplicationFailureCode::QueueLimit => {
					RetryClass::SameGoalEligible
				}
				ApplicationFailureCode::InvalidRequest | ApplicationFailureCode::NotFound => {
					RetryClass::RequiresGoalOrPlanChange
				}
				ApplicationFailureCode::MalformedData
				| ApplicationFailureCode::SettlementFailed
				| ApplicationFailureCode::Internal
				| ApplicationFailureCode::Unclassified => RetryClass::RequiresHuman,
			},
			Self::UnknownProtocol { .. } => RetryClass::RequiresHuman,
		}
	}

	/// Stable public code safe for lists, models, and other Nodes.
	///
	/// Every [`ForbiddenReason`] collapses to `"authority.denied"` outwardly so
	/// hidden ADR 0120 details never leak.
	pub fn public_code(&self) -> &'static str {
		match self {
			Self::Runner(RunnerFailureCode::PodOutage) => "runner.pod_outage",
			Self::Runner(RunnerFailureCode::DiskFull) => "runner.disk_full",
			Self::Runner(RunnerFailureCode::RenderFailed) => "runner.render_failed",
			Self::Runner(RunnerFailureCode::CommandTimeout) => "runner.command_timeout",
			Self::Runner(RunnerFailureCode::SandboxUnavailable) => "runner.sandbox_unavailable",
			Self::Runner(RunnerFailureCode::TransportError) => "runner.transport_error",
			Self::Provider(ProviderFailureCode::RateLimited) => "provider.rate_limited",
			Self::Provider(ProviderFailureCode::ServiceUnavailable) => {
				"provider.service_unavailable"
			}
			Self::Provider(ProviderFailureCode::SummaryStageRejected) => {
				"provider.summary_stage_rejected"
			}
			Self::Provider(ProviderFailureCode::StreamInterrupted) => "provider.stream_interrupted",
			Self::Provider(ProviderFailureCode::MalformedResponse) => "provider.malformed_response",
			Self::Provider(ProviderFailureCode::ModelUnavailable) => "provider.model_unavailable",
			Self::GoalJudge(GoalJudgeFailureCode::ProviderUnavailable) => {
				"goal_judge.provider_unavailable"
			}
			Self::GoalJudge(GoalJudgeFailureCode::EvidenceUnavailable) => {
				"goal_judge.evidence_unavailable"
			}
			Self::GoalJudge(GoalJudgeFailureCode::ParseFailureExhausted) => {
				"goal_judge.parse_failure_exhausted"
			}
			Self::GoalJudge(GoalJudgeFailureCode::TaskLayerCheckpointing) => {
				"goal_judge.task_layer_checkpointing"
			}
			Self::Tool(ToolFailureCode::EndpointUnavailable) => "tool.endpoint_unavailable",
			Self::Tool(ToolFailureCode::Timeout) => "tool.timeout",
			Self::Tool(ToolFailureCode::InvalidReceiptAuthority) => {
				"tool.invalid_receipt_authority"
			}
			Self::Tool(ToolFailureCode::ExecutionFailed) => "tool.execution_failed",
			Self::Authority(_) => AUTHORITY_DENIED,
			Self::Fold(FoldFailureCode::Conflict) => "fold.conflict",
			Self::Fold(FoldFailureCode::VolumeUnavailable) => "fold.volume_unavailable",
			Self::Fold(FoldFailureCode::DigestMismatch) => "fold.digest_mismatch",
			Self::Fold(FoldFailureCode::ScopeViolation) => "fold.scope_violation",
			Self::DrivePublication(DriveFailureCode::VersionConflict) => "drive.version_conflict",
			Self::DrivePublication(DriveFailureCode::QuotaExceeded) => "drive.quota_exceeded",
			Self::DrivePublication(DriveFailureCode::StorageUnavailable) => {
				"drive.storage_unavailable"
			}
			Self::DrivePublication(DriveFailureCode::DigestMismatch) => "drive.digest_mismatch",
			Self::Placement(PlacementFailureCode::StaleGeneration) => "placement.stale_generation",
			Self::Placement(PlacementFailureCode::CapacityExhausted) => {
				"placement.capacity_exhausted"
			}
			Self::Placement(PlacementFailureCode::PodReclaimed) => "placement.pod_reclaimed",
			Self::Placement(PlacementFailureCode::ContentionExhausted) => {
				"placement.contention_exhausted"
			}
			Self::Budget(BudgetFailureCode::HardLimitReached) => "budget.hard_limit_reached",
			Self::Budget(BudgetFailureCode::PlanAllowanceExhausted) => {
				"budget.plan_allowance_exhausted"
			}
			Self::Context(ContextFailureCode::RecipientInputLimit) => {
				"context.recipient_input_limit"
			}
			Self::Context(ContextFailureCode::ContextUnreducible) => "context.unreducible",
			Self::Context(ContextFailureCode::RetryExhausted) => "context.retry_exhausted",
			Self::Context(ContextFailureCode::WindowExhausted) => "context.window_exhausted",
			Self::Context(ContextFailureCode::TranscriptUnavailable) => {
				"context.transcript_unavailable"
			}
			Self::Database(DatabaseFailureCode::Unavailable) => "database.unavailable",
			Self::Database(DatabaseFailureCode::SerializationConflict) => {
				"database.serialization_conflict"
			}
			Self::Database(DatabaseFailureCode::LockTimeout) => "database.lock_timeout",
			Self::Database(DatabaseFailureCode::InvariantViolation) => {
				"database.invariant_violation"
			}
			Self::IdentityService(IdentityServiceFailureCode::SignInUnavailable) => {
				"identity.sign_in_unavailable"
			}
			Self::IdentityService(IdentityServiceFailureCode::CredentialStoreUnavailable) => {
				"identity.credential_store_unavailable"
			}
			Self::Application(ApplicationFailureCode::InvalidRequest) => {
				"application.invalid_request"
			}
			Self::Application(ApplicationFailureCode::Conflict) => "application.conflict",
			Self::Application(ApplicationFailureCode::NotFound) => "application.not_found",
			Self::Application(ApplicationFailureCode::MalformedData) => {
				"application.malformed_data"
			}
			Self::Application(ApplicationFailureCode::QueueLimit) => "application.queue_limit",
			Self::Application(ApplicationFailureCode::SettlementFailed) => {
				"application.settlement_failed"
			}
			Self::Application(ApplicationFailureCode::Internal) => "application.internal",
			Self::Application(ApplicationFailureCode::Unclassified) => "application.unclassified",
			Self::UnknownProtocol {
				boundary: ProtocolBoundary::Runner,
				..
			} => "runner.unknown_protocol",
			Self::UnknownProtocol {
				boundary: ProtocolBoundary::Provider,
				..
			} => "provider.unknown_protocol",
			Self::UnknownProtocol {
				boundary: ProtocolBoundary::Federation,
				..
			} => "federation.unknown_protocol",
			Self::UnknownProtocol {
				boundary: ProtocolBoundary::ToolReceipt,
				..
			} => "tool_receipt.unknown_protocol",
		}
	}

	/// All that another Node, a list view or a model may learn of this failure.
	pub fn disclose_external_or_model(&self) -> PublicFailure {
		PublicFailure {
			public_code: self.public_code().to_owned(),
		}
	}

	/// Disclosure for an authorized requester or same-Node Conductor.
	///
	/// Hidden ADR 0120 [`ForbiddenReason`] details remain redacted from
	/// `same_node_failure` when `reveal_authority_reason` is `false`.
	pub fn disclose_same_node_authorized(
		&self,
		subject_thread_id: Option<Uuid>,
		scoped_detail: Option<String>,
		reveal_authority_reason: bool,
	) -> FailureDisclosure {
		let exposed_failure = match self {
			Self::Authority(_) if !reveal_authority_reason => None,
			other => Some(other.clone()),
		};
		FailureDisclosure {
			public_code: self.public_code().to_owned(),
			retry_class: self.retry_class(),
			same_node_failure: exposed_failure,
			scoped_detail: if matches!(self, Self::Authority(_)) && !reveal_authority_reason {
				None
			} else {
				scoped_detail
			},
			subject_thread_id,
		}
	}
}

/// The outermost disclosure tier: the fixed public code and nothing else, not
/// even how the failure may be retried.
///
/// ```compile_fail
/// use aidash_domain::settlement::PublicFailure;
/// let _ = PublicFailure { public_code: "authority.denied".into() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "PublicFailureWire")]
pub struct PublicFailure {
	public_code: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PublicFailureWire {
	public_code: String,
}

impl TryFrom<PublicFailureWire> for PublicFailure {
	type Error = Error;

	fn try_from(wire: PublicFailureWire) -> Result<Self> {
		if !is_public_code(&wire.public_code) {
			return Err(Error::Invalid(
				"Failure disclosure requires a fixed public code".into(),
			));
		}
		Ok(Self {
			public_code: wire.public_code,
		})
	}
}

impl PublicFailure {
	pub fn public_code(&self) -> &str {
		&self.public_code
	}
}

/// What an authorized requester or the Conductor on the same Node may learn of a
/// [`BoundaryFailure`]. Everyone else gets a [`PublicFailure`].
///
/// Only [`BoundaryFailure::disclose_same_node_authorized`] builds one, and
/// deserialization checks the same rules, so a view can neither carry detail it
/// must hide nor name a code or a retry class its failure does not have:
///
/// ```compile_fail
/// use aidash_domain::settlement::FailureDisclosure;
/// let _ = FailureDisclosure { public_code: "authority.denied".into(), ..todo!() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "FailureDisclosureWire")]
pub struct FailureDisclosure {
	public_code: String,
	retry_class: RetryClass,
	#[serde(skip_serializing_if = "Option::is_none")]
	same_node_failure: Option<BoundaryFailure>,
	#[serde(skip_serializing_if = "Option::is_none")]
	scoped_detail: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	subject_thread_id: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FailureDisclosureWire {
	public_code: String,
	retry_class: RetryClass,
	#[serde(default)]
	same_node_failure: Option<BoundaryFailure>,
	#[serde(default)]
	scoped_detail: Option<String>,
	#[serde(default)]
	subject_thread_id: Option<Uuid>,
}

impl TryFrom<FailureDisclosureWire> for FailureDisclosure {
	type Error = Error;

	fn try_from(wire: FailureDisclosureWire) -> Result<Self> {
		match &wire.same_node_failure {
			Some(failure) => {
				if wire.public_code != failure.public_code()
					|| wire.retry_class != failure.retry_class()
				{
					return Err(Error::Invalid(
						"Failure disclosure does not match the failure it names".into(),
					));
				}
			}
			// Only a denial hides which failure it was, so the code and the class
			// of a view that names none are fixed as well.
			None => {
				if wire.public_code != AUTHORITY_DENIED
					|| wire.retry_class != RetryClass::RequiresHuman
				{
					return Err(Error::Invalid(
						"Failure disclosure must name the failure it describes".into(),
					));
				}
				if wire.scoped_detail.is_some() {
					return Err(Error::Invalid(
						"Failure disclosure carries detail its tier hides".into(),
					));
				}
			}
		}
		Ok(Self {
			public_code: wire.public_code,
			retry_class: wire.retry_class,
			same_node_failure: wire.same_node_failure,
			scoped_detail: wire.scoped_detail,
			subject_thread_id: wire.subject_thread_id,
		})
	}
}

/// Whether `code` has the fixed `origin.code` shape. A newer peer may send a
/// code this build does not list, but never prose.
fn is_public_code(code: &str) -> bool {
	let part = |part: &str| {
		!part.is_empty()
			&& part
				.bytes()
				.all(|byte| byte.is_ascii_lowercase() || byte == b'_')
	};
	code.len() <= MAX_REDACTED_CODE_LEN
		&& code
			.split_once('.')
			.is_some_and(|(origin, name)| part(origin) && part(name))
}

impl FailureDisclosure {
	pub fn public_code(&self) -> &str {
		&self.public_code
	}

	pub fn retry_class(&self) -> RetryClass {
		self.retry_class
	}

	pub fn same_node_failure(&self) -> Option<&BoundaryFailure> {
		self.same_node_failure.as_ref()
	}

	pub fn scoped_detail(&self) -> Option<&str> {
		self.scoped_detail.as_deref()
	}

	pub fn subject_thread_id(&self) -> Option<Uuid> {
		self.subject_thread_id
	}
}
