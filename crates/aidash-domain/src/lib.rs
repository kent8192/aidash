//! Business models, authorization rules, and state invariants.
mod text;

pub mod accounts;
pub mod agent_engine;
pub mod agent_plugin;
pub mod agent_result;
pub mod artifact;
pub mod audit;
pub mod browser;
pub mod budgets;
pub mod candidate;
pub mod capabilities;
pub mod capacity;
pub mod collections;
pub mod configuration;
pub mod consent;
pub mod context;
pub mod custom_image;
pub mod data_protection;
pub mod dependency_policy;
pub mod deployment;
pub mod digest;
pub mod duties;
pub mod egress;
pub mod execution_pod;
pub mod exposure;
pub mod external_agent;
pub mod external_operations;
pub mod forbidden;
pub mod harness_contract;
pub mod identity;
pub mod ids;
pub mod invocation;
pub mod judgment;
pub mod keyless;
pub mod marketplace;
pub mod media;
pub mod memory;
pub mod message;
pub mod model;
pub mod model_call;
pub mod notice;
pub mod oauth_connections;
pub mod offering;
pub mod outages;
pub mod package_download;
pub mod peer_wait;
pub mod plan_connections;
pub mod preview;
pub mod projection;
pub mod provider;
pub mod provider_credentials;
pub mod refusal;
pub mod registry;
pub mod research;
pub mod retry;
pub mod rotation;
pub mod run_activity;
pub mod run_alert;
pub mod run_environment;
pub mod run_input;
pub mod scaling;
pub mod scratch;
pub mod standing_instructions;
pub mod task;
pub mod tenant;
pub mod tool;
pub mod uploads;
pub mod work_claims;
pub mod workload;
pub mod workspace;
pub mod workspace_files;
pub mod workspace_secrets;

pub use forbidden::ForbiddenReason;

/// An invariant rejected before any external effect is performed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
	#[error(transparent)]
	ScratchSettings(Box<scratch::ScratchSettingsRefusal>),
	#[error("{0}")]
	Invalid(String),
	#[error("{0}")]
	Conflict(String),
	/// Persisted state written by a build that knows more than this one. The Run is
	/// intact; a worker with the missing capability can load it.
	#[error("persisted state needs a newer worker: {0}")]
	UnsupportedState(String),
	/// A rule refused the operation. The message never names the reason.
	#[error("forbidden")]
	ForbiddenBecause(ForbiddenReason),
	/// The Agent definition's Exposure policy has been retired (`legacy@1` or omitted).
	#[error("{0}")]
	ExposureRetired(String),
	/// A rule refused a tool call before it had any effect, with the text an Agent reads
	/// (#2199). After an effect, a tool returns a receipt that names the refusal instead.
	#[error("{}", .0.message())]
	ToolRefused(Box<tool::ReceiptRefusal>),
}

impl Error {
	pub fn is_forbidden(&self) -> bool {
		self.forbidden_reason().is_some()
	}

	pub fn forbidden_reason(&self) -> Option<ForbiddenReason> {
		match self {
			Self::ForbiddenBecause(reason) => Some(*reason),
			_ => None,
		}
	}
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<serde_json::Error> for Error {
	fn from(error: serde_json::Error) -> Self {
		Self::Invalid(error.to_string())
	}
}
pub use agent_engine::AgentEngine;
pub use artifact::{Artifact, ArtifactVersionRef};
pub use audit::{AuditAction, AuditActor, AuditEvent};
pub use candidate::{CandidateStatus, CompletionCandidate};
pub use consent::{
	AdvanceConsent, ConnectionScope, ConnectionWorkspaceScope, Consent, ExactCall,
	WorkspaceConnection,
};
pub use custom_image::{
	Architecture, HoldReason, ImageApproval, ImageChoice, ImageDecisionSummary, ImageDigest,
	ImageName, ImagePlatform, ImageSource, ImageStanding, ImageStatus, ImageUse, PinnedImage,
	ReplacedImage, TenantImage, Withdrawal, WithdrawalKind,
};
pub use duties::Duty;
pub use execution_pod::{
	AcceleratorRequest, Attach, PodLeave, PodNeeds, PodReason, RunPod, RunPodState, RuntimeKind,
};
pub use external_operations::ExternalOperation;
pub use identity::mcp_clients::{McpAnswerSource, McpClientProvenance};
pub use ids::{ArtifactId, CandidateId, ExecutionGeneration, RunId, TaskId, TenantId, WorkspaceId};
pub use judgment::JudgmentAttempt;
pub use message::{BoardEntry, BoardEntryKind, Message};
pub use notice::{
	Notice, NoticeDeliveryState, NoticePriority, RunInbox, TurnNoticeBudget, UrgentIndicator,
};
pub use peer_wait::{
	PeerWait, PeerWaitCondition, PeerWaitOutcome, PeerWaitRefusal, PeerWaitRegistration,
	PeerWaitResolution,
};
pub use run_activity::{HarnessKind, RunActivity, RunActivityContent, RunActivityKind};
pub use run_alert::{RunAlert, RunAlertKind, RunAlertTracker, RunCondition, RunWaitDetail};
pub use run_environment::{
	EnvironmentEvent, EnvironmentPodState, ImageIdentity, OsPackageChange, OsPackageManager,
	PackageChangeKind, RunEnvironment,
};
pub use scratch::{
	CheckpointLedger, CheckpointPolicy, CheckpointPurpose, CheckpointRecord, RecoveryReport,
	SaveFailure, SaveFailureKind, ScratchSettling, ScratchSpace, SettlingReason, StoredArchive,
};
pub use task::{RunAuthority, RunKind, RunPhase, Task, TaskRun, TaskStatus, WaitReason};
pub use tenant::{
	Tenant, TenantAccess, TenantInvitation, TenantKind, TenantMembership, TenantRole, TenantSlug,
};
pub use work_claims::WorkClaim;
pub use workspace::{Workspace, WorkspaceAccessMode, WorkspaceMembership, WorkspaceSlug};

pub use agent_plugin::{PluginData, PluginSource, PromotedArtifact, TenantPlugin};
pub use memory::{Note, NoteContent};
pub use oauth_connections::{ConnectionState, OAuthConnection};
pub use workspace_secrets::WorkspaceSecret;
