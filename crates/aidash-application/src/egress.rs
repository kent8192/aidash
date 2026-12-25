//! Ports for the internal streaming gateway; authority and counters stay durable.
use crate::{Result, tenant_secrets::SecretRoute};
use aidash_domain::ForbiddenReason;
use aidash_domain::egress::ExternalService;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use std::sync::Arc;
use uuid::Uuid;

/// One admitted request from a Scratch Space to an External service.
pub struct Admission {
	pub destination: aidash_domain::keyless::Destination,
	pub request: Uuid,
	pub service: String,
	pub definition: ExternalService,
	/// When the request must have finished, whatever it is still sending.
	pub expires_at: DateTime<Utc>,
	/// The value a self-hosted gateway attaches itself. A brokered request
	/// never carries it (ADR 0095).
	pub credential: Option<SecretString>,
	/// Where a request for a secret-bearing External service goes when a Tenant
	/// Secret broker is configured. The broker attaches the value.
	pub route: Option<SecretRoute>,
	pub meter: Arc<dyn Meter>,
}

/// Why an External service is not usable from a Scratch Space, said to the
/// code that called it together with the services it can use now (#738).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceRefusal {
	/// One of the `aidash_domain::egress::SERVICE_*` codes.
	pub code: &'static str,
	/// The External services this Scratch Space can use now, by id.
	pub available: Vec<String>,
}

/// The outcome of asking to call an External service from a Scratch Space.
pub enum ExternalAdmission {
	Reconnect { resource: String },
	Admitted(Box<Admission>),
	Refused(ServiceRefusal),
}

/// One admitted request from an Execution Pod (or App Pod) to the App API
/// (`http://api.aidash.internal/...`) through the Egress gateway (#1657).
#[derive(Clone, PartialEq, Eq)]
pub struct AppApiAdmission {
	pub tenant: String,
	pub node: String,
	pub run_id: Option<Uuid>,
	pub operation_id: Option<Uuid>,
	pub tool: Option<aidash_domain::registry::EntityRef>,
	pub declared_effects: aidash_domain::app_api::DeclaredEffects,
	pub bearer_token: String,
	pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for AppApiAdmission {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AppApiAdmission")
			.field("tenant", &self.tenant)
			.field("node", &self.node)
			.field("run_id", &self.run_id)
			.field("operation_id", &self.operation_id)
			.field("tool", &self.tool)
			.field("declared_effects", &self.declared_effects)
			.field("bearer_token", &"<redacted>")
			.field("expires_at", &self.expires_at)
			.finish()
	}
}

/// One admitted request from an External Agent Pod to the Anthropic API gateway.
pub struct ExternalAgentGatewayAdmission {
	pub operation_id: Uuid,
	pub tenant: String,
	pub destination: aidash_domain::keyless::Destination,
	/// When the gateway request must have finished.
	pub expires_at: DateTime<Utc>,
	/// The secret value a self-hosted or test gateway attaches itself. A brokered
	/// request never carries it (ADR 0095).
	pub credential: Option<SecretString>,
	/// How `credential` is attached when calling upstream directly.
	pub attach: aidash_capability::tenant_secret::Attach,
	/// Where a brokered request goes (`<broker>/v1/forward`) with a fresh `< 60s` JWT.
	pub route: Option<SecretRoute>,
}

/// A debit committed its bytes and decided that the stream must stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebitRefusal {
	/// The operation's byte budget was exhausted.
	Limit,
	/// The operation or session expired.
	Expired,
	/// The operation is no longer active.
	Inactive,
	/// The Scratch Space's daily budget was exhausted.
	ScopeBudget,
	/// The request's authority was refused.
	Forbidden,
}
impl DebitRefusal {
	/// A store failure is not a decision: the caller must retry its bytes.
	pub fn of(error: &crate::Error) -> Option<Self> {
		use crate::Error;
		match error {
			Error::Conflict(code) if code == aidash_domain::egress::LIMIT_EXCEEDED => {
				Some(Self::Limit)
			}
			Error::Conflict(code) if code == aidash_domain::egress::OPERATION_EXPIRED => {
				Some(Self::Expired)
			}
			Error::Conflict(code) if code == aidash_domain::egress::OPERATION_INACTIVE => {
				Some(Self::Inactive)
			}
			Error::Refused(code) if code == "egress_budget_exhausted" => Some(Self::ScopeBudget),
			Error::ForbiddenBecause(_) | Error::Unauthorized | Error::AuthorityRefused(_) => {
				Some(Self::Forbidden)
			}
			_ => None,
		}
	}
}

#[derive(Clone, Copy)]
pub enum Direction {
	Sent,
	Received,
}

/// What one request cost at the gateway, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequestTimes {
	/// From the end of admission to the end of the response. A response that
	/// ends its own stream includes its final debit, unless that debit failed
	/// and was left to the background; one that stops at its `Content-Length`
	/// does not.
	pub duration_ms: u64,
	/// The gateway's admission call: the token, the authority's recheck, the
	/// budget locks and the record's first write.
	pub admission_ms: u64,
	/// From the end of the response until its final debit settled, including a
	/// first attempt that failed and the retries after it, or until the debit
	/// was given up (`egress_debit_abandoned`). Bytes kept when a debit failed in
	/// the middle of a stream, which stops the stream and is charged in the
	/// background, may settle later and are not counted.
	pub settle_ms: u64,
}

#[async_trait]
pub trait Meter: Send + Sync {
	/// Recheck authority even when no body bytes are flowing.
	async fn check_active(&self) -> Result<()> {
		Ok(())
	}
	/// Atomically adds body bytes the gateway has streamed, in batches, to the
	/// request record. The bytes are always committed, even past a limit.
	/// Afterwards the call reports why the stream must stop, for example
	/// `Forbidden` when its authority was revoked.
	/// Scoped meters can also refuse for their budget or suspension. When their
	/// Scratch Space's live authority refuses, they still add the bytes to its
	/// daily totals and return `Forbidden`, which outranks their other
	/// refusals; a scope whose state is gone keeps them only in the request
	/// record. All such
	/// decisions are classified by [`DebitRefusal`]. Any other error means
	/// the bytes were not committed, and the caller charges them again.
	async fn charge(&self, direction: Direction, bytes: usize) -> Result<()>;
	/// Retryable cumulative report. Adapters with a durable request record
	/// use its high-water mark. Meters that consume deltas receive the pending
	/// amount for this attempt.
	async fn charge_cumulative(
		&self,
		direction: Direction,
		pending: usize,
		_cumulative: u64,
	) -> Result<()> {
		self.charge(direction, pending).await
	}
	/// Completes the metadata-only request record, including failures and partial bodies.
	async fn finish(&self, status: u16, times: RequestTimes, error: Option<&str>) -> Result<()>;
}

/// Compare stored opaque credentials without early exit on matching bytes.
/// Credential length is public; issuers should use fixed-length random tokens.
pub fn credentials_match(expected: &str, provided: &str) -> bool {
	use subtle::ConstantTimeEq;
	bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
}

/// Limits for one gateway instance and scope tunnel.
#[derive(Clone, Copy, Debug)]
pub struct TunnelLimits {
	pub idle_timeout: std::time::Duration,
	pub max_lifetime: std::time::Duration,
}
impl Default for TunnelLimits {
	fn default() -> Self {
		Self {
			idle_timeout: std::time::Duration::from_secs(300),
			max_lifetime: std::time::Duration::from_secs(86400),
		}
	}
}

/// Settings resolved from a revocable Execution Pod proxy credential.
#[derive(Clone, Debug)]
pub struct ScopeSettings {
	/// Run associated with a process credential; preparation has no Run.
	pub run_id: Option<Uuid>,
	/// The only External services this credential may use: a Script tool's
	/// declared ones (#1657). `None` leaves the Scratch Space's own set.
	pub services: Option<std::collections::BTreeSet<String>>,
	pub id: aidash_domain::egress::ScopeId,
	pub allowed_hosts: aidash_domain::egress::AllowedHosts,
	pub budget: aidash_domain::egress::DailyBudget,
	pub anomaly: aidash_domain::egress::AnomalyRule,
	pub operator_allows_all: bool,
	pub tunnel_limits: TunnelLimits,
}

impl ScopeSettings {
	/// Whether this credential may ask for `service` at all.
	pub fn permits_service(&self, service: &str) -> bool {
		self.services
			.as_ref()
			.is_none_or(|services| services.contains(service))
	}
}

/// Metadata for a completed connection; URL paths and bodies are never recorded.
#[derive(Clone, Debug)]
pub struct ConnectionRecord {
	pub run_id: Option<Uuid>,
	pub admission_ms: Option<u64>,
	pub settle_ms: Option<u64>,
	/// Stable identity permits retries and updates to the same live record.
	pub id: Uuid,
	pub scope: aidash_domain::egress::ScopeId,
	pub host: String,
	pub port: u16,
	pub sent_bytes: u64,
	pub received_bytes: u64,
	pub duration_ms: u64,
	pub outcome: String,
	/// The code the client received, for a connection that did not complete.
	pub error: Option<String>,
	/// How long it waited for its Egress fair share; `None` until known.
	pub wait_ms: Option<u64>,
}

/// Supplies live Scratch Space authority to the durable egress adapter.
/// Implementations verify credential authenticity, expiry and revocation, bind
/// it to the Tenant and Node, compare opaque credentials using `credentials_match`
/// (or a constant-time cryptographic verification), and reload the active Space and current Tenant
/// policy for an already authenticated scope. Host settings must be narrowed
/// by the current Tenant allowlist and the operator's Offering decision.
#[async_trait]
pub trait ScopeAuthority: Send + Sync {
	async fn authenticate(&self, credential: &str) -> Result<ScopeSettings>;
	async fn current(&self, scope: &aidash_domain::egress::ScopeId) -> Result<ScopeSettings>;
	/// Admits one request from an authenticated scope to an External service
	/// made available to its Scratch Space, attaching its Tenant Secret. The
	/// returned meter records request metadata and bytes, and its
	/// `check_active` rechecks that the service is still on the Scratch Space
	/// and still approved; scope budgets are charged by the durable adapter,
	/// not by the authority's meter. A scope without a Run is refused. So is a
	/// scope whose daily allowance or the service's own daily share is spent
	/// (`Refused("egress_budget_exhausted")`), before any secret is attached or
	/// request record written, so that a refused request leaves no record.
	async fn admit_external(
		&self,
		scope: &ScopeSettings,
		service: &str,
		method: &str,
		path: &str,
		query_digest: &str,
	) -> Result<ExternalAdmission>;
}

/// Durable scope authority. Implementations must serialize budget debits across
/// all gateway instances. Debits are made before bytes
/// leave the gateway and may be reserved in batches; unused reservations must be
/// returned on completion. Each debit is associated with its UTC day.
/// A gateway task polls several of these calls and of its [`Meter`]s at once, so
/// an implementation that opens a transaction opens it on a task of its own.
#[async_trait]
pub trait EgressScopes: Send + Sync {
	async fn resolve(&self, credential: &str) -> Result<ScopeSettings>;
	/// Admit an External service made available to this scope. Implementations
	/// recheck the scope, service and daily limits before attaching any secret.
	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		method: &str,
		path: &str,
		query_digest: &str,
	) -> Result<ExternalAdmission>;
	/// Refuses a new connection once the scope's daily budget is spent. It reads
	/// and writes nothing else. The gateway records a connection after admission.
	async fn admit_connection(&self, scope: &ScopeSettings) -> Result<()>;
	/// Reauthenticate the credential and return current policy.
	async fn check_active(&self, scope: &ScopeSettings, credential: &str) -> Result<ScopeSettings>;
	/// Reserves the increase over the connection’s previous cumulative target.
	/// The connection must have a durable record. Retry with the same target
	/// and day. Refunded bytes never lower the target.
	async fn debit(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		day: chrono::NaiveDate,
		connection: Uuid,
	) -> Result<()>;
	/// Records forwarded bytes independently of the reservation. The same
	/// cumulative report can be retried without charging for those bytes again.
	async fn report_forwarded(
		&self,
		_scope: &ScopeSettings,
		_connection: Uuid,
		_direction: Direction,
		_cumulative: u64,
		_day: chrono::NaiveDate,
	) -> Result<()> {
		Ok(())
	}
	async fn refund(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: chrono::NaiveDate,
	) -> Result<()>;
	/// Idempotently inserts or updates a connection by record ID.
	async fn record(&self, record: ConnectionRecord) -> Result<()>;
	/// Adds counts of connections that ended before admission. Each tally is
	/// written once; a lost write loses only counts.
	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> Result<()>;
	/// Tells the operator that a scope allowed to reach any host reached more
	/// distinct hosts in a minute than its anomaly rule expects. Nothing stops.
	async fn notify_many_hosts(
		&self,
		scope: &aidash_domain::egress::ScopeId,
		hosts: usize,
	) -> Result<()>;
	/// Admit one request from an External Agent Pod on `/v3/external-agent-gateway/{operation_id}`.
	/// Implementations verify the HMAC gateway token, confirm `operation_id` is an active
	/// (`running`) `external_agent_delegate` operation, and mint a fresh Tenant Secret route.
	async fn admit_external_agent_gateway(
		&self,
		_operation_id: Uuid,
		_token: &str,
		_method: &str,
		_path: &str,
	) -> Result<ExternalAgentGatewayAdmission> {
		Err(crate::Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	}
	/// Recheck whether the `external_agent_delegate` operation is still active during a stream.
	async fn external_agent_gateway_active(
		&self,
		_operation_id: Uuid,
		_tenant: &str,
	) -> Result<()> {
		Ok(())
	}
	/// Admit one request from a Pod command to `http://api.aidash.internal/...` (#1657).
	async fn admit_app_api(
		&self,
		_credential: &str,
		_method: &str,
		_path: &str,
	) -> Result<AppApiAdmission> {
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	/// Recheck during a stream whether the command behind `credential` may
	/// still call the App API.
	async fn app_api_active(&self, _credential: &str) -> Result<()> {
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}

/// How many connections of one scope to one host ended for one reason, before
/// they held a Host connection limit, within one minute (#845).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalTally {
	pub scope: aidash_domain::egress::ScopeId,
	/// The start of the minute the connections ended in.
	pub minute: chrono::DateTime<chrono::Utc>,
	/// Empty for the hosts beyond a minute's cap, counted together.
	pub host: String,
	/// The code the client received, or `egress_client_closed`.
	pub reason: String,
	pub count: u64,
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
