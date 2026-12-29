//! Workspace Secret lifecycle (ADR 0051). A value is written to the Secret Store
//! and never returned; metadata carries only a Fingerprint, the last four
//! characters and the hosts the value may be sent to.
use crate::{
	Error, Result,
	provider_access::KeyMaterialReader,
	provider_credentials::{Store, settle_versions},
};
use aidash_capability::workspace_secret::{Attach, Destination, SecretSubject};
use aidash_domain::workspace_secrets::{self, State, UNAVAILABLE, WorkspaceSecret};
use aidash_domain::{ForbiddenReason, WorkspaceId, workspace::Access};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, SecretString};
use sha2::Sha256;
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
};
use tokio::time::Instant;
use url::Url;
use uuid::Uuid;

pub mod readiness;

/// Durable per-Workspace fencing token for Workspace Secret mutations and
/// reconciliation so no DB transaction or advisory lock ever spans Secret
/// Store I/O (ADR 0234).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
	pub owner_token: Uuid,
	pub generation: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
	Acquired(Claim),
	Busy,
}

#[async_trait]
pub trait Repository: Send + Sync {
	/// Recheck admission, current membership and any Run generation on each use.
	async fn check_call(&self, workspace_id: WorkspaceId, subject: &SecretSubject) -> Result<()>;

	/// The Workspace Secret of that name that is not deleted.
	async fn named(&self, workspace_id: WorkspaceId, name: &str)
	-> Result<Option<WorkspaceSecret>>;
	/// A Workspace Secret in any state, for lifecycle work.
	async fn by_id(&self, workspace_id: WorkspaceId, id: Uuid) -> Result<Option<WorkspaceSecret>>;
	async fn list(&self, workspace_id: WorkspaceId) -> Result<Vec<WorkspaceSecret>>;
	async fn acquire_claim(
		&self,
		workspace_id: WorkspaceId,
		lease_seconds: i64,
	) -> Result<ClaimOutcome>;
	async fn release_claim(&self, workspace_id: WorkspaceId, claim: Claim) -> Result<()>;
	async fn named_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		name: &str,
	) -> Result<Option<WorkspaceSecret>>;
	async fn by_id_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		id: Uuid,
	) -> Result<Option<WorkspaceSecret>>;
	/// Inserts `value` atomically under `claim` after checking `max_per_workspace`.
	async fn insert_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		max_per_workspace: usize,
		value: &WorkspaceSecret,
	) -> Result<()>;
	/// Check the revision and ownership again as part of the write.
	#[allow(clippy::too_many_arguments)]
	async fn save_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		expected_revision: i64,
		value: &WorkspaceSecret,
		event: &str,
		actor: &str,
	) -> Result<()>;
	/// Removes the row of a Workspace Secret whose Secret Store contents are gone.
	async fn remove_fenced(&self, workspace_id: WorkspaceId, claim: Claim, id: Uuid) -> Result<()>;
	/// A bounded UUID keyset page of rows whose Secret Store contents may need
	/// cleanup: pending rows and deleted rows that still carry a pin.
	async fn reconciliation_candidates(
		&self,
		workspace_id: WorkspaceId,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<WorkspaceSecret>>;
	/// Every Workspace Secret of a Workspace, whatever its state, for its purge.
	async fn all(&self, workspace_id: WorkspaceId) -> Result<Vec<WorkspaceSecret>>;
}

const CLAIM_LEASE_SECONDS: i64 = 60;
const CLAIM_WAIT_ATTEMPTS: usize = 200;
const CLAIM_WAIT_MS: u64 = 25;

/// One Workspace Secret call as the broker must authorize it. The Service fills
/// the Workspace Secret id and its pinned version from the current metadata.
#[derive(Clone)]
pub struct SecretCallGrant {
	pub workspace_id: WorkspaceId,
	pub secret: Uuid,
	/// The numeric version of the pinned Secret Store resource, as the broker
	/// reads `versions/{version}`.
	pub version: String,
	pub destination: Destination,
	pub methods: Vec<String>,
	pub attach: Attach,
	pub subject: SecretSubject,
	pub max_response_bytes: Option<u64>,
}

/// Where a brokered call goes and the token that authorizes it. `base` is the
/// broker's `{endpoint}/v1/forward`; the token is a Workspace Secret Capability
/// Token (ADR 0095).
#[derive(Clone)]
pub struct SecretRoute {
	pub workspace_id: WorkspaceId,
	pub base: Url,
	pub token: SecretString,
}

/// The Workspace Secret one call names, for a metadata-only record. It never
/// carries the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretIdentity {
	pub id: Uuid,
	/// The numeric Secret Store version the broker reads.
	pub version: String,
}

/// A resolution and the Workspace Secret it used, so a transport can record the
/// id and version without a second metadata read.
pub struct Resolution {
	pub resolved: Resolved,
	pub secret: Option<SecretIdentity>,
}

/// How long a minted broker route is reused. The broker token lives 60 s, so
/// a route is re-minted before it expires even while an operation still runs.
pub const ROUTE_TTL: std::time::Duration = std::time::Duration::from_secs(50);

/// One broker route kept for less than its token's lifetime.
#[derive(Clone)]
pub struct CachedRoute {
	pub base: Url,
	pub token: SecretString,
	pub secret: SecretIdentity,
}

type RouteEntries = HashMap<(WorkspaceId, Uuid, String), (CachedRoute, Instant)>;

/// Short-lived broker routes keyed by operation and External service. One
/// gateway serves many requests at once, so lookups and inserts are safe
/// across them; a race mints a second token but never reuses a stale one.
#[derive(Default)]
pub struct RouteCache {
	entries: Mutex<RouteEntries>,
}
impl RouteCache {
	/// The route for this operation and service, unless it is 50 seconds old
	/// or more. Expired entries are dropped as they are seen.
	pub fn get(
		&self,
		workspace_id: WorkspaceId,
		operation: Uuid,
		service: &str,
	) -> Option<CachedRoute> {
		let mut entries = self
			.entries
			.lock()
			.expect("Workspace Secret route cache lock");
		entries.retain(|_, (_, since)| since.elapsed() < ROUTE_TTL);
		entries
			.get(&(workspace_id, operation, service.to_owned()))
			.map(|(route, _)| route.clone())
	}
	pub fn insert(
		&self,
		workspace_id: WorkspaceId,
		operation: Uuid,
		service: &str,
		route: CachedRoute,
	) {
		let mut entries = self
			.entries
			.lock()
			.expect("Workspace Secret route cache lock");
		entries.retain(|_, (_, since)| since.elapsed() < ROUTE_TTL);
		// A gateway is long-lived; keep one operation's routes from growing it.
		if entries.len() < 10_000 {
			entries.insert(
				(workspace_id, operation, service.to_owned()),
				(route, Instant::now()),
			);
		}
	}
}

/// The Workspace Secret broker of a Cloud or Dedicated Deployment. A
/// self-hosted Deployment configures none and reads the value instead.
#[async_trait]
pub trait SecretCalls: Send + Sync {
	async fn route(&self, grant: SecretCallGrant) -> Result<SecretRoute>;
}

/// What a transport knows about one call, before the Service looks the named
/// Workspace Secret up. It is only needed when a broker is configured.
#[derive(Clone)]
pub struct SecretCall {
	pub destination: Destination,
	pub methods: Vec<String>,
	pub attach: Attach,
	pub subject: SecretSubject,
	pub max_response_bytes: Option<u64>,
}

/// How a call's Workspace Secret was resolved. A brokered call never reads the
/// value: the transport sends it to [`SecretRoute::base`] with [`SecretRoute::token`].
pub enum Resolved {
	/// A self-hosted node reads the pinned version to make the call.
	Value(SecretString),
	/// A Cloud or Dedicated node forwards through the Workspace Secret broker.
	Brokered(SecretRoute),
}

/// The narrowest path prefix that still contains `endpoint`: the endpoint
/// path's directory, up to and including its last `/`. The broker signs this
/// prefix alone, and each call appends the remaining path to it. For
/// `https://api.example.com/v1/tools/run` the prefix is `/v1/tools/` and the
/// remainder is `run`; for `https://api.example.com/run` it is `/` and `run`.
fn endpoint_path_parts(endpoint: &str) -> Result<(String, String)> {
	let url = Url::parse(endpoint)
		.map_err(|_| Error::Invalid("invalid Workspace Secret endpoint URL".into()))?;
	let path = url.path();
	let cut = path.rfind('/').map_or(0, |index| index + 1);
	let prefix = if cut == 0 { "/" } else { &path[..cut] };
	Ok((prefix.into(), path[cut..].into()))
}

/// The directory of a URL path, up to and including its last `/`: what the
/// broker signs for an External service's base URL. `/v1/` stays `/v1/`,
/// and an endpoint-style `/v1/invoke` signs `/v1/` so the forwarded path keeps
/// `invoke` exactly, without a trailing slash.
pub fn path_directory(path: &str) -> &str {
	match path.rfind('/') {
		Some(index) => &path[..=index],
		None => "/",
	}
}

/// The destination a tool or test endpoint signs. `path_prefix` is the
/// endpoint path's directory, so the token never covers a sibling path.
pub fn endpoint_destination(endpoint: &str) -> Result<Destination> {
	let url = Url::parse(endpoint)
		.map_err(|_| Error::Invalid("invalid Workspace Secret endpoint URL".into()))?;
	if url.host_str().is_none() {
		return Err(Error::Invalid(
			"invalid Workspace Secret endpoint URL".into(),
		));
	}
	Ok(Destination {
		origin: url.origin().ascii_serialization(),
		path_prefix: endpoint_path_parts(endpoint)?.0,
	})
}

/// The part of the endpoint path outside its signed [`endpoint_destination`]
/// prefix. The transport appends it to the broker's `{endpoint}/v1/forward`.
pub fn forward_rest(endpoint: &str) -> Result<String> {
	Ok(endpoint_path_parts(endpoint)?.1)
}

/// OAuth identity drops trailing slashes, but forwarding must preserve the
/// original endpoint. Its signed directory retains an endpoint's trailing `/`.
pub fn connection_forward_rest(resource: &str, destination: &Destination) -> Result<String> {
	let url = Url::parse(resource).map_err(|_| Error::Invalid("invalid MCP resource".into()))?;
	if url.origin().ascii_serialization() != destination.origin {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	let prefix = &destination.path_prefix;
	if url.path().trim_end_matches('/') == prefix.trim_end_matches('/') {
		return Ok(String::new());
	}
	url.path()
		.strip_prefix(prefix)
		.map(str::to_owned)
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
}

/// What an invocation records about the Workspace Secret it carried. The value
/// itself is never recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRecord {
	pub id: Uuid,
	/// The pinned Secret Store version, as the broker reads it.
	pub version: String,
	pub host: String,
}

/// One call's credential: a Workspace Connection or a named Workspace Secret.
/// A brokered credential can mint a new token for
/// the next request of a long-lived MCP session; a self-hosted one carries the
/// value read for this call alone.
#[derive(Clone)]
pub enum CallSecret {
	BrokeredConnection {
		record: ConnectionRecord,
		source: Arc<dyn SecretRouteSource>,
		rest: String,
	},
	Connection {
		record: ConnectionRecord,
		source: Arc<dyn BearerSource>,
	},
	Value {
		record: SecretRecord,
		value: SecretString,
		/// How the value travels, exactly as a broker would attach it from the
		/// same [`SecretCall`]: `Authorization: Bearer <value>` or a raw header.
		attach: Attach,
	},
	Brokered {
		record: SecretRecord,
		source: Arc<dyn SecretRouteSource>,
		/// The endpoint path outside its signed prefix.
		rest: String,
	},
}
impl CallSecret {
	pub fn record(&self) -> Option<&SecretRecord> {
		match self {
			Self::Value { record, .. } | Self::Brokered { record, .. } => Some(record),
			Self::Connection { .. } | Self::BrokeredConnection { .. } => None,
		}
	}
}

/// Metadata of the Workspace's OAuth Connection used by an invocation. Never a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionRecord {
	pub id: Uuid,
	pub resource: String,
	pub host: String,
}

/// A long-lived MCP session obtains the current bearer before each request.
#[async_trait]
pub trait BearerSource: Send + Sync {
	fn workspace_id(&self) -> WorkspaceId;
	async fn bearer(&self) -> Result<SecretString>;
	/// A server refused the bearer; the next request must force a refresh.
	async fn invalidate(&self);
}

/// Mints another route for the same call. A transport that keeps one MCP
/// session open past a token's lifetime calls this rather than reading a value
/// or calling the tool endpoint directly.
#[async_trait]
pub trait SecretRouteSource: Send + Sync {
	fn workspace_id(&self) -> WorkspaceId;
	async fn route(&self) -> Result<SecretRoute>;
	/// A connection bearer was refused; make the next route refresh.
	async fn invalidate(&self) {}
}

pub struct Service {
	pub repository: Arc<dyn Repository>,
	pub store: Arc<dyn Store>,
	/// Reads one pinned version, only on a self-hosted node; the value is read
	/// to make the call and goes nowhere else. `None` where the application
	/// host is write-only (ADR 0002).
	pub reader: Option<Arc<dyn KeyMaterialReader>>,
	/// Routes calls through the Workspace Secret broker on Cloud and Dedicated.
	/// `None` on self-hosted, where [`Service::reader`] reads instead.
	pub calls: Option<Arc<dyn SecretCalls>>,
	/// Provisioning a value computes its fingerprint. A broker-only gateway resolves existing pins.
	pub fingerprint_key: Option<SecretString>,
	pub max_per_workspace: usize,
}

/// What a caller may learn about a Workspace Secret.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "WorkspaceSecretMetadata")]
pub struct Metadata {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub name: String,
	pub hosts: Vec<String>,
	pub fingerprint: String,
	pub last4: String,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	pub revision: i64,
}
impl From<WorkspaceSecret> for Metadata {
	fn from(v: WorkspaceSecret) -> Self {
		Self {
			id: v.id,
			workspace_id: v.workspace_id,
			name: v.name,
			hosts: v.hosts,
			fingerprint: v.fingerprint,
			last4: v.last4,
			created_at: v.created_at,
			updated_at: v.updated_at,
			revision: v.revision,
		}
	}
}

/// A store, replace or host change. `expected_revision` is 0 for a new name.
pub struct Put {
	pub expected_revision: i64,
	pub value: Option<SecretString>,
	pub hosts: Option<Vec<String>>,
}

/// A validated new name and value in one ownership namespace.
struct NewSecret<'a> {
	workspace_id: WorkspaceId,
	name: &'a str,
	value: SecretString,
	hosts: Vec<String>,
}

pub const RECONCILIATION_BATCH_SIZE: usize = 25;
/// A Workspace Secret whose value never arrived expires after this long.
const PENDING_EXPIRY: Duration = Duration::minutes(5);

/// Each supervised pass advances even when one candidate's cleanup fails.
#[derive(Debug)]
pub struct Reconciliation {
	pub cleaned: usize,
	pub failed: usize,
	pub next: Option<Uuid>,
}

fn validate_value(value: &SecretString) -> Result<()> {
	let value = value.expose_secret();
	if value.is_empty()
		|| value.len() > 4096
		|| !value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
		|| value.trim() != value
	{
		return Err(Error::Invalid(
			"a Workspace Secret value is 1 to 4096 printable ASCII characters without surrounding spaces".into(),
		));
	}

	Ok(())
}
fn unavailable() -> Error {
	Error::Invalid(UNAVAILABLE.into())
}

/// A capability token names `versions/{version}`, so only the numeric part of
/// the Store's pinned resource is a claim.
fn numeric_version(version: &str) -> Result<String> {
	let (_, number) = version
		.rsplit_once("/versions/")
		.ok_or_else(|| Error::Invalid("Workspace Secret has an invalid pinned version".into()))?;
	if number.is_empty() || number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
		return Err(Error::Invalid(
			"Workspace Secret has an invalid pinned version".into(),
		));
	}
	Ok(number.into())
}

/// Registration, installation and test profiles refuse any definition that
/// would send a Workspace Secret to a host it does not record. `hosts` is what
/// the Workspace's active Workspace Secret `name` records, `None` if there is none.
pub fn admit(name: &str, endpoint: &str, hosts: Option<&[String]>) -> Result<()> {
	let hosts =
		hosts.ok_or_else(|| Error::Invalid(format!("Workspace Secret {name} does not exist")))?;
	if !workspace_secrets::permits(hosts, endpoint)? {
		return Err(Error::Invalid(format!(
			"Workspace Secret {name} does not record the host of {endpoint}"
		)));
	}
	Ok(())
}

impl SecretCall {
	pub fn check_workspace(&self, workspace_id: WorkspaceId) -> Result<()> {
		let valid = match &self.subject {
			SecretSubject::Run(run) => {
				run.workspace_id == workspace_id.get()
					&& run.execution_generation > 0
					&& !run.task_id.is_nil()
					&& !run.run_id.is_nil()
					&& !run.call.is_nil()
			}
			SecretSubject::Operation {
				workspace_id: scope,
				operation,
			} => *scope == workspace_id.get() && !operation.is_nil(),
			SecretSubject::Workbench {
				workspace_id: scope,
				call,
			} => *scope == workspace_id.get() && !call.is_nil(),
		};
		if !valid
			|| workspace_id.get().is_nil()
			|| !workspace_secrets::header_valid(self.attach.header())
		{
			return Err(unavailable());
		}
		Ok(())
	}
}
impl Service {
	async fn named(
		&self,
		workspace_id: WorkspaceId,
		name: &str,
		claim: Option<Claim>,
	) -> Result<Option<WorkspaceSecret>> {
		let row = match claim {
			Some(claim) => {
				self.repository
					.named_fenced(workspace_id, claim, name)
					.await?
			}
			None => self.repository.named(workspace_id, name).await?,
		};
		if row.as_ref().is_some_and(|row| {
			row.workspace_id != workspace_id || row.name != name || row.state == State::Deleted
		}) {
			return Err(unavailable());
		}
		Ok(row)
	}
	async fn with_claim<T>(
		&self,
		workspace_id: WorkspaceId,
		work: impl AsyncFnOnce(Claim) -> Result<T>,
	) -> Result<T> {
		let mut acquired = None;
		for _ in 0..CLAIM_WAIT_ATTEMPTS {
			match self
				.repository
				.acquire_claim(workspace_id, CLAIM_LEASE_SECONDS)
				.await?
			{
				ClaimOutcome::Acquired(claim) => {
					acquired = Some(claim);
					break;
				}
				ClaimOutcome::Busy => {
					tokio::time::sleep(std::time::Duration::from_millis(CLAIM_WAIT_MS)).await;
				}
			}
		}
		let claim = acquired.ok_or_else(|| {
			Error::Conflict("Workspace Secret update is already in progress".into())
		})?;
		let result = work(claim).await;
		if let Err(error) = self.repository.release_claim(workspace_id, claim).await {
			tracing::warn!(%error, "Workspace Secret claim could not be released");
		}
		result
	}
	fn fingerprint(
		&self,
		workspace_id: WorkspaceId,
		value: &SecretString,
	) -> Result<(String, String)> {
		let key = self
			.fingerprint_key
			.as_ref()
			.ok_or_else(|| Error::Internal("no fingerprint key is configured".into()))?;
		// Independent Workspace keys, and a domain separator of their own, so a
		// Workspace Secret never shares a Fingerprint with Key Material.
		let mut workspace_key = Hmac::<Sha256>::new_from_slice(key.expose_secret().as_bytes())
			.expect("HMAC accepts arbitrary keys");
		workspace_key.update(b"aidash-workspace-secret-fingerprint-v1\0");
		workspace_key.update(workspace_id.get().as_bytes());
		let workspace_key = workspace_key.finalize().into_bytes();
		let mut digest =
			Hmac::<Sha256>::new_from_slice(&workspace_key).expect("HMAC accepts derived key");
		digest.update(value.expose_secret().as_bytes());
		let bytes = digest.finalize().into_bytes();
		let fingerprint = bytes[..8].iter().map(|b| format!("{b:02x}")).collect();
		let last4 = value
			.expose_secret()
			.chars()
			.rev()
			.take(4)
			.collect::<Vec<_>>()
			.into_iter()
			.rev()
			.collect();
		Ok((fingerprint, last4))
	}

	pub async fn list(&self, workspace_id: WorkspaceId) -> Result<Vec<Metadata>> {
		let rows = self.repository.list(workspace_id).await?;
		Ok(rows
			.into_iter()
			.filter(|row| row.state != State::Deleted && row.workspace_id == workspace_id)
			.map(Metadata::from)
			.collect())
	}

	/// The active Workspace Secrets, for readiness facts. A pending or
	/// deleted name is not usable, so it is left out.
	pub async fn active(&self, workspace_id: WorkspaceId) -> Result<Vec<Metadata>> {
		let rows = self.repository.list(workspace_id).await?;
		Ok(rows
			.into_iter()
			.filter(|row| row.state == State::Active && row.workspace_id == workspace_id)
			.map(Metadata::from)
			.collect())
	}
	pub async fn get(&self, workspace_id: WorkspaceId, name: &str) -> Result<Metadata> {
		workspace_secrets::validate_name(name)?;
		let row = self.named(workspace_id, name, None).await?;
		row.map(Into::into)
			.ok_or_else(|| Error::NotFound("Workspace Secret".into()))
	}

	/// The hosts of an active Workspace Secret, for admission of the definitions
	/// that name it. `None` when it does not exist.
	pub async fn hosts(
		&self,
		workspace_id: WorkspaceId,
		name: &str,
	) -> Result<Option<Vec<String>>> {
		let row = self.named(workspace_id, name, None).await?;
		Ok(row.filter(|r| r.state == State::Active).map(|r| r.hosts))
	}

	/// Stores a new Workspace Secret, or replaces the value and the hosts of an
	/// existing one. A replacement changes no definition version.
	pub async fn put(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		name: &str,
		input: Put,
		by: Access,
	) -> Result<Metadata> {
		by.require_owner(workspace_id)?;
		let actor = &by.identity_id().to_string();
		workspace_secrets::validate_name(name)?;
		if let Some(value) = &input.value {
			validate_value(value)?;
		}
		let hosts = input
			.hosts
			.as_deref()
			.map(workspace_secrets::normalize_hosts)
			.transpose()?;
		self.with_claim(workspace_id, async |claim| {
			match self.named(workspace_id, name, Some(claim)).await? {
				None => {
					if input.expected_revision != 0 {
						return Err(Error::Conflict("stale Workspace Secret revision".into()));
					}
					let (Some(value), Some(hosts)) = (input.value, hosts) else {
						return Err(Error::Invalid(
							"a new Workspace Secret needs a value and its hosts".into(),
						));
					};
					self.create(
						outside,
						NewSecret {
							workspace_id,
							name,
							value,
							hosts,
						},
						claim,
						actor,
					)
					.await
				}
				Some(mut row) => {
					row.check_revision(input.expected_revision)?;
					let expected_revision = row.revision;
					let old = row.require_active()?.to_owned();
					if input.value.is_none() && hosts.is_none() {
						return Err(Error::Invalid(
							"nothing to change: send a value, hosts or both".into(),
						));
					}
					// ADR 0096: where the Store seals the hosts with the value, the
					// application host cannot attach new hosts to a value it cannot read.
					if self.store.seals_secret_hosts() && hosts.is_some() && input.value.is_none() {
						return Err(Error::Invalid(
							"changing a Workspace Secret's hosts requires its value on this Deployment"
								.into(),
						));
					}
					let mut added = false;
					if let Some(value) = &input.value {
						// A sealed Store also records the hosts, so a new value sent
						// without hosts keeps the current ones.
						let (fingerprint, last4) = self.fingerprint(workspace_id, value)?;
						let sealed_hosts = hosts.as_deref().unwrap_or(&row.hosts);
						let version = self
							.store
							.add_secret_version(
								outside,
								workspace_id,
								&row.secret_resource,
								sealed_hosts,
								value,
							)
							.await?;
						row.pinned_version = Some(version);
						row.fingerprint = fingerprint;
						row.last4 = last4;
						added = true;
					}
					if let Some(hosts) = hosts {
						row.hosts = hosts;
					}
					row.updated_at = Utc::now();
					row.revision += 1;

					if let Err(error) = self
						.repository
						.save_fenced(
							workspace_id,
							claim,
							expected_revision,
							&row,
							"workspace_secret.updated",
							actor,
						)
						.await
					{
						if added {
							self.settle_failed_write(outside, claim, &row).await;
						}
						return Err(error);
					}
					// The pin is durable; an old version that cannot be disabled now
					// is retried by reconciliation.
					if added
						&& self
							.store
							.disable(outside, workspace_id, &old)
							.await
							.is_err()
					{
						tracing::warn!("Workspace Secret replaced; old version cleanup is pending");
					}
					Ok(row.into())
				}
			}
		})
		.await
	}

	async fn create(
		&self,
		outside: &mut crate::OutsideTx,
		input: NewSecret<'_>,
		claim: Claim,
		actor: &str,
	) -> Result<Metadata> {
		let NewSecret {
			workspace_id,
			name,
			value,
			hosts,
		} = input;
		let id = Uuid::now_v7();
		let (fingerprint, last4) = self.fingerprint(workspace_id, &value)?;
		let now = Utc::now();
		let mut row = WorkspaceSecret {
			id,
			workspace_id,
			name: name.into(),
			hosts,

			secret_resource: self.store.secret_resource(id),
			pinned_version: None,
			fingerprint,
			last4,
			state: State::Pending,
			created_at: now,
			updated_at: now,
			revision: 1,
		};
		self.repository
			.insert_fenced(workspace_id, claim, self.max_per_workspace, &row)
			.await?;
		self.store.create_secret(outside, workspace_id, id).await?;
		let version = self
			.store
			.add_secret_version(
				outside,
				workspace_id,
				&row.secret_resource,
				&row.hosts,
				&value,
			)
			.await?;
		let pending = self.named(workspace_id, name, Some(claim)).await?;
		if pending.is_none_or(|p| p.id != id || p.state != State::Pending) {
			// Reconciliation may win while the Secret Store write is in flight.
			self.store
				.delete(outside, workspace_id, &row.secret_resource)
				.await?;
			return Err(Error::Conflict("Workspace Secret creation expired".into()));
		}
		row.pinned_version = Some(version);
		row.state = State::Active;
		row.revision += 1;
		if let Err(error) = self
			.repository
			.save_fenced(
				workspace_id,
				claim,
				1,
				&row,
				"workspace_secret.created",
				actor,
			)
			.await
		{
			self.settle_failed_write(outside, claim, &row).await;
			return Err(error);
		}
		Ok(row.into())
	}

	/// Destroys what a write stored whose record did not commit. The record,
	/// read again under the same claim, decides: a commit that only lost its
	/// answer pinned the version, which then stays. If the claim was lost,
	/// nothing is destroyed here and reconciliation settles from the record.
	async fn settle_failed_write(
		&self,
		outside: &mut crate::OutsideTx,
		claim: Claim,
		row: &WorkspaceSecret,
	) {
		if self
			.settle_candidate_fenced(outside, claim, row, true)
			.await
			.is_err()
		{
			tracing::warn!("a refused Workspace Secret value is not destroyed yet");
		}
	}

	/// Deletes a Workspace Secret: the calls that name it fail with
	/// `secret_unavailable` from the moment this commits, and its value is
	/// destroyed. Cleanup that fails here is retried by reconciliation.
	pub async fn delete(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		name: &str,
		expected_revision: i64,
		by: Access,
	) -> Result<Metadata> {
		by.require_owner(workspace_id)?;
		let actor = &by.identity_id().to_string();
		workspace_secrets::validate_name(name)?;
		let row = self
			.with_claim(workspace_id, async |claim| {
				let mut row = self
					.named(workspace_id, name, Some(claim))
					.await?
					.ok_or_else(|| Error::NotFound("Workspace Secret".into()))?;
				row.check_revision(expected_revision)?;
				if row.state != State::Active {
					return Err(Error::Conflict(
						"Workspace Secret cannot be deleted in its current state".into(),
					));
				}
				// Deleted is the durable, irreversible intent. The pin stays as the
				// cleanup marker until every Secret Store effect has succeeded.
				row.state = State::Deleted;
				row.updated_at = Utc::now();
				row.revision += 1;
				self.repository
					.save_fenced(
						workspace_id,
						claim,
						expected_revision,
						&row,
						"workspace_secret.deleted",
						actor,
					)
					.await?;
				Ok(row)
			})
			.await?;
		if self
			.reconcile_candidate(outside, row.clone())
			.await
			.is_err()
		{
			tracing::warn!("Workspace Secret deleted; Secret Store cleanup is pending");
		}
		Ok(row.into())
	}

	/// The active Workspace Secret a call names, after re-checking the endpoint's
	/// host. Missing, deleted, or no longer host-matching is `secret_unavailable`.
	async fn active_row(
		&self,
		workspace_id: WorkspaceId,
		name: &str,
		endpoint: &str,
	) -> Result<WorkspaceSecret> {
		let row = self.named(workspace_id, name, None).await?;
		let Some(row) = row.filter(|r| r.state == State::Active) else {
			return Err(unavailable());
		};
		if !workspace_secrets::permits(&row.hosts, endpoint).unwrap_or(false) {
			return Err(unavailable());
		}
		Ok(row)
	}

	/// Resolves the Workspace Secret one call names, or `secret_unavailable` when
	/// it is missing, deleted, or no longer records the endpoint's host. This
	/// is where dispatch re-checks what registration checked.
	///
	/// With a [`SecretCalls`] configured the value is never read: the Service
	/// re-checks the metadata and returns a [`Resolved::Brokered`] route. A
	/// transport that cannot broker must pass `None` and is refused. Without a
	/// broker, the pinned version is read and returned as [`Resolved::Value`].
	#[cfg(any(test, feature = "test-support"))]
	pub async fn resolve(
		&self,
		workspace_id: WorkspaceId,
		name: &str,
		endpoint: &str,
		call: Option<SecretCall>,
	) -> Result<Resolved> {
		let row = self.active_row(workspace_id, name, endpoint).await?;
		self.resolve_row(workspace_id, &row, call).await
	}

	/// The route and the Workspace Secret identity the resolution
	/// used, so a transport records its record without reading the value.
	pub async fn resolve_with_secret(
		&self,
		workspace_id: WorkspaceId,
		name: &str,
		endpoint: &str,
		call: SecretCall,
	) -> Result<Resolution> {
		let row = self.active_row(workspace_id, name, endpoint).await?;
		let pinned = row.require_active()?.to_owned();
		let resolved = self.resolve_row(workspace_id, &row, Some(call)).await?;
		let version = match &resolved {
			Resolved::Brokered(_) => numeric_version(&pinned)?,
			// A self-hosted record names the same numeric pin the broker
			// would read; a pin this store cannot express stays as it is.
			Resolved::Value(_) => numeric_version(&pinned).unwrap_or(pinned),
		};
		Ok(Resolution {
			resolved,
			secret: Some(SecretIdentity {
				id: row.id,
				version,
			}),
		})
	}

	/// The resolution shared by
	/// [`Service::resolve_with_secret`] and [`Service::call_secret`]: the
	/// caller has already checked the Workspace Secret's state and the endpoint's
	/// host.
	async fn resolve_row(
		&self,
		workspace_id: WorkspaceId,
		row: &WorkspaceSecret,
		call: Option<SecretCall>,
	) -> Result<Resolved> {
		if row.workspace_id != workspace_id {
			return Err(unavailable());
		}
		if let Some(call) = &call {
			call.check_workspace(workspace_id)?;
			self.repository
				.check_call(workspace_id, &call.subject)
				.await?;
		}
		let pinned = row.require_active()?.to_owned();
		if let Some(calls) = &self.calls {
			let call = call.ok_or_else(|| {
				Error::Invalid("this call path cannot use the Workspace Secret broker".into())
			})?;
			// The token's destination is checked as well, so a broker never sees
			// a route the metadata does not record.
			if !workspace_secrets::permits(&row.hosts, &call.destination.origin).unwrap_or(false) {
				return Err(unavailable());
			}
			let route = calls
				.route(SecretCallGrant {
					workspace_id,
					secret: row.id,
					version: numeric_version(&pinned)?,
					destination: call.destination,
					methods: call.methods,
					attach: call.attach,
					subject: call.subject,
					max_response_bytes: call.max_response_bytes,
				})
				.await?;
			if route.workspace_id != workspace_id {
				return Err(unavailable());
			}
			return Ok(Resolved::Brokered(route));
		}
		let reader = self
			.reader
			.as_ref()
			.ok_or_else(|| Error::Unavailable("Secret Store is not readable".into()))?;
		match reader
			.read_isolated(workspace_id, &row.secret_resource, &pinned)
			.await
		{
			Ok(value) => Ok(Resolved::Value(value)),
			// A rejected pin is permanent; a store outage stays retryable.
			Err(Error::Invalid(_)) => Err(unavailable()),
			Err(error) => Err(error),
		}
	}

	/// The direct value for a self-hosted transport. It refuses to read when a
	/// broker is configured, so a Cloud or Dedicated Deployment never falls
	/// back to the value (ADR 0095).
	#[cfg(any(test, feature = "test-support"))]
	pub async fn resolve_value(
		&self,
		workspace_id: WorkspaceId,
		name: &str,
		endpoint: &str,
	) -> Result<SecretString> {
		match self.resolve(workspace_id, name, endpoint, None).await? {
			Resolved::Value(value) => Ok(value),
			Resolved::Brokered(_) => Err(Error::Invalid(
				"this call path cannot use the Workspace Secret broker".into(),
			)),
		}
	}

	/// One transport call's credential and the metadata its invocation records.
	///
	/// A self-hosted Deployment reads the pinned value once and returns it. A
	/// Cloud or Dedicated Deployment mints the first route now and returns a
	/// source that mints another for the next request of a long-lived MCP
	/// session; it never reads the value and never falls back to a direct call.
	pub async fn call_secret(
		self: &Arc<Self>,
		workspace_id: WorkspaceId,
		name: &str,
		endpoint: &str,
		call: SecretCall,
	) -> Result<CallSecret> {
		let row = self.active_row(workspace_id, name, endpoint).await?;
		self.call_secret_row(&row, endpoint, call).await
	}

	async fn call_secret_row(
		self: &Arc<Self>,
		row: &WorkspaceSecret,
		endpoint: &str,
		call: SecretCall,
	) -> Result<CallSecret> {
		if row.state != State::Active
			|| !workspace_secrets::permits(&row.hosts, endpoint).unwrap_or(false)
		{
			return Err(unavailable());
		}
		let pinned = row.require_active().map_err(|_| unavailable())?.to_owned();
		let record = SecretRecord {
			id: row.id,
			version: numeric_version(&pinned)?,
			host: workspace_secrets::endpoint_host(endpoint)?,
		};
		let recorded = SecretIdentity {
			id: record.id,
			version: record.version.clone(),
		};
		let attach = call.attach.clone();
		match self
			.resolve_row(row.workspace_id, row, Some(call.clone()))
			.await?
		{
			Resolved::Brokered(first) => Ok(CallSecret::Brokered {
				record,
				source: Arc::new(RefreshSource {
					service: Arc::downgrade(self),
					workspace_id: row.workspace_id,
					secret: row.id,
					endpoint: endpoint.into(),
					call,
					recorded,
					first: Mutex::new(Some(first)),
				}),
				rest: forward_rest(endpoint)?,
			}),
			Resolved::Value(value) => Ok(CallSecret::Value {
				record,
				value,
				attach,
			}),
		}
	}

	/// Destroys every Workspace Secret of a Workspace and its Secret Store contents,
	/// for Workspace Deletion's purge.
	pub async fn purge_workspace(
		&self,
		outside: &mut crate::OutsideTx,
		by: Access,
	) -> Result<usize> {
		let workspace_id = by.workspace_id();
		by.require_owner(workspace_id)?;
		let mut purged = 0;
		for row in self.repository.all(workspace_id).await? {
			if row.workspace_id != workspace_id {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			self.with_claim(workspace_id, async |claim| {
				self.destroy_contents(outside, &row).await?;
				self.repository
					.remove_fenced(workspace_id, claim, row.id)
					.await
			})
			.await?;
			purged += 1;
		}
		Ok(purged)
	}

	async fn destroy_contents(
		&self,
		outside: &mut crate::OutsideTx,
		row: &WorkspaceSecret,
	) -> Result<()> {
		for version in self
			.store
			.versions(outside, row.workspace_id, &row.secret_resource)
			.await?
		{
			self.store
				.destroy(outside, row.workspace_id, &version)
				.await?;
		}
		self.store
			.delete(outside, row.workspace_id, &row.secret_resource)
			.await
	}

	pub async fn reconcile(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
	) -> Result<usize> {
		let result = self.reconcile_page(outside, workspace_id, None).await?;
		if result.failed != 0 {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"clean up Workspace Secrets",
				"Workspace Secret cleanup is pending",
			));
		}
		Ok(result.cleaned)
	}
	/// Runs one bounded page. Callers keep `next` and delay before the next
	/// pass, so one outage cannot starve later secrets.
	pub async fn reconcile_page(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		after: Option<Uuid>,
	) -> Result<Reconciliation> {
		let candidates = self
			.repository
			.reconciliation_candidates(workspace_id, after, RECONCILIATION_BATCH_SIZE)
			.await?;
		let next = if candidates.len() == RECONCILIATION_BATCH_SIZE {
			candidates.last().map(|row| row.id)
		} else {
			None
		};
		let mut result = Reconciliation {
			cleaned: 0,
			failed: 0,
			next,
		};
		for candidate in candidates {
			if candidate.workspace_id != workspace_id {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			match self.reconcile_candidate(outside, candidate).await {
				Ok(true) => result.cleaned += 1,
				Ok(false) => {}
				Err(_) => result.failed += 1,
			}
		}
		Ok(result)
	}
	async fn reconcile_candidate(
		&self,
		outside: &mut crate::OutsideTx,
		candidate: WorkspaceSecret,
	) -> Result<bool> {
		let ClaimOutcome::Acquired(claim) = self
			.repository
			.acquire_claim(candidate.workspace_id, CLAIM_LEASE_SECONDS)
			.await?
		else {
			return Ok(false);
		};
		let result = self
			.settle_candidate_fenced(outside, claim, &candidate, false)
			.await;
		let _ = self
			.repository
			.release_claim(candidate.workspace_id, claim)
			.await;
		result
	}
	/// `abandoned` says that the write behind `candidate` has failed. The
	/// version it pins there is then the one the write stored.
	async fn settle_candidate_fenced(
		&self,
		outside: &mut crate::OutsideTx,
		claim: Claim,
		candidate: &WorkspaceSecret,
		abandoned: bool,
	) -> Result<bool> {
		let Some(mut row) = self
			.repository
			.by_id_fenced(candidate.workspace_id, claim, candidate.id)
			.await?
		else {
			return Ok(false);
		};
		if row.workspace_id != candidate.workspace_id || row.id != candidate.id {
			return Err(unavailable());
		}
		let expected_revision = row.revision;
		let mut cleaned = false;
		match row.state {
			State::Pending if abandoned || row.created_at <= Utc::now() - PENDING_EXPIRY => {
				// Deleting is idempotent across crashes before and after the write.
				self.store
					.delete(outside, row.workspace_id, &row.secret_resource)
					.await?;
				row.state = State::Deleted;
				row.revision += 1;
				self.repository
					.save_fenced(
						candidate.workspace_id,
						claim,
						expected_revision,
						&row,
						"workspace_secret.deleted",
						"workspace-secret-reconciler",
					)
					.await?;
				cleaned = true;
			}
			State::Active => {
				let versions = self
					.store
					.versions(outside, row.workspace_id, &row.secret_resource)
					.await?;
				// Listed first, then confirmed: see `settle_versions`.
				self.repository
					.by_id_fenced(row.workspace_id, claim, row.id)
					.await?
					.filter(|r| r.id == row.id && r.workspace_id == row.workspace_id)
					.ok_or_else(|| Error::NotFound("Workspace Secret".into()))?
					.check_revision(row.revision)?;
				settle_versions(
					outside,
					self.store.as_ref(),
					row.workspace_id,
					versions,
					row.require_active()?,
					candidate.pinned_version.as_deref().filter(|_| abandoned),
				)
				.await?;
			}
			State::Deleted if row.pinned_version.is_some() => {
				self.destroy_contents(outside, &row).await?;
				row.pinned_version = None;
				self.repository
					.save_fenced(
						candidate.workspace_id,
						claim,
						expected_revision,
						&row,
						"workspace_secret.cleanup_completed",
						"workspace-secret-reconciler",
					)
					.await?;
				cleaned = true;
			}
			State::Pending | State::Deleted => {}
		}
		Ok(cleaned)
	}
}

/// Re-routes one call through the broker after a token's lifetime. It keeps a
/// weak Service so a finished request does not pin the Secret Store.
struct RefreshSource {
	service: std::sync::Weak<Service>,
	workspace_id: WorkspaceId,
	secret: Uuid,
	endpoint: String,
	call: SecretCall,
	/// The Workspace Secret and version the invocation recorded. A refresh mints
	/// only for these, so every request matches the record.
	recorded: SecretIdentity,
	/// The route minted when the call started, used before the first refresh.
	first: Mutex<Option<SecretRoute>>,
}

#[async_trait]
impl SecretRouteSource for RefreshSource {
	fn workspace_id(&self) -> WorkspaceId {
		self.workspace_id
	}
	async fn route(&self) -> Result<SecretRoute> {
		let service = self.service.upgrade().ok_or_else(|| {
			Error::Internal("Workspace Secret broker routing is no longer available".into())
		})?;
		// Keep the selected id across refreshes: never reuse a replacement created after deletion.
		let row = service
			.repository
			.by_id(self.workspace_id, self.secret)
			.await?;
		let row = row
			.filter(|row| row.workspace_id == self.workspace_id && row.state == State::Active)
			.ok_or_else(unavailable)?;
		if !workspace_secrets::permits(&row.hosts, &self.endpoint).unwrap_or(false)
			|| row.id != self.recorded.id
			|| numeric_version(row.require_active()?)? != self.recorded.version
		{
			return Err(unavailable());
		}
		let first = self.first.lock().unwrap().take();
		if let Some(route) = first {
			service
				.repository
				.check_call(self.workspace_id, &self.call.subject)
				.await?;
			return Ok(route);
		}
		match service
			.resolve_row(self.workspace_id, &row, Some(self.call.clone()))
			.await?
		{
			Resolved::Brokered(route) => Ok(route),
			Resolved::Value(_) => Err(Error::Invalid(
				"this call path cannot use the Workspace Secret broker".into(),
			)),
		}
	}
}

#[cfg(test)]
mod tests;
