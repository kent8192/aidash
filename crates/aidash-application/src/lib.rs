//! Authorized use cases and the external capabilities they require.
pub mod accounts;
pub mod apps;
pub mod authorization;
pub mod browser;
pub mod catalog;
pub mod collections;
pub mod connection_calls;
pub mod connection_wait;
pub mod context;
pub mod decision;
pub mod deliverables;
pub mod deployment;
pub mod drive;
pub mod duties;
pub mod embedding;
pub mod execution;
pub mod external_agent;
pub mod federation;
pub mod flows;
pub mod lifecycle;
pub mod mcp_listing;
pub mod memory;
pub mod model_calls;
pub mod nodes;
pub mod oauth_connections;
pub mod org_chart;
pub mod outside_tx;
pub use outside_tx::{Held, OutsideTx};
pub mod task_group;
pub use task_group::{TaskGroup, spawn_isolated};
pub mod plan_connections;
pub mod plugin_stdio;
pub mod plugin_tools;
pub mod ports;
pub mod preview;
pub mod provider_access;
pub mod provider_authorization;
pub mod provider_credentials;
pub mod recovery;
/// Keyed suppression of repeated warnings (#1428).
pub mod repeats;
pub mod research;
pub mod route_refusal;
pub mod safety_stop;
pub mod scratch;
pub mod script_tools;
pub mod settlement_mappers;
pub mod site_signins;
pub mod subnode_journal;
pub mod tenancy;
pub mod tenant_secrets;
pub mod upstream;
pub mod usage;
pub mod web_request;
pub mod worker_budget;

pub type Result<T> = std::result::Result<T, Error>;

/// A required placement resource was busy before this Pod could be used.
/// A retry needs a new authorization boundary. The caller must still reconcile
/// any other effects already issued for the invocation or its siblings.
#[derive(Debug, thiserror::Error)]
#[error("Task Pod placement is busy")]
pub struct PlacementContention {
	pub space: uuid::Uuid,
	#[source]
	source: Box<dyn std::error::Error + Send + Sync>,
}

impl PlacementContention {
	pub fn new(space: uuid::Uuid, source: impl std::error::Error + Send + Sync + 'static) -> Self {
		Self {
			space,
			source: Box::new(source),
		}
	}
}

/// Nothing ran, so the harness answers the call as `rejected`.
impl From<aidash_domain::capabilities::faults::PodFault> for Error {
	fn from(fault: aidash_domain::capabilities::faults::PodFault) -> Self {
		Self::ToolRefused(Box::new(fault.refusal()))
	}
}

/// A domain refusal becomes this layer's own, so a branch on a refusal need not look inside
/// [`Error::Domain`].
impl From<aidash_domain::Error> for Error {
	fn from(error: aidash_domain::Error) -> Self {
		match error {
			aidash_domain::Error::ForbiddenBecause(reason) => Self::ForbiddenBecause(reason),
			aidash_domain::Error::ExposureRetired(reason) => Self::ExposureRetired(reason),
			aidash_domain::Error::ToolRefused(refusal) => Self::ToolRefused(refusal),
			error => Self::Domain(error),
		}
	}
}

impl From<PlacementContention> for Error {
	fn from(contention: PlacementContention) -> Self {
		Self::TemporaryDatabase(Box::new(contention))
	}
}

/// Errors at the use-case boundary contain no transport or database types.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error(transparent)]
	TaskModel(#[from] aidash_domain::TaskModelRefusal),
	/// The transport proved the operation did not execute; never inferred from tool JSON.
	#[error("{}", .0.code())]
	Connection(aidash_domain::agent_plugin::ConnectionCause),
	#[error(transparent)]
	Domain(aidash_domain::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
	#[error("{0}")]
	Invalid(String),
	/// A document the caller supplied failed its own rules. Each violation
	/// names the path to fix; the HTTP envelope lists them under `violations`.
	#[error("the document has {} violations", .0.len())]
	InvalidDocument(Vec<aidash_domain::topology::Violation>),
	#[error("{0}")]
	Conflict(String),
	/// The Home checked the children under the parent lock and refused this
	/// completion. The Run may only act on children its own reads disclose.
	#[error("task has unresolved children")]
	UnresolvedChildren,
	#[error(
		"STALE_TASK_POD_READ: Task Pod placement changed. Submit a new file read or search to resolve the current placement, or verify the published attachment in its Thread."
	)]
	StaleTaskPodRead,
	#[error("{0}")]
	RecipientInputLimit(String),
	#[error("QUEUE_LIMIT")]
	QueueLimit,
	#[error("Waiting for Task Pod capacity: {}", .0.reason)]
	TaskPodCapacityPending(CapacityPending),
	/// The Task's completion was accepted and left to its Card Writer, which
	/// settles the work the Task held and ends the Run (Settle Wait, ADR
	/// 0222). The worker no longer holds the Run and stops here.
	#[error("SETTLING")]
	Settling,
	/// Someone else decided the approval first (ADR 0135). Only a person who
	/// may decide it now is told who and how.
	#[error("APPROVAL_ALREADY_DECIDED")]
	ApprovalDecided {
		decided_by: String,
		outcome: aidash_domain::capabilities::approvals::DecidedOutcome,
	},
	#[error("{0}")]
	NotFound(String),
	/// The request is well formed and the facts it names do not hold, such as a
	/// Deployment that does not publish the key it was registered with.
	#[error("{0}")]
	Unprocessable(String),
	/// `[deployment] federation` is off, or this Deployment holds no Deployment
	/// Key, so nothing is sent to another Deployment.
	#[error("federation_disabled")]
	FederationDisabled,
	/// The Card Writer refused a Conductor's wait or completion (ADR 0240 §6).
	/// The Conductor thinks again with the denial as Goal feedback.
	#[error(transparent)]
	ConductorWaitDenied(Box<aidash_domain::conductor_wait::ConductorWaitDenial>),
	/// See [`aidash_domain::Error::ToolRefused`]. Nothing ran, so the harness answers the call
	/// with a `rejected` result.
	#[error("{}", .0.message())]
	ToolRefused(Box<aidash_domain::tool::ReceiptRefusal>),
	/// The build's admission gate refused new work; the code is shown to the caller.
	#[error("{0}")]
	Refused(String),
	#[error("unauthorized")]
	Unauthorized,
	/// A refusal and why it was made. HTTP callers and other Nodes read plain `forbidden`; only
	/// code and logs inside this Node see the reason.
	#[error("forbidden")]
	ForbiddenBecause(aidash_domain::ForbiddenReason),
	#[error("SCRATCH_ACCESS_DENIED: {0}")]
	ScratchAccessDenied(&'static str),
	/// The Run's authority refused a tool call; it pauses naming the tool and
	/// the check. Everywhere else it is a [`Error::ForbiddenBecause`].
	#[error("forbidden")]
	AuthorityRefused(Box<aidash_domain::tool::AuthorityRefusal>),
	/// A person may resume the Run, but something it read stands in the way.
	#[error("{0}")]
	ResumeBlocked(aidash_domain::run_state::RunReadsBlock),
	/// A person's policy allows the Run, but something it read hides it. It says
	/// why; everywhere else a hidden Run is refused like any other.
	#[error("forbidden")]
	RunHidden(aidash_domain::run_state::RunReadsBlock),
	#[error("{0}")]
	RemoteExecutionRefused(aidash_domain::federation::execution::Refusal),
	/// A call to an outside service failed (ADR 0196). It shows the source's
	/// own text; the service and operation go to logs.
	#[error(transparent)]
	Upstream(Box<upstream::UpstreamFailure>),
	/// An invariant this process relies on broke: a poisoned lock, an
	/// impossible state or a value that cannot be encoded.
	#[error("{0}")]
	Internal(String),
	/// A local dependency this process needs is not available, such as missing
	/// configuration or a stopped supervisor.
	#[error("{0}")]
	Unavailable(String),
	/// A Runner refusal with the call it answered (#1428). It is handled
	/// like [`Error::Upstream`]; only logs read the call.
	#[error(transparent)]
	Runner(Box<ports::capabilities::execution_pod::RunnerRefusal>),
	#[error("OAuth Client secret storage is unavailable")]
	OAuthClientSecretsUnavailable,
	/// This Deployment's Secret Store cannot hold MCP OAuth Connections.
	#[error("connection_unavailable")]
	ConnectionStoreUnavailable,
	/// The tool request is known not to have been delivered, or the service
	/// explicitly asked for a retry. The harness journals this before retrying.
	#[error("{message}")]
	ToolNotDelivered {
		message: String,
		retry_after: Option<std::time::Duration>,
	},
	/// Another Node of this Tenant did not answer a check the call depends
	/// on, so the call is neither allowed nor refused (#751). `after_effect`
	/// is set when the check ran after the call took effect, where running it
	/// again could repeat the effect.
	#[error("Node {node} could not be reached to confirm this. Try again.")]
	NodeUnreachable { node: String, after_effect: bool },
	/// An MCP HTTP endpoint answered with a failure before protocol decoding.
	#[error("tool service returned HTTP {status}")]
	ToolServiceStatus {
		status: u16,
		body: String,
		retry_after: Option<std::time::Duration>,
	},
	/// A journaled tool retry, carrying its invocation-local retry count.
	#[error("{message}")]
	ToolRetry {
		message: String,
		count: u32,
		retry_after: Option<std::time::Duration>,
	},
	#[error("model {model} pinned provider route is unavailable: {refusal}")]
	ProviderRouteUnavailable {
		model: String,
		refusal: route_refusal::RouteRefusal,
	},
	/// OpenRouter's ZDR catalog offers the model no route that meets the
	/// call's Data Protection Level. Waiting does not change that.
	#[error("Data Protection: {}", .refusal.sentence(.model))]
	DataProtectionRoute {
		model: String,
		refusal: aidash_domain::data_protection::CatalogRefusal,
	},
	#[error("verified model media route unavailable for {model}{}", route_refusal::CandidateRefusals(.candidates))]
	MediaRouteUnavailable {
		model: String,
		candidates: Vec<route_refusal::RouteRefusal>,
	},
	#[error("Kubernetes observations unavailable; check service account and API connectivity")]
	OrchestrationUnavailable,
	#[error("OpenRouter returned {status}: {reason}")]
	ProviderRejected { status: u16, reason: String },
	/// A streamed response produced no data within the stall timeout.
	#[error("model provider stream stalled")]
	InferenceStalled,
	#[error("semantic backend unavailable or invalid; inspect index status and retry")]
	SemanticUnavailable,
	/// The Tenant had no Provider Credential bound for `provider` when the
	/// Run was admitted, so the Run holds no pin for it (ADR 0041). This is
	/// a missing binding, not a missing permission (#1476).
	#[error(
		"PROVIDER_UNAVAILABLE: the Tenant has no Provider Credential bound for provider {provider}, so this Run cannot use it; this is not an access problem and retrying will not help"
	)]
	ProviderUnbound { provider: String },
	/// Native memory of this Home is closed while a write's outcome is unknown
	/// (ADR 0083). It reopens by itself once reconciled, so a Run waits for it
	/// (ADR 0129).
	#[error("native memory is closed until its last write is reconciled; it reopens by itself")]
	MemoryClosed,
	#[error("journal_expired")]
	JournalExpired,
	/// A Budget that covers the Run is at its Hard Limit (#1012). `stop`
	/// pauses the Run for a person; otherwise it sleeps until the Budget has
	/// room again.
	#[error("{message}")]
	BudgetExhausted { stop: bool, message: String },
	#[error("external identity status is unavailable")]
	IdentityStatusUnavailable,
	#[error("external identity disabled")]
	IdentityDisabled,
	/// An authenticated authority identified the suspension epoch stopping a Run.
	#[error("account suspended")]
	AccountSuspended { epoch: u64 },
	#[error("{0}")]
	RemoteSemantic(aidash_domain::semantic::Failure),
	/// Typed context-recovery pause; never retried as transport.
	#[error("{0}")]
	Context(aidash_domain::context::recovery::Failure),
	#[error("The Summary Allowance is exhausted")]
	SummaryExhausted(aidash_domain::context::recovery::SummaryBlock),
	/// Every Decider Route was unavailable in this decision. The step is
	/// retried a bounded number of times before it pauses as
	/// `decider_unavailable` (ADR 0066).
	#[error("every Decider Route is unavailable")]
	DeciderOutage,
	/// A truncated or refused provider completion. It pauses like `Context`;
	/// its usage still settles the call's reservation, and no tool call from
	/// it is ever dispatched.
	#[error("{0}")]
	TerminalResponse(
		aidash_domain::context::recovery::Failure,
		Box<aidash_domain::provider::ModelResponse>,
	),
	/// A Plan Connection could not serve a call (ADR 0007). Never retried as
	/// transport and never answered by a Provider Credential.
	#[error("{0}")]
	Plan(#[from] aidash_domain::plan_connections::Failure),
	/// A provider-proven input overflow may require a Summary.
	#[error("the provider reported that the request exceeded its context window")]
	ContextOverflow,
	#[error("The Enterprise Broker rejected the request body before sending it to the provider")]
	BrokerRequestBodyTooLarge,
	/// A payload-size rejection requires fewer bytes and skips the Summary Stage.
	#[error("{reason}")]
	ProviderInputTooLarge { status: u16, reason: String },
	/// A stored Binding snapshot pins a retired Projection Version or Harness Contract.
	#[error("PROJECTION_RETIRED: {0}")]
	ProjectionRetired(String),
	/// A stored Agent definition or Binding snapshot pins a retired or omitted Exposure policy.
	#[error("EXPOSURE_RETIRED: {0}")]
	ExposureRetired(String),
	#[error("atomic transaction visibility pending; retry after recovery")]
	TransactionPending,
	/// An Atomic Transaction committed while the work was in progress: it
	/// starts again from fresh state (ADR 0153). Recurring work leaves the rest
	/// for its next pass.
	#[error(
		"an atomic transaction committed while this work was in progress; retrying from fresh state"
	)]
	VisibilityChanged,
	/// Running work did not finish within the limit of an Authority Change,
	/// which was not applied. Recurring work leaves it for its next pass.
	#[error("POLICY_BUSY")]
	PolicyBusy { retry_after: u64 },
	/// Another transaction holds the Run row during an activation claim.
	#[error("Run row lock contended")]
	RunLockContended,
	/// An activation delivery must retry the exact obligation after rollback.
	#[error("Activation obligation busy")]
	ActivationObligationBusy,
	/// The Tenant Secret broker could not serve the call. A person cannot repair
	/// this: the message names no broker reason, only the Deployment Administrator-side fault
	/// and the correlation the broker logged.
	#[error(
		"Tenant Secret calls are unavailable because of a Deployment Administrator issue (correlation: {})",
		correlation.as_deref().unwrap_or("none")
	)]
	BrokerUnavailable { correlation: Option<String> },
	/// The Tenant Secret broker refused the call as its Deployment Administrator configured it.
	/// The reason stays in server logs; the caller sees only the correlation.
	#[error(
		"Tenant Secret calls were refused because of a Deployment Administrator issue (correlation: {})",
		correlation.as_deref().unwrap_or("none")
	)]
	BrokerRejected { correlation: Option<String> },
	/// Opaque adapter errors retain their identity for retry and recovery.
	#[error(transparent)]
	Port(Box<dyn std::error::Error + Send + Sync>),
	/// The database could not serve this call for now and the work is unchanged.
	/// It waits and tries again: it never fails a Run or counts towards a limit
	/// on failures. The adapter decides what qualifies and keeps its own error.
	#[error(transparent)]
	TemporaryDatabase(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
	/// [`Error::ForbiddenBecause`], here or in the domain. Refusals that callers see differently,
	/// such as [`Error::AuthorityRefused`], are not included.
	pub fn is_forbidden(&self) -> bool {
		match self {
			Self::ForbiddenBecause(_) => true,
			Self::Domain(error) => error.is_forbidden(),
			_ => false,
		}
	}

	/// The typed fault of a file or Pod tool call that was refused.
	pub fn pod_fault(&self) -> Option<&aidash_domain::capabilities::faults::PodFault> {
		match self {
			Self::ToolRefused(refusal) => refusal.pod_fault(),
			_ => None,
		}
	}

	/// What this error says, for a receipt or record that carries it. `to_string` leaves out
	/// the quotes of a typed refusal and the reason of an authority one.
	pub fn words(&self) -> String {
		match self {
			Self::ToolRefused(refusal) => refusal.words(),
			Self::NotFound(_) => aidash_domain::forbidden::not_found().message().to_string(),
			Self::ForbiddenBecause(reason) => aidash_domain::agent_result::Explain::explain(reason)
				.message()
				.to_string(),
			_ => self.to_string(),
		}
	}

	/// Whether a tool call that ends with this error can be recorded as `rejected`, which tells
	/// the Agent that nothing ran. The harness records no other error that way. A call that has
	/// already kept a part of its work answers with a receipt for these instead.
	#[deny(clippy::wildcard_enum_match_arm)]
	pub fn reads_as_nothing_ran(&self) -> bool {
		match self {
			Self::Invalid(_)
			| Self::Refused(_)
			| Self::ToolRefused(_)
			| Self::Json(_)
			| Self::NotFound(_)
			| Self::ForbiddenBecause(_)
			| Self::Unauthorized
			| Self::AuthorityRefused(_)
			| Self::Connection(_)
			| Self::StaleTaskPodRead
			| Self::RecipientInputLimit(_)
			| Self::TaskModel(_) => true,
			Self::Domain(error) => match error {
				aidash_domain::Error::Invalid(_)
				| aidash_domain::Error::ForbiddenBecause(_)
				| aidash_domain::Error::ToolRefused(_) => true,
				aidash_domain::Error::ScratchSettings(_)
				| aidash_domain::Error::Conflict(_)
				| aidash_domain::Error::ExposureRetired(_)
				| aidash_domain::Error::UnsupportedState(_) => false,
			},
			Self::InvalidDocument(_)
			| Self::Conflict(_)
			| Self::UnresolvedChildren
			| Self::QueueLimit
			| Self::TaskPodCapacityPending(_)
			| Self::Settling
			| Self::ApprovalDecided { .. }
			| Self::Unprocessable(_)
			| Self::FederationDisabled
			| Self::ConductorWaitDenied(_)
			| Self::ScratchAccessDenied(_)
			| Self::ResumeBlocked(_)
			| Self::RunHidden(_)
			| Self::RemoteExecutionRefused(_)
			| Self::Upstream(_)
			| Self::Internal(_)
			| Self::Unavailable(_)
			| Self::Runner(_)
			| Self::OAuthClientSecretsUnavailable
			| Self::ConnectionStoreUnavailable
			| Self::ToolNotDelivered { .. }
			| Self::NodeUnreachable { .. }
			| Self::ToolServiceStatus { .. }
			| Self::ToolRetry { .. }
			| Self::ProviderRouteUnavailable { .. }
			| Self::DataProtectionRoute { .. }
			| Self::MediaRouteUnavailable { .. }
			| Self::OrchestrationUnavailable
			| Self::ProviderRejected { .. }
			| Self::InferenceStalled
			| Self::SemanticUnavailable
			| Self::ProviderUnbound { .. }
			| Self::MemoryClosed
			| Self::JournalExpired
			| Self::BudgetExhausted { .. }
			| Self::IdentityStatusUnavailable
			| Self::IdentityDisabled
			| Self::AccountSuspended { .. }
			| Self::RemoteSemantic(_)
			| Self::Context(_)
			| Self::SummaryExhausted(_)
			| Self::DeciderOutage
			| Self::TerminalResponse(..)
			| Self::Plan(_)
			| Self::ContextOverflow
			| Self::BrokerRequestBodyTooLarge
			| Self::ProviderInputTooLarge { .. }
			| Self::ProjectionRetired(_)
			| Self::ExposureRetired(_)
			| Self::TransactionPending
			| Self::VisibilityChanged
			| Self::PolicyBusy { .. }
			| Self::RunLockContended
			| Self::ActivationObligationBusy
			| Self::BrokerUnavailable { .. }
			| Self::BrokerRejected { .. }
			| Self::Port(_)
			| Self::TemporaryDatabase(_) => false,
		}
	}

	/// Whether a repository refused a change with this error. It then decided so
	/// before it asked for a commit, so nothing was stored. After any other
	/// error the commit may have taken effect.
	pub(crate) fn is_refusal(&self) -> bool {
		self.is_forbidden()
			|| matches!(
				self,
				Self::Conflict(_)
					| Self::UnresolvedChildren
					| Self::Invalid(_)
					| Self::NotFound(_)
					| Self::ToolRefused(_)
					| Self::Unauthorized
			)
	}
	pub fn forbidden_reason(&self) -> Option<aidash_domain::ForbiddenReason> {
		match self {
			Self::ForbiddenBecause(reason) => Some(*reason),
			Self::Domain(error) => error.forbidden_reason(),
			_ => None,
		}
	}

	/// Only the placement owner can identify the resource that caused a wait.
	pub fn placement_contention(&self) -> Option<&PlacementContention> {
		match self {
			Self::TemporaryDatabase(source) => source.downcast_ref(),
			_ => None,
		}
	}

	pub fn is_placement_contention(&self) -> bool {
		self.placement_contention().is_some()
	}

	/// An outside call failed, a Runner refused, or a local failure occurred
	/// that recovery treats the same way (ADR 0196).
	pub fn is_external(&self) -> bool {
		matches!(
			self,
			Self::Upstream(_) | Self::Internal(_) | Self::Unavailable(_) | Self::Runner(_)
		)
	}

	/// Why the Runner refused a request, when this is such a refusal.
	pub fn runner_code(
		&self,
	) -> Option<&ports::capabilities::execution_pod::ExecutionPodErrorCode> {
		match self {
			Self::Runner(refusal) => Some(&refusal.code),
			_ => None,
		}
	}

	/// The text of a failure that was once `External(String)`: an outside
	/// call, a broken invariant or an unavailable dependency. Code that still
	/// compares such text uses this so every kind takes the same branch, as
	/// `External` did (ADR 0196).
	pub fn flattened_text(&self) -> Option<String> {
		match self {
			Self::Upstream(failure) => Some(failure.to_string()),
			Self::Internal(message) | Self::Unavailable(message) => Some(message.clone()),
			_ => None,
		}
	}

	/// Whether this is one of the kinds that replaced `External(String)`.
	pub fn is_flattened(&self) -> bool {
		matches!(
			self,
			Self::Upstream(_) | Self::Internal(_) | Self::Unavailable(_)
		)
	}

	/// A failed call to an outside service, keeping its source (ADR 0196).
	pub fn upstream(
		service: upstream::Service,
		operation: &'static str,
		source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
	) -> Self {
		Self::Upstream(Box::new(upstream::UpstreamFailure::new(
			service, operation, source,
		)))
	}

	/// What makes two failures "the same" for [`repeats::Repeats`]: a Runner
	/// refusal's code and Task, otherwise the start of the message.
	pub fn repeat_key(&self) -> String {
		match self {
			Self::Runner(refusal) => refusal.repeat_key(),
			error => error.to_string().chars().take(160).collect(),
		}
	}

	/// The transport stopped answering after dispatch. The invocation journal must
	/// reconcile this call before another worker considers replay.
	pub fn answer_may_be_lost(&self) -> bool {
		match self {
			Self::Upstream(_) | Self::Internal(_) | Self::Unavailable(_) | Self::Runner(_) => true,
			Self::Port(source) => {
				source.is::<ports::capabilities::execution_pod::RunnerTimeout>()
					|| source
						.downcast_ref::<ports::capabilities::execution_pod::PodOutage>()
						.is_some_and(|outage| outage.may_have_run)
			}
			_ => false,
		}
	}

	/// Admission and request encoding can both stop a call before provider I/O.
	pub fn provider_dispatch_blocked(&self) -> bool {
		matches!(self, Self::Port(source) if source.is::<recovery::ProviderAdmissionWait>()
			|| source.is::<ports::execution::media::RemoteAttachmentChanged>()
			|| source.is::<ports::cache::PrefixViolation>())
	}

	/// The provider answered a sent request with a failure that opened or joined
	/// a shared outage, so a later attempt may ask again. Its cost stays unknown.
	pub fn provider_outage(&self) -> bool {
		matches!(self, Self::Port(source) if source.is::<recovery::DependencyWait>())
	}

	/// The provider's refusal to take the request now (#1403).
	pub fn provider_throttle(&self) -> Option<&recovery::ProviderThrottle> {
		match self {
			Self::Port(source) => source.downcast_ref(),
			_ => None,
		}
	}

	/// Pre-inference size refusals release the reservation and carry no usage.
	pub fn input_rejection(&self) -> Option<aidash_domain::context::recovery::InputRejection> {
		use aidash_domain::context::recovery::InputRejection;
		match self {
			Self::ProviderInputTooLarge { .. } => Some(InputRejection::ProviderInputTooLarge),
			Self::BrokerRequestBodyTooLarge => Some(InputRejection::BrokerRequestBodyTooLarge),
			Self::ContextOverflow => Some(InputRejection::ContextOverflow),
			_ => None,
		}
	}

	/// The provider answered with a refusal, including a Throttle.
	pub fn provider_refused(&self) -> bool {
		matches!(
			self,
			Self::ProviderRejected { .. } | Self::ProviderInputTooLarge { .. }
		) || self.provider_throttle().is_some()
	}

	/// Billable usage of a completed provider call, including a terminal one.
	pub fn terminal_usage(&self) -> Option<&aidash_domain::provider::ModelResponse> {
		match self {
			Self::TerminalResponse(_, usage) => Some(usage),
			_ => None,
		}
	}

	/// Once its usage is settled, a terminal response is a typed context pause.
	pub fn settled(self) -> Self {
		match self {
			Self::TerminalResponse(failure, _) => Self::Context(failure),
			error => error,
		}
	}
}

pub mod events;

pub mod tools;

pub mod registry;

pub mod threads;

pub mod marketplace;

/// Preserve portable contract failures at the transport/use-case boundary.
impl From<aidash_domain::semantic::remote::ContractError> for Error {
	fn from(error: aidash_domain::semantic::remote::ContractError) -> Self {
		use aidash_domain::semantic::remote::ContractError;
		match error {
			ContractError::Domain(error) => error.into(),
			ContractError::Json(error) => error.into(),
			ContractError::Semantic(reason) => Self::RemoteSemantic(reason),
		}
	}
}

pub mod generation;

pub mod semantic;

pub mod capabilities;

pub mod transactions;

pub mod activation;

#[cfg(test)]
pub(crate) mod test_support;

pub mod egress;

pub mod oauth_clients;
pub mod provider_tools;
pub mod subnodes;

/// Why a Task waits for room for its Task Pod, and how long it has waited
/// (#1384 decision 10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapacityPending {
	pub reason: String,
	pub waited_seconds: u64,
}

impl CapacityPending {
	/// How long to wait before trying again: as long as the Task has already
	/// waited, from 1 to 30 seconds, so the wait doubles (#1384 decision 10).
	pub fn retry_after(&self) -> std::time::Duration {
		std::time::Duration::from_secs(self.waited_seconds.clamp(1, 30))
	}
}
