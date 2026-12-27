//! Failure classifications shared by worker ports and native adapters.
use crate::authorization::refusal_note::Note;
use aidash_domain::{
	context::recovery::Failure as ContextFailure,
	semantic::Failure as SemanticFailure,
	settlement::BoundaryFailure,
	tool::{AuthorityRefusal, RefusalCheck},
};

/// Why a Run's authority stopped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityFailure {
	/// The external identity provider's status could not be read.
	IdentityUnavailable,
	/// The common Account was suspended under this epoch.
	AccountSuspended { epoch: u64 },
	/// Authority was denied. The refusal names the tool (or stage) and the check; `None` is a
	/// refusal nothing has named yet, which [`AuthorityFailure::named`] fills in where the Run's
	/// state is known.
	Denied(Option<AuthorityRefusal>),
}

/// Pause intent stays typed across the worker port. Only the event log uses names.
#[derive(Debug, Clone, Copy)]
pub enum Pause {
	Authority,
	IdentityUnavailable,
	AccountSuspended(u64),
	Budget,
	MediaRoute,
	Service,
	/// The bounded retries of a refusal only a person can end are spent.
	OperatorNeeded,
	PlanAllowance,
	Node,
}

impl Pause {
	pub fn kind(self) -> aidash_domain::intervention::Kind {
		use aidash_domain::intervention::Kind;
		match self {
			Self::Authority => Kind::AuthorityPause,
			Self::IdentityUnavailable => Kind::IdentityStatusUnavailable,
			Self::AccountSuspended(_) => Kind::AccountSuspended,
			Self::Budget => Kind::BudgetStop,
			Self::MediaRoute => Kind::MediaRoute,
			Self::Service | Self::OperatorNeeded | Self::PlanAllowance | Self::Node => {
				Kind::OutageExhausted
			}
		}
	}
	pub fn event(self) -> aidash_domain::run_state::RunEventKind {
		use aidash_domain::run_state::RunEventKind;
		match self {
			Self::Authority | Self::IdentityUnavailable | Self::AccountSuspended(_) => {
				RunEventKind::AuthorizationBlocked
			}
			Self::Budget => RunEventKind::BudgetExhausted,
			Self::MediaRoute => RunEventKind::MediaRouteBlocked,
			Self::Service | Self::OperatorNeeded => RunEventKind::ServiceUnavailable,
			Self::PlanAllowance => RunEventKind::PlanAllowanceExhausted,
			Self::Node => RunEventKind::NodeUnreachable,
		}
	}
}

impl AuthorityFailure {
	pub fn pause(&self) -> Pause {
		match self {
			Self::IdentityUnavailable => Pause::IdentityUnavailable,
			Self::AccountSuspended { epoch } => Pause::AccountSuspended(*epoch),
			Self::Denied(_) => Pause::Authority,
		}
	}

	/// The sentence a paused Run shows as its `error`.
	pub fn reason(&self) -> String {
		match self {
			Self::IdentityUnavailable => "identity status unavailable".into(),
			Self::AccountSuspended { epoch } => format!("account_suspended:{epoch}"),
			Self::Denied(Some(refusal)) => refusal.to_string(),
			Self::Denied(None) => "an authority check refused this step".into(),
		}
	}

	/// Name an unnamed refusal after `stage` and the check recorded in `note`; without a note the
	/// check is [`RefusalCheck::Unnamed`]. Every other failure passes through.
	pub fn named(self, stage: &str, note: Option<Note>) -> Self {
		match self {
			Self::Denied(None) => {
				let note = note.unwrap_or_else(|| Note::new(RefusalCheck::Unnamed, None));
				Self::Denied(Some(AuthorityRefusal {
					tool: stage.to_owned(),
					check: note.check,
					action: note.action,
					subject: note.subject,
					call: None,
				}))
			}
			other => other,
		}
	}

	pub fn refusal(&self) -> Option<&AuthorityRefusal> {
		match self {
			Self::Denied(refusal) => refusal.as_ref(),
			Self::IdentityUnavailable | Self::AccountSuspended { .. } => None,
		}
	}
}

/// An explicit minimum delay returned by a provider.
#[derive(Debug, thiserror::Error)]
#[error("Provider returned HTTP {status} with a retry delay")]
pub struct ProviderBackoff {
	pub status: u16,
	pub minimum: chrono::Duration,
}

/// A provider answered that it cannot take the request now: 429, 503 with
/// `Retry-After`, or overloaded (#1403). A spent quota is not a Throttle.
#[derive(Clone, Debug, thiserror::Error)]
#[error("Provider throttled the request (HTTP {status}): {reason}")]
pub struct ProviderThrottle {
	pub status: u16,
	/// The provider's `Retry-After`, when it gave one.
	pub retry_after: Option<std::time::Duration>,
	pub reason: String,
}

/// A real retry is already scheduled for this authorized dependency.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{service} is waiting for recovery ({reason})")]
pub struct DependencyWait {
	pub service: String,
	pub reason: String,
	/// The manager or operator the representative asked for help, if any.
	pub asked: Option<String>,
	/// The shared dependency outage row (`dependency_outages.id`) when coordinated.
	pub outage_id: Option<String>,
	/// `next_try` is this Run's own probe of the shared Outage, so it must wake then.
	/// Otherwise `next_try` is only a safety net and a wake may already be saved.
	pub probes: bool,
	pub started_at: chrono::DateTime<chrono::Utc>,
	pub next_try: chrono::DateTime<chrono::Utc>,
}

/// The shared provider gate parked this attempt before entering the adapter.
/// A wait returned after an HTTP failure has no such guarantee.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct ProviderAdmissionWait(pub DependencyWait);

/// Adapter classification retains transport details outside the use case.
#[derive(Debug)]
pub enum ExecutionFailure {
	Semantic(SemanticFailure),
	/// A typed context-recovery outcome. It pauses the Run; never a transport retry.
	Context(ContextFailure),
	SummaryExhausted(aidash_domain::context::recovery::SummaryBlock),
	/// Every Decider Route was unavailable. The step is retried a bounded
	/// number of times, then waits out the outage (ADR 0066, ADR 0129).
	DeciderOutage,
	Authority(AuthorityFailure),
	/// Another Node did not answer a check the Run depends on (#751). The step
	/// is retried a bounded number of times, then waits out the outage (ADR
	/// 0129). Without `retry`, a tool's effect has already happened, so taking
	/// the step up again reconciles that call instead of repeating it.
	NodeUnreachable {
		node: String,
		retry: bool,
	},
	MediaRoute(String),
	/// The named service does not answer, for a reason that ends by itself.
	/// The step is retried a bounded number of times, then waits out the
	/// outage (ADR 0129).
	ServiceOutage(String),
	/// A refusal only a person can end, or one whose code is unknown. The step
	/// is retried a bounded number of times, then the Run pauses (#2188).
	OperatorNeeded(String),
	DependencyWait(DependencyWait),
	/// The ChatGPT plan's usage limit is reached. OpenAI gives no reset time, so
	/// the Run waits and tries again every hour (ADR 0129, amending ADR 0007).
	PlanAllowance(String),
	/// A Budget at its Hard Limit (#1012): pause for a person when `stop`,
	/// otherwise sleep and recheck every hour. Neither spends an attempt.
	Budget {
		stop: bool,
		message: String,
	},
	QueueLimit,
	TaskPodCapacityPending(crate::CapacityPending),
	TaskPodCapacityExhausted(String),
	Deferred,
	/// The database could not serve the step. The Run waits and resumes for as
	/// long as that lasts, spending none of its attempts (#728).
	DatabaseUnavailable,
	ToolRetry {
		count: u32,
		retry_after: Option<std::time::Duration>,
		message: String,
	},
	/// The provider cannot take the request now (#1403). A Work Queue item's Run
	/// waits for `retry_after` without spending an attempt; any other Run retries
	/// no sooner than it.
	Throttle {
		status: u16,
		retry_after: Option<std::time::Duration>,
		message: String,
	},
	Inference {
		transport: bool,
		status: Option<u16>,
		message: String,
	},
	ProjectionRetired(String),
	ExposureRetired(String),
	/// A database failure that waiting cannot fix. The Run ends with it as
	/// its Terminal Cause (#1848).
	Database(String),
	/// A failure whose boundary the adapter knows but that has no recovery of
	/// its own. It ends the Run like [`Self::Other`], and its settlement keeps
	/// the boundary (ADR 0253).
	Boundary {
		failure: BoundaryFailure,
		message: String,
	},
	Other(String),
}

/// A step failure with the boundary it came from. The classification decides
/// what the Run does next; the boundary is what its settlement records if the
/// failure ends it (ADR 0253).
#[derive(Debug)]
pub struct StepFailure {
	pub failure: ExecutionFailure,
	pub boundary: BoundaryFailure,
}

impl From<ExecutionFailure> for StepFailure {
	fn from(failure: ExecutionFailure) -> Self {
		Self {
			boundary: crate::settlement_mappers::map_execution_failure(&failure),
			failure,
		}
	}
}

impl ExecutionFailure {
	/// Both the background delivery worker and normal execution recover
	/// through the same typed decision. No diagnostic text is interpreted.
	pub fn delivery_failure(&self) -> aidash_domain::run_state::machine::DeliveryFailure {
		use aidash_domain::run_state::machine::DeliveryFailure;
		if self.retryable()
			|| matches!(
				self,
				Self::DatabaseUnavailable
					| Self::Deferred
					| Self::NodeUnreachable { .. }
					| Self::ServiceOutage(_)
					| Self::DependencyWait(_)
					| Self::TaskPodCapacityPending(_)
					| Self::ToolRetry { .. }
					| Self::DeciderOutage
					| Self::Semantic(SemanticFailure::Unavailable | SemanticFailure::Pending)
			) {
			DeliveryFailure::Transient(self.message())
		} else {
			DeliveryFailure::Refused(self.message())
		}
	}

	/// The fixed code a retry after this failure records as the Run's Last
	/// Transient Error (#1848). None for a failure the Run does not retry.
	pub fn transient_error(&self) -> Option<aidash_domain::run_state::TransientError> {
		use aidash_domain::run_state::TransientError;
		Some(match self {
			Self::DatabaseUnavailable => TransientError::Database,
			Self::Deferred => TransientError::ExecutionState,
			Self::TaskPodCapacityPending(_) => TransientError::PodCapacity,
			Self::Throttle { .. } => TransientError::ProviderThrottle,
			Self::Inference { .. } => TransientError::Provider,
			Self::ToolRetry { .. } => TransientError::ToolEndpoint,
			Self::DeciderOutage => TransientError::Decider,
			Self::NodeUnreachable { .. } => TransientError::Node,
			Self::ServiceOutage(_) | Self::OperatorNeeded(_) | Self::DependencyWait(_) => {
				TransientError::Service
			}
			Self::Semantic(_) => TransientError::Semantic,
			_ => return None,
		})
	}
	/// What a Run that waits after this failure waits for (#1848).
	pub fn wait_kind(&self) -> aidash_domain::run_state::WaitKind {
		use aidash_domain::run_state::WaitKind;
		match self {
			Self::DatabaseUnavailable | Self::Database(_) => WaitKind::Database,
			Self::Deferred => WaitKind::ExecutionState,
			Self::TaskPodCapacityPending(_) | Self::TaskPodCapacityExhausted(_) => {
				WaitKind::PodCapacity
			}
			Self::Throttle { .. } | Self::Inference { .. } => WaitKind::Provider,
			Self::ToolRetry { .. } => WaitKind::ToolEndpoint,
			Self::DeciderOutage => WaitKind::Decider,
			Self::NodeUnreachable { .. } => WaitKind::Node,
			Self::ServiceOutage(_) | Self::OperatorNeeded(_) | Self::DependencyWait(_) => {
				WaitKind::Service
			}
			Self::Semantic(_) => WaitKind::Semantic,
			Self::PlanAllowance(_) => WaitKind::PlanAllowance,
			Self::Budget { .. } => WaitKind::Budget,
			Self::Context(_)
			| Self::SummaryExhausted(_)
			| Self::Authority(_)
			| Self::MediaRoute(_)
			| Self::QueueLimit
			| Self::ProjectionRetired(_)
			| Self::ExposureRetired(_)
			| Self::Boundary { .. }
			| Self::Other(_) => WaitKind::Person,
		}
	}
	pub fn retryable(&self) -> bool {
		matches!(self, Self::Throttle { .. })
			|| matches!(
				self,
				Self::Inference {
					transport: true,
					..
				}
			) || matches!(
			self,
			Self::Inference {
				status: Some(408 | 429 | 500..=599),
				..
			}
		)
	}
	pub fn message(&self) -> String {
		match self {
			Self::Semantic(reason) => reason.to_string(),
			Self::Context(reason) => reason.to_string(),
			Self::SummaryExhausted(_) => ContextFailure::SummaryAllowanceExhausted.to_string(),
			Self::Authority(failure) => failure.reason(),
			Self::MediaRoute(message)
			| Self::PlanAllowance(message)
			| Self::Budget { message, .. }
			| Self::Inference { message, .. }
			| Self::Throttle { message, .. }
			| Self::TaskPodCapacityExhausted(message)
			| Self::Database(message)
			| Self::Boundary { message, .. }
			| Self::Other(message) => message.clone(),
			Self::ProjectionRetired(reason) => format!("PROJECTION_RETIRED: {reason}"),
			Self::ExposureRetired(reason) => format!("EXPOSURE_RETIRED: {reason}"),
			Self::TaskPodCapacityPending(pending) => {
				format!("Waiting for Task Pod capacity: {}", pending.reason)
			}
			Self::QueueLimit => aidash_domain::capabilities::sessions::QUEUE_LIMIT.into(),
			Self::Deferred => "execution state is temporarily unavailable".into(),
			Self::DatabaseUnavailable => "the database is temporarily unavailable".into(),
			Self::ToolRetry { message, .. } => message.clone(),
			Self::DeciderOutage => "every Decider Route is unavailable".into(),
			Self::DependencyWait(wait) => wait.to_string(),
			Self::ServiceOutage(service) => format!("{service} is unavailable"),
			Self::OperatorNeeded(refusal) => refusal.clone(),
			Self::NodeUnreachable { node, .. } => {
				format!("Node {node} could not be reached to confirm this. Try again.")
			}
		}
	}
}
