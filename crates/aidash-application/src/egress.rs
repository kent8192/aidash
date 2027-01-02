//! Ports for the internal streaming gateway; authority and counters stay durable.
use crate::{Error, Result, workspace_secrets::SecretRoute};
use aidash_domain::{
	ExecutionGeneration, ForbiddenReason, RunAuthority, RunPhase, TaskRun, TenantId,
	egress::{EgressGrant, ExternalService, ScopeId},
	external_operations::DispatchPermit,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

mod live;
pub use live::Transfer;

/// Apply the same transition as the task_runs_revoke_egress trigger when
/// saving a Run. Preserve revocation timestamps across replays. In particular
/// the new worker cannot carry forward the old worker's open connections.
pub fn revoke_stale(grants: &mut [EgressGrant], run: &TaskRun, now: DateTime<Utc>) {
	for grant in grants {
		if grant.workspace_id == run.workspace_id
			&& grant.run_id == run.id
			&& (grant.execution_generation != run.execution_generation
				|| run.phase != RunPhase::Running
				|| run.paused_at.is_some())
		{
			grant.revoked_at.get_or_insert(now);
		}
	}
}

/// One admitted request from a Scratch Space to an External service.
pub struct Admission {
	/// Spend the single-use permit by sending its own arguments.
	pub permit: DispatchPermit,
	pub destination: aidash_domain::keyless::Destination,
	pub request: Uuid,
	pub service: String,
	pub definition: ExternalService,
	/// When the request must have finished, whatever it is still sending.
	pub expires_at: DateTime<Utc>,
	/// The value a self-hosted gateway attaches itself. A brokered request
	/// never carries it (ADR 0095).
	pub credential: Option<SecretString>,
	/// Where a request for a secret-bearing External service goes when a Workspace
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
			Error::ForbiddenBecause(_) | Error::Unauthorized => Some(Self::Forbidden),
			_ => None,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
	Sent,
	Received,
}

/// What one request cost at the gateway, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
	async fn check_active(&self) -> Result<()>;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSettings {
	pub tenant_id: TenantId,
	/// Immutable credential generation. Accounting stays with the same Run across takeovers.
	pub execution_generation: ExecutionGeneration,
	/// The only External services this credential may use: a Script tool's
	/// declared ones (#1657). `None` leaves the Scratch Space's own set.
	pub services: Option<BTreeSet<String>>,
	pub id: ScopeId,
	pub allowed_hosts: aidash_domain::egress::AllowedHosts,
	pub budget: aidash_domain::egress::DailyBudget,
	pub anomaly: aidash_domain::egress::AnomalyRule,
	pub operator_allows_all: bool,
	pub tunnel_limits: TunnelLimits,
	/// True when the Tenant requires download inspection before installation (ADR 0295 EG6, PO9).
	#[serde(default)]
	pub inspect_downloads: bool,
	/// Vendor hosts permitted only on ACP harness credentials (`aidash-harness-v1`),
	/// empty on sandbox credentials (`aidash-run-v1`) (ADR 0295 EG27).
	#[serde(default)]
	pub vendor_hosts: Vec<String>,
	/// Package registry hosts blocked by the Tenant's effective `allowed_sources` (ADR 0295 PO7).
	#[serde(default)]
	pub denied_hosts: BTreeSet<String>,
}

fn host_matches(host: &str, pattern: &str) -> bool {
	let pattern = pattern.to_ascii_lowercase();
	if let Some(suffix) = pattern.strip_prefix("*.") {
		!suffix.is_empty()
			&& host
				.strip_suffix(suffix)
				.is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)
	} else {
		host == pattern
	}
}

impl ScopeSettings {
	/// Check the original credential against the live grant and Run. Never
	/// replace the credential's generation with the latest one on a retry.
	pub fn check_grant(
		&self,
		grant: &EgressGrant,
		run: &TaskRun,
		now: DateTime<Utc>,
	) -> Result<()> {
		let authority = RunAuthority {
			workspace_id: self.id.workspace_id,
			run_id: self.id.run_id,
			task_id: run.task_id,
			generation: self.execution_generation,
		};
		grant
			.admit(run, &authority, now)
			.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))?;
		Ok(())
	}

	/// Whether this credential may ask for `service` at all.
	pub fn permits_service(&self, service: &str) -> bool {
		self.services
			.as_ref()
			.is_none_or(|services| services.contains(service))
	}

	/// Whether `host` is one of this harness credential's own vendor hosts.
	/// Always false for sandbox credentials (`vendor_hosts` is empty).
	pub fn is_vendor_host(&self, host: &str) -> bool {
		let trimmed = host.trim();
		if trimmed.is_empty() || !trimmed.is_ascii() {
			return false;
		}
		self.vendor_hosts
			.iter()
			.any(|vendor| vendor.eq_ignore_ascii_case(trimmed))
	}

	/// Check whether this credential may reach `host` under Workspace policy,
	/// dependency policy source denials, and harness vendor-host separation.
	pub fn permits_host(&self, host: &str) -> std::result::Result<(), &'static str> {
		let trimmed = host.trim();
		if trimmed.is_empty() || !trimmed.is_ascii() {
			return Err("egress_host_forbidden");
		}
		let lower = trimmed.to_ascii_lowercase();
		if self.is_vendor_host(&lower) {
			return Ok(());
		}
		if self
			.denied_hosts
			.iter()
			.any(|denied| host_matches(&lower, denied))
		{
			return Err(aidash_domain::egress::SOURCE_FORBIDDEN);
		}
		if self.allowed_hosts.permits(&lower, self.operator_allows_all) {
			Ok(())
		} else {
			Err("egress_host_forbidden")
		}
	}

	/// Authorize a host for an opaque `CONNECT` tunnel (`EG7`, `PO9`, `PO10`): enforces
	/// [`Self::permits_host`] and refuses general tunnels with `egress_inspection_required`
	/// when `inspect_downloads` is enabled (exempting only harness `vendor_hosts` and
	/// Aidash internal service hosts).
	pub fn permits_tunnel(&self, host: &str) -> std::result::Result<(), &'static str> {
		self.permits_host(host)?;
		let lower = host.trim().to_ascii_lowercase();
		if self.inspect_downloads
			&& !self.is_vendor_host(&lower)
			&& lower != aidash_domain::egress::SERVICES_HOST
			&& !lower.ends_with(".aidash.internal")
		{
			return Err(aidash_domain::egress::INSPECTION_REQUIRED);
		}
		Ok(())
	}
}

/// Metadata for a completed connection; URL paths and bodies are never recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRecord {
	pub execution_generation: ExecutionGeneration,
	pub admission_ms: Option<u64>,
	pub settle_ms: Option<u64>,
	/// Stable identity permits retries and updates to the same live record.
	pub id: Uuid,
	pub scope: ScopeId,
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

/// Authenticate opaque credentials using [`credentials_match`] or a signature.
/// Re-read the original generation's grant, the Run and Workspace policy on
/// every check, including for an idle stream. A credential never upgrades
/// to the replacement worker's access.
#[async_trait]
pub trait ScopeAuthority: Send + Sync {
	async fn authenticate(&self, credential: &str) -> Result<ScopeSettings>;
	async fn current(&self, scope: &ScopeSettings) -> Result<ScopeSettings>;
	/// Call [`Transfer::admit`] before attaching any secret.
	/// The meter must interrupt open responses on revocation of either
	/// the grant or the Connection, and settle bytes already forwarded.
	async fn admit_external(
		&self,
		scope: &ScopeSettings,
		service: &str,
		permit: DispatchPermit,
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
		permit: DispatchPermit,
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
		scope: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: chrono::NaiveDate,
	) -> Result<()>;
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
	async fn notify_many_hosts(&self, scope: &ScopeId, hosts: usize) -> Result<()>;
}

/// How many connections of one scope to one host ended for one reason, before
/// they held a Host connection limit, within one minute (#845).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalTally {
	pub execution_generation: ExecutionGeneration,
	pub scope: ScopeId,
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
