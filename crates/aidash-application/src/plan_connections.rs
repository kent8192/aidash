//! Plan Connection lifecycle (ADR 0007, ADR 0031, ADR 0234). The server runs
//! Sign in with ChatGPT: it keeps the `state`, the `nonce` and the PKCE
//! verifier, and it alone exchanges the code. The callback URL reaches it from
//! a desktop relay or a paste. Plan Tokens go straight into the Secret Store;
//! only a narrow read port returns them, for one call.
//!
//! OIDC refreshes are serialized durably across all workers and service
//! instances via a persisted refresh claim carrying a monotonic fencing
//! generation, lease owner/expiry, dispatch phase, and intent version. Every
//! database phase commits and closes its transaction before any Secret Store
//! or OIDC HTTP call runs. If a claim expires after dispatch (or crashes
//! before rotated credential storage completes), the expired claim never
//! silently authorizes a second refresh: it transitions to `uncertain`,
//! reconciles any durable replacement, and otherwise requires explicit
//! reconnection. A replacement that becomes durable only after that is still
//! adopted, as long as nothing else has changed the connection.
use crate::{
	Error, Result,
	provider_access::KeyMaterialReader,
	provider_authorization::{challenge, random_secret},
	provider_credentials::Store,
	task_group::spawn_shielded_root,
};
use aidash_domain::plan_connections::{
	self as domain, Callback, CallbackResult, Failure, Pin, PlanConnection, PlanModel, Scope, State,
};
use aidash_domain::provider_credentials::Provider;
use aidash_domain::rotation::Recovery;
use aidash_domain::{TenantId, ids::IdentityId};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// How long a pending authorization waits for its callback URL. It covers
/// the consent page and, for a paste, copying the address back.
pub const LIFETIME_MINUTES: i64 = 15;
/// Lease lifetime of one durable refresh claim. An expired claim never
/// silently authorizes another refresh; it moves to `uncertain` instead.
pub const REFRESH_LEASE_SECONDS: i64 = 60;
/// The actor recorded for writes no person made, such as a call's refresh.
pub const SYSTEM_ACTOR: &str = "system";
/// Listings of an ending connection's versions that are revoked and deleted. A
/// refresh the ending interrupted can add one version while the first runs.
const ENDING_ROUNDS: usize = 2;

/// The waits before each further try of a write that must not be lost.
const RETRY_WAITS: [std::time::Duration; 3] = [
	std::time::Duration::from_millis(100),
	std::time::Duration::from_millis(250),
	std::time::Duration::from_millis(500),
];

/// Bounded retry count when concurrent writers advance revision/generation
/// while reading or reconciling a connection snapshot.
const MAX_SNAPSHOT_RELOADS: usize = 4;

/// How long a call waits for the refresh that another call has under way. A
/// refresh takes a few seconds; a stuck one holds its claim for
/// [`REFRESH_LEASE_SECONDS`].
const REFRESH_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const REFRESH_POLL: std::time::Duration = std::time::Duration::from_millis(200);
/// What must be left of an access token that is used while its replacement is
/// being fetched, so that the request reaches OpenAI before the expiry.
const ACCESS_LEEWAY_SECONDS: i64 = 15;

/// One call's wait for a refresh that another call has under way.
#[derive(Default)]
struct RefreshWait {
	until: Option<tokio::time::Instant>,
	/// The connection's revision when it last waited.
	revision: Option<i64>,
}
impl RefreshWait {
	async fn pause(&mut self, row: &PlanConnection) -> Result<()> {
		let now = tokio::time::Instant::now();
		if *self.until.get_or_insert(now + REFRESH_WAIT) <= now {
			return Err(plan_unavailable());
		}
		self.revision = Some(row.revision);
		tokio::time::sleep(REFRESH_POLL).await;
		Ok(())
	}
	/// Whether the connection changed since the last wait, so that a token
	/// rejected before it is no longer the current one.
	fn is_over(&self, row: &PlanConnection) -> bool {
		self.revision
			.is_some_and(|revision| revision != row.revision)
	}
}

/// Fenced ownership token and monotonic generation for one refresh attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshClaim {
	pub connection: Uuid,
	pub owner: Uuid,
	pub generation: i64,
	pub base_revision: i64,
}

/// Durable phase of a connection's refresh claim row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshClaimState {
	Idle {
		generation: i64,
	},
	Claimed {
		claim: RefreshClaim,
		lease_until: DateTime<Utc>,
	},
	Dispatched {
		claim: RefreshClaim,
		lease_until: DateTime<Utc>,
		intent_version: String,
	},
	Uncertain {
		generation: i64,
		base_revision: i64,
		intent_version: Option<String>,
	},
	/// A disconnect or a retirement revokes and deletes the grant. While the
	/// lease lasts nothing refreshes or reconnects; an expired one is as
	/// uncertain as the refresh it may have interrupted.
	Ending {
		claim: RefreshClaim,
		lease_until: DateTime<Utc>,
		intent_version: Option<String>,
	},
}

impl RefreshClaimState {
	/// The fencing generation of the claim, whatever its phase.
	pub fn generation(&self) -> i64 {
		match self {
			Self::Idle { generation } | Self::Uncertain { generation, .. } => *generation,
			Self::Claimed { claim, .. }
			| Self::Dispatched { claim, .. }
			| Self::Ending { claim, .. } => claim.generation,
		}
	}
}

/// A connection being ended, and the claim that keeps a refresh or a
/// reconnection from committing meanwhile.
#[derive(Debug, Clone)]
pub struct Ending {
	pub row: PlanConnection,
	pub claim: RefreshClaim,
}

/// Atomic result of trying to acquire a durable refresh claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
	/// Caller won the durable claim (`state = 'claimed'`, transaction committed).
	Acquired(RefreshClaim),
	/// Another worker holds an unexpired claim. Never send a duplicate refresh.
	Busy,
	/// The connection advanced after the caller read it, such as by another
	/// worker's finished refresh. Read it again.
	Moved,
	/// A previous claim expired (or is already marked `uncertain`). Reconcile
	/// any durable replacement first; never silently start a second refresh.
	Uncertain {
		generation: i64,
		base_revision: i64,
		intent_version: Option<String>,
	},
}

/// Atomic result of a fenced post-refresh metadata commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitRefreshOutcome {
	/// Metadata updated and claim released to `idle` with incremented generation.
	Committed,
	/// Claim owner, generation, base revision, or intent version did not match.
	Stale,
	/// Lease expired before commit; the claim has been moved to `uncertain`
	/// with an incremented generation so the late write is rejected.
	Expired,
}

/// Owned connection state update paired with its audit event and actor.
#[derive(Debug, Clone)]
pub struct StateUpdate {
	pub row: PlanConnection,
	pub event: &'static str,
	pub actor: String,
}

/// Why a new grant was not reported as stored.
enum Unwritten {
	/// No row names the grant, and none will.
	Refused(Error),
	/// The commit ended without an answer, so a row may name the grant.
	Unknown(Error),
}
impl From<Error> for Unwritten {
	fn from(error: Error) -> Self {
		Self::Refused(error)
	}
}

/// Point-in-time read of one owner's Plan Connection, and
/// durable refresh claim, captured with database time in one short transaction.
#[derive(Debug, Clone)]
pub struct Snapshot {
	pub row: Option<PlanConnection>,
	pub claim: Option<RefreshClaimState>,
	pub db_now: DateTime<Utc>,
}

/// The host-held half of one authorization. The browser or desktop client
/// receives only `url`.
pub struct Request {
	pub scope: Scope,
	pub state: SecretString,
	pub nonce: SecretString,
	pub verifier: SecretString,
	pub redirect_uri: String,
	pub url: String,
}

/// Starts one authorization for a loopback `port`: the desktop client's
/// listener, or [`domain::PASTE_PORT`] for a paste. A reconnect reuses the
/// connection's issued client, so OpenAI keeps its registration and limits.
pub fn begin(
	scope: Scope,
	host_id: &str,
	port: u16,
	saved_client: Option<&str>,
) -> Result<Request> {
	let redirect_uri = domain::redirect_uri(port)?;
	let state = SecretString::from(random_secret());
	let nonce = SecretString::from(random_secret());
	let verifier = SecretString::from(random_secret());
	let mut url = Provider::Chatgpt
		.authorization_url()
		.and_then(|url| url::Url::parse(url).ok())
		.ok_or_else(|| Error::Invalid("invalid Sign in with ChatGPT URL".into()))?;
	{
		let mut query = url.query_pairs_mut();
		query
			.append_pair("response_type", "code")
			.append_pair("client_id", saved_client.unwrap_or(domain::DYNAMIC_CLIENT))
			.append_pair("redirect_uri", &redirect_uri)
			.append_pair("scope", domain::SCOPES)
			.append_pair("resource", domain::RESOURCE)
			.append_pair("state", state.expose_secret())
			.append_pair("nonce", nonce.expose_secret())
			.append_pair("code_challenge", &challenge(&verifier))
			.append_pair("code_challenge_method", "S256")
			.append_pair("ext_agent_host_id", host_id);
		if saved_client.is_none() {
			query.append_pair("agent_name_hint", domain::AGENT_NAME);
		}
	}
	Ok(Request {
		scope,
		state,
		nonce,
		verifier,
		redirect_uri,
		url: url.into(),
	})
}

/// Tokens OpenAI issued from a code exchange or a refresh.
pub struct Issued {
	pub access_token: SecretString,
	pub refresh_token: SecretString,
	pub id_token: Option<SecretString>,
	pub expires_in: i64,
	/// Granted scopes; a refresh may omit them, which keeps the grant.
	pub scope: Option<String>,
	/// OpenAI's `earliest_refresh_at`: no refresh before it.
	pub earliest_refresh_at: Option<DateTime<Utc>>,
}

pub struct ExchangeRequest<'a> {
	pub client_id: &'a str,
	pub code: &'a str,
	pub verifier: &'a SecretString,
	pub redirect_uri: &'a str,
}

/// Why a refresh failed.
#[derive(Debug)]
pub enum RefreshFailure {
	/// The refresh token is unusable: the grant has ended.
	Terminal,
	/// A confirmed rejection or failure before dispatch; the tokens are kept.
	Unavailable(Error),
	/// The request may have replaced the grant, but no usable reply arrived.
	/// Keep the durable intent and never replay the possibly spent token.
	Ambiguous(Error),
}

/// OpenAI's OAuth and model-list endpoints. Implementations never log, event
/// or copy token responses into errors.
#[async_trait]
pub trait Authorization: Send + Sync {
	async fn exchange(&self, request: ExchangeRequest<'_>) -> Result<Issued>;
	/// Verifies the signature, issuer, audience (the issued client), expiry
	/// and `nonce` of the ID token from an exchange, and returns its verified
	/// `sub`: the ChatGPT account the grant was issued for.
	async fn verify_id_token(
		&self,
		id_token: &SecretString,
		client_id: &str,
		nonce: &str,
	) -> Result<String>;
	async fn refresh(
		&self,
		client_id: &str,
		refresh_token: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure>;
	/// RFC 7009 revocation. An already-invalid token also succeeds.
	async fn revoke(&self, client_id: &str, refresh_token: &SecretString) -> Result<()>;
	/// The owner's model list, `visibility == "list"` entries only.
	async fn models(&self, access_token: &SecretString) -> Result<Vec<PlanModel>>;
}

/// Self-contained short-transaction persistence for Plan Connections.
///
/// Every method commits or rolls back its database transaction before
/// returning, so no lock or transaction ever spans a Secret Store or OIDC
/// HTTP call.
#[async_trait]
pub trait Repository: Send + Sync {
	/// Check the current Run lease, pinned personal account and that the Run's
	/// Workspace belongs to the owner's Personal Tenant together, before a
	/// provider call can spend this Plan.
	async fn check_run(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		authority: aidash_domain::RunAuthority,
		pin: &Pin,
	) -> Result<()>;

	/// Reads the owner's Plan Connection, refresh claim, and
	/// database timestamp in one short transaction.
	async fn read_snapshot(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Snapshot>;
	/// The owner's row once every change of it that is under way has ended. A
	/// caller whose own commit was not confirmed learns here what became of it.
	async fn settled_row(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Option<PlanConnection>>;

	/// Inserts the initial registration row under the owner lock if none
	/// exists. Returns `true` when this call created the row.
	async fn insert_registered(
		&self,
		outside: &mut crate::OutsideTx,
		value: &PlanConnection,
		reconnecting: bool,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;

	/// Commits a connected or reconnected grant when the owner still matches
	/// and the stored row matches `expected_revision`, `client_id`,
	/// and `account`. Resets any refresh claim to `idle` while incrementing its
	/// fencing generation so late writes from prior refreshes are rejected.
	/// Refused with [`being_disconnected`] while an ending holds the claim, or
	/// when one began after the caller read `expected_generation`: it may have
	/// deleted the version `value` pins.
	#[allow(clippy::too_many_arguments)]
	async fn save_reconnected(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		expected_generation: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<()>;

	/// Saves a non-refresh state transition if the row still matches `id` and
	/// `expected_revision`. Returns `false` on mismatch.
	async fn save_state(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;
	/// Atomically acquires a refresh claim with a monotonic fencing generation
	/// using database time. An unexpired claim returns [`ClaimOutcome::Busy`].
	/// An expired claim (`claimed` or `dispatched`) moves to `uncertain` with
	/// an incremented generation and returns [`ClaimOutcome::Uncertain`].
	async fn acquire_refresh_claim(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome>;
	/// Records that the refresh intent is durable and OIDC dispatch is about to
	/// begin, fenced on `(owner, generation, base_revision)` and unexpired
	/// lease. Returns `false` if ownership was lost; caller must not dispatch.
	async fn mark_refresh_dispatched(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool>;
	/// Commits rotated connection metadata fenced on the exact `(owner,
	/// generation, base_revision, intent_version)` and an unexpired lease.
	/// Expired claims transition to `uncertain` with incremented generation and
	/// return [`CommitRefreshOutcome::Expired`].
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the fenced claim and its new state.
	async fn commit_refreshed(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<CommitRefreshOutcome>;
	/// Adopts a durable Secret Store replacement during recovery when the row
	/// still matches `expected_revision` and the claim (if present) is `idle`
	/// or `uncertain` at `expected_generation`. Resets the claim to `idle` with
	/// an incremented generation.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the fenced claim and its new state.
	async fn commit_recovered(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;
	/// Moves the claim to `uncertain` with an incremented generation (clearing
	/// owner/lease so late writes fail), optionally recording a connection
	/// state update (such as `NeedsReconnection`) in the same transaction.
	#[allow(clippy::too_many_arguments)]
	async fn mark_refresh_uncertain(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool>;
	/// Releases an owned claim back to `idle` (incrementing generation) only
	/// when the caller proved no token rotation occurred (e.g., failed intent
	/// write before dispatch or confirmed provider `Unavailable` rejection).
	async fn release_refresh_claim(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool>;
	/// Releases an `uncertain` claim back to `idle` (incrementing generation)
	/// only when `intent_version` is `NULL` (dispatch never committed) and the
	/// Secret Store scan found no `RefreshIntent` or `Replacement`.
	async fn release_undispatched_expired_claim(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool>;
	/// Commits a terminal discard (`NeedsReconnection`, `pinned_version = None`)
	/// and resets the claim to `idle` with incremented generation. When `claim`
	/// is `Some`, enforces exact `(owner, generation, base_revision)` and an
	/// unexpired lease; when `None`, refuses if an unexpired claim is active.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the fenced claim and its new state.
	async fn finish_discard(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;
	/// Validates `expected_revision` and takes the claim for ending the
	/// connection, from a refresh too, without changing the connection's
	/// `revision`. An ending whose lease still runs is joined; an expired one
	/// is replaced by a new generation. If no connection
	/// exists, cancels pending authorization attempts and returns `Ok(None)`.
	async fn begin_disconnect(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
	) -> Result<Option<Ending>>;

	/// Takes the claim on the connection, if any, as [`Self::begin_disconnect`] does,
	/// without deleting the row yet.
	async fn begin_retire(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Option<Ending>>;

	/// Renews the lease of an ending that still holds its claim on an
	/// unchanged connection. [`Error::NotFound`] when the connection is gone,
	/// [`Error::Conflict`] when it moved on or the lease ran out: a
	/// reconnection that saw the expired lease counts on it. The caller must
	/// then revoke and delete nothing more.
	async fn extend_ending(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
	) -> Result<()>;

	/// Gives up an ending that failed: its claim becomes `uncertain` at once,
	/// so a retry or a reconnection need not wait for the lease. Does nothing
	/// when the claim is no longer held.
	async fn release_ending(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
	) -> Result<()>;

	/// Deletes the connection row (and pending authorization attempts when
	/// `cancel_attempts` is `true`) once `id` and `revision` still match.
	async fn finish_disconnect(
		&self,
		outside: &mut crate::OutsideTx,
		value: &PlanConnection,
		cancel_attempts: bool,
		event: &'static str,
		actor: &str,
	) -> Result<()>;
}

/// What a pending authorization contributes to its completion.
pub struct Pending<'a> {
	/// Scope of the initiating session, recovered from its server-held attempt.
	pub scope: Scope,
	/// The `state` generated for this attempt; the callback must return it.
	pub state: &'a str,
	pub verifier: &'a SecretString,
	pub nonce: &'a str,
	pub redirect_uri: &'a str,
	pub saved_client: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PlanAuthorizationOutcome")]
pub enum Outcome {
	Connected,
	Reconnected,
	Denied,
	Failed,
	/// The grant lacked `chatgpt.tokens.use.direct`. Its tokens were revoked;
	/// only the issued client and account are kept, so enabling plan usage
	/// later reauthorizes the same client (OpenAI's recovery guidance).
	PlanUsageNotGranted,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanConnectionMetadata")]
pub struct Metadata {
	pub id: Uuid,
	pub tenant_id: TenantId,
	pub owner_identity_id: IdentityId,
	pub provider: Provider,
	/// Effective state of the Personal Tenant's connection.
	pub state: State,
	pub connected_at: DateTime<Utc>,
	pub refreshed_at: Option<DateTime<Utc>>,
	/// When the connection needs reconnection unless a call refreshes it.
	pub refresh_expires_at: DateTime<Utc>,
	pub revision: i64,
}
impl From<&PlanConnection> for Metadata {
	fn from(value: &PlanConnection) -> Self {
		Self {
			id: value.id,
			tenant_id: value.tenant_id,
			owner_identity_id: value.owner_identity_id,
			provider: value.provider,
			state: value.state,
			connected_at: value.connected_at,
			refreshed_at: value.refreshed_at,
			refresh_expires_at: value.refresh_expires_at,
			revision: value.revision,
		}
	}
}

/// The result of a disconnect. OpenAI may be unreachable; Aidash's copy is
/// deleted either way, and the owner is told when revocation is unconfirmed.
#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema)]
#[schemars(rename = "PlanDisconnection")]
pub struct Disconnection {
	pub revoked: bool,
}

/// Plan Tokens as one Store version.
#[derive(Serialize, Deserialize)]
struct Stored {
	access_token: String,
	refresh_token: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	rotation: Option<Replacement>,
}

/// Encrypted alongside tokens, never projected as connection metadata. A
/// durable intent precedes the external effect; its exact base prevents a
/// receipt from attaching to a reconnect or another identity's grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RefreshIntent {
	tenant_id: TenantId,
	owner_identity_id: IdentityId,
	connection: Uuid,
	revision: i64,
	pin: Option<String>,
}
impl RefreshIntent {
	fn for_row(row: &PlanConnection) -> Self {
		Self::at(row, row.revision)
	}
	/// The intent of a refresh that started from `row` at `revision`.
	fn at(row: &PlanConnection, revision: i64) -> Self {
		Self {
			tenant_id: row.tenant_id,
			owner_identity_id: row.owner_identity_id,
			connection: row.id,
			revision,
			pin: row.pinned_version.clone(),
		}
	}
}
#[derive(Serialize, Deserialize)]
struct Replacement {
	intent_version: String,
	intent: RefreshIntent,
	access_expires_at: DateTime<Utc>,
	earliest_refresh_at: Option<DateTime<Utc>>,
	refresh_expires_at: DateTime<Utc>,
	refreshed_at: DateTime<Utc>,
}
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StoredVersion {
	Tokens(Stored),
	Intent {
		refresh_intent: RefreshIntent,
	},
	/// A lost-key version may contain an unknown live grant. This token-free
	/// record survives ordinary cleanup under an available encryption key.
	RevocationPending {
		revocation_unconfirmed: Uuid,
	},
}
impl StoredVersion {
	fn seal(&self) -> SecretString {
		serde_json::to_string(self)
			.expect("Plan Token journal serializes")
			.into()
	}
	fn open(value: &SecretString) -> Result<Self> {
		serde_json::from_str(value.expose_secret())
			.map_err(|_| Error::Invalid("unreadable Plan Token journal".into()))
	}
}
struct Tokens {
	access: SecretString,
	refresh: SecretString,
}
impl Tokens {
	fn seal(issued: &Issued) -> SecretString {
		serde_json::to_string(&Stored {
			access_token: issued.access_token.expose_secret().to_owned(),
			refresh_token: issued.refresh_token.expose_secret().to_owned(),
			rotation: None,
		})
		.expect("token JSON serializes")
		.into()
	}
	fn open(value: &SecretString) -> Result<Self> {
		let stored: Stored = serde_json::from_str(value.expose_secret())
			.map_err(|_| Error::Invalid("unreadable Plan Tokens".into()))?;
		Ok(Self {
			access: stored.access_token.into(),
			refresh: stored.refresh_token.into(),
		})
	}
}

fn issued_lifetime(issued: &Issued) -> Result<Duration> {
	if !(1..=86_400).contains(&issued.expires_in)
		|| issued.access_token.expose_secret().is_empty()
		|| issued.refresh_token.expose_secret().is_empty()
	{
		return Err(Error::upstream(
			crate::upstream::Service::OAuth,
			"issue tokens",
			"Sign in with ChatGPT returned unusable tokens",
		));
	}
	Ok(Duration::seconds(issued.expires_in))
}

/// OpenAI's refresh gate for tokens that expire at `access_expires_at`. A gate
/// past that expiry would block every refresh, so it is clamped there.
fn earliest_refresh(issued: &Issued, access_expires_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
	issued
		.earliest_refresh_at
		.map(|at| at.min(access_expires_at))
}

/// A Store operation on something already gone counts as done, so a retried
/// cleanup completes.
fn gone(result: Result<()>) -> Result<()> {
	match result {
		Err(Error::NotFound(_)) => Ok(()),
		result => result,
	}
}

/// Why a reconnection is refused while, or because, a disconnect or a
/// retirement took the connection.
pub fn being_disconnected() -> Error {
	Error::Conflict(
		"the Plan Connection is being disconnected; start Sign in with ChatGPT again".into(),
	)
}

/// Retried with the usual bounded backoff, never a request to reconnect.
fn plan_unavailable() -> Error {
	Error::upstream(
		crate::upstream::Service::ModelProvider,
		"read plan usage",
		"ChatGPT plan usage is temporarily unavailable",
	)
}

fn claim_is_active(claim: Option<&RefreshClaimState>, db_now: DateTime<Utc>) -> bool {
	matches!(
		claim,
		Some(RefreshClaimState::Claimed { lease_until, .. })
			| Some(RefreshClaimState::Dispatched { lease_until, .. })
			| Some(RefreshClaimState::Ending { lease_until, .. })
			if *lease_until > db_now
	)
}

fn claim_matches(current: Option<&RefreshClaimState>, expected: RefreshClaim) -> bool {
	matches!(
		current,
		Some(RefreshClaimState::Claimed { claim, .. })
			| Some(RefreshClaimState::Dispatched { claim, .. })
			if *claim == expected
	)
}

/// What a cleanup does with a connected grant that no pin leads to: a
/// connection attempt stored it and has not committed, or never will.
#[derive(Clone, Copy)]
enum Unpinned {
	/// Destroyed after the caller's own commit, which makes any other
	/// attempt's commit fail.
	Superseded,
	/// Kept, for a caller that destroys versions before it commits.
	Kept,
}

enum RecoverySource {
	Uncertain {
		generation: i64,
		intent_version: Option<String>,
	},
	StoreOnly(Option<i64>),
}

enum RecoveryOutcome {
	Clean,
	Recovered,
	NeedsReconnection,
	Reload,
}

/// Waits before another try of a write that failed with `error`. `false` once
/// `waits` is used up, if the same write would be refused again, or if the
/// caller's token may not open another transaction (`usable`).
async fn may_retry(
	usable: bool,
	error: &Error,
	waits: &mut std::slice::Iter<'_, std::time::Duration>,
) -> bool {
	// A conflict is a refusal of this attempt, not of the write.
	let refused = error.is_refusal() && !matches!(error, Error::Conflict(_));
	if refused || !usable {
		return false;
	}
	let Some(wait) = waits.next() else {
		return false;
	};
	tokio::time::sleep(*wait).await;
	true
}

#[derive(Clone)]
pub struct Service {
	pub repository: Arc<dyn Repository>,
	/// Plan versions must be durable and visible through `versions`/`reader`
	/// before `add_version` returns, independently of connection metadata
	/// writes. The Self-hosted PostgreSQL Store provides this recovery boundary.
	pub store: Arc<dyn Store>,
	pub reader: Arc<dyn KeyMaterialReader>,
	pub authorization: Arc<dyn Authorization>,
}

impl Service {
	/// Check adapter output too. Never use another Tenant's pin, even on
	/// a cleanup or recovery path that otherwise only checks the revision.
	async fn snapshot(&self, outside: &mut crate::OutsideTx, owner: &Scope) -> Result<Snapshot> {
		let snapshot = self.repository.read_snapshot(outside, owner).await?;
		if snapshot.row.as_ref().is_some_and(|row| {
			row.tenant_id != owner.tenant_id()
				|| row.owner_identity_id != owner.owner_identity_id()
				|| row.provider != Provider::Chatgpt
		}) {
			return Err(Error::Plan(Failure::NotConnected));
		}
		Ok(snapshot)
	}

	async fn tokens(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
		version: &str,
	) -> Result<Tokens> {
		let secret = self
			.reader
			.read(outside, row.tenant_id, &row.secret_resource, version)
			.await?;
		Tokens::open(&secret)
	}

	/// The owner's connection, if any.
	pub async fn status(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Option<Metadata>> {
		let mut reloads = 0usize;
		loop {
			let snapshot = self.snapshot(outside, owner).await?;
			let Some(mut row) = snapshot.row else {
				return Ok(None);
			};
			let outcome = if claim_is_active(snapshot.claim.as_ref(), snapshot.db_now) {
				RecoveryOutcome::Clean
			} else {
				self.recover_snapshot(
					outside,
					owner,
					&mut row,
					snapshot.claim.as_ref(),
					snapshot.db_now,
				)
				.await?
			};
			if matches!(
				outcome,
				RecoveryOutcome::Recovered | RecoveryOutcome::Reload
			) {
				reloads += 1;
				if reloads >= MAX_SNAPSHOT_RELOADS {
					return Err(plan_unavailable());
				}
				continue;
			}
			let mut metadata = Metadata::from(&row);
			if row.state == State::Active && row.require_usable(*owner, Utc::now()).is_err() {
				metadata.state = State::NeedsReconnection;
			}
			return Ok(Some(metadata));
		}
	}

	/// Only the Personal Tenant Owner can start or renew this connection.
	pub async fn check(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Option<String>> {
		let snapshot = self.snapshot(outside, owner).await?;
		Ok(snapshot.row.map(|row| row.client_id))
	}

	/// Completes one authorization from the callback URL a desktop client
	/// relayed or the owner pasted, for the External Identity whose session
	/// started it. A declined or failed consent stores nothing and never
	/// reaches the exchange.
	pub async fn complete(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pending: Pending<'_>,
		callback: &Callback,
		actor: &str,
	) -> Result<Outcome> {
		// Bind the callback to the attempt that generated its state before
		// trusting anything else in it, including a denial.
		if *owner != pending.scope || callback.state != pending.state {
			return Err(Error::Invalid(
				"the callback does not belong to this Sign in with ChatGPT attempt".into(),
			));
		}
		let (code, returned_client) = match &callback.result {
			CallbackResult::Denied => return Ok(Outcome::Denied),
			CallbackResult::Failed => return Ok(Outcome::Failed),
			CallbackResult::Code { code, client_id } => (code, client_id.as_deref()),
		};
		let client = domain::issued_client(pending.saved_client, returned_client)?;
		// An attempt started with the connection's saved client renews that
		// connection; if it is gone by now, a disconnect ended it.
		let reconnecting = pending.saved_client.is_some();
		let issued = self
			.authorization
			.exchange(ExchangeRequest {
				client_id: &client,
				code,
				verifier: pending.verifier,
				redirect_uri: pending.redirect_uri,
			})
			.await?;
		let verified = match &issued.id_token {
			Some(id_token) => {
				self.authorization
					.verify_id_token(id_token, &client, pending.nonce)
					.await
			}
			None => Err(Error::Invalid(
				"Sign in with ChatGPT returned no ID token".into(),
			)),
		};
		// The ID token is only verified, never kept: Plan Tokens are the
		// access and refresh tokens alone. Its subject identifies the account.
		let account = match verified {
			Ok(account) => account,
			Err(error) => {
				self.revoke_quietly(outside, &client, &issued.refresh_token)
					.await;
				return Err(error);
			}
		};
		// A response may omit `scope` when it equals the requested one
		// (RFC 6749 §5.1), which includes plan usage; a reported scope must.
		if !issued
			.scope
			.as_deref()
			.is_none_or(domain::grants_plan_usage)
		{
			self.revoke_quietly(outside, &client, &issued.refresh_token)
				.await;
			// Keep the sign-in without plan usage: a later attempt reuses the
			// issued client instead of registering another one.
			if self
				.register(outside, owner, &client, &account, reconnecting, actor)
				.await
				.is_err()
			{
				tracing::warn!("the issued client of a grant without plan usage was not kept");
			}
			return Ok(Outcome::PlanUsageNotGranted);
		}
		let lifetime = match issued_lifetime(&issued) {
			Ok(lifetime) => lifetime,
			Err(error) => {
				self.revoke_quietly(outside, &client, &issued.refresh_token)
					.await;
				return Err(error);
			}
		};
		match self
			.write(
				outside,
				owner,
				client.clone(),
				account,
				&issued,
				lifetime,
				reconnecting,
				actor,
			)
			.await
		{
			Ok(outcome) => Ok(outcome),
			Err(Unwritten::Refused(error)) => {
				// Tokens Aidash could not store must not stay live at OpenAI.
				self.revoke_quietly(outside, &client, &issued.refresh_token)
					.await;
				Err(error)
			}
			Err(Unwritten::Unknown(error)) => {
				tracing::warn!("a Plan Connection grant is kept: its commit is unconfirmed");
				Err(error)
			}
		}
	}

	/// Records the issued client, the verified account and the connecting
	/// identity before any Plan Token is stored. The row is the only pointer
	/// to its Store resource, so tokens are never written where a disconnect
	/// or reconnect cannot find them. Until tokens are pinned, the connection
	/// needs reconnection.
	/// A reconnection never creates one: the connection it renews was
	/// disconnected meanwhile, and recreating it would undo that.
	/// Returns whether this call created it.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the identity being connected.
	async fn register(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		client: &str,
		account: &str,
		reconnecting: bool,
		actor: &str,
	) -> Result<bool> {
		let snapshot = self.snapshot(outside, owner).await?;
		if snapshot.row.is_some() {
			return Ok(false);
		}
		if reconnecting {
			return Err(Error::Conflict(
				"the Plan Connection was disconnected while reconnecting".into(),
			));
		}
		let now = Utc::now();
		let id = Uuid::now_v7();
		let resource = self.store.plan_resource(id);
		self.store
			.create_plan(outside, owner.tenant_id(), id)
			.await?;
		let row = PlanConnection {
			id,
			tenant_id: owner.tenant_id(),
			owner_identity_id: owner.owner_identity_id(),
			provider: Provider::Chatgpt,
			client_id: client.to_owned(),
			account: account.to_owned(),
			secret_resource: resource.clone(),
			pinned_version: None,
			state: State::NeedsReconnection,
			access_expires_at: now,
			earliest_refresh_at: None,
			refresh_expires_at: now,
			connected_at: now,
			refreshed_at: None,
			revision: 1,
		};
		match self
			.repository
			.insert_registered(
				outside,
				&row,
				reconnecting,
				"plan_connection.registered",
				actor,
			)
			.await
		{
			Ok(created) => {
				if !created {
					// Another registration won the owner row; remove our unused resource.
					self.delete_resource(outside, row.tenant_id, &resource)
						.await;
				}
				Ok(created)
			}
			// The resource holds no tokens yet, but a row that was committed
			// without an answer to us names it.
			Err(error) => match self.repository.settled_row(outside, owner).await {
				Ok(Some(stored)) if stored.id == id => Ok(true),
				Ok(_) => {
					self.delete_resource(outside, row.tenant_id, &resource)
						.await;
					Err(error)
				}
				Err(_) => {
					tracing::warn!("an unconfirmed Plan Connection keeps its empty resource");
					Err(error)
				}
			},
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn write(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		client: String,
		account: String,
		issued: &Issued,
		lifetime: Duration,
		reconnecting: bool,
		actor: &str,
	) -> std::result::Result<Outcome, Unwritten> {
		let first = self
			.register(outside, owner, &client, &account, reconnecting, actor)
			.await?;
		let snapshot = self.snapshot(outside, owner).await?;
		let mut row = snapshot.row.ok_or_else(|| {
			Error::Conflict("the Plan Connection was disconnected while connecting".into())
		})?;
		let expected_revision = row.revision;
		let expected_generation = snapshot
			.claim
			.as_ref()
			.map_or(1, RefreshClaimState::generation);
		if matches!(snapshot.claim, Some(RefreshClaimState::Ending { .. }))
			&& claim_is_active(snapshot.claim.as_ref(), snapshot.db_now)
		{
			return Err(being_disconnected().into());
		}
		// A reconnection keeps the connection and its issued client, and must
		// authenticate the same ChatGPT account it was issued for.
		if row.client_id != client {
			return Err(
				Error::Invalid("Sign in with ChatGPT returned a different client".into()).into(),
			);
		}
		if row.account != account {
			return Err(Error::Conflict(
				"Sign in with ChatGPT authenticated a different ChatGPT account; \
				 disconnect this Plan Connection before connecting another account"
					.into(),
			)
			.into());
		}
		// Terminal cleanup removes the old pin before any uncertainty
		// evidence. If it was interrupted, a reconnect must durably retain
		// that missing-pin evidence before replacing it with a new grant.
		// Only this call's unchanged initial registration has no prior grant.
		if !first || row.revision != 1 {
			let versions = self
				.store
				.versions(outside, row.tenant_id, &row.secret_resource)
				.await?;
			let unresolved_claim = match &snapshot.claim {
				// The rotated pair is stored, so its grant is known and a later
				// disconnect revokes it.
				Some(
					RefreshClaimState::Dispatched {
						intent_version: intent,
						..
					}
					| RefreshClaimState::Uncertain {
						intent_version: Some(intent),
						..
					},
				) => self
					.stored_replacement(outside, &row, &versions, intent)
					.await
					.is_none(),
				Some(
					RefreshClaimState::Uncertain {
						intent_version: None,
						..
					}
					| RefreshClaimState::Ending { .. },
				) => true,
				Some(RefreshClaimState::Idle { .. } | RefreshClaimState::Claimed { .. }) | None => {
					false
				}
			};
			if unresolved_claim
				|| !row
					.pinned_version
					.as_ref()
					.is_some_and(|pin| versions.contains(pin))
			{
				// Always a version of its own: an interrupted disconnect may
				// still delete an earlier marker, but none written after it.
				self.mark_uncertain(outside, &row).await?;
			}
		}
		let now = Utc::now();
		let stale = self
			.stale_versions(outside, &row, None, Unpinned::Superseded)
			.await;
		let version = self
			.store
			.add_version(
				outside,
				owner.tenant_id(),
				&row.secret_resource,
				&Tokens::seal(issued),
			)
			.await?;
		row.pinned_version = Some(version.clone());
		row.state = State::Active;
		row.access_expires_at = now + lifetime;
		row.earliest_refresh_at = earliest_refresh(issued, row.access_expires_at);
		row.refresh_expires_at = now + domain::refresh_lifetime();
		row.connected_at = now;
		row.refreshed_at = None;
		row.revision += 1;
		let event = if first {
			"plan_connection.connected"
		} else {
			"plan_connection.reconnected"
		};
		if let Err(error) = self
			.repository
			.save_reconnected(
				outside,
				owner,
				expected_revision,
				expected_generation,
				&row,
				event,
				actor,
			)
			.await
		{
			match self.repository.settled_row(outside, owner).await {
				// The commit took effect and only its answer was lost.
				Ok(Some(stored)) if stored.pinned_version.as_ref() == Some(&version) => {}
				// Each change raises the revision by one, so a row that is not
				// past this one never held the new version.
				stored
					if error.is_refusal()
						|| stored.as_ref().is_ok_and(|stored| {
							stored
								.as_ref()
								.is_none_or(|stored| stored.revision <= row.revision)
						}) =>
				{
					self.destroy_quietly(outside, row.tenant_id, &version).await;
					return Err(Unwritten::Refused(error));
				}
				// The version is or was pinned, for all this call knows. A later
				// reconnection or disconnection finds it either way.
				Ok(_) | Err(_) => return Err(Unwritten::Unknown(error)),
			}
		}
		for version in stale {
			self.destroy_quietly(outside, row.tenant_id, &version).await;
		}
		Ok(if first {
			Outcome::Connected
		} else {
			Outcome::Reconnected
		})
	}

	/// Versions known to be superseded by the current pin or by a confirmed
	/// refresh outcome. Unresolved intents and unpinned replacements survive
	/// reconnects and terminal cleanup so disconnect can still revoke/report
	/// them. A newer connection revision alone cannot confirm an old grant.
	async fn stale_versions(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
		resolved_intent: Option<&str>,
		unpinned: Unpinned,
	) -> Vec<String> {
		let Ok(versions) = self
			.store
			.versions(outside, row.tenant_id, &row.secret_resource)
			.await
		else {
			return Vec::new();
		};
		let mut entries = std::collections::BTreeMap::new();
		for version in versions {
			let Ok(value) = self
				.reader
				.read(outside, row.tenant_id, &row.secret_resource, &version)
				.await
			else {
				continue;
			};
			if let Ok(entry) = StoredVersion::open(&value) {
				entries.insert(version, entry);
			}
		}
		// Follow only receipts in the committed pin's ancestry. Other receipts
		// may belong to a refresh interrupted before metadata committed.
		let mut committed = std::collections::BTreeSet::new();
		let mut pin = row.pinned_version.as_ref();
		while let Some(version) = pin {
			if !committed.insert(version.clone()) {
				break;
			}
			pin = match entries.get(version) {
				Some(StoredVersion::Tokens(Stored {
					rotation: Some(receipt),
					..
				})) => receipt.intent.pin.as_ref(),
				_ => None,
			};
		}
		let mut resolved = std::collections::BTreeSet::new();
		if let Some(intent) = resolved_intent {
			resolved.insert(intent.to_owned());
		}
		for (version, entry) in &entries {
			if let StoredVersion::Tokens(Stored {
				rotation: Some(receipt),
				..
			}) = entry && committed.contains(version)
			{
				resolved.insert(receipt.intent_version.clone());
			}
		}
		entries
			.into_iter()
			.filter_map(|(version, entry)| {
				let disposable = match entry {
					StoredVersion::Intent { .. } => resolved.contains(&version),
					StoredVersion::RevocationPending { .. } => false,
					StoredVersion::Tokens(Stored {
						rotation: Some(receipt),
						..
					}) => committed.contains(&version) || resolved.contains(&receipt.intent_version),
					StoredVersion::Tokens(_) => match unpinned {
						Unpinned::Superseded => true,
						Unpinned::Kept => committed.contains(&version),
					},
				};
				disposable.then_some(version)
			})
			.collect()
	}

	/// Revokes the grant at OpenAI, then deletes Aidash's copy. A revocation
	/// OpenAI did not confirm still deletes the copy and reports it.
	pub async fn disconnect(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		actor: &str,
	) -> Result<Disconnection> {
		let Some(ending) = self
			.repository
			.begin_disconnect(outside, owner, expected_revision)
			.await?
		else {
			return Err(Error::NotFound("Plan Connection not found".into()));
		};
		let revoked = self
			.end(
				outside,
				owner,
				&ending,
				true,
				"plan_connection.disconnected",
				actor,
			)
			.await?;
		Ok(Disconnection { revoked })
	}

	/// Revoke and erase the Personal Tenant's plan before deleting it.
	pub async fn retire(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		actor: &str,
	) -> Result<()> {
		let Some(ending) = self.repository.begin_retire(outside, owner).await? else {
			return Ok(());
		};
		// Gone means that a concurrent disconnect or retirement finished first.
		gone(
			self.end(
				outside,
				owner,
				&ending,
				false,
				"plan_connection.retired",
				actor,
			)
			.await
			.map(drop),
		)
	}

	/// Revokes the grant, then deletes the tokens and the connection, while
	/// the claim keeps every refresh and reconnection from committing. Returns
	/// whether OpenAI confirmed the revocation.
	async fn end(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		ending: &Ending,
		cancel_attempts: bool,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		if ending.row.tenant_id != owner.tenant_id()
			|| ending.row.owner_identity_id != owner.owner_identity_id()
			|| ending.row.provider != Provider::Chatgpt
			|| ending.row.id != ending.claim.connection
		{
			return Err(Error::Plan(Failure::NotConnected));
		}
		let ended: Result<bool> = async {
			// The row is the only pointer to the tokens: delete them first, so a
			// failed cleanup leaves the connection for a retried disconnect.
			let revoked = self.end_grants(outside, owner, ending).await?;
			self.repository
				.finish_disconnect(outside, &ending.row, cancel_attempts, event, actor)
				.await?;
			Ok(revoked)
		}
		.await;
		if ended.is_err() {
			// A release that fails leaves the claim to its lease.
			if self
				.repository
				.release_ending(outside, owner, ending.claim)
				.await
				.is_err()
			{
				tracing::warn!("the claim of an interrupted disconnect was not released");
			}
		}
		ended
	}

	/// Whether the connection admission pinned may serve a call now. Unlike
	/// [`Self::bearer`] it neither reads Plan Tokens nor refreshes them.
	pub async fn usable(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
	) -> Result<()> {
		let snapshot = self.snapshot(outside, owner).await?;
		let row = snapshot
			.row
			.filter(|row| row.holds(pin))
			.ok_or(Error::Plan(Failure::NotConnected))?;
		row.require_usable(*owner, Utc::now())
			.map(drop)
			.map_err(Error::Plan)
	}

	/// Records lost-key Plan versions before offline recovery removes them.
	/// A surviving current pin can still serve calls, but a token-free marker
	/// retains uncertainty about older unpinned grants through reconnection.
	pub async fn mark_unreadable(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		id: Uuid,
		pinned_lost: bool,
		actor: &str,
	) -> Result<()> {
		let snapshot = self.snapshot(outside, owner).await?;
		let Some(mut row) = snapshot.row.filter(|row| row.id == id) else {
			return Ok(());
		};
		let expected_revision = row.revision;
		let versions = self
			.store
			.versions(outside, row.tenant_id, &row.secret_resource)
			.await?;
		self.retain_uncertainty(outside, &row, &versions).await?;
		if pinned_lost && row.state != State::NeedsReconnection {
			row.state = State::NeedsReconnection;
			row.revision += 1;
			let _ = self
				.repository
				.save_state(
					outside,
					owner,
					expected_revision,
					&row,
					"plan_connection.needs_reconnection",
					actor,
				)
				.await?;
		}
		Ok(())
	}

	/// Preserve evidence before unavailable versions or a missing old pin
	/// can be replaced. This Store commit survives metadata rollback.
	async fn retain_uncertainty(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
		versions: &[String],
	) -> Result<()> {
		for version in versions {
			if let Ok(value) = self
				.reader
				.read(outside, row.tenant_id, &row.secret_resource, version)
				.await && matches!(StoredVersion::open(&value), Ok(StoredVersion::RevocationPending { revocation_unconfirmed }) if revocation_unconfirmed == row.id)
			{
				return Ok(());
			}
		}
		self.mark_uncertain(outside, row).await
	}

	/// The version in which the refresh that wrote `intent` stored the pair it
	/// was issued, if the intent that proves it is there too. An unreadable
	/// version proves nothing.
	async fn stored_replacement(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
		versions: &[String],
		intent: &str,
	) -> Option<String> {
		if !versions.iter().any(|version| version == intent) {
			return None;
		}
		for version in versions {
			if let Ok(value) = self
				.reader
				.read(outside, row.tenant_id, &row.secret_resource, version)
				.await && matches!(StoredVersion::open(&value), Ok(StoredVersion::Tokens(Stored { rotation: Some(rotation), .. })) if rotation.intent_version == intent)
			{
				return Some(version.clone());
			}
		}
		None
	}

	/// Stores the marker of a grant whose revocation is unconfirmed.
	async fn mark_uncertain(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
	) -> Result<()> {
		self.store
			.add_version(
				outside,
				row.tenant_id,
				&row.secret_resource,
				&StoredVersion::RevocationPending {
					revocation_unconfirmed: row.id,
				}
				.seal(),
			)
			.await?;
		Ok(())
	}

	/// The access token for one call on the connection admission pinned.
	/// Refreshes only when the token is about to expire, serialized durably
	/// across all workers and instances via a fenced database claim. During
	/// another call's refresh it serves the old token while that still works,
	/// and otherwise waits for the new one.
	pub async fn bearer(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
	) -> Result<SecretString> {
		self.access_inner(outside, owner, pin, false).await
	}

	/// Forces one refresh after OpenAI rejected the access token. Returns
	/// whether the caller may retry with the new token.
	pub async fn refresh_rejected(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
	) -> Result<bool> {
		self.access_inner(outside, owner, pin, true)
			.await
			.map(|_| true)
	}

	/// Checks the pin in a short transaction, reconciles any expired or
	/// uncertain claim, and coordinates refresh without holding any database
	/// transaction across Secret Store or OIDC HTTP calls.
	async fn access_inner(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
		mut force: bool,
	) -> Result<SecretString> {
		let mut reloads = 0usize;
		let mut wait = RefreshWait::default();
		loop {
			let snapshot = self.snapshot(outside, owner).await?;
			let mut row = snapshot
				.row
				.filter(|row| row.holds(pin))
				.ok_or(Error::Plan(Failure::NotConnected))?;
			force &= !wait.is_over(&row);
			let active_claim = claim_is_active(snapshot.claim.as_ref(), snapshot.db_now);
			if !active_claim {
				match self
					.recover_snapshot(
						outside,
						owner,
						&mut row,
						snapshot.claim.as_ref(),
						snapshot.db_now,
					)
					.await?
				{
					RecoveryOutcome::Recovered | RecoveryOutcome::Reload => {
						reloads += 1;
						if reloads >= MAX_SNAPSHOT_RELOADS {
							return Err(plan_unavailable());
						}
						force = false;
						continue;
					}
					RecoveryOutcome::NeedsReconnection => {
						return Err(Error::Plan(Failure::NeedsReconnection));
					}
					RecoveryOutcome::Clean => {}
				}
			}
			if row.state != State::Active {
				let failure = if row.state == State::Ineligible {
					Failure::Ineligible
				} else {
					Failure::NeedsReconnection
				};
				return Err(Error::Plan(failure));
			}
			let now = Utc::now();
			let version = match row.require_usable(*owner, now) {
				Ok(version) => version.to_owned(),
				// Unused past its refresh lifetime: record that it needs
				// reconnection and destroy its tokens, not only refuse the call.
				Err(Failure::NeedsReconnection) if row.state == State::Active => {
					if active_claim {
						wait.pause(&row).await?;
						continue;
					}
					self.discard(outside, owner, row, State::NeedsReconnection, None, None)
						.await?;
					return Err(Error::Plan(Failure::NeedsReconnection));
				}
				Err(failure) => return Err(Error::Plan(failure)),
			};
			let still_works = !force
				&& (!row.needs_refresh(now)
					|| row.access_expires_at > now + Duration::seconds(ACCESS_LEEWAY_SECONDS));
			if active_claim && !still_works {
				wait.pause(&row).await?;
				continue;
			}
			// OpenAI may refuse a refresh before its `earliest_refresh_at`, and
			// a refused refresh would end the grant: wait instead.
			if force && !row.may_refresh(now) {
				return Err(plan_unavailable());
			}
			let tokens = match self.tokens(outside, &row, &version).await {
				Ok(tokens) => tokens,
				// Whoever holds the claim is replacing or deleting this version
				// and records the outcome itself.
				Err(Error::Invalid(_)) if active_claim => {
					wait.pause(&row).await?;
					continue;
				}
				// The Store rejects this pin for good: a discard destroyed its
				// version but lost the transition, or its Master Key is gone.
				// Record the reconnection instead of failing every call on it.
				Err(Error::Invalid(_)) => {
					let expected_revision = row.revision;
					row.state = State::NeedsReconnection;
					row.revision += 1;
					if self
						.repository
						.save_state(
							outside,
							owner,
							expected_revision,
							&row,
							"plan_connection.needs_reconnection",
							SYSTEM_ACTOR,
						)
						.await?
					{
						return Err(Error::Plan(Failure::NeedsReconnection));
					}
					// Another worker replaced the pin and destroyed the version
					// this call was reading: the connection is fine, read it again.
					reloads += 1;
					if reloads >= MAX_SNAPSHOT_RELOADS {
						return Err(plan_unavailable());
					}
					force = false;
					continue;
				}
				Err(error) => return Err(error),
			};
			if active_claim || (!force && !row.needs_refresh(now)) {
				return Ok(tokens.access);
			}
			let lease = Duration::seconds(REFRESH_LEASE_SECONDS);
			match self
				.repository
				.acquire_refresh_claim(outside, owner, pin, row.revision, lease)
				.await?
			{
				ClaimOutcome::Busy if still_works => return Ok(tokens.access),
				ClaimOutcome::Busy => wait.pause(&row).await?,
				ClaimOutcome::Moved => {
					reloads += 1;
					if reloads >= MAX_SNAPSHOT_RELOADS {
						return Err(plan_unavailable());
					}
					force = false;
				}
				ClaimOutcome::Uncertain {
					generation,
					base_revision,
					intent_version,
				} => {
					match self
						.reconcile_uncertain(
							outside,
							owner,
							&mut row,
							generation,
							base_revision,
							intent_version,
						)
						.await?
					{
						RecoveryOutcome::Recovered | RecoveryOutcome::Reload => {
							reloads += 1;
							if reloads >= MAX_SNAPSHOT_RELOADS {
								return Err(plan_unavailable());
							}
							force = false;
							continue;
						}
						RecoveryOutcome::NeedsReconnection => {
							return Err(Error::Plan(Failure::NeedsReconnection));
						}
						RecoveryOutcome::Clean => {
							reloads += 1;
							if reloads >= MAX_SNAPSHOT_RELOADS {
								return Err(plan_unavailable());
							}
							continue;
						}
					}
				}
				ClaimOutcome::Acquired(claim) => {
					// The old refresh token is spent once OpenAI has rotated
					// it. A Run cancelled after that must not take the only
					// copy of the new one with it.
					let (service, owner) = (self.clone(), *owner);
					let refresh = spawn_shielded_root(outside, move |outside| {
						Box::pin(async move {
							service
								.refresh_claimed(outside, &owner, row, tokens, claim, lease, now)
								.await
						})
					});
					let refreshed = refresh.try_join().await.map_err(|_| plan_unavailable())?;
					refreshed.apply_refusal_note();
					return refreshed.value;
				}
			}
		}
	}

	async fn recover_snapshot(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		row: &mut PlanConnection,
		claim: Option<&RefreshClaimState>,
		db_now: DateTime<Utc>,
	) -> Result<RecoveryOutcome> {
		if row.state != State::Active && !matches!(claim, Some(RefreshClaimState::Uncertain { .. }))
		{
			return Ok(RecoveryOutcome::Clean);
		}
		match claim {
			Some(RefreshClaimState::Claimed {
				claim: expired,
				lease_until,
			}) if *lease_until <= db_now => {
				if !self
					.repository
					.mark_refresh_uncertain(
						outside,
						owner,
						Some(*expired),
						row.revision,
						None,
						None,
						None,
					)
					.await?
				{
					return Ok(RecoveryOutcome::Reload);
				}
				self.reconcile_uncertain(
					outside,
					owner,
					row,
					expired.generation + 1,
					expired.base_revision,
					None,
				)
				.await
			}
			Some(RefreshClaimState::Dispatched {
				claim: expired,
				lease_until,
				intent_version,
			}) if *lease_until <= db_now => {
				if !self
					.repository
					.mark_refresh_uncertain(
						outside,
						owner,
						Some(*expired),
						row.revision,
						None,
						Some(intent_version.clone()),
						None,
					)
					.await?
				{
					return Ok(RecoveryOutcome::Reload);
				}
				self.reconcile_uncertain(
					outside,
					owner,
					row,
					expired.generation + 1,
					expired.base_revision,
					Some(intent_version.clone()),
				)
				.await
			}
			Some(RefreshClaimState::Uncertain {
				generation,
				base_revision,
				intent_version,
			}) => {
				self.reconcile_uncertain(
					outside,
					owner,
					row,
					*generation,
					*base_revision,
					intent_version.clone(),
				)
				.await
			}
			Some(RefreshClaimState::Ending {
				claim: expired,
				lease_until,
				intent_version,
			}) if *lease_until <= db_now => {
				if !self
					.repository
					.mark_refresh_uncertain(
						outside,
						owner,
						None,
						row.revision,
						Some(expired.generation),
						intent_version.clone(),
						None,
					)
					.await?
				{
					return Ok(RecoveryOutcome::Reload);
				}
				self.reconcile_uncertain(
					outside,
					owner,
					row,
					expired.generation + 1,
					expired.base_revision,
					intent_version.clone(),
				)
				.await
			}
			Some(RefreshClaimState::Claimed { .. })
			| Some(RefreshClaimState::Dispatched { .. })
			| Some(RefreshClaimState::Ending { .. }) => Ok(RecoveryOutcome::Clean),
			Some(RefreshClaimState::Idle { generation }) => {
				self.reconcile_store(
					outside,
					owner,
					row,
					RecoverySource::StoreOnly(Some(*generation)),
				)
				.await
			}
			None => {
				self.reconcile_store(outside, owner, row, RecoverySource::StoreOnly(None))
					.await
			}
		}
	}

	async fn scan_recovery(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
		base: &RefreshIntent,
	) -> Result<(bool, Vec<String>, Vec<(String, Replacement)>)> {
		let mut intents = Vec::new();
		let mut replacements = Vec::new();
		let versions = self
			.store
			.versions(outside, row.tenant_id, &row.secret_resource)
			.await?;
		let pinned_exists = row
			.pinned_version
			.as_ref()
			.is_some_and(|pin| versions.contains(pin));
		for version in versions {
			if row.pinned_version.as_ref() == Some(&version) {
				continue;
			}
			let value = match self
				.reader
				.read(outside, row.tenant_id, &row.secret_resource, &version)
				.await
			{
				Ok(value) => value,
				Err(error @ Error::Invalid(_)) => {
					// A completed refresh cleans up after releasing its claim.
					// Ignore a version it removed after this scan listed it,
					// but keep failures for versions that still exist.
					if !self
						.store
						.versions(outside, row.tenant_id, &row.secret_resource)
						.await?
						.contains(&version)
					{
						continue;
					}
					return Err(error);
				}
				Err(error) => return Err(error),
			};
			match StoredVersion::open(&value)? {
				StoredVersion::Intent { refresh_intent } if refresh_intent == *base => {
					intents.push(version)
				}
				StoredVersion::Tokens(Stored {
					rotation: Some(rotation),
					..
				}) if rotation.intent == *base => replacements.push((version, rotation)),
				_ => {}
			}
		}
		Ok((pinned_exists, intents, replacements))
	}

	/// Reconciles an `uncertain` claim against the Secret Store without ever
	/// re-sending a rotating refresh token.
	async fn reconcile_uncertain(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		row: &mut PlanConnection,
		generation: i64,
		base_revision: i64,
		intent_version: Option<String>,
	) -> Result<RecoveryOutcome> {
		if row.state != State::Active {
			return self
				.recover_given_up(
					outside,
					owner,
					row,
					generation,
					base_revision,
					intent_version.as_deref(),
				)
				.await;
		}
		if row.revision != base_revision {
			return Ok(RecoveryOutcome::Reload);
		}
		self.reconcile_store(
			outside,
			owner,
			row,
			RecoverySource::Uncertain {
				generation,
				intent_version,
			},
		)
		.await
	}

	/// Adopts the pair of a refresh that stored it only after another caller had
	/// recorded that the connection needs reconnection. That record is the one
	/// change since the refresh's base: a reconnection, a disconnect or a
	/// discard leaves another revision, claim or pin. Anything short of that
	/// refresh's own pair leaves the connection as it was recorded.
	async fn recover_given_up(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		row: &mut PlanConnection,
		generation: i64,
		base_revision: i64,
		intent_version: Option<&str>,
	) -> Result<RecoveryOutcome> {
		if row.state != State::NeedsReconnection
			|| row.pinned_version.is_none()
			|| row.revision != base_revision.saturating_add(1)
		{
			return Ok(RecoveryOutcome::Clean);
		}
		let base = RefreshIntent::at(row, base_revision);
		let (pinned_exists, intents, replacements) =
			match self.scan_recovery(outside, row, &base).await {
				Ok(found) => found,
				// An unreadable version proves nothing, and the state that asks
				// the owner to reconnect must stay readable.
				Err(Error::Invalid(_)) => return Ok(RecoveryOutcome::Clean),
				Err(error) => return Err(error),
			};
		match Recovery::plan(pinned_exists, &intents, replacements, |(_, r)| {
			&r.intent_version
		}) {
			Recovery::Commit((version, replacement))
				if intent_version.is_none_or(|recorded| recorded == replacement.intent_version) =>
			{
				self.commit_replacement(outside, owner, row, Some(generation), version, replacement)
					.await
			}
			_ => Ok(RecoveryOutcome::Clean),
		}
	}

	/// Pins a stored `replacement`, unless the connection changed since `row`
	/// was read. The next refresh cleans up what it supersedes.
	async fn commit_replacement(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		row: &mut PlanConnection,
		expected_generation: Option<i64>,
		version: String,
		replacement: Replacement,
	) -> Result<RecoveryOutcome> {
		let expected_revision = row.revision;
		row.state = State::Active;
		row.pinned_version = Some(version);
		row.access_expires_at = replacement.access_expires_at;
		row.earliest_refresh_at = replacement.earliest_refresh_at;
		row.refresh_expires_at = replacement.refresh_expires_at;
		row.refreshed_at = Some(replacement.refreshed_at);
		row.revision += 1;
		if self
			.repository
			.commit_recovered(
				outside,
				owner,
				expected_revision,
				expected_generation,
				row,
				"plan_connection.refreshed",
				SYSTEM_ACTOR,
			)
			.await?
		{
			Ok(RecoveryOutcome::Recovered)
		} else {
			Ok(RecoveryOutcome::Reload)
		}
	}

	async fn reconcile_store(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		row: &mut PlanConnection,
		source: RecoverySource,
	) -> Result<RecoveryOutcome> {
		let expected_revision = row.revision;
		let base = RefreshIntent::for_row(row);
		let (pinned_exists, intents, replacements) =
			self.scan_recovery(outside, row, &base).await?;
		let recovery = Recovery::plan(pinned_exists, &intents, replacements, |(_, r)| {
			&r.intent_version
		});
		let clean = matches!(recovery, Recovery::Current);
		let (expected_generation, intent_version) = match source {
			RecoverySource::StoreOnly(expected_generation) => {
				if clean {
					return Ok(RecoveryOutcome::Clean);
				}
				(expected_generation, intents.into_iter().next())
			}
			RecoverySource::Uncertain {
				generation,
				intent_version,
			} => {
				// Only a claim that expired before `mark_refresh_dispatched` committed
				// AND has zero intent/replacement records in the Secret Store is proven
				// undispatched and safe to return to `idle`.
				if clean && intent_version.is_none() {
					return if self
						.repository
						.release_undispatched_expired_claim(
							outside,
							owner,
							generation,
							expected_revision,
						)
						.await?
					{
						Ok(RecoveryOutcome::Clean)
					} else {
						Ok(RecoveryOutcome::Reload)
					};
				}
				(Some(generation), intent_version)
			}
		};
		if let Recovery::Commit((version, replacement)) = recovery {
			return self
				.commit_replacement(
					outside,
					owner,
					row,
					expected_generation,
					version,
					replacement,
				)
				.await;
		}
		row.state = State::NeedsReconnection;
		row.revision += 1;
		let update = StateUpdate {
			row: row.clone(),
			event: "plan_connection.needs_reconnection",
			actor: SYSTEM_ACTOR.to_owned(),
		};
		if self
			.repository
			.mark_refresh_uncertain(
				outside,
				owner,
				None,
				expected_revision,
				expected_generation,
				intent_version,
				Some(update),
			)
			.await?
		{
			Ok(RecoveryOutcome::NeedsReconnection)
		} else {
			Ok(RecoveryOutcome::Reload)
		}
	}

	/// Takes back a refresh that did not spend its token. The intent goes
	/// first: one left behind reads as an interrupted refresh, which ends the
	/// connection, and so does a claim still dispatched with it.
	async fn withdraw_intent(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		let mut waits = RETRY_WAITS.iter();
		while let Err(error) = gone(
			self.store
				.destroy(outside, owner.tenant_id(), intent_version)
				.await,
		) {
			if !may_retry(outside.is_usable(), &error, &mut waits).await {
				return Err(error);
			}
		}
		// Whether the dispatch was recorded is unknown if its commit failed.
		for recorded in [Some(intent_version.to_owned()), None] {
			let mut waits = RETRY_WAITS.iter();
			loop {
				match self
					.repository
					.release_refresh_claim(outside, owner, claim, recorded.clone())
					.await
				{
					Ok(true) => return Ok(()),
					Ok(false) => break,
					Err(error) => {
						if !may_retry(outside.is_usable(), &error, &mut waits).await {
							return Err(error);
						}
					}
				}
			}
		}
		Ok(())
	}

	/// Stores the rotated pair, of which the caller holds the only copy. A
	/// failed write may have landed, and recovery refuses to choose between two
	/// copies, so each further try first looks for the last one.
	async fn store_replacement(
		&self,
		outside: &mut crate::OutsideTx,
		row: &PlanConnection,
		intent_version: &str,
		replacement: &SecretString,
	) -> Result<String> {
		let mut waits = RETRY_WAITS.iter();
		loop {
			let error = match self
				.store
				.add_version(outside, row.tenant_id, &row.secret_resource, replacement)
				.await
			{
				Ok(version) => return Ok(version),
				Err(error) => error,
			};
			if !may_retry(outside.is_usable(), &error, &mut waits).await {
				return Err(error);
			}
			if let Ok(versions) = self
				.store
				.versions(outside, row.tenant_id, &row.secret_resource)
				.await && let Some(version) = self
				.stored_replacement(outside, row, &versions, intent_version)
				.await
			{
				return Ok(version);
			}
		}
	}

	/// Commits the refreshed `row`, whose pair is durable. If every try fails,
	/// the next call recovers it from the Store.
	async fn commit_rotation(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent_version: &str,
		row: &PlanConnection,
	) -> Result<CommitRefreshOutcome> {
		let mut waits = RETRY_WAITS[..2].iter();
		let mut retried = false;
		loop {
			match self
				.repository
				.commit_refreshed(
					outside,
					owner,
					claim,
					intent_version,
					row,
					"plan_connection.refreshed",
					SYSTEM_ACTOR,
				)
				.await
			{
				// The earlier try committed and only its answer was lost.
				Ok(CommitRefreshOutcome::Stale)
					if retried
						&& self.snapshot(outside, owner).await?.row.is_some_and(|now| {
							now.id == row.id && now.pinned_version == row.pinned_version
						}) =>
				{
					return Ok(CommitRefreshOutcome::Committed);
				}
				Ok(outcome) => return Ok(outcome),
				Err(error) => {
					if !may_retry(outside.is_usable(), &error, &mut waits).await {
						return Err(error);
					}
					retried = true;
				}
			}
		}
	}

	/// Runs on a task that outlives its caller; see [`Self::access_inner`].
	#[allow(clippy::too_many_arguments)]
	async fn refresh_claimed(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		mut row: PlanConnection,
		tokens: Tokens,
		claim: RefreshClaim,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<SecretString> {
		let intent = RefreshIntent::for_row(&row);
		let intent_version = match self
			.store
			.add_version(
				outside,
				row.tenant_id,
				&row.secret_resource,
				&StoredVersion::Intent {
					refresh_intent: intent.clone(),
				}
				.seal(),
			)
			.await
		{
			Ok(version) => version,
			Err(error) => {
				let _ = self
					.repository
					.release_refresh_claim(outside, owner, claim, None)
					.await;
				return Err(error);
			}
		};
		// Commit dispatch state BEFORE calling the OIDC provider, closing the
		// database transaction completely before any network I/O.
		match self
			.repository
			.mark_refresh_dispatched(outside, owner, claim, &intent_version, lease)
			.await
		{
			Ok(true) => {}
			// Claim was lost before dispatch committed; the provider was never called.
			Ok(false) => {
				self.destroy_quietly(outside, row.tenant_id, &intent_version)
					.await;
				return Err(plan_unavailable());
			}
			Err(error) => {
				if outside.is_usable() {
					let _ = self
						.withdraw_intent(outside, owner, claim, &intent_version)
						.await;
				}
				return Err(error);
			}
		}
		let rotation = aidash_domain::rotation::Intent::written(&intent_version);
		let issued = match outside
			.exclusive(async || {
				self.authorization
					.refresh(&row.client_id, &tokens.refresh)
					.await
			})
			.await
		{
			Ok(issued) => issued,
			Err(RefreshFailure::Terminal) => {
				if let Err(error) = self
					.discard(
						outside,
						owner,
						row.clone(),
						State::NeedsReconnection,
						Some(&intent_version),
						Some(claim),
					)
					.await
				{
					// Terminal failure is confirmed; mark uncertain without
					// changing `row.state` so the next call reconciles immediately
					// instead of waiting for lease expiry or retrying refresh.
					let _ = self
						.repository
						.mark_refresh_uncertain(
							outside,
							owner,
							Some(claim),
							row.revision,
							None,
							Some(intent_version),
							None,
						)
						.await;
					return Err(error);
				}
				return Err(Error::Plan(Failure::NeedsReconnection));
			}
			Err(RefreshFailure::Unavailable(error)) => {
				// The token is unspent. A cleanup that keeps failing is
				// conservatively treated like an interrupted request on restart.
				self.withdraw_intent(outside, owner, claim, &intent_version)
					.await?;
				return Err(error);
			}
			Err(RefreshFailure::Ambiguous(error)) => {
				let expected_revision = row.revision;
				row.state = State::NeedsReconnection;
				row.revision += 1;
				let _ = self
					.repository
					.mark_refresh_uncertain(
						outside,
						owner,
						Some(claim),
						expected_revision,
						None,
						Some(intent_version),
						Some(StateUpdate {
							row,
							event: "plan_connection.needs_reconnection",
							actor: SYSTEM_ACTOR.to_owned(),
						}),
					)
					.await?;
				return Err(error);
			}
		};
		// A refresh omits `scope` to keep the grant; a reported scope set
		// without plan usage means the grant no longer authorizes it.
		if issued
			.scope
			.as_deref()
			.is_some_and(|scope| !domain::grants_plan_usage(scope))
		{
			return Err(self
				.abandon_rotation(
					outside,
					owner,
					&row,
					&issued,
					&intent_version,
					claim,
					Error::Plan(Failure::NeedsReconnection),
				)
				.await);
		}
		let lifetime = match issued_lifetime(&issued) {
			Ok(lifetime) => lifetime,
			Err(error) => {
				return Err(self
					.abandon_rotation(outside, owner, &row, &issued, &intent_version, claim, error)
					.await);
			}
		};
		let stale = self
			.stale_versions(outside, &row, Some(&intent_version), Unpinned::Superseded)
			.await;
		let replacement = StoredVersion::Tokens(Stored {
			access_token: issued.access_token.expose_secret().to_owned(),
			refresh_token: issued.refresh_token.expose_secret().to_owned(),
			rotation: Some(Replacement {
				intent_version: intent_version.clone(),
				intent,
				access_expires_at: now + lifetime,
				earliest_refresh_at: earliest_refresh(&issued, now + lifetime),
				refresh_expires_at: now + domain::refresh_lifetime(),
				refreshed_at: now,
			}),
		});
		// Store the rotated pair before anything else: the old refresh token
		// is already spent.
		let receipt = rotation.received(replacement);
		let version = match self
			.store_replacement(outside, &row, &intent_version, &receipt.value().seal())
			.await
		{
			Ok(version) => version,
			// This token can no longer call out to revoke the grant. The write
			// may have landed, so the next call looks for it.
			Err(error) if !outside.is_usable() => return Err(error),
			Err(error) => {
				return Err(self
					.abandon_rotation(outside, owner, &row, &issued, &intent_version, claim, error)
					.await);
			}
		};
		let version = receipt.persisted(version);
		row.pinned_version = Some(version.pin().to_owned());
		row.access_expires_at = now + lifetime;
		row.earliest_refresh_at = earliest_refresh(&issued, row.access_expires_at);
		row.refresh_expires_at = now + domain::refresh_lifetime();
		row.refreshed_at = Some(now);
		row.revision += 1;
		// Fenced metadata commit. If ownership was lost or expired, keep the
		// durable replacement in the Secret Store so recovery or disconnect can
		// adopt or revoke it without replaying the spent token.
		match self
			.commit_rotation(outside, owner, claim, &intent_version, &row)
			.await?
		{
			CommitRefreshOutcome::Committed => {
				let _ = version.committed();
				for version in stale {
					self.destroy_quietly(outside, row.tenant_id, &version).await;
				}
				Ok(issued.access_token)
			}
			// The next attempt finds the outcome: a durable replacement that it
			// adopts, a reconnected grant, or an ended connection.
			CommitRefreshOutcome::Stale | CommitRefreshOutcome::Expired => Err(plan_unavailable()),
		}
	}

	/// A refresh whose rotated pair could not be kept. The old refresh token
	/// is spent, so the connection cannot be used again: the new grant is
	/// revoked rather than left live at OpenAI, and the connection asks for
	/// reconnection. Every stored version, including any written for the new
	/// pair, is destroyed only after confirmed revocation. Otherwise the intent
	/// remains as evidence of an unknown grant.
	#[allow(clippy::too_many_arguments)]
	async fn abandon_rotation(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		spent: &PlanConnection,
		issued: &Issued,
		intent_version: &str,
		claim: RefreshClaim,
		error: Error,
	) -> Error {
		let revoked = outside
			.exclusive(async || {
				self.authorization
					.revoke(&spent.client_id, &issued.refresh_token)
					.await
			})
			.await
			.is_ok();
		let recovered = async {
			let snapshot = self.snapshot(outside, owner).await?;
			// Only the state and claim whose token was spent: a reconnect or
			// newer generation keeps its grant untouched.
			let Some(mut row) = snapshot.row.filter(|row| {
				row.id == spent.id
					&& row.revision == spent.revision
					&& row.pinned_version == spent.pinned_version
			}) else {
				return Ok(());
			};
			if !claim_matches(snapshot.claim.as_ref(), claim) {
				return Ok(());
			}
			if revoked {
				self.discard(
					outside,
					owner,
					row,
					State::NeedsReconnection,
					Some(intent_version),
					Some(claim),
				)
				.await
			} else {
				let expected_revision = row.revision;
				row.state = State::NeedsReconnection;
				row.revision += 1;
				let _ = self
					.repository
					.mark_refresh_uncertain(
						outside,
						owner,
						Some(claim),
						expected_revision,
						None,
						Some(intent_version.to_owned()),
						Some(StateUpdate {
							row,
							event: "plan_connection.needs_reconnection",
							actor: SYSTEM_ACTOR.to_owned(),
						}),
					)
					.await?;
				Ok(())
			}
		}
		.await;
		match recovered {
			Ok(()) => Error::Plan(Failure::NeedsReconnection),
			Err(_) => {
				tracing::warn!(
					"a Plan Connection whose refresh could not be stored was not marked for reconnection"
				);
				error
			}
		}
	}

	/// Marks the connection [`State::Ineligible`] after OpenAI reported that
	/// the owner's plan cannot be used; its owner is notified by the event.
	pub async fn mark_ineligible(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
	) -> Result<()> {
		let mut reported = None;
		for _ in 0..MAX_SNAPSHOT_RELOADS {
			let snapshot = self.snapshot(outside, owner).await?;
			let Some(mut row) = snapshot
				.row
				.filter(|row| row.holds(pin) && row.state == State::Active)
			else {
				return Ok(());
			};
			// Its row must stay as it is for the disconnect that deletes it.
			if matches!(snapshot.claim, Some(RefreshClaimState::Ending { .. }))
				&& claim_is_active(snapshot.claim.as_ref(), snapshot.db_now)
			{
				return Ok(());
			}
			// A refresh that commits meanwhile keeps the reported grant, so the
			// mark is tried again; a grant connected later was never reported.
			if *reported.get_or_insert(row.connected_at) != row.connected_at {
				return Ok(());
			}
			let expected_revision = row.revision;
			row.state = State::Ineligible;
			row.revision += 1;
			if self
				.repository
				.save_state(
					outside,
					owner,
					expected_revision,
					&row,
					"plan_connection.ineligible",
					SYSTEM_ACTOR,
				)
				.await?
			{
				return Ok(());
			}
		}
		Err(plan_unavailable())
	}

	/// The owner's ChatGPT model list, read with their own Plan Connection.
	pub async fn models(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Vec<PlanModel>> {
		let snapshot = self.snapshot(outside, owner).await?;
		let pin = &snapshot
			.row
			.map(|row| row.pin())
			.ok_or(Error::Plan(Failure::NotConnected))?;
		let access = self.bearer(outside, owner, pin).await?;
		let result = match self.authorization.models(&access).await {
			// OpenAI can reject an access token before its recorded expiry.
			// As for inference, one forced refresh decides whether the owner
			// must reconnect.
			Err(Error::Plan(Failure::NeedsReconnection)) => {
				let access = self.access_inner(outside, owner, pin, true).await?;
				match self.authorization.models(&access).await {
					// OpenAI asks for a new sign-in only after a terminal refresh
					// error or a confirmed revocation; a fresh token's rejection
					// is neither.
					Err(Error::Plan(Failure::NeedsReconnection)) => Err(plan_unavailable()),
					result => result,
				}
			}
			result => result,
		};
		if matches!(result, Err(Error::Plan(Failure::Ineligible))) {
			self.mark_ineligible(outside, owner, pin).await?;
		}
		result
	}

	/// Ends use after a rejected refresh. Superseded tokens are destroyed;
	/// unresolved grants stay reachable for disconnect. The issued client is
	/// kept for reconnection.
	async fn discard(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		mut row: PlanConnection,
		state: State,
		resolved_intent: Option<&str>,
		claim: Option<RefreshClaim>,
	) -> Result<()> {
		// Recheck claim ownership and revision before deleting any Secret Store
		// version so a stale worker never destroys a replacement grant.
		let snapshot = self.snapshot(outside, owner).await?;
		let Some(current) = snapshot
			.row
			.filter(|current| current.id == row.id && current.revision == row.revision)
		else {
			return Ok(());
		};
		match claim {
			Some(expected) => {
				if !claim_matches(snapshot.claim.as_ref(), expected) {
					return Ok(());
				}
			}
			None => {
				if claim_is_active(snapshot.claim.as_ref(), snapshot.db_now) {
					return Err(plan_unavailable());
				}
			}
		}
		let expected_revision = current.revision;
		let event = match state {
			State::Ineligible => "plan_connection.ineligible",
			State::Active | State::NeedsReconnection => "plan_connection.needs_reconnection",
		};
		row.state = state;
		// These versions are destroyed before the transition commits, so a
		// grant that a concurrent reconnection stored but has not pinned yet
		// must not be among them.
		let mut versions = self
			.stale_versions(outside, &row, resolved_intent, Unpinned::Kept)
			.await;
		let pinned = row.pinned_version.take();
		row.revision = expected_revision + 1;
		// Destroy the pinned version last so until then it stays readable for
		// retries if cleanup fails.
		versions.sort_by_key(|version| Some(version) == pinned.as_ref());
		for version in versions {
			gone(self.store.destroy(outside, row.tenant_id, &version).await)?;
		}
		let _ = self
			.repository
			.finish_discard(
				outside,
				owner,
				claim,
				expected_revision,
				&row,
				event,
				SYSTEM_ACTOR,
			)
			.await?;
		Ok(())
	}

	/// Revokes and deletes every stored version of an ending connection, then
	/// its resource. Returns whether OpenAI confirmed every revocation.
	async fn end_grants(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		ending: &Ending,
	) -> Result<bool> {
		let row = &ending.row;
		let mut versions = self.ending_versions(outside, owner, ending).await?;
		let mut revoked = true;
		for _ in 0..ENDING_ROUNDS {
			revoked &= self
				.revoke_versions(outside, owner, ending, &versions)
				.await?;
			self.delete_versions(outside, owner, ending, versions)
				.await?;
			// A refresh this ending interrupted may have stored its new pair.
			versions = self.ending_versions(outside, owner, ending).await?;
			if versions.is_empty() {
				break;
			}
		}
		gone(
			self.store
				.delete_emptied(outside, row.tenant_id, &row.secret_resource)
				.await,
		)?;
		Ok(revoked)
	}

	/// The versions this ending may revoke and delete. The claim is confirmed
	/// after the listing: while it lasts no reconnection commits, so nothing
	/// in the list belongs to a later generation. A version that is not in the
	/// list is never touched, however late the ending resumes.
	async fn ending_versions(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		ending: &Ending,
	) -> Result<Vec<String>> {
		let row = &ending.row;
		let versions = match self
			.store
			.versions(outside, row.tenant_id, &row.secret_resource)
			.await
		{
			Err(Error::NotFound(_)) => Vec::new(),
			versions => versions?,
		};
		self.repository
			.extend_ending(outside, owner, ending.claim)
			.await?;
		Ok(versions)
	}

	/// Revokes the grants of `versions`. The claim is renewed before each
	/// revocation, an external call of its own length. Returns whether OpenAI
	/// confirmed all of them.
	async fn revoke_versions(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		ending: &Ending,
		versions: &[String],
	) -> Result<bool> {
		let row = &ending.row;
		let mut confirmed = row
			.pinned_version
			.as_ref()
			.is_some_and(|pin| versions.contains(pin));
		let mut intents = Vec::new();
		let mut replacements = Vec::new();
		for version in versions {
			let stored = match self
				.reader
				.read(outside, row.tenant_id, &row.secret_resource, version)
				.await
			{
				Ok(value) => StoredVersion::open(&value),
				Err(error) => Err(error),
			};
			match stored {
				Ok(StoredVersion::Tokens(tokens)) => {
					self.repository
						.extend_ending(outside, owner, ending.claim)
						.await?;
					if outside
						.exclusive(async || {
							self.authorization
								.revoke(&row.client_id, &tokens.refresh_token.into())
								.await
						})
						.await
						.is_err()
					{
						confirmed = false;
					}
					if let Some(rotation) = tokens.rotation {
						replacements.push(rotation);
					}
				}
				Ok(StoredVersion::Intent { refresh_intent }) => {
					intents.push((version, refresh_intent))
				}
				Ok(StoredVersion::RevocationPending { .. }) => confirmed = false,
				Err(_) => confirmed = false,
			}
		}
		// RFC 7009 success for an old token says nothing about an unknown
		// replacement. A missing local receipt leaves revocation unconfirmed.
		Ok(confirmed
			&& intents.iter().all(|(version, intent)| {
				replacements.iter().any(|replacement| {
					replacement.intent_version == **version && replacement.intent == *intent
				})
			}))
	}

	async fn revoke_quietly(
		&self,
		outside: &mut crate::OutsideTx,
		client: &str,
		refresh: &SecretString,
	) {
		if outside
			.exclusive(async || self.authorization.revoke(client, refresh).await)
			.await
			.is_err()
		{
			tracing::warn!("Plan Connection revocation was not confirmed");
		}
	}

	/// Deletes `versions`. One that is already gone counts as deleted, so a
	/// retried cleanup completes. Each deletion is an external call of its own
	/// length, so the claim is renewed before it.
	async fn delete_versions(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Scope,
		ending: &Ending,
		mut versions: Vec<String>,
	) -> Result<()> {
		let row = &ending.row;
		// Once any uncertainty evidence is deleted, a failed metadata deletion
		// must still be unconfirmed on retry. Remove the committed pin first;
		// a row without a pin is never proof of upstream revocation either.
		// Reconnect preserves a missing pin as a durable uncertainty marker
		// before writing a new grant, so it cannot erase this evidence.
		versions.sort_by_key(|version| Some(version) != row.pinned_version.as_ref());
		for version in versions {
			self.repository
				.extend_ending(outside, owner, ending.claim)
				.await?;
			gone(self.store.destroy(outside, row.tenant_id, &version).await)?;
		}
		Ok(())
	}

	async fn destroy_quietly(
		&self,
		outside: &mut crate::OutsideTx,
		tenant_id: TenantId,
		version: &str,
	) {
		if self
			.store
			.destroy(outside, tenant_id, version)
			.await
			.is_err()
		{
			tracing::warn!("Plan Token version cleanup failed");
		}
	}

	async fn delete_resource(
		&self,
		outside: &mut crate::OutsideTx,
		tenant_id: TenantId,
		resource: &str,
	) {
		if self
			.store
			.delete(outside, tenant_id, resource)
			.await
			.is_err()
		{
			tracing::warn!("Plan Token resource cleanup failed");
		}
	}
}

#[cfg(test)]
mod tests;
