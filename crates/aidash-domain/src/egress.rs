//! Network use is fenced by the current Run lease. Accounting follows the Run
//! across changes of Worker (ADRs 0286 and 0289).
use crate::consent::{ExactCall, WorkspaceConnection};
use crate::ids::{ExecutionGeneration, RunId, WorkspaceId};
use crate::task::{RunAuthority, TaskRun};
use crate::{Error, Result, registry::Entry};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The identity used to account for one Run's private Scratch Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeId {
	pub workspace_id: WorkspaceId,
	pub run_id: RunId,
}

/// The gateway reads this row and the Run again before forwarding traffic,
/// including on open streams. The grant alone authorizes no destination or action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressGrant {
	pub workspace_id: WorkspaceId,
	pub run_id: RunId,
	pub execution_generation: ExecutionGeneration,
	pub created_at: DateTime<Utc>,
	pub revoked_at: Option<DateTime<Utc>>,
}

impl EgressGrant {
	pub fn issue(run: &TaskRun, authority: &RunAuthority, now: DateTime<Utc>) -> Result<Self> {
		run.admits(authority, now)?;
		if run.paused_at.is_some() || authority.generation == ExecutionGeneration::FIRST {
			return Err(Error::Conflict(OPERATION_INACTIVE.into()));
		}
		Ok(Self {
			workspace_id: authority.workspace_id,
			run_id: authority.run_id,
			execution_generation: authority.generation,
			created_at: now,
			revoked_at: None,
		})
	}

	/// On refusal, stop forwarding and settle bytes already transferred.
	pub fn admit(
		&self,
		run: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<ScopeId> {
		run.admits(authority, now)?;
		if run.paused_at.is_some()
			|| self.revoked_at.is_some()
			|| self.workspace_id != authority.workspace_id
			|| self.run_id != authority.run_id
			|| self.execution_generation == ExecutionGeneration::FIRST
			|| self.execution_generation != authority.generation
		{
			return Err(Error::Conflict(OPERATION_INACTIVE.into()));
		}
		Ok(ScopeId {
			workspace_id: self.workspace_id,
			run_id: self.run_id,
		})
	}

	/// Recheck the Connection for an already authorized call, on an open stream as well: it can be
	/// revoked, or closed to this Workspace, at any time. Consent to dispatch is checked separately
	/// by [`crate::external_operations::ExternalOperation`].
	pub fn admit_transfer(
		&self,
		run: &TaskRun,
		authority: &RunAuthority,
		connection: WorkspaceConnection<'_>,
		call: &ExactCall,
		now: DateTime<Utc>,
	) -> Result<ScopeId> {
		let scope = self.admit(run, authority, now)?;
		if connection.workspace_id() != scope.workspace_id {
			return Err(Error::ForbiddenBecause(crate::ForbiddenReason::WrongScope));
		}
		connection.scope().covers(call)?;
		Ok(scope)
	}
}

/// The package sources a Scratch Space may reach where the operator permits no
/// all-host access (#845): each ecosystem's official,
/// anonymously readable package sources and the delivery hosts they send
/// downloads to, and the hosts a tool fetches itself or its runtime from. No
/// unofficial mirrors, no new general-purpose content hosts, and nothing whose
/// terms restrict commercial use (Anaconda's own channels; conda-forge instead).
/// Hosts marked "seen" were reached by the tools on the #845 live rig; the rest
/// come from each project's documentation.
pub const DEFAULT_ALLOWED_HOSTS: &[&str] = &[
	// JavaScript: npm, pnpm and bun (seen); yarn 1 (seen); corepack fetching
	// yarn (seen); JSR.
	"registry.npmjs.org",
	"registry.yarnpkg.com",
	"repo.yarnpkg.com",
	"jsr.io",
	"npm.jsr.io",
	// Python: pip and uv (seen); uv's Python builds (seen); conda-forge.
	"pypi.org",
	"files.pythonhosted.org",
	"releases.astral.sh",
	"conda.anaconda.org",
	// Rust: cargo's sparse index and downloads; rustup toolchains.
	"crates.io",
	"index.crates.io",
	"static.crates.io",
	"static.rust-lang.org",
	// Go: module proxy and checksum database, which also serve toolchains.
	"proxy.golang.org",
	"sum.golang.org",
	// Java: Maven Central, the Gradle plugin portal and Gradle distributions.
	"repo.maven.apache.org",
	"repo1.maven.org",
	"plugins.gradle.org",
	"services.gradle.org",
	"downloads.gradle.org",
	// Ruby, PHP (Composer metadata; packages come from GitHub), .NET, Dart,
	// Elixir and R.
	"rubygems.org",
	"index.rubygems.org",
	"repo.packagist.org",
	"packagist.org",
	"getcomposer.org",
	"api.nuget.org",
	"pub.dev",
	"hex.pm",
	"repo.hex.pm",
	"builds.hex.pm",
	"cloud.r-project.org",
	// GitHub, for sources and release downloads.
	"github.com",
	"api.github.com",
	"codeload.github.com",
	"objects.githubusercontent.com",
	"release-assets.githubusercontent.com",
	// OS packages: Debian (seen), Ubuntu including arm64 ports, Alpine.
	"deb.debian.org",
	"security.debian.org",
	"archive.ubuntu.com",
	"security.ubuntu.com",
	"ports.ubuntu.com",
	"dl-cdn.alpinelinux.org",
	// Anonymous container pulls.
	"registry-1.docker.io",
	"auth.docker.io",
	"production.cloudflare.docker.com",
	"ghcr.io",
	"pkg-containers.githubusercontent.com",
	"quay.io",
	"cdn.quay.io",
];

/// How many hosts one Workspace can list.
pub const MAX_ALLOWED_HOSTS: usize = 512;

/// The public hosts that what runs in a Workspace can connect to. The Egress gateway refuses
/// private, loopback, link-local and metadata addresses whatever this says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AllowedHosts {
	/// Host names such as `api.example.com`, or `*.example.com` for all names below one. With
	/// `allow_all` false, an empty list blocks every connection.
	pub hosts: Vec<String>,
	/// Whether every public host is allowed, listed or not.
	pub allow_all: bool,
}
impl Default for AllowedHosts {
	/// Every public host.
	fn default() -> Self {
		Self {
			hosts: Vec::new(),
			allow_all: true,
		}
	}
}
impl AllowedHosts {
	/// No host at all.
	pub fn none() -> Self {
		Self {
			hosts: Vec::new(),
			allow_all: false,
		}
	}

	/// The [`DEFAULT_ALLOWED_HOSTS`] and nothing else.
	pub fn package_sources() -> Self {
		Self {
			hosts: DEFAULT_ALLOWED_HOSTS
				.iter()
				.map(|host| (*host).to_owned())
				.collect(),
			allow_all: false,
		}
	}

	/// The same hosts as they are stored: trimmed, in lower case and each of them once.
	pub fn normalized(self) -> Result<Self> {
		let mut hosts: Vec<String> = Vec::new();
		for entry in &self.hosts {
			let host = entry.trim().to_ascii_lowercase();
			if !is_host_name(host.strip_prefix("*.").unwrap_or(&host)) {
				return Err(Error::Invalid(format!(
					"{entry:?} is not a host name or a *.domain wildcard"
				)));
			}
			if !hosts.contains(&host) {
				hosts.push(host);
			}
			if hosts.len() > MAX_ALLOWED_HOSTS {
				return Err(Error::Invalid(format!(
					"a Workspace lists at most {MAX_ALLOWED_HOSTS} hosts"
				)));
			}
		}
		Ok(Self {
			hosts,
			allow_all: self.allow_all,
		})
	}

	/// All-host access also requires the operator's permission. Without it, a Workspace that
	/// allows all hosts reaches the package sources and the hosts it lists. Host access never
	/// proves a call read-only.
	pub fn permits(&self, host: &str, operator_allows_all: bool) -> bool {
		if host.is_empty() || !host.is_ascii() {
			return false;
		}
		let host = host.to_ascii_lowercase();
		if self.allow_all && (operator_allows_all || DEFAULT_ALLOWED_HOSTS.contains(&&*host)) {
			return true;
		}
		self.hosts.iter().any(|pattern| {
			let pattern = pattern.to_ascii_lowercase();
			if let Some(suffix) = pattern.strip_prefix("*.") {
				!suffix.is_empty()
					&& host
						.strip_suffix(suffix)
						.is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)
			} else {
				host == pattern
			}
		})
	}
}

fn is_host_name(name: &str) -> bool {
	name.len() <= 253
		&& name.split('.').all(|label| {
			matches!(label.len(), 1..=63)
				&& !label.starts_with('-')
				&& !label.ends_with('-')
				&& label
					.bytes()
					.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
		})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyBudget {
	pub sent_bytes: u64,
	pub received_bytes: u64,
}
impl Default for DailyBudget {
	fn default() -> Self {
		Self {
			sent_bytes: 100 * (1 << 30),
			received_bytes: 100 * (1 << 30),
		}
	}
}

/// When a scope that may reach any host reaches more distinct hosts in a minute
/// than this, the operator is told; nothing is stopped (#845). Installs touch a
/// handful of hosts, a scan many. Under a host list every other host is refused
/// one connection at a time, so the rule has nothing to add there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnomalyRule {
	pub distinct_hosts_per_minute: u32,
}
impl Default for AnomalyRule {
	fn default() -> Self {
		Self {
			distinct_hosts_per_minute: 100,
		}
	}
}

pub const DISCLOSURE: &str = "Sandboxed code may send this External service anything it can read, including Workspace data in the Run's Scratch Space. New disclosures, changes and uncertain actions require consent. Aidash's zero data retention and Usage Record guarantees do not apply to these calls.";
pub const UNAVAILABLE: &str = "EGRESS_UNAVAILABLE";
/// A budget counter reached its limit: the gateway stops the stream.
pub const LIMIT_EXCEEDED: &str = "egress_limit_exceeded";
/// The operation token expired or its operation is missing, or the Live preview ended or expired.
pub const OPERATION_EXPIRED: &str = "operation_expired";
/// The Run or operation is no longer active.
pub const OPERATION_INACTIVE: &str = "operation_inactive";
/// The host that code in an Execution Pod sends External service requests to,
/// over plain HTTP through its proxy: `http://services.aidash.internal/<service>/<path>`.
/// `.internal` is reserved for private use, so no public host can take it (#738).
pub const SERVICES_HOST: &str = "services.aidash.internal";
/// The host that code in an Execution Pod sends Script SDK requests to,
/// over plain HTTP through its proxy: `http://api.aidash.internal/...`.
/// `.internal` is reserved for private use, so no public host can take it (#1657).
pub const API_HOST: &str = "api.aidash.internal";
/// The Workspace has no available Connection for this service.
pub const SERVICE_NOT_AVAILABLE: &str = "external_service_not_available";
/// The Script tool that asked does not declare `external:<service>` (#1657).
pub const SERVICE_NOT_DECLARED: &str = "external_service_not_declared";
/// The service does not allow the request's method.
pub const SERVICE_METHOD_FORBIDDEN: &str = "external_service_method_forbidden";
/// Opaque tunnels are refused when the Tenant requires download inspection before install.
pub const INSPECTION_REQUIRED: &str = "egress_inspection_required";
/// A package download was blocked by dependency policy.
pub const PACKAGE_REFUSED: &str = "package_refused";
/// Download inspection did not finish within the request wait budget; clients may retry.
pub const INSPECTION_PENDING: &str = "package_inspection_pending";
/// Download inspection is required but no inspector is available (fails closed).
pub const INSPECTION_UNAVAILABLE: &str = "package_inspection_unavailable";
/// Download exceeds the maximum size permitted for inspection.
pub const PACKAGE_TOO_LARGE: &str = "package_too_large";
/// A host is outside the dependency policy's allowed package sources.
pub const SOURCE_FORBIDDEN: &str = "egress_source_forbidden";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
	pub sent_bytes: u64,
	pub received_bytes: u64,
	pub requests: u32,
}
impl Default for Limits {
	fn default() -> Self {
		Self {
			sent_bytes: 1 << 30,
			received_bytes: 1 << 30,
			requests: 1000,
		}
	}
}
impl Limits {
	pub fn validate(&self) -> Result<()> {
		if self.sent_bytes == 0
			|| self.received_bytes == 0
			|| self.requests == 0
			|| self.sent_bytes > i64::MAX as u64
			|| self.received_bytes > i64::MAX as u64
			|| self.requests > i32::MAX as u32
		{
			return Err(Error::Invalid(
				"External service limits must be positive signed integers".into(),
			));
		}
		Ok(())
	}
	pub fn lower_than(&self, ceiling: Self) -> Result<Self> {
		self.validate()?;
		if self.sent_bytes > ceiling.sent_bytes
			|| self.received_bytes > ceiling.received_bytes
			|| self.requests > ceiling.requests
		{
			return Err(Error::Invalid(
				"External service limits exceed Deployment ceilings".into(),
			));
		}
		Ok(*self)
	}
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
	pub sent_bytes: u64,
	pub received_bytes: u64,
	pub requests: u32,
}
pub enum Debit {
	Sent(u64),
	Received(u64),
	Request,
}
impl Usage {
	/// Debit before forwarding. A refused debit leaves every counter unchanged.
	pub fn debit(self, limits: Limits, debit: Debit) -> Result<Self> {
		let exceeded = || Error::Conflict("egress_limit_exceeded".into());
		let mut next = self;
		match debit {
			Debit::Sent(bytes) => {
				next.sent_bytes = next.sent_bytes.checked_add(bytes).ok_or_else(exceeded)?
			}
			Debit::Received(bytes) => {
				next.received_bytes = next
					.received_bytes
					.checked_add(bytes)
					.ok_or_else(exceeded)?
			}
			Debit::Request => next.requests = next.requests.checked_add(1).ok_or_else(exceeded)?,
		}
		if next.sent_bytes > limits.sent_bytes
			|| next.received_bytes > limits.received_bytes
			|| next.requests > limits.requests
		{
			return Err(exceeded());
		}
		Ok(next)
	}

	/// Records body bytes that already crossed the gateway. Unlike
	/// [`Self::debit`] it never refuses, so a counter always holds what was
	/// transferred, saturating at `u64::MAX`. The flag reports whether this
	/// debit added bytes and left its counter at or above the limit; the caller
	/// then stops the stream, so a budget is exceeded by at most one debit.
	/// A request is still refused before it starts with [`Self::debit`].
	pub fn record(self, limits: Limits, debit: Debit) -> (Self, bool) {
		let mut next = self;
		let exhausted = match debit {
			Debit::Sent(bytes) => {
				next.sent_bytes = next.sent_bytes.saturating_add(bytes);
				bytes > 0 && next.sent_bytes >= limits.sent_bytes
			}
			Debit::Received(bytes) => {
				next.received_bytes = next.received_bytes.saturating_add(bytes);
				bytes > 0 && next.received_bytes >= limits.received_bytes
			}
			Debit::Request => {
				next.requests = next.requests.saturating_add(1);
				next.requests > limits.requests
			}
		};
		(next, exhausted)
	}
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Authentication {
	#[default]
	Bearer,
	Header {
		name: String,
	},
}
impl Authentication {
	pub fn header(&self) -> &str {
		match self {
			Self::Bearer => "authorization",
			Self::Header { name } => name,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalService {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub oauth_connection: Option<String>,
	pub base_url: String,
	pub methods: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret: Option<String>,
	#[serde(default)]
	pub authentication: Authentication,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub limits: Option<Limits>,
}
impl ExternalService {
	pub fn validate(&self) -> Result<()> {
		let url = url::Url::parse(&self.base_url)
			.map_err(|_| Error::Invalid("invalid External service base URL".into()))?;
		if url.scheme() != "https"
			|| url.host_str().is_none()
			|| !url.username().is_empty()
			|| url.password().is_some()
			|| url.query().is_some()
			|| url.fragment().is_some()
		{
			return Err(Error::Invalid("External service requires one HTTPS base URL without credentials, query or fragment".into()));
		}
		let methods = self.methods.iter().collect::<BTreeSet<_>>();
		if methods.is_empty()
			|| methods.len() != self.methods.len()
			|| self.methods.iter().any(|m| {
				!["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"].contains(&m.as_str())
			}) {
			return Err(Error::Invalid("External service methods must be unique HTTP methods; CONNECT and TRACE are forbidden".into()));
		}
		if let Some(resource) = &self.oauth_connection {
			crate::oauth_connections::validate_destination(resource, &self.base_url)?;
			if self.secret.is_some() || self.authentication != Authentication::Bearer {
				return Err(Error::Invalid("OAuth Connections require bearer authentication and cannot also specify a Tenant secret.".into()));
			}
		}
		if let Some(secret) = &self.secret {
			crate::workspace_secrets::validate_name(secret)?;
		}
		if !crate::workspace_secrets::header_valid(self.authentication.header()) {
			return Err(Error::Invalid(
				"invalid External service credential header".into(),
			));
		}
		if let Some(limits) = self.limits {
			limits.validate()?;
		}
		Ok(())
	}
}

pub fn definition(entry: &Entry) -> Result<ExternalService> {
	if entry.kind != "external_service" {
		return Err(Error::Invalid("expected External service".into()));
	}
	let service: ExternalService = serde_json::from_value(entry.config.clone())?;
	service.validate()?;
	Ok(service)
}

fn operation_via() -> String {
	"operation".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RequestRecord {
	pub id: uuid::Uuid,
	pub workspace_id: WorkspaceId,
	pub run_id: RunId,
	pub execution_generation: ExecutionGeneration,
	/// `None` for a request made with a Live preview's session token.
	pub operation_id: Option<uuid::Uuid>,
	pub service: String,
	pub method: String,
	pub path: String,
	pub query_digest: String,
	pub status: i32,
	pub sent_bytes: i64,
	pub received_bytes: i64,
	pub duration_ms: i64,
	/// The gateway's admission call, in milliseconds. Absent until the outcome
	/// is settled.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub admission_ms: Option<i64>,
	/// From the end of the response until its final debit settled, in
	/// milliseconds. Absent until the outcome is settled.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub settle_ms: Option<i64>,
	/// `operation`, `pod` or `page`: which path admitted the request.
	#[serde(default = "operation_via")]
	pub via: String,
	pub error: Option<String>,
	/// The Tenant secret and pinned version a call carried, and the host it
	/// went to. Absent for a service without a Tenant secret (ADR 0095).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret_id: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret_version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret_host: Option<String>,
	pub created_at: DateTime<Utc>,
}

pub mod price;

#[cfg(test)]
mod tests;
