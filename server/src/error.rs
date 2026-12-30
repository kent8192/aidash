use aidash_application::ports::tools::ListFailure;
use aidash_domain::identity::tenancy::CreationRefusal;
use http::{HeaderValue, header::RETRY_AFTER};
use reinhardt::core::exception::{DatabaseErrorKind, Error as FrameworkError};
use reinhardt::{Response as HttpResponse, StatusCode};
use serde_json::json;

fn tenant_creation_message(refusal: &CreationRefusal) -> &'static str {
	match refusal {
		CreationRefusal::NotAllowed => "tenant creation is not allowed",
		CreationRefusal::HourlyLimit { .. } => "tenant_creation_rate_limited",
		CreationRefusal::TotalLimit => "tenant_limit_reached",
	}
}

pub type Result<T> = std::result::Result<T, Error>;

/// A known Credential or its issuing identity is no longer usable.
#[derive(Debug, Clone, Copy)]
pub enum CredentialReason {
	Expired,
	Revoked,
	ParentEnded,
	MappingDisabled,
	IdentityDisabled,
}

impl CredentialReason {
	fn as_str(self) -> &'static str {
		match self {
			Self::Expired => "expired",
			Self::Revoked => "revoked",
			Self::ParentEnded => "parent_ended",
			Self::MappingDisabled => "mapping_disabled",
			Self::IdentityDisabled => "identity_disabled",
		}
	}
}

/// Scratch Space work handed back in [`Error::OutsideTransaction`] for the
/// owner of the transaction it could not run under (ADR 0255 §4). Opaque
/// outside the crate, which alone runs the work.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct HandedBack(Box<crate::apps::execution::repositories::operations::pods::OutsideWork>);

impl HandedBack {
	pub(crate) fn new(
		work: crate::apps::execution::repositories::operations::pods::OutsideWork,
	) -> Self {
		Self(Box::new(work))
	}

	/// The work, for the transaction's owner to run.
	pub(crate) fn into_work(
		self,
	) -> Box<crate::apps::execution::repositories::operations::pods::OutsideWork> {
		self.0
	}
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("database lock order violation")]
	LockOrderViolation,
	#[error(transparent)]
	TaskModel(#[from] aidash_domain::TaskModelRefusal),
	#[error("{}", .0.code())]
	Connection(aidash_domain::agent_plugin::ConnectionCause),
	#[error("{0}")]
	Framework(FrameworkError),
	#[error("{0}")]
	Invalid(String),
	/// A document the caller supplied failed its own rules. Each violation
	/// names the path to fix; the envelope lists them under `violations`.
	#[error("the document has {} violations", .0.len())]
	InvalidDocument(Vec<aidash_domain::topology::Violation>),
	#[error(transparent)]
	ScratchSettings(Box<aidash_domain::scratch::ScratchSettingsRefusal>),
	#[error("PROJECTION_RETIRED: {0}")]
	ProjectionRetired(String),
	#[error("EXPOSURE_RETIRED: {0}")]
	ExposureRetired(String),
	#[error("{0}")]
	Conflict(String),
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
	#[error("Waiting for Task Pod capacity")]
	TaskPodCapacityPending(aidash_application::CapacityPending),
	/// A Settle Request now holds the completion (ADR 0222).
	#[error("SETTLING")]
	Settling,
	#[error(transparent)]
	PlacementContention(aidash_application::PlacementContention),
	/// Someone else decided the approval first (ADR 0135); 409 naming who and how.
	#[error("APPROVAL_ALREADY_DECIDED")]
	ApprovalDecided {
		decided_by: String,
		outcome: aidash_domain::capabilities::approvals::DecidedOutcome,
	},
	#[error("{0}")]
	NotFound(String),
	/// Federation with other Deployments is off or has no key (503).
	#[error("federation_disabled")]
	FederationDisabled,
	/// The request is well formed and the facts it names do not hold (422).
	#[error("{0}")]
	Unprocessable(String),
	#[error("unauthorized")]
	Unauthorized,
	#[error("unauthorized")]
	CredentialUnauthorized(CredentialReason),
	/// See [`aidash_application::Error::ForbiddenBecause`]. The reason is never in the response.
	#[error("forbidden")]
	ForbiddenBecause(aidash_domain::ForbiddenReason),
	#[error("SCRATCH_ACCESS_DENIED: {0}")]
	ScratchAccessDenied(&'static str),
	#[error("forbidden")]
	CredentialForbidden(CredentialReason),
	/// A tool call the Run's authority refused; the API answers it like [`Error::ForbiddenBecause`].
	#[error("forbidden")]
	AuthorityRefused(Box<aidash_domain::tool::AuthorityRefusal>),
	#[error("{0}")]
	ResumeBlocked(aidash_domain::run_state::RunReadsBlock),
	#[error("forbidden")]
	RunHidden(aidash_domain::run_state::RunReadsBlock),
	#[error("{0}")]
	RemoteExecutionRefused(aidash_domain::federation::execution::Refusal),
	/// The Card Writer refused a Conductor's wait or completion (ADR 0240 §6).
	#[error(transparent)]
	ConductorWaitDenied(Box<aidash_domain::conductor_wait::ConductorWaitDenial>),
	/// See [`aidash_domain::Error::ToolRefused`]. The API answers it with the refusal's
	/// message and code (400).
	#[error("{}", .0.message())]
	ToolRefused(Box<aidash_domain::tool::ReceiptRefusal>),
	/// The build's admission gate refused new work (402); the code is stable.
	#[error("{0}")]
	Refused(String),
	#[error("back-channel logout is busy; retry shortly")]
	RateLimited,
	/// The Tenancy Rules refuse this Tenant creation now.
	#[error("{}", tenant_creation_message(.0))]
	TenantCreation(aidash_domain::identity::tenancy::CreationRefusal),
	/// The Tenant is deleted (ADR 0060). Its members' browser Mappings see
	/// this; credentials that could be probed from outside see 401 instead.
	#[error("tenant_deleted")]
	TenantDeleted,
	/// "Nodes per Tenant", or the Tier's limit, refuses another Node.
	#[error("node_limit_reached")]
	NodeLimitReached,
	#[error("external identity status is unavailable")]
	IdentityStatusUnavailable,
	#[error("account suspended")]
	AccountSuspended { epoch: u64 },
	#[error("OAuth Client secret storage is unavailable")]
	OAuthClientSecretsUnavailable,
	#[error("media decoder slot was unavailable for 10 seconds")]
	MediaDecoderBusy,
	#[error("media decoding exceeded 20 seconds")]
	MediaDecodeTimeout,
	#[error("{0}")]
	ReadTimeout(String),
	#[error(transparent)]
	DependencyWait(Box<aidash_application::recovery::DependencyWait>),
	#[error(transparent)]
	ProviderThrottle(aidash_application::recovery::ProviderThrottle),
	#[error(transparent)]
	PodOutage(aidash_application::ports::capabilities::execution_pod::PodOutage),
	/// Scratch Space work the caller must run with its transaction released,
	/// then call again with the result (ADR 0255 §4). Every owner of an
	/// authority transaction that reaches a Task Pod or a saved tree handles
	/// it; one that reaches a response is a bug.
	#[error(transparent)]
	OutsideTransaction(HandedBack),
	#[error(transparent)]
	RunnerTimeout(aidash_application::ports::capabilities::execution_pod::RunnerTimeout),
	#[error(transparent)]
	McpListing(aidash_application::ports::tools::ListFailure),
	#[error(transparent)]
	McpSessionMemoryShort(aidash_application::ports::tools::McpSessionMemoryShort),
	#[error("verified model media route unavailable for {model}{}", aidash_application::route_refusal::CandidateRefusals(.candidates))]
	MediaRouteUnavailable {
		model: String,
		candidates: Vec<aidash_application::route_refusal::RouteRefusal>,
	},
	#[error("atomic transaction visibility pending; retry after recovery")]
	TransactionPending,
	/// Running work did not finish within the limit of an Authority Change,
	/// which was not applied (503). The same request can be sent again.
	#[error("POLICY_BUSY")]
	PolicyBusy { retry_after: u64 },
	/// An Atomic Transaction committed while the work was in progress, or a
	/// newer input arrived during inference: the work starts again from fresh
	/// state (ADR 0153). Over HTTP it is a 503 with code `visibility_changed`.
	#[error(
		"an atomic transaction committed while this work was in progress; retrying from fresh state"
	)]
	StaleInference,
	#[error("semantic backend unavailable or invalid; inspect index status and retry")]
	SemanticUnavailable,
	/// See [`aidash_application::Error::ProviderUnbound`]. Tools see code
	/// `PROVIDER_UNAVAILABLE` and `retryable: false`.
	#[error(
		"PROVIDER_UNAVAILABLE: the Tenant has no Provider Credential bound for provider {provider}, so this Run cannot use it; this is not an access problem and retrying will not help"
	)]
	ProviderUnbound { provider: String },
	#[error("native memory is closed until its last write is reconciled; it reopens by itself")]
	MemoryClosed,
	#[error("journal_expired")]
	JournalExpired,
	#[error("{message}")]
	BudgetExhausted { stop: bool, message: String },
	#[error("{0}")]
	RemoteSemantic(crate::semantic::remote::Failure),
	#[error("{0}")]
	Context(aidash_domain::context::recovery::Failure),
	#[error("The Summary Allowance is exhausted")]
	SummaryExhausted(aidash_domain::context::recovery::SummaryBlock),
	#[error("every Decider Route is unavailable")]
	DeciderOutage,
	#[error("the provider reported that the request exceeded its context window")]
	ContextOverflow,
	#[error("The Enterprise Broker rejected the request body before sending it to the provider")]
	BrokerRequestBodyTooLarge,
	#[error("Kubernetes observations unavailable; check service account and API connectivity")]
	OrchestrationUnavailable,
	/// A call to an outside service failed (ADR 0196); see
	/// [`aidash_application::Error::Upstream`].
	#[error(transparent)]
	Upstream(Box<aidash_application::upstream::UpstreamFailure>),
	/// An invariant this process relies on broke.
	#[error("{0}")]
	Internal(String),
	/// Another transaction holds the Run row during an activation claim.
	#[error("Run row lock contended")]
	RunLockContended,
	#[error("{0} is busy during maintenance")]
	SweepBusy(&'static str),
	/// A local dependency this process needs is not available.
	#[error("{0}")]
	Unavailable(String),
	/// A Runner refusal with the call it answered (#1428): handled like
	/// [`Error::Upstream`], logged with its route, Task and generations.
	#[error(transparent)]
	Runner(Box<aidash_application::ports::capabilities::execution_pod::RunnerRefusal>),
	/// The configured Secret Store does not support MCP OAuth Connections.
	#[error("connection_unavailable")]
	ConnectionStoreUnavailable,
	#[error("{message}")]
	ToolNotDelivered {
		message: String,
		retry_after: Option<std::time::Duration>,
	},
	/// Another Node did not answer a check this call depends on (#751).
	#[error("Node {node} could not be reached to confirm this. Try again.")]
	NodeUnreachable { node: String, after_effect: bool },
	#[error("{message}")]
	ToolRetry {
		message: String,
		count: u32,
		retry_after: Option<std::time::Duration>,
	},
	#[error("OpenRouter returned {status}: {reason}")]
	ProviderRejected { status: u16, reason: String },
	#[error("{reason}")]
	ProviderInputTooLarge { status: u16, reason: String },
	/// A Plan Connection could not serve a call (ADR 0007); never retried.
	#[error("{0}")]
	Plan(#[from] aidash_domain::plan_connections::Failure),
	/// A streamed provider response stopped producing data. Retryable like a
	/// provider transport timeout.
	#[error("model provider stream stalled")]
	InferenceStalled,
	#[error("{0}")]
	Database(#[from] sqlx::Error),
	#[error("{0}")]
	Json(#[from] serde_json::Error),
	#[error("{0}")]
	Io(#[from] std::io::Error),
}

impl From<FrameworkError> for Error {
	fn from(error: FrameworkError) -> Self {
		// A transaction refused by its Visibility Epoch check (ADR 0153).
		if error.database_error().is_some_and(|error| {
			error.code() == Some(crate::database::visibility::VISIBILITY_CHANGED_CODE)
		}) {
			return Self::StaleInference;
		}
		if error
			.database_error()
			.is_some_and(|error| error.code() == Some(crate::database::lock_order::VIOLATION_CODE))
		{
			return Self::LockOrderViolation;
		}
		Self::Framework(error)
	}
}

impl Error {
	pub fn http_response(self) -> HttpResponse {
		let yielded = crate::apps::execution::models::event_records::yielded(&self);
		let unknown = self.has_database_code("08007");
		let committed = self.has_database_code("event_committed");
		let transaction_pending = matches!(&self, Self::TransactionPending)
			|| (!yielded
				&& !matches!(&self, Self::PlacementContention(_))
				&& self.has_database_code("55P03"));
		let pool_refusal = [
			crate::database::fair_share::FAIR_SHARE_CODE,
			crate::database::fair_share::POOL_BUSY_CODE,
			crate::database::limits::CONNECTIONS_EXHAUSTED_CODE,
		]
		.into_iter()
		.find(|code| self.has_database_code(code));
		let run_message_pending = self.has_database_code("A3301");
		let (status, message) = match &self {
			Self::Invalid(s)
				if matches!(
					s.as_str(),
					"tenant_configurator_administrator_required"
						| "tenant_configurator_remote_grant_forbidden"
				) || s.starts_with(
					aidash_domain::memory::promotion::EPISODE_PROMOTION_BLOCKED_PREFIX,
				) =>
			{
				(StatusCode::FORBIDDEN, s.clone())
			}
			Self::Invalid(s) => (StatusCode::BAD_REQUEST, s.clone()),
			Self::RecipientInputLimit(s) => (StatusCode::BAD_REQUEST, s.clone()),
			Self::ToolRetry { message, .. }
				if message == aidash_application::subnode_journal::SEQUENCE_CONFLICT =>
			{
				(StatusCode::SERVICE_UNAVAILABLE, message.clone())
			}
			Self::InvalidDocument(_) => (StatusCode::BAD_REQUEST, self.to_string()),
			Self::McpListing(failure) => {
				let status = match failure {
					ListFailure::ListingTimeout => StatusCode::GATEWAY_TIMEOUT,
					ListFailure::ListingTooLarge => StatusCode::BAD_GATEWAY,
					_ => StatusCode::BAD_REQUEST,
				};
				(status, self.to_string())
			}
			Self::ScratchSettings(refusal) => (StatusCode::BAD_REQUEST, refusal.to_string()),
			Self::ProjectionRetired(_) | Self::ExposureRetired(_) | Self::UnresolvedChildren => {
				(StatusCode::CONFLICT, self.to_string())
			}
			Self::Conflict(s) => {
				tracing::debug!(reason = s, "request conflicts with current state");
				(StatusCode::CONFLICT, s.clone())
			}
			Self::StaleTaskPodRead => (StatusCode::CONFLICT, self.to_string()),
			Self::TaskPodCapacityPending(pending) => (
				StatusCode::SERVICE_UNAVAILABLE,
				format!("TASK_POD_CAPACITY_PENDING: {}", pending.reason),
			),
			Self::QueueLimit | Self::ApprovalDecided { .. } => {
				(StatusCode::CONFLICT, self.to_string())
			}
			Self::Settling => (StatusCode::ACCEPTED, self.to_string()),
			Self::NotFound(s) => (StatusCode::NOT_FOUND, s.clone()),
			Self::TaskModel(_) => (StatusCode::UNPROCESSABLE_ENTITY, self.to_string()),
			Self::Unprocessable(s) => (StatusCode::UNPROCESSABLE_ENTITY, s.clone()),
			Self::Unauthorized | Self::CredentialUnauthorized(_) => {
				(StatusCode::UNAUTHORIZED, "unauthorized".into())
			}
			Self::Connection(cause) => (StatusCode::CONFLICT, cause.code().into()),
			Self::ScratchAccessDenied(_) => (StatusCode::FORBIDDEN, self.to_string()),
			Self::ForbiddenBecause(_)
			| Self::CredentialForbidden(_)
			| Self::AuthorityRefused(_)
			| Self::RunHidden(_)
			| Self::AccountSuspended { .. } => (StatusCode::FORBIDDEN, "forbidden".into()),
			Self::ResumeBlocked(block) => (StatusCode::CONFLICT, block.to_string()),
			Self::RemoteExecutionRefused(reason) => (StatusCode::FORBIDDEN, reason.to_string()),
			Self::Refused(code) => (StatusCode::PAYMENT_REQUIRED, code.clone()),
			Self::ToolRefused(refusal) => (
				StatusCode::BAD_REQUEST,
				match refusal.pod_fault() {
					// A person who reads the Layer learns who discarded it and when (#1402).
					Some(
						fault @ aidash_domain::capabilities::faults::PodFault::TaskLayerDiscarded {
							..
						},
					) => fault.to_string(),
					_ => self.to_string(),
				},
			),
			Self::ConductorWaitDenied(denial) => (StatusCode::CONFLICT, denial.message()),
			Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, self.to_string()),
			Self::TenantDeleted => (StatusCode::GONE, self.to_string()),
			Self::NodeLimitReached => (StatusCode::FORBIDDEN, self.to_string()),
			Self::FederationDisabled => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
			Self::TenantCreation(refusal) => (
				match refusal {
					CreationRefusal::HourlyLimit { .. } => StatusCode::TOO_MANY_REQUESTS,
					CreationRefusal::NotAllowed | CreationRefusal::TotalLimit => {
						StatusCode::FORBIDDEN
					}
				},
				self.to_string(),
			),
			Self::ProviderThrottle(throttle) => (
				StatusCode::from_u16(throttle.status).unwrap_or(StatusCode::TOO_MANY_REQUESTS),
				self.to_string(),
			),
			Self::OutsideTransaction(work) => {
				tracing::error!(
					?work,
					"Scratch Space work that must run outside its transaction reached a response"
				);
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"operation failed; see server logs".into(),
				)
			}
			Self::DependencyWait(_)
			| Self::MediaDecoderBusy
			| Self::PodOutage(_)
			| Self::McpSessionMemoryShort(_) => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
			Self::MediaDecodeTimeout | Self::RunnerTimeout(_) | Self::ReadTimeout(_) => {
				(StatusCode::GATEWAY_TIMEOUT, self.to_string())
			}
			Self::IdentityStatusUnavailable
			| Self::OAuthClientSecretsUnavailable
			| Self::MediaRouteUnavailable { .. } => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
			Self::PlacementContention(_)
			| Self::TransactionPending
			| Self::ConnectionStoreUnavailable
			| Self::SemanticUnavailable
			| Self::MemoryClosed
			| Self::OrchestrationUnavailable => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
			Self::JournalExpired => (StatusCode::GONE, self.to_string()),
			Self::ProviderUnbound { .. } => (StatusCode::CONFLICT, self.to_string()),
			Self::BudgetExhausted { .. } => (StatusCode::PAYMENT_REQUIRED, self.to_string()),
			Self::RemoteSemantic(reason) => (
				if reason.transient() || matches!(reason, crate::semantic::remote::Failure::Pending)
				{
					StatusCode::SERVICE_UNAVAILABLE
				} else {
					StatusCode::CONFLICT
				},
				self.to_string(),
			),
			Self::StaleInference => (
				StatusCode::SERVICE_UNAVAILABLE,
				format!(
					"{}: {self}",
					crate::database::visibility::VISIBILITY_CHANGED_CODE
				),
			),
			Self::Context(_) | Self::SummaryExhausted(_) => {
				(StatusCode::CONFLICT, self.to_string())
			}
			Self::DeciderOutage | Self::NodeUnreachable { .. } => {
				(StatusCode::SERVICE_UNAVAILABLE, self.to_string())
			}
			Self::BrokerRequestBodyTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, self.to_string()),
			Self::ContextOverflow => (
				StatusCode::BAD_REQUEST,
				"the request exceeded the model context window".into(),
			),
			Self::ProviderRejected { status, .. } | Self::ProviderInputTooLarge { status, .. } => (
				StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY),
				self.to_string(),
			),
			Self::Plan(failure) => {
				use aidash_domain::plan_connections::Failure;
				(
					match failure {
						Failure::UsageLimit => StatusCode::TOO_MANY_REQUESTS,
						Failure::Unsupported(_) => StatusCode::BAD_REQUEST,
						Failure::Misconfigured => StatusCode::BAD_GATEWAY,
						Failure::Unavailable(_)
						| Failure::NotConnected
						| Failure::NotAdmitted
						| Failure::NeedsReconnection
						| Failure::Ineligible
						| Failure::Restricted => StatusCode::CONFLICT,
					},
					self.to_string(),
				)
			}
			Self::Framework(FrameworkError::ParamValidation(context))
				if matches!(
					context.param_type,
					reinhardt::core::exception::ParamType::Json
				) =>
			{
				let status = if context.field_name.as_deref() == Some("Content-Type") {
					StatusCode::UNSUPPORTED_MEDIA_TYPE
				} else {
					StatusCode::BAD_REQUEST
				};
				(status, "invalid JSON request".into())
			}
			_ if run_message_pending => {
				(StatusCode::CONFLICT, "run messages await inference".into())
			}
            _ if unknown => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Commit outcome unknown. Reload the current state before submitting another change.".into(),
            ),
            _ if committed => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The event committed but its receipt could not be read. Reload the current state.".into(),
            ),
            _ if yielded => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Event publication busy. The change rolled back.".into(),
            ),
			_ if transaction_pending => (
				StatusCode::SERVICE_UNAVAILABLE,
				"atomic transaction visibility pending; retry after recovery".into(),
			),
			Self::PolicyBusy { .. } => (StatusCode::SERVICE_UNAVAILABLE, "POLICY_BUSY".into()),
			Self::Framework(error) if pool_refusal.is_some() => (
				StatusCode::SERVICE_UNAVAILABLE,
				error
					.database_error()
					.expect("coded database error")
					.message()
					.to_owned(),
			),
			_ if self.is_transient_database() => {
				tracing::warn!(error = %self, "request failed on a temporary database error");
				(
					StatusCode::SERVICE_UNAVAILABLE,
					"database temporarily unavailable; retry".into(),
				)
			}
			Self::Unavailable(_) => {
				tracing::warn!(error = %self, "request failed on an unavailable local dependency");
				(
					StatusCode::SERVICE_UNAVAILABLE,
					"service temporarily unavailable; retry".into(),
				)
			}
			_ if self.is_task_graph_cycle() => (
				StatusCode::BAD_REQUEST,
				"Task parents and dependencies must not form a cycle.".into(),
			),
			Self::Framework(error) if error.database_error().is_some() => {
				tracing::error!(error = %error, "request failed");
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"operation failed; see server logs".into(),
				)
			}
			Self::Framework(error) if error.status_code() < 500 => {
				tracing::debug!(error = %error, "request rejected by framework");
				(
					StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::BAD_REQUEST),
					"invalid request".into(),
				)
			}
			Self::Upstream(failure) => {
				tracing::error!(
					error = %failure,
					service = %failure.service,
					operation = failure.operation,
					"request failed"
				);
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"operation failed; see server logs".into(),
				)
			}
			Self::Runner(refusal) => {
				tracing::error!(error = %refusal, call = ?refusal.call, "request failed");
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"operation failed; see server logs".into(),
				)
			}
			_ => {
				tracing::error!(error = %self, "request failed");
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"operation failed; see server logs".into(),
				)
			}
		};
		let mut envelope = match &self {
			Self::Plan(aidash_domain::plan_connections::Failure::Unavailable(reason)) => {
				json!({"error": message, "code": reason})
			}
			Self::JournalExpired => json!({"error": message, "code": "journal_expired"}),
			Self::MediaDecoderBusy => json!({"error": message, "code": "media_decoder_busy"}),
			Self::MediaDecodeTimeout => json!({"error": message, "code": "media_decode_timeout"}),
			Self::ReadTimeout(_) => json!({"error": message, "code": "read_timeout"}),
			Self::PodOutage(outage) => json!({"error":message,"code":outage.code.to_string()}),
			Self::RunnerTimeout(_) => {
				json!({"error": message, "code": aidash_application::ports::capabilities::execution_pod::RunnerTimeout::CODE})
			}
			Self::McpListing(failure) => json!({"error": message, "code": failure.code()}),
			Self::ToolRefused(refusal) => {
				use aidash_domain::agent_result::Explain as _;
				let mut body = json!({
					"error": message,
					"code": refusal.explain().code().as_str(),
					"tool_refusal": true,
				});
				if let aidash_domain::tool::ReceiptRefusal::Coordination(
					aidash_domain::coordination::Refusal::Task(task_refusal),
				) = refusal.as_ref()
					&& let Some(wire) =
						aidash_domain::federation::execution::RemoteDelegationRefusal::from_task_refusal(
							task_refusal,
						)
				{
					body["delegation_refusal"] =
						serde_json::to_value(wire).expect("delegation refusal serializes");
				}
				body
			}
			Self::McpSessionMemoryShort(_) => {
				json!({"error": message, "code": aidash_application::ports::tools::McpSessionMemoryShort::CODE})
			}
			Self::ScratchSettings(refusal) => {
				use crate::apps::workspaces::serializers::scratch::ScratchSettingsError;
				json!(ScratchSettingsError::new(&message, refusal))
			}
			Self::Invalid(s)
				if s.starts_with(
					aidash_domain::memory::promotion::EPISODE_PROMOTION_BLOCKED_PREFIX,
				) =>
			{
				let blocked_reasons: Vec<&str> = s
					.strip_prefix(
						aidash_domain::memory::promotion::EPISODE_PROMOTION_BLOCKED_PREFIX,
					)
					.unwrap_or("")
					.split(',')
					.filter(|part| !part.is_empty())
					.collect();
				json!({
					"error": s,
					"code": "episode_promotion_blocked",
					"blocked_reasons": blocked_reasons,
				})
			}
			Self::Invalid(s)
				if matches!(
					s.as_str(),
					"tenant_configurator_administrator_required"
						| "tenant_configurator_remote_grant_forbidden"
				) =>
			{
				json!({"error":s,"code":s})
			}
			Self::TaskModel(reason) => {
				let mut value = json!(reason);
				value["error"] = json!(message);
				value
			}
			Self::ProjectionRetired(_) => json!({"error": message, "code": "projection_retired"}),
			Self::ExposureRetired(_) => json!({"error": message, "code": "exposure_retired"}),
			Self::UnresolvedChildren => json!({"error": message, "code": "unresolved_children"}),
			Self::StaleInference => json!({
				"error": message,
				"code": crate::database::visibility::VISIBILITY_CHANGED_CODE,
			}),
			Self::NodeUnreachable { node, after_effect } => {
				json!({"error": message, "code": "node_unreachable", "node": node, "after_effect": after_effect})
			}
			Self::ApprovalDecided {
				decided_by,
				outcome,
			} => json!({
				"error": message,
				"code": "approval_already_decided",
				"decided_by": decided_by,
				"outcome": outcome,
			}),
			Self::InvalidDocument(violations) => {
				json!({"error": message, "violations": violations})
			}
			_ if unknown => json!({"error":message,"code":"commit_outcome_unknown"}),
			_ if committed => json!({"error":message,"code":"event_committed"}),
			_ if yielded => json!({"error":message,"code":"event_publication_busy"}),
			_ if pool_refusal.is_some() => json!({"error": message, "code": pool_refusal}),
			_ => json!({"error": message}),
		};
		if let Self::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::ReceiverRefused(reason),
		) = &self
		{
			envelope = serde_json::to_value(reason).expect("execution refusal serializes");
			envelope["error"] = json!(message);
		}
		match &self {
			Self::CredentialUnauthorized(reason) | Self::CredentialForbidden(reason) => {
				envelope["reason"] = json!(reason.as_str())
			}
			Self::AccountSuspended { .. } => envelope["reason"] = json!("account_suspended"),
			_ => {}
		}
		if let Self::RunHidden(block) | Self::ResumeBlocked(block) = &self {
			envelope["run_reads"] = json!(block);
		}
		let mut response = HttpResponse::new(status)
			.with_body(serde_json::to_vec(&envelope).expect("error envelope serializes"))
			.with_header("Content-Type", "application/json");
		if let Self::RemoteExecutionRefused(reason) = &self
			&& let Ok(value) = HeaderValue::from_str(&reason.header())
		{
			response.headers.insert("x-aidash-execution-refusal", value);
		}
		if transaction_pending {
			response.headers.insert(
				"x-aidash-transaction-pending",
				HeaderValue::from_static("1"),
			);
		}
		if run_message_pending {
			response.headers.insert(
				"x-aidash-run-message-pending",
				HeaderValue::from_static("1"),
			);
		}
		if let Self::TenantCreation(CreationRefusal::HourlyLimit {
			retry_after_seconds,
		}) = &self
		{
			response
				.headers
				.insert(RETRY_AFTER, HeaderValue::from(*retry_after_seconds));
		} else if let Self::PolicyBusy { retry_after } = &self {
			response
				.headers
				.insert(RETRY_AFTER, HeaderValue::from(*retry_after));
			// A peer's client keeps no body of a refusal.
			response
				.headers
				.insert("x-aidash-policy-busy", HeaderValue::from(*retry_after));
		} else if status == StatusCode::SERVICE_UNAVAILABLE
			|| status == StatusCode::TOO_MANY_REQUESTS
		{
			response
				.headers
				.insert(RETRY_AFTER, HeaderValue::from_static("1"));
		}
		if let Self::RemoteSemantic(reason) = self
			&& let Some(code) = serde_json::to_value(reason)
				.ok()
				.and_then(|v| v.as_str().map(str::to_owned))
			&& let Ok(value) = http::HeaderValue::from_str(&code)
		{
			if reason.compatible() != reason {
				response.headers.insert("x-aidash-semantic-cause", value);
				// Established peers read the compatible reason. An index that needs
				// repair keeps the outage's `unavailable`; every older cause keeps
				// the `context_budget` it has always been sent as.
				response.headers.insert(
					"x-aidash-semantic-reason",
					HeaderValue::from_static(
						if reason == crate::semantic::remote::Failure::IndexRepair {
							"unavailable"
						} else {
							"context_budget"
						},
					),
				);
			} else {
				response.headers.insert("x-aidash-semantic-reason", value);
			}
		}

		response
	}
}

impl Error {
	pub fn has_database_code(&self, expected: &str) -> bool {
		match self {
			Self::PlacementContention(busy) => std::error::Error::source(busy)
				.and_then(|source| source.downcast_ref::<Self>())
				.is_some_and(|source| source.has_database_code(expected)),
			Self::Database(error) => error
				.as_database_error()
				.is_some_and(|error| error.code().as_deref() == Some(expected)),
			Self::Framework(error) => error
				.database_error()
				.is_some_and(|error| error.code() == Some(expected)),
			_ => false,
		}
	}

	// The deferred Task graph checks can reject a proposed edge at commit.
	// Keep the underlying constraint intact until the HTTP response is built.
	fn is_task_graph_cycle(&self) -> bool {
		if !self.has_database_code("23514") {
			return false;
		}
		let constraint = match self {
			Self::Database(error) => error.as_database_error().and_then(|db| db.constraint()),
			Self::Framework(error) => error.database_error().and_then(|db| db.constraint()),
			_ => return false,
		};
		matches!(
			constraint,
			Some("tasks_parent_cycle" | "tasks_dependency_cycle")
		)
	}

	/// Whether this came from the database at all, temporary or not. Callers
	/// that otherwise redact or flatten an error keep these typed (#787).
	pub(crate) fn is_database(&self) -> bool {
		match self {
			Self::Database(_) | Self::PlacementContention(_) => true,
			Self::Framework(error) => error.database_error().is_some(),
			_ => false,
		}
	}

	pub(crate) fn is_transient_database(&self) -> bool {
		// Transaction resolution unknown is in the connection class, but
		// the application must reconcile the original receipt before retry.
		if self.has_database_code("08007") {
			return false;
		}
		fn retryable_code(code: &str) -> bool {
			code.starts_with("08")
				|| matches!(
					code,
					"40001"
						| "40P01" | "53300"
						| "55P03" | "57014"
						| "57P01" | "57P02"
						| "57P03" | "A3301"
				)
		}
		match self {
			Self::SweepBusy(_) | Self::PlacementContention(_) => true,
			Self::Database(
				sqlx::Error::PoolTimedOut
				| sqlx::Error::Io(_)
				| sqlx::Error::Tls(_)
				| sqlx::Error::Protocol(_),
			) => true,
			Self::Database(sqlx::Error::Database(error)) => {
				error.code().is_some_and(|code| retryable_code(&code))
			}
			Self::Framework(error) => error.database_error().is_some_and(|error| {
				matches!(
					error.kind(),
					DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
				) || error.code().is_some_and(retryable_code)
					|| (error.code() == Some(crate::database::limits::UNCONFIRMED_ROLLBACK_CODE)
						&& std::error::Error::source(error).is_some_and(|source| {
							if let Some(crate_error) = source.downcast_ref::<Self>() {
								crate_error.is_transient_database()
							} else if let Some(framework) =
								source.downcast_ref::<reinhardt::core::exception::Error>()
							{
								framework.database_error().is_some_and(|db| {
									matches!(
										db.kind(),
										DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
									) || db.code().is_some_and(retryable_code)
								})
							} else {
								false
							}
						}))
			}),
			_ => false,
		}
	}

	/// Connection failures can start a hold on lease recoveries (ADR 0123).
	/// A pool acquisition timeout alone can also occur on a healthy database.
	pub(crate) fn is_database_unreachable(&self) -> bool {
		fn connection_code(code: &str) -> bool {
			code.len() == 5 && (code.starts_with("08") || code.starts_with("57P0"))
		}
		fn connection_error(error: &sqlx::Error) -> bool {
			match error {
				sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => true,
				sqlx::Error::Database(error) => {
					error.code().is_some_and(|code| connection_code(&code))
				}
				_ => false,
			}
		}
		/// A failed acquisition wraps the driver's error more than once.
		fn driver_error<'a>(
			error: &'a (dyn std::error::Error + 'static),
		) -> Option<&'a sqlx::Error> {
			std::iter::successors(error.source(), |source| source.source())
				.find_map(|source| source.downcast_ref())
		}
		match self {
			Self::Database(error) => connection_error(error),
			Self::Framework(framework) => framework.database_error().is_some_and(|error| {
				error.code().is_some_and(connection_code)
					|| driver_error(error)
						.or_else(|| driver_error(framework))
						.map_or_else(
							|| error.kind() == DatabaseErrorKind::Connection,
							connection_error,
						)
			}),
			_ => false,
		}
	}
}

#[cfg(test)]
#[path = "apps/execution/tests/errors.rs"]
mod tests;

impl From<reqwest::Error> for Error {
	fn from(e: reqwest::Error) -> Self {
		// URLs can contain credentials; provider response bodies are never exposed.
		// A URL can carry credentials; the source keeps none.
		Self::upstream(
			aidash_application::upstream::Service::Web,
			"send HTTP request",
			e.without_url(),
		)
	}
}

/// Nothing ran, so the harness answers the call as `rejected`.
impl From<aidash_domain::capabilities::faults::PodFault> for Error {
	fn from(fault: aidash_domain::capabilities::faults::PodFault) -> Self {
		Self::ToolRefused(Box::new(fault.refusal()))
	}
}

impl From<aidash_domain::Error> for Error {
	fn from(error: aidash_domain::Error) -> Self {
		match error {
			aidash_domain::Error::ExposureRetired(reason) => Self::ExposureRetired(reason),
			aidash_domain::Error::Invalid(message) => Self::Invalid(message),
			aidash_domain::Error::ScratchSettings(refusal) => Self::ScratchSettings(refusal),
			aidash_domain::Error::Conflict(message) => Self::Conflict(message),
			error @ aidash_domain::Error::UnsupportedState(_) => Self::Conflict(error.to_string()),
			aidash_domain::Error::ForbiddenBecause(reason) => Self::ForbiddenBecause(reason),
			aidash_domain::Error::ToolRefused(refusal) => Self::ToolRefused(refusal),
		}
	}
}

impl From<aidash_application::Error> for Error {
	fn from(error: aidash_application::Error) -> Self {
		use aidash_application::Error as ApplicationError;
		match error {
			ApplicationError::Connection(cause) => Self::Connection(cause),
			ApplicationError::Domain(error) => error.into(),
			ApplicationError::Json(error) => Self::Json(error),
			ApplicationError::Invalid(message) => Self::Invalid(message),
			ApplicationError::InvalidDocument(violations) => Self::InvalidDocument(violations),
			ApplicationError::Conflict(message) => Self::Conflict(message),
			ApplicationError::UnresolvedChildren => Self::UnresolvedChildren,
			ApplicationError::StaleTaskPodRead => Self::StaleTaskPodRead,
			ApplicationError::RecipientInputLimit(message) => Self::RecipientInputLimit(message),
			ApplicationError::TaskPodCapacityPending(pending) => {
				Self::TaskPodCapacityPending(pending)
			}
			ApplicationError::QueueLimit => Self::QueueLimit,
			ApplicationError::Settling => Self::Settling,
			ApplicationError::ApprovalDecided {
				decided_by,
				outcome,
			} => Self::ApprovalDecided {
				decided_by,
				outcome,
			},
			ApplicationError::NotFound(message) => Self::NotFound(message),
			ApplicationError::TaskModel(reason) => Self::TaskModel(reason),
			ApplicationError::Unprocessable(message) => Self::Unprocessable(message),
			ApplicationError::FederationDisabled => Self::FederationDisabled,
			ApplicationError::Refused(code) => Self::Refused(code),
			ApplicationError::ToolRefused(refusal) => Self::ToolRefused(refusal),
			ApplicationError::ConductorWaitDenied(denial) => Self::ConductorWaitDenied(denial),
			ApplicationError::Unauthorized => Self::Unauthorized,
			ApplicationError::ForbiddenBecause(reason) => Self::ForbiddenBecause(reason),
			ApplicationError::ScratchAccessDenied(check) => Self::ScratchAccessDenied(check),
			ApplicationError::IdentityDisabled => {
				Self::CredentialForbidden(CredentialReason::IdentityDisabled)
			}
			ApplicationError::AuthorityRefused(refusal) => Self::AuthorityRefused(refusal),
			ApplicationError::ResumeBlocked(block) => Self::ResumeBlocked(block),
			ApplicationError::RunHidden(block) => Self::RunHidden(block),
			ApplicationError::RemoteExecutionRefused(reason) => {
				Self::RemoteExecutionRefused(reason)
			}
			ApplicationError::Upstream(failure) => Self::Upstream(failure),
			ApplicationError::Internal(message) => Self::Internal(message),
			ApplicationError::Unavailable(message) => Self::Unavailable(message),
			ApplicationError::Runner(refusal) => Self::Runner(refusal),
			ApplicationError::ConnectionStoreUnavailable => Self::ConnectionStoreUnavailable,
			ApplicationError::ToolNotDelivered {
				message,
				retry_after,
			} => Self::ToolNotDelivered {
				message,
				retry_after,
			},
			ApplicationError::NodeUnreachable { node, after_effect } => {
				Self::NodeUnreachable { node, after_effect }
			}
			error @ ApplicationError::ToolServiceStatus { .. } => Self::upstream(
				aidash_application::upstream::Service::Mcp,
				"call tool",
				error,
			),
			ApplicationError::ToolRetry {
				message,
				count,
				retry_after,
			} => Self::ToolRetry {
				message,
				count,
				retry_after,
			},
			ApplicationError::MediaRouteUnavailable { model, candidates } => {
				Self::MediaRouteUnavailable { model, candidates }
			}
			error @ ApplicationError::DataProtectionRoute { .. } => {
				Self::Invalid(error.to_string())
			}
			error @ ApplicationError::ProviderRouteUnavailable { .. } => {
				Self::Invalid(error.to_string())
			}
			ApplicationError::OrchestrationUnavailable => Self::OrchestrationUnavailable,
			ApplicationError::RemoteSemantic(reason) => Self::RemoteSemantic(reason),
			ApplicationError::Context(reason) | ApplicationError::TerminalResponse(reason, _) => {
				Self::Context(reason)
			}
			ApplicationError::SummaryExhausted(block) => Self::SummaryExhausted(block),
			ApplicationError::BrokerRequestBodyTooLarge => Self::BrokerRequestBodyTooLarge,
			ApplicationError::ContextOverflow => Self::ContextOverflow,
			ApplicationError::ProviderInputTooLarge { status, reason } => {
				Self::ProviderInputTooLarge { status, reason }
			}
			ApplicationError::DeciderOutage => Self::DeciderOutage,
			ApplicationError::ProjectionRetired(reason) => Self::ProjectionRetired(reason),
			ApplicationError::ExposureRetired(reason) => Self::ExposureRetired(reason),
			ApplicationError::SemanticUnavailable => Self::SemanticUnavailable,
			ApplicationError::ProviderUnbound { provider } => Self::ProviderUnbound { provider },
			ApplicationError::JournalExpired => Self::JournalExpired,
			ApplicationError::MemoryClosed => Self::MemoryClosed,
			ApplicationError::BudgetExhausted { stop, message } => {
				Self::BudgetExhausted { stop, message }
			}
			ApplicationError::IdentityStatusUnavailable => Self::IdentityStatusUnavailable,
			ApplicationError::AccountSuspended { epoch } => Self::AccountSuspended { epoch },
			ApplicationError::OAuthClientSecretsUnavailable => Self::OAuthClientSecretsUnavailable,
			ApplicationError::ProviderRejected { status, reason } => {
				Self::ProviderRejected { status, reason }
			}
			ApplicationError::Plan(failure) => Self::Plan(failure),
			ApplicationError::InferenceStalled => Self::InferenceStalled,
			ApplicationError::TransactionPending => Self::TransactionPending,
			ApplicationError::VisibilityChanged => Self::StaleInference,
			ApplicationError::PolicyBusy { retry_after } => Self::PolicyBusy { retry_after },
			ApplicationError::RunLockContended => Self::RunLockContended,
			ApplicationError::ActivationObligationBusy => Self::SweepBusy("Activation obligation"),
			// The broker fault keeps its generic Deployment Administrator message and correlation.
			error @ (ApplicationError::BrokerUnavailable { .. }
			| ApplicationError::BrokerRejected { .. }) => Self::upstream(
				aidash_application::upstream::Service::Broker,
				"serve Tenant Secret",
				error,
			),
			ApplicationError::Port(error)
				if error.is::<aidash_application::recovery::ProviderBackoff>() =>
			{
				let backoff = error
					.downcast::<aidash_application::recovery::ProviderBackoff>()
					.expect("checked ProviderBackoff type");
				Self::ProviderRejected {
					status: backoff.status,
					reason: "Provider requested a delayed retry".into(),
				}
			}
			ApplicationError::Port(error)
				if error.is::<aidash_application::recovery::ProviderThrottle>() =>
			{
				Self::ProviderThrottle(*error.downcast().expect("checked ProviderThrottle type"))
			}
			ApplicationError::Port(error)
				if error.is::<aidash_application::recovery::ProviderAdmissionWait>() =>
			{
				let wait = error
					.downcast::<aidash_application::recovery::ProviderAdmissionWait>()
					.expect("checked ProviderAdmissionWait type");
				Self::DependencyWait(Box::new(wait.0))
			}
			ApplicationError::Port(error)
				if error.is::<aidash_application::recovery::DependencyWait>() =>
			{
				Self::DependencyWait(error.downcast().expect("checked DependencyWait type"))
			}
			ApplicationError::Port(error)
				if error
					.is::<aidash_application::ports::capabilities::execution_pod::PodOutage>() =>
			{
				Self::PodOutage(*error.downcast().expect("checked PodOutage type"))
			}
			ApplicationError::Port(error) if error.is::<HandedBack>() => {
				Self::OutsideTransaction(*error.downcast().expect("checked HandedBack type"))
			}
			ApplicationError::Port(error)
				if error
					.is::<aidash_application::ports::capabilities::execution_pod::RunnerTimeout>(
					) =>
			{
				Self::RunnerTimeout(*error.downcast().expect("checked RunnerTimeout type"))
			}
			ApplicationError::Port(error)
				if error.is::<aidash_application::ports::tools::McpSessionMemoryShort>() =>
			{
				Self::McpSessionMemoryShort(
					*error
						.downcast()
						.expect("checked McpSessionMemoryShort type"),
				)
			}
			ApplicationError::Port(error)
				if matches!(
					error.downcast_ref::<aidash_application::ports::tools::ListFailure>(),
					Some(
						aidash_application::ports::tools::ListFailure::ListingTooLarge
							| aidash_application::ports::tools::ListFailure::ListingTimeout
					)
				) =>
			{
				Self::McpListing(*error.downcast().expect("checked ListFailure type"))
			}
			ApplicationError::TemporaryDatabase(error)
				if error.is::<aidash_application::PlacementContention>() =>
			{
				Self::PlacementContention(*error.downcast().expect("checked placement contention"))
			}
			ApplicationError::Port(error) | ApplicationError::TemporaryDatabase(error) => {
				match error.downcast::<Self>() {
					Ok(error) => *error,
					Err(error) => Self::Unavailable(error.to_string()),
				}
			}
		}
	}
}

/// A Runner refusal stays typed; a transport failure keeps its own error.
impl From<aidash_application::ports::capabilities::execution_pod::ExecutionPodError> for Error {
	fn from(
		error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError,
	) -> Self {
		aidash_application::Error::from(error).into()
	}
}

impl Error {
	/// [`Error::ForbiddenBecause`]. Refusals that callers see differently,
	/// such as [`Error::CredentialForbidden`], are not included.
	pub fn is_forbidden(&self) -> bool {
		matches!(self, Self::ForbiddenBecause(_))
	}

	pub fn forbidden_reason(&self) -> Option<aidash_domain::ForbiddenReason> {
		match self {
			Self::ForbiddenBecause(reason) => Some(*reason),
			_ => None,
		}
	}

	/// What this error says, for a receipt or record that carries it. `to_string` leaves out
	/// the quotes of a typed refusal and the reason of an authority one.
	pub(crate) fn words(&self) -> String {
		match self {
			Self::ToolRefused(refusal) => refusal.words(),
			Self::ForbiddenBecause(reason) => aidash_domain::agent_result::Explain::explain(reason)
				.message()
				.to_string(),
			_ => self.to_string(),
		}
	}

	/// An outside call failed, a Runner refused, or a local failure occurred
	/// that callers retrying outside failures treat the same way (ADR 0196).
	pub(crate) fn is_external(&self) -> bool {
		matches!(
			self,
			Self::Upstream(_)
				| Self::Internal(_)
				| Self::Unavailable(_)
				| Self::RunLockContended
				| Self::Runner(_)
		)
	}

	/// The text of a failure that was once `External(String)`; see
	/// [`aidash_application::Error::flattened_text`].
	pub(crate) fn flattened_text(&self) -> Option<String> {
		match self {
			Self::Upstream(failure) => Some(failure.to_string()),
			Self::Internal(message) | Self::Unavailable(message) => Some(message.clone()),
			Self::RunLockContended => Some(self.to_string()),
			_ => None,
		}
	}

	/// A failed call to an outside service, keeping its source (ADR 0196).
	pub(crate) fn upstream(
		service: aidash_application::upstream::Service,
		operation: &'static str,
		source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
	) -> Self {
		Self::Upstream(Box::new(
			aidash_application::upstream::UpstreamFailure::new(service, operation, source),
		))
	}

	/// What makes two failures "the same" for repeated-warning suppression.
	pub(crate) fn repeat_key(&self) -> String {
		match self {
			Self::Runner(refusal) => refusal.repeat_key(),
			error => error.to_string().chars().take(160).collect(),
		}
	}
}

/// Preserve database codes and domain-specific recovery errors across ports.
impl From<Error> for aidash_application::Error {
	fn from(error: Error) -> Self {
		match error {
			Error::Connection(cause) => Self::Connection(cause),
			Error::Invalid(message) => Self::Invalid(message),
			Error::InvalidDocument(violations) => Self::InvalidDocument(violations),
			Error::ScratchSettings(refusal) => {
				aidash_domain::Error::ScratchSettings(refusal).into()
			}
			Error::Conflict(message) => Self::Conflict(message),
			Error::UnresolvedChildren => Self::UnresolvedChildren,
			Error::StaleTaskPodRead => Self::StaleTaskPodRead,
			Error::RecipientInputLimit(message) => Self::RecipientInputLimit(message),
			Error::QueueLimit => Self::QueueLimit,
			Error::Settling => Self::Settling,
			Error::TaskPodCapacityPending(pending) => Self::TaskPodCapacityPending(pending),
			Error::PlacementContention(busy) => busy.into(),
			Error::ApprovalDecided {
				decided_by,
				outcome,
			} => Self::ApprovalDecided {
				decided_by,
				outcome,
			},
			Error::NotFound(message) => Self::NotFound(message),
			Error::TaskModel(reason) => Self::TaskModel(reason),
			Error::Unprocessable(message) => Self::Unprocessable(message),
			Error::FederationDisabled => Self::FederationDisabled,
			Error::ForbiddenBecause(reason) => Self::ForbiddenBecause(reason),
			Error::ScratchAccessDenied(check) => Self::ScratchAccessDenied(check),
			// The reason is for the HTTP caller; work refused by a credential pauses
			// like any other refused authority (ADR 0131).
			Error::CredentialForbidden(_) => {
				Self::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
			}
			Error::CredentialUnauthorized(_) => Self::Unauthorized,
			// Work stopped by a Tenant Deletion pauses like any refused authority. The note
			// names the check where it reaches the application, so every source of the error
			// (the Tenant's policy lock, its deletion record) is covered at once.
			Error::TenantDeleted => {
				aidash_application::authorization::refusal_note::set(
					aidash_application::authorization::refusal_note::Note::new(
						aidash_domain::tool::RefusalCheck::TenantDeletion,
						None,
					),
				);
				Self::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
			}
			Error::AuthorityRefused(refusal) => Self::AuthorityRefused(refusal),
			Error::ResumeBlocked(block) => Self::ResumeBlocked(block),
			Error::RunHidden(block) => Self::RunHidden(block),
			Error::RemoteExecutionRefused(reason) => Self::RemoteExecutionRefused(reason),
			Error::Refused(code) => Self::Refused(code),
			Error::ToolRefused(refusal) => Self::ToolRefused(refusal),
			Error::ConductorWaitDenied(denial) => Self::ConductorWaitDenied(denial),
			Error::Unauthorized => Self::Unauthorized,
			Error::Upstream(failure) => Self::Upstream(failure),
			Error::Internal(message) => Self::Internal(message),
			Error::Unavailable(message) => Self::Unavailable(message),
			Error::RunLockContended => Self::RunLockContended,
			Error::Runner(refusal) => Self::Runner(refusal),
			Error::ProviderThrottle(error) => Self::Port(Box::new(error)),
			Error::DependencyWait(error) => Self::Port(error),
			Error::PodOutage(error) => Self::Port(Box::new(error)),
			Error::OutsideTransaction(work) => Self::Port(Box::new(work)),
			Error::RunnerTimeout(error) => Self::Port(Box::new(error)),
			Error::ReadTimeout(message) => Self::Unavailable(message),
			Error::McpListing(error) => error.into(),
			Error::McpSessionMemoryShort(error) => Self::Port(Box::new(error)),
			Error::Json(error) => Self::Json(error),
			Error::RemoteSemantic(reason) => Self::RemoteSemantic(reason),
			Error::Context(reason) => Self::Context(reason),
			Error::SummaryExhausted(block) => Self::SummaryExhausted(block),
			Error::DeciderOutage => Self::DeciderOutage,
			Error::BrokerRequestBodyTooLarge => Self::BrokerRequestBodyTooLarge,
			Error::ContextOverflow => Self::ContextOverflow,
			Error::ProviderInputTooLarge { status, reason } => {
				Self::ProviderInputTooLarge { status, reason }
			}
			Error::ProjectionRetired(reason) => Self::ProjectionRetired(reason),
			Error::ExposureRetired(reason) => Self::ExposureRetired(reason),
			Error::MediaRouteUnavailable { model, candidates } => {
				Self::MediaRouteUnavailable { model, candidates }
			}
			Error::SemanticUnavailable => Self::SemanticUnavailable,
			Error::OrchestrationUnavailable => Self::OrchestrationUnavailable,
			Error::OAuthClientSecretsUnavailable => Self::OAuthClientSecretsUnavailable,
			Error::ProviderUnbound { provider } => Self::ProviderUnbound { provider },
			// A step's error passes through here when its authority ends, and its
			// settlement names the Provider only while the refusal keeps its type.
			Error::ProviderRejected { status, reason } => Self::ProviderRejected { status, reason },
			Error::JournalExpired => Self::JournalExpired,
			Error::MemoryClosed => Self::MemoryClosed,
			Error::BudgetExhausted { stop, message } => Self::BudgetExhausted { stop, message },
			Error::IdentityStatusUnavailable => Self::IdentityStatusUnavailable,
			Error::AccountSuspended { epoch } => Self::AccountSuspended { epoch },
			Error::ConnectionStoreUnavailable => Self::ConnectionStoreUnavailable,
			Error::TransactionPending => Self::TransactionPending,
			Error::StaleInference => Self::VisibilityChanged,
			Error::PolicyBusy { retry_after } => Self::PolicyBusy { retry_after },
			Error::InferenceStalled => Self::InferenceStalled,
			Error::ToolNotDelivered {
				message,
				retry_after,
			} => Self::ToolNotDelivered {
				message,
				retry_after,
			},
			Error::NodeUnreachable { node, after_effect } => {
				Self::NodeUnreachable { node, after_effect }
			}
			Error::ToolRetry {
				message,
				count,
				retry_after,
			} => Self::ToolRetry {
				message,
				count,
				retry_after,
			},
			Error::Plan(failure) => Self::Plan(failure),
			error if error.is_transient_database() => Self::TemporaryDatabase(Box::new(error)),
			error => Self::Port(Box::new(error)),
		}
	}
}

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

impl From<aidash_domain::transactions::MissingParticipant> for Error {
	fn from(_: aidash_domain::transactions::MissingParticipant) -> Self {
		Self::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
	}
}
