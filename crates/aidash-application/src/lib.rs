//! Use cases of Tenants and their Workspaces, and the external services they require.
pub mod collections;
pub mod configurator;
pub mod coordination;
pub mod dependencies;
pub mod duties;
pub mod egress;
pub mod external_operations;
pub mod images;
pub mod inbox;
pub mod mcp_listing;
pub mod memory;
pub mod model_calls;
pub mod oauth_connections;
pub mod outside_tx;
pub mod packages;
pub mod plan_connections;
pub mod plugin_stdio;
pub mod plugin_tools;
pub mod plugins;
pub mod ports;
pub mod preview;
pub mod provider_access;
pub mod provider_authorization;
pub mod provider_credentials;
pub mod provider_tools;
pub mod recovery;
pub mod registry;
pub mod repeats;
pub mod route_refusal;
pub mod script_tools;
pub mod sign_in;
pub mod task_group;
pub mod tenants;
pub mod upstream;
pub mod work_claims;
pub mod worker_budget;
pub mod workspace_files;
pub mod workspace_secrets;
pub mod workspaces;

pub use outside_tx::{Held, OutsideTx};
pub use task_group::{TaskGroup, spawn_isolated};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub type Result<T> = std::result::Result<T, Error>;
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

/// Errors at the use-case boundary contain no transport or database types.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("Submission changed, active candidate {current:?} at Goal revision {goal_revision}")]
	StaleCandidate {
		current: Option<aidash_domain::CandidateId>,
		goal_revision: aidash_domain::ids::GoalRevision,
	},

	/// The transport proved the operation did not execute; never inferred from tool JSON.
	#[error("{}", .0.code())]
	Connection(aidash_domain::agent_plugin::ConnectionCause),
	#[error(transparent)]
	Domain(aidash_domain::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
	#[error("{0}")]
	Invalid(String),
	#[error("{0}")]
	Conflict(String),
	#[error("{0}")]
	NotFound(String),
	#[error("{0}")]
	Unprocessable(String),
	/// See [`aidash_domain::Error::ToolRefused`]. Nothing ran, so the harness answers the call
	/// with a `rejected` result.
	#[error("{}", .0.message())]
	ToolRefused(Box<aidash_domain::tool::ReceiptRefusal>),
	/// The build's admission gate refused new work; the code is shown to the caller.
	#[error("{0}")]
	Refused(String),
	#[error("unauthorized")]
	Unauthorized,
	#[error("forbidden")]
	ForbiddenBecause(aidash_domain::ForbiddenReason),
	#[error("SCRATCH_ACCESS_DENIED: {0}")]
	ScratchAccessDenied(&'static str),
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
	#[error("the model provider returned {status}: {reason}")]
	ProviderRejected { status: u16, reason: String },
	/// A streamed response produced no data within the stall timeout.
	#[error("model provider stream stalled")]
	InferenceStalled,
	#[error("semantic backend unavailable or invalid; inspect index status and retry")]
	SemanticUnavailable,
	/// The Workspace had no Provider Credential bound for `provider` when the
	/// Run was admitted, so the Run holds no pin for it (ADR 0041). This is
	/// a missing binding, not a missing permission (#1476).
	#[error(
		"PROVIDER_UNAVAILABLE: the Workspace has no Provider Credential bound for provider {provider}, so this Run cannot use it; this is not an access problem and retrying will not help"
	)]
	ProviderUnbound { provider: String },
	#[error("external identity status is unavailable")]
	IdentityStatusUnavailable,
	#[error("external identity disabled")]
	IdentityDisabled,
	/// An authenticated authority identified the suspension epoch stopping a Run.
	#[error("account suspended")]
	AccountSuspended { epoch: u64 },
	/// Typed context-recovery pause; never retried as transport.
	#[error("{0}")]
	Context(aidash_domain::context::recovery::Failure),
	#[error("The Summary Allowance is exhausted")]
	SummaryExhausted(aidash_domain::context::recovery::SummaryBlock),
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
	/// The broker that keeps the stored secrets could not serve the call. A person cannot repair
	/// this: the message names no broker reason, only the Deployment Administrator-side fault
	/// and the correlation the broker logged.
	#[error(
		"Calls with a stored secret are unavailable because of a Deployment Administrator issue (correlation: {})",
		correlation.as_deref().unwrap_or("none")
	)]
	BrokerUnavailable { correlation: Option<String> },
	/// The broker that keeps the stored secrets refused the call as its Deployment Administrator configured it.
	/// The reason stays in server logs; the caller sees only the correlation.
	#[error(
		"Calls with a stored secret were refused because of a Deployment Administrator issue (correlation: {})",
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
	/// Refusals are decided before commit. Other failures may hide a committed write.
	pub(crate) fn is_refusal(&self) -> bool {
		self.is_forbidden()
			|| matches!(
				self,
				Self::Conflict(_)
					| Self::Invalid(_)
					| Self::NotFound(_)
					| Self::ToolRefused(_)
					| Self::Unauthorized
			)
	}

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

	/// Whether the provider does not know the key that a model call came with. No time cures that.
	pub fn refuses_the_key(&self) -> bool {
		matches!(self, Self::ProviderRejected { status: 401, .. })
	}

	pub fn forbidden_reason(&self) -> Option<aidash_domain::ForbiddenReason> {
		match self {
			Self::ForbiddenBecause(reason) => Some(*reason),
			Self::Domain(error) => error.forbidden_reason(),
			_ => None,
		}
	}

	/// An outside call failed, a Runner refused, or a local failure occurred
	/// that recovery treats the same way (ADR 0196).
	pub fn is_external(&self) -> bool {
		matches!(
			self,
			Self::Upstream(_) | Self::Internal(_) | Self::Unavailable(_)
		)
	}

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
	/// Admission and request encoding can both stop a call before provider I/O.
	pub fn provider_dispatch_blocked(&self) -> bool {
		matches!(self, Self::Port(source) if source.is::<recovery::ProviderAdmissionWait>()
			|| source.is::<recovery::BeforeProviderDispatch>()
			|| source.is::<ports::InputWithdrawn>()
			|| source.is::<ports::cache::PrefixViolation>())
	}

	/// Record that the adapter had not sent its request when this happened.
	/// Only the kinds that a sent request also ends with need the mark. The
	/// others keep their variant, on which callers decide.
	pub fn before_provider_dispatch(self) -> Self {
		match self {
			Self::Upstream(_) | Self::InferenceStalled => {
				Self::Port(Box::new(recovery::BeforeProviderDispatch(self)))
			}
			error => error,
		}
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
