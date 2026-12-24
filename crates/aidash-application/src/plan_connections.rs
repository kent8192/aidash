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
//! reconnection.
use crate::{
	Error, OutsideTx, Result,
	provider_access::KeyMaterialReader,
	provider_authorization::{challenge, random_secret},
	provider_credentials::Store,
};
use aidash_domain::plan_connections::{
	self as domain, Callback, CallbackResult, Failure, MappedIdentity, Pin, PlanConnection,
	PlanModel, State,
};
use aidash_domain::provider_credentials::Provider;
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

/// Bounded retry count when concurrent writers advance revision/generation
/// while reading or reconciling a connection snapshot.
const MAX_SNAPSHOT_RELOADS: usize = 4;

/// The subject that owns a Plan Connection, in its Tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
	pub tenant: String,
	pub subject: String,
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

/// Point-in-time read of one owner's Plan Connection, mapped identities, and
/// durable refresh claim, captured with database time in one short transaction.
#[derive(Debug, Clone)]
pub struct Snapshot {
	pub row: Option<PlanConnection>,
	pub mapped: Vec<MappedIdentity>,
	pub claim: Option<RefreshClaimState>,
	pub db_now: DateTime<Utc>,
}

/// The host-held half of one authorization. The browser or desktop client
/// receives only `url`.
pub struct Request {
	pub state: SecretString,
	pub nonce: SecretString,
	pub verifier: SecretString,
	pub redirect_uri: String,
	pub url: String,
}

/// Starts one authorization for a loopback `port`: the desktop client's
/// listener, or [`domain::PASTE_PORT`] for a paste. A reconnect reuses the
/// connection's issued client, so OpenAI keeps its registration and limits.
pub fn begin(host_id: &str, port: u16, saved_client: Option<&str>) -> Result<Request> {
	let redirect_uri = domain::redirect_uri(port)?;
	let state = SecretString::from(random_secret());
	let nonce = SecretString::from(random_secret());
	let verifier = SecretString::from(random_secret());
	let mut url = url::Url::parse(Provider::Chatgpt.authorization_url())
		.map_err(|_| Error::Invalid("invalid Sign in with ChatGPT URL".into()))?;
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
/// HTTP call. Capability-bound `*_with` methods execute through
/// `Pool::scoped_with` in database-backed adapters.
#[async_trait]
pub trait Repository: Send + Sync {
	/// Reads the owner's Plan Connection, mapped identities, refresh claim, and
	/// database timestamp in one short transaction.
	async fn read_snapshot(&self, owner: &Owner) -> Result<Snapshot>;
	async fn read_snapshot_with(&self, outside: &mut OutsideTx, owner: &Owner) -> Result<Snapshot> {
		outside
			.exclusive(async || self.read_snapshot(owner).await)
			.await
	}

	/// The owner's row once every change of it that is under way has ended. A
	/// caller whose own commit was not confirmed learns here what became of it.
	async fn settled_row(&self, owner: &Owner) -> Result<Option<PlanConnection>>;

	/// The owner of one connection, read in one short transaction.
	async fn owner_of(&self, id: Uuid) -> Result<Option<Owner>>;
	async fn owner_of_with(&self, outside: &mut OutsideTx, id: Uuid) -> Result<Option<Owner>> {
		outside.exclusive(async || self.owner_of(id).await).await
	}

	/// The owners of every Plan Connection in one Tenant.
	async fn owners(&self, tenant: &str) -> Result<Vec<Owner>>;

	/// Inserts the initial registration row under the owner lock if none
	/// exists. Returns `true` when this call created the row.
	async fn insert_registered(
		&self,
		value: &PlanConnection,
		expected_identity: Uuid,
		reconnecting: bool,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;

	/// Commits a connected or reconnected grant when `expected_identity` is
	/// still sole and the stored row matches `expected_revision`, `client_id`,
	/// and `account`. Resets any refresh claim to `idle` while incrementing its
	/// fencing generation so late writes from prior refreshes are rejected.
	/// Refused with [`being_disconnected`] while an ending holds the claim, or
	/// when one began after the caller read `expected_generation`: it may have
	/// deleted the version `value` pins.
	#[allow(clippy::too_many_arguments)]
	async fn save_reconnected(
		&self,
		owner: &Owner,
		expected_identity: Uuid,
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
		owner: &Owner,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;
	async fn save_state_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.save_state(owner, expected_revision, value, event, actor)
					.await
			})
			.await
	}

	/// Atomically acquires a refresh claim with a monotonic fencing generation
	/// using database time. An unexpired claim returns [`ClaimOutcome::Busy`].
	/// An expired claim (`claimed` or `dispatched`) moves to `uncertain` with
	/// an incremented generation and returns [`ClaimOutcome::Uncertain`].
	async fn acquire_refresh_claim(
		&self,
		owner: &Owner,
		pin: Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome>;
	async fn acquire_refresh_claim_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		pin: Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome> {
		outside
			.exclusive(async || {
				self.acquire_refresh_claim(owner, pin, expected_revision, lease)
					.await
			})
			.await
	}

	/// Records that the refresh intent is durable and OIDC dispatch is about to
	/// begin, fenced on `(owner, generation, base_revision)` and unexpired
	/// lease. Returns `false` if ownership was lost; caller must not dispatch.
	async fn mark_refresh_dispatched(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool>;
	async fn mark_refresh_dispatched_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.mark_refresh_dispatched(owner, claim, intent_version, lease)
					.await
			})
			.await
	}

	/// Commits rotated connection metadata fenced on the exact `(owner,
	/// generation, base_revision, intent_version)` and an unexpired lease.
	/// Expired claims transition to `uncertain` with incremented generation and
	/// return [`CommitRefreshOutcome::Expired`].
	async fn commit_refreshed(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<CommitRefreshOutcome>;
	#[allow(clippy::too_many_arguments)]
	async fn commit_refreshed_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<CommitRefreshOutcome> {
		outside
			.exclusive(async || {
				self.commit_refreshed(owner, claim, intent_version, value, event, actor)
					.await
			})
			.await
	}

	/// Adopts a durable Secret Store replacement during recovery when the row
	/// still matches `expected_revision` and the claim (if present) is `idle`
	/// or `uncertain` at `expected_generation`. Resets the claim to `idle` with
	/// an incremented generation.
	async fn commit_recovered(
		&self,
		owner: &Owner,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;
	#[allow(clippy::too_many_arguments)]
	async fn commit_recovered_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.commit_recovered(
					owner,
					expected_revision,
					expected_generation,
					value,
					event,
					actor,
				)
				.await
			})
			.await
	}

	/// Moves the claim to `uncertain` with an incremented generation (clearing
	/// owner/lease so late writes fail), optionally recording a connection
	/// state update (such as `NeedsReconnection`) in the same transaction.
	#[allow(clippy::too_many_arguments)]
	async fn mark_refresh_uncertain(
		&self,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool>;
	#[allow(clippy::too_many_arguments)]
	async fn mark_refresh_uncertain_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.mark_refresh_uncertain(
					owner,
					claim,
					expected_revision,
					expected_generation,
					intent_version,
					strand,
				)
				.await
			})
			.await
	}

	/// Releases an owned claim back to `idle` (incrementing generation) only
	/// when the caller proved no token rotation occurred (e.g., failed intent
	/// write before dispatch or confirmed provider `Unavailable` rejection).
	async fn release_refresh_claim(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool>;
	async fn release_refresh_claim_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.release_refresh_claim(owner, claim, intent_version)
					.await
			})
			.await
	}

	/// Releases an `uncertain` claim back to `idle` (incrementing generation)
	/// only when `intent_version` is `NULL` (dispatch never committed) and the
	/// Secret Store scan found no `RefreshIntent` or `Replacement`.
	async fn release_undispatched_expired_claim(
		&self,
		owner: &Owner,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool>;
	async fn release_undispatched_expired_claim_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.release_undispatched_expired_claim(
					owner,
					expected_generation,
					expected_revision,
				)
				.await
			})
			.await
	}

	/// Commits a terminal discard (`NeedsReconnection`, `pinned_version = None`)
	/// and resets the claim to `idle` with incremented generation. When `claim`
	/// is `Some`, enforces exact `(owner, generation, base_revision)` and an
	/// unexpired lease; when `None`, refuses if an unexpired claim is active.
	async fn finish_discard(
		&self,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool>;
	#[allow(clippy::too_many_arguments)]
	async fn finish_discard_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		outside
			.exclusive(async || {
				self.finish_discard(owner, claim, expected_revision, value, event, actor)
					.await
			})
			.await
	}

	/// Validates `expected_revision` and takes the claim for ending the
	/// connection, from a refresh too, without changing the connection's
	/// `revision`. An ending whose lease still runs is joined; an expired one
	/// is replaced by a new generation. If no connection
	/// exists, cancels pending authorization attempts and returns `Ok(None)`.
	async fn begin_disconnect(
		&self,
		owner: &Owner,
		expected_revision: i64,
	) -> Result<Option<Ending>>;

	/// Checks whether the owner has a connection to retire (optionally only
	/// when unmapped) and takes its claim as [`Self::begin_disconnect`] does,
	/// without deleting the row yet.
	async fn begin_retire(&self, owner: &Owner, only_if_unmapped: bool) -> Result<Option<Ending>>;

	/// Renews the lease of an ending that still holds its claim on an
	/// unchanged connection. [`Error::NotFound`] when the connection is gone,
	/// [`Error::Conflict`] when it moved on or the lease ran out: a
	/// reconnection that saw the expired lease counts on it. The caller must
	/// then revoke and delete nothing more.
	async fn extend_ending(&self, owner: &Owner, claim: RefreshClaim) -> Result<()>;

	/// Gives up an ending that failed: its claim becomes `uncertain` at once,
	/// so a retry or a reconnection need not wait for the lease. Does nothing
	/// when the claim is no longer held.
	async fn release_ending(&self, owner: &Owner, claim: RefreshClaim) -> Result<()>;

	/// Deletes the connection row (and pending authorization attempts when
	/// `cancel_attempts` is `true`) once `id` and `revision` still match.
	async fn finish_disconnect(
		&self,
		value: &PlanConnection,
		cancel_attempts: bool,
		event: &'static str,
		actor: &str,
	) -> Result<()>;
}

/// What a pending authorization contributes to its completion.
pub struct Pending<'a> {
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
	pub tenant: String,
	pub subject: String,
	pub provider: Provider,
	/// Effective state, including the connecting identity's current Mapping
	/// eligibility. The stored grant state is preserved while identity use pauses.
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
			tenant: value.tenant.clone(),
			subject: value.subject.clone(),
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
	tenant: String,
	subject: String,
	connection: Uuid,
	identity: Uuid,
	revision: i64,
	pin: Option<String>,
}
impl RefreshIntent {
	fn for_row(row: &PlanConnection) -> Self {
		Self {
			tenant: row.tenant.clone(),
			subject: row.subject.clone(),
			connection: row.id,
			identity: row.identity_id,
			revision: row.revision,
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
	Unconfirmed {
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

enum RecoveryOutcome {
	Clean,
	Recovered,
	NeedsReconnection,
	Reload,
}

/// Optional `&mut OutsideTx` capability threaded through the refresh protocol
/// so callers holding an `OutsideTx` enforce exclusive borrowing through
/// `Pool::scoped_with` and `outside.exclusive`, while HTTP/CLI callers run
/// identical short committed transactions.
enum TxBoundary<'a> {
	Token(&'a mut OutsideTx),
	ShortTx,
}

impl TxBoundary<'_> {
	async fn read_snapshot(&mut self, repo: &dyn Repository, owner: &Owner) -> Result<Snapshot> {
		match self {
			Self::Token(outside) => repo.read_snapshot_with(outside, owner).await,
			Self::ShortTx => repo.read_snapshot(owner).await,
		}
	}

	async fn owner_of(&mut self, repo: &dyn Repository, id: Uuid) -> Result<Option<Owner>> {
		match self {
			Self::Token(outside) => repo.owner_of_with(outside, id).await,
			Self::ShortTx => repo.owner_of(id).await,
		}
	}

	async fn save_state(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.save_state_with(outside, owner, expected_revision, value, event, actor)
					.await
			}
			Self::ShortTx => {
				repo.save_state(owner, expected_revision, value, event, actor)
					.await
			}
		}
	}

	async fn acquire_refresh_claim(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		pin: Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome> {
		match self {
			Self::Token(outside) => {
				repo.acquire_refresh_claim_with(outside, owner, pin, expected_revision, lease)
					.await
			}
			Self::ShortTx => {
				repo.acquire_refresh_claim(owner, pin, expected_revision, lease)
					.await
			}
		}
	}

	async fn mark_refresh_dispatched(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.mark_refresh_dispatched_with(outside, owner, claim, intent_version, lease)
					.await
			}
			Self::ShortTx => {
				repo.mark_refresh_dispatched(owner, claim, intent_version, lease)
					.await
			}
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn commit_refreshed(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<CommitRefreshOutcome> {
		match self {
			Self::Token(outside) => {
				repo.commit_refreshed_with(
					outside,
					owner,
					claim,
					intent_version,
					value,
					event,
					actor,
				)
				.await
			}
			Self::ShortTx => {
				repo.commit_refreshed(owner, claim, intent_version, value, event, actor)
					.await
			}
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn commit_recovered(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.commit_recovered_with(
					outside,
					owner,
					expected_revision,
					expected_generation,
					value,
					event,
					actor,
				)
				.await
			}
			Self::ShortTx => {
				repo.commit_recovered(
					owner,
					expected_revision,
					expected_generation,
					value,
					event,
					actor,
				)
				.await
			}
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn mark_refresh_uncertain(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.mark_refresh_uncertain_with(
					outside,
					owner,
					claim,
					expected_revision,
					expected_generation,
					intent_version,
					strand,
				)
				.await
			}
			Self::ShortTx => {
				repo.mark_refresh_uncertain(
					owner,
					claim,
					expected_revision,
					expected_generation,
					intent_version,
					strand,
				)
				.await
			}
		}
	}

	async fn release_refresh_claim(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.release_refresh_claim_with(outside, owner, claim, intent_version)
					.await
			}
			Self::ShortTx => {
				repo.release_refresh_claim(owner, claim, intent_version)
					.await
			}
		}
	}

	async fn release_undispatched_expired_claim(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.release_undispatched_expired_claim_with(
					outside,
					owner,
					expected_generation,
					expected_revision,
				)
				.await
			}
			Self::ShortTx => {
				repo.release_undispatched_expired_claim(
					owner,
					expected_generation,
					expected_revision,
				)
				.await
			}
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn finish_discard(
		&mut self,
		repo: &dyn Repository,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		match self {
			Self::Token(outside) => {
				repo.finish_discard_with(
					outside,
					owner,
					claim,
					expected_revision,
					value,
					event,
					actor,
				)
				.await
			}
			Self::ShortTx => {
				repo.finish_discard(owner, claim, expected_revision, value, event, actor)
					.await
			}
		}
	}

	async fn read_secret(
		&mut self,
		reader: &dyn KeyMaterialReader,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		match self {
			Self::Token(outside) => reader.read_with(outside, tenant, resource, version).await,
			Self::ShortTx => reader.read(tenant, resource, version).await,
		}
	}

	async fn add_version(
		&mut self,
		outside: &mut crate::OutsideTx,
		store: &dyn Store,
		tenant: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		match self {
			Self::Token(outside) => store.add_version_with(outside, tenant, resource, key).await,
			Self::ShortTx => store.add_version(outside, tenant, resource, key).await,
		}
	}

	async fn versions(
		&mut self,
		store: &dyn Store,
		tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		match self {
			Self::Token(outside) => store.versions_with(outside, tenant, resource).await,
			Self::ShortTx => store.versions(tenant, resource).await,
		}
	}

	async fn destroy(&mut self, store: &dyn Store, tenant: &str, version: &str) -> Result<()> {
		match self {
			Self::Token(outside) => store.destroy_with(outside, tenant, version).await,
			Self::ShortTx => store.destroy(tenant, version).await,
		}
	}

	async fn refresh_provider(
		&mut self,
		auth: &dyn Authorization,
		client_id: &str,
		refresh_token: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		match self {
			Self::Token(outside) => {
				outside
					.exclusive(async || auth.refresh(client_id, refresh_token).await)
					.await
			}
			Self::ShortTx => auth.refresh(client_id, refresh_token).await,
		}
	}

	async fn revoke_provider(
		&mut self,
		auth: &dyn Authorization,
		client_id: &str,
		refresh_token: &SecretString,
	) -> Result<()> {
		match self {
			Self::Token(outside) => {
				outside
					.exclusive(async || auth.revoke(client_id, refresh_token).await)
					.await
			}
			Self::ShortTx => auth.revoke(client_id, refresh_token).await,
		}
	}
}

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
	async fn tokens(
		&self,
		boundary: &mut TxBoundary<'_>,
		row: &PlanConnection,
		version: &str,
	) -> Result<Tokens> {
		let secret = boundary
			.read_secret(
				self.reader.as_ref(),
				&row.tenant,
				&row.secret_resource,
				version,
			)
			.await?;
		Tokens::open(&secret)
	}

	/// The owner's connection, if any.
	pub async fn status(&self, owner: &Owner) -> Result<Option<Metadata>> {
		let mut boundary = TxBoundary::ShortTx;
		let mut reloads = 0usize;
		loop {
			let snapshot = boundary
				.read_snapshot(self.repository.as_ref(), owner)
				.await?;
			let Some(mut row) = snapshot.row else {
				return Ok(None);
			};
			let outcome = if claim_is_active(snapshot.claim.as_ref(), snapshot.db_now) {
				RecoveryOutcome::Clean
			} else {
				self.recover_snapshot(
					&mut boundary,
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
			// Identity Disablement pauses rather than mutates the stored state.
			// Another identity mapped to the subject never inherits this grant.
			if !row.serves(&snapshot.mapped) {
				metadata.state = State::Ineligible;
			} else if row.state == State::Active && row.require_usable(Utc::now()).is_err() {
				metadata.state = State::NeedsReconnection;
			}
			return Ok(Some(metadata));
		}
	}

	/// Refuses before OpenAI issues anything when `identity` may not hold the
	/// owner's Plan Connection: it is not the only active External Identity
	/// mapped to the subject.
	pub async fn check(&self, owner: &Owner, identity: Uuid) -> Result<Option<String>> {
		let snapshot = self.repository.read_snapshot(owner).await?;
		if domain::sole_identity(&snapshot.mapped) != Some(identity) {
			return Err(shared_subject());
		}
		Ok(snapshot.row.map(|row| row.client_id))
	}

	/// Completes one authorization from the callback URL a desktop client
	/// relayed or the owner pasted, for the External Identity whose session
	/// started it. A declined or failed consent stores nothing and never
	/// reaches the exchange.
	pub async fn complete(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Owner,
		identity: Uuid,
		pending: Pending<'_>,
		callback: &Callback,
		actor: &str,
	) -> Result<Outcome> {
		// Bind the callback to the attempt that generated its state before
		// trusting anything else in it, including a denial.
		if callback.state != pending.state {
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
				self.revoke_quietly(&mut TxBoundary::ShortTx, &client, &issued.refresh_token)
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
			self.revoke_quietly(&mut TxBoundary::ShortTx, &client, &issued.refresh_token)
				.await;
			// Keep the sign-in without plan usage: a later attempt reuses the
			// issued client instead of registering another one.
			if self
				.register(owner, identity, &client, &account, reconnecting, actor)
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
				self.revoke_quietly(&mut TxBoundary::ShortTx, &client, &issued.refresh_token)
					.await;
				return Err(error);
			}
		};
		match self
			.write(
				outside,
				owner,
				identity,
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
				self.revoke_quietly(&mut TxBoundary::ShortTx, &client, &issued.refresh_token)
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
	async fn register(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Owner,
		identity: Uuid,
		client: &str,
		account: &str,
		reconnecting: bool,
		actor: &str,
	) -> Result<bool> {
		let snapshot = self.repository.read_snapshot(owner).await?;
		if domain::sole_identity(&snapshot.mapped) != Some(identity) {
			return Err(shared_subject());
		}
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
		self.store.create_plan(outside, &owner.tenant, id).await?;
		let row = PlanConnection {
			id,
			tenant: owner.tenant.clone(),
			subject: owner.subject.clone(),
			identity_id: identity,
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
				&row,
				identity,
				reconnecting,
				"plan_connection.registered",
				actor,
			)
			.await
		{
			Ok(created) => {
				if !created {
					// Another registration won the owner row; remove our unused resource.
					self.delete_resource(outside, &row.tenant, &resource).await;
				}
				Ok(created)
			}
			// The resource holds no tokens yet, but a row that was committed
			// without an answer to us names it.
			Err(error) => match self.repository.settled_row(owner).await {
				Ok(Some(stored)) if stored.id == id => Ok(true),
				Ok(_) => {
					self.delete_resource(outside, &row.tenant, &resource).await;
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
		owner: &Owner,
		identity: Uuid,
		client: String,
		account: String,
		issued: &Issued,
		lifetime: Duration,
		reconnecting: bool,
		actor: &str,
	) -> std::result::Result<Outcome, Unwritten> {
		let first = self
			.register(owner, identity, &client, &account, reconnecting, actor)
			.await?;
		let mut boundary = TxBoundary::ShortTx;
		let snapshot = boundary
			.read_snapshot(self.repository.as_ref(), owner)
			.await?;
		if domain::sole_identity(&snapshot.mapped) != Some(identity) {
			return Err(shared_subject().into());
		}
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
			let versions = boundary
				.versions(self.store.as_ref(), &row.tenant, &row.secret_resource)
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
				) => {
					!self
						.replacement_stored(&mut boundary, &row, &versions, intent)
						.await
				}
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
				self.mark_uncertain(outside, &mut boundary, &row).await?;
			}
		}
		let now = Utc::now();
		let stale = self
			.stale_versions(&mut boundary, &row, None, Unpinned::Superseded)
			.await;
		let version = boundary
			.add_version(
				outside,
				self.store.as_ref(),
				&owner.tenant,
				&row.secret_resource,
				&Tokens::seal(issued),
			)
			.await?;
		row.pinned_version = Some(version.clone());
		// The identity that renewed the grant is the one it serves from now on.
		// Runs admitted for the previous identity keep pins it no longer holds.
		row.identity_id = identity;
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
				owner,
				identity,
				expected_revision,
				expected_generation,
				&row,
				event,
				actor,
			)
			.await
		{
			match self.repository.settled_row(owner).await {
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
					self.destroy_quietly(&mut boundary, &row.tenant, &version)
						.await;
					return Err(Unwritten::Refused(error));
				}
				// The version is or was pinned, for all this call knows. A later
				// reconnection or disconnection finds it either way.
				Ok(_) | Err(_) => return Err(Unwritten::Unknown(error)),
			}
		}
		for version in stale {
			self.destroy_quietly(&mut boundary, &row.tenant, &version)
				.await;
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
		boundary: &mut TxBoundary<'_>,
		row: &PlanConnection,
		resolved_intent: Option<&str>,
		unpinned: Unpinned,
	) -> Vec<String> {
		let Ok(versions) = boundary
			.versions(self.store.as_ref(), &row.tenant, &row.secret_resource)
			.await
		else {
			return Vec::new();
		};
		let mut entries = std::collections::BTreeMap::new();
		for version in versions {
			let Ok(value) = boundary
				.read_secret(
					self.reader.as_ref(),
					&row.tenant,
					&row.secret_resource,
					&version,
				)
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
					StoredVersion::Unconfirmed { .. } => false,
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
		owner: &Owner,
		expected_revision: i64,
		actor: &str,
	) -> Result<Disconnection> {
		let Some(ending) = self
			.repository
			.begin_disconnect(owner, expected_revision)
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

	/// Ends every Plan Connection of an owner who lost access: a removed or
	/// disabled Mapping, or leaving the Tenant (ADR 0007).
	pub async fn retire(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Owner,
		actor: &str,
	) -> Result<()> {
		self.finish_retirement(outside, owner, false, actor).await
	}

	/// [`Self::retire`] once the identity that connected the subject's
	/// connection no longer holds an enabled Mapping to it. A Mapping of
	/// another identity never keeps the connection, and Identity Disablement
	/// alone only pauses it.
	pub async fn retire_unmapped(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Owner,
		actor: &str,
	) -> Result<()> {
		self.finish_retirement(outside, owner, true, actor).await
	}

	async fn finish_retirement(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &Owner,
		only_if_unmapped: bool,
		actor: &str,
	) -> Result<()> {
		let Some(ending) = self
			.repository
			.begin_retire(owner, only_if_unmapped)
			.await?
		else {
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
		owner: &Owner,
		ending: &Ending,
		cancel_attempts: bool,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		let mut boundary = TxBoundary::ShortTx;
		let ended: Result<bool> = async {
			// The row is the only pointer to the tokens: delete them first, so a
			// failed cleanup leaves the connection for a retried disconnect.
			let revoked = self
				.end_grants(outside, &mut boundary, owner, ending)
				.await?;
			self.repository
				.finish_disconnect(&ending.row, cancel_attempts, event, actor)
				.await?;
			Ok(revoked)
		}
		.await;
		if ended.is_err() {
			// A release that fails leaves the claim to its lease.
			if self
				.repository
				.release_ending(owner, ending.claim)
				.await
				.is_err()
			{
				tracing::warn!("the claim of an interrupted disconnect was not released");
			}
		}
		ended
	}

	/// Ends every Plan Connection in one Tenant, as recording a Tenant
	/// Deletion requires before any purge (#239).
	pub async fn retire_tenant(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		actor: &str,
	) -> Result<()> {
		for owner in self.repository.owners(tenant).await? {
			self.retire(outside, &owner, actor).await?;
		}
		Ok(())
	}

	/// Whether the connection admission pinned may serve a call now. Unlike
	/// [`Self::bearer`] it neither reads Plan Tokens nor refreshes them.
	pub async fn usable(&self, pin: Pin) -> Result<()> {
		self.usable_inner(&mut TxBoundary::ShortTx, pin).await
	}

	/// Capability-bound variant of [`Self::usable`].
	pub async fn usable_with(&self, outside: &mut OutsideTx, pin: Pin) -> Result<()> {
		self.usable_inner(&mut TxBoundary::Token(outside), pin)
			.await
	}

	async fn usable_inner(&self, boundary: &mut TxBoundary<'_>, pin: Pin) -> Result<()> {
		let owner = boundary
			.owner_of(self.repository.as_ref(), pin.connection)
			.await?
			.ok_or(Error::Plan(Failure::NotConnected))?;
		let snapshot = boundary
			.read_snapshot(self.repository.as_ref(), &owner)
			.await?;
		let row = snapshot
			.row
			.filter(|row| row.holds(pin))
			.ok_or(Error::Plan(Failure::NotConnected))?;
		if !row.serves(&snapshot.mapped) {
			return Err(Error::Plan(Failure::NotConnected));
		}
		row.require_usable(Utc::now())
			.map(drop)
			.map_err(Error::Plan)
	}

	/// Records lost-key Plan versions before offline recovery removes them.
	/// A surviving current pin can still serve calls, but a token-free marker
	/// retains uncertainty about older unpinned grants through reconnection.
	pub async fn mark_unreadable(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		pinned_lost: bool,
		actor: &str,
	) -> Result<()> {
		let Some(owner) = self.repository.owner_of(id).await? else {
			return Ok(());
		};
		let mut boundary = TxBoundary::ShortTx;
		let snapshot = boundary
			.read_snapshot(self.repository.as_ref(), &owner)
			.await?;
		let Some(mut row) = snapshot.row.filter(|row| row.id == id) else {
			return Ok(());
		};
		let expected_revision = row.revision;
		let versions = boundary
			.versions(self.store.as_ref(), &row.tenant, &row.secret_resource)
			.await?;
		self.retain_uncertainty(outside, &mut boundary, &row, &versions)
			.await?;
		if pinned_lost && row.state != State::NeedsReconnection {
			row.state = State::NeedsReconnection;
			row.revision += 1;
			let _ = boundary
				.save_state(
					self.repository.as_ref(),
					&owner,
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
		boundary: &mut TxBoundary<'_>,
		row: &PlanConnection,
		versions: &[String],
	) -> Result<()> {
		for version in versions {
			if let Ok(value) = boundary
				.read_secret(
					self.reader.as_ref(),
					&row.tenant,
					&row.secret_resource,
					version,
				)
				.await && matches!(StoredVersion::open(&value), Ok(StoredVersion::Unconfirmed { revocation_unconfirmed }) if revocation_unconfirmed == row.id)
			{
				return Ok(());
			}
		}
		self.mark_uncertain(outside, boundary, row).await
	}

	/// Whether the refresh that wrote `intent` also stored the pair it was
	/// issued, along with the intent that proves it. An unreadable version
	/// proves nothing.
	async fn replacement_stored(
		&self,
		boundary: &mut TxBoundary<'_>,
		row: &PlanConnection,
		versions: &[String],
		intent: &str,
	) -> bool {
		if !versions.iter().any(|version| version == intent) {
			return false;
		}
		for version in versions {
			if let Ok(value) = boundary
				.read_secret(
					self.reader.as_ref(),
					&row.tenant,
					&row.secret_resource,
					version,
				)
				.await && matches!(StoredVersion::open(&value), Ok(StoredVersion::Tokens(Stored { rotation: Some(rotation), .. })) if rotation.intent_version == intent)
			{
				return true;
			}
		}
		false
	}

	/// Stores the marker of a grant whose revocation is unconfirmed.
	async fn mark_uncertain(
		&self,
		outside: &mut crate::OutsideTx,
		boundary: &mut TxBoundary<'_>,
		row: &PlanConnection,
	) -> Result<()> {
		boundary
			.add_version(
				outside,
				self.store.as_ref(),
				&row.tenant,
				&row.secret_resource,
				&StoredVersion::Unconfirmed {
					revocation_unconfirmed: row.id,
				}
				.seal(),
			)
			.await?;
		Ok(())
	}

	/// The access token for one call on the connection admission pinned.
	/// Refreshes only when the token is about to expire, serialized durably
	/// across all workers and instances via a fenced database claim.
	pub async fn bearer(&self, outside: &mut crate::OutsideTx, pin: Pin) -> Result<SecretString> {
		self.access_inner(outside, &mut TxBoundary::ShortTx, pin, false)
			.await
	}

	/// Capability-bound variant of [`Self::bearer`].
	pub async fn bearer_with(&self, outside: &mut OutsideTx, pin: Pin) -> Result<SecretString> {
		self.access_inner(outside, &mut TxBoundary::Token(outside), pin, false)
			.await
	}

	/// Forces one refresh after OpenAI rejected the access token. Returns
	/// whether the caller may retry with the new token.
	pub async fn refresh_rejected(&self, outside: &mut crate::OutsideTx, pin: Pin) -> Result<bool> {
		self.access_inner(outside, &mut TxBoundary::ShortTx, pin, true)
			.await
			.map(|_| true)
	}

	/// Capability-bound variant of [`Self::refresh_rejected`].
	pub async fn refresh_rejected_with(&self, outside: &mut OutsideTx, pin: Pin) -> Result<bool> {
		self.access_inner(outside, &mut TxBoundary::Token(outside), pin, true)
			.await
			.map(|_| true)
	}

	/// Checks the pin in a short transaction, reconciles any expired or
	/// uncertain claim, and coordinates refresh without holding any database
	/// transaction across Secret Store or OIDC HTTP calls.
	async fn access_inner(
		&self,
		outside: &mut crate::OutsideTx,
		boundary: &mut TxBoundary<'_>,
		pin: Pin,
		mut force: bool,
	) -> Result<SecretString> {
		let mut reloads = 0usize;
		loop {
			let owner = boundary
				.owner_of(self.repository.as_ref(), pin.connection)
				.await?
				.ok_or(Error::Plan(Failure::NotConnected))?;
			let snapshot = boundary
				.read_snapshot(self.repository.as_ref(), &owner)
				.await?;
			let mut row = snapshot
				.row
				.filter(|row| row.holds(pin))
				.ok_or(Error::Plan(Failure::NotConnected))?;
			if !row.serves(&snapshot.mapped) {
				return Err(Error::Plan(Failure::NotConnected));
			}
			let active_claim = claim_is_active(snapshot.claim.as_ref(), snapshot.db_now);
			if !active_claim {
				match self
					.recover_snapshot(
						boundary,
						&owner,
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
			let version = match row.require_usable(now) {
				Ok(version) => version.to_owned(),
				// Unused past its refresh lifetime: record that it needs
				// reconnection and destroy its tokens, not only refuse the call.
				Err(Failure::NeedsReconnection) if row.state == State::Active => {
					if active_claim {
						return Err(plan_unavailable());
					}
					self.discard(boundary, &owner, row, State::NeedsReconnection, None, None)
						.await?;
					return Err(Error::Plan(Failure::NeedsReconnection));
				}
				Err(failure) => return Err(Error::Plan(failure)),
			};
			// OpenAI may refuse a refresh before its `earliest_refresh_at`, and
			// a refused refresh would end the grant: wait instead.
			if force && !row.may_refresh(now) {
				return Err(plan_unavailable());
			}
			let tokens = match self.tokens(boundary, &row, &version).await {
				Ok(tokens) => tokens,
				// Whoever holds the claim is replacing or deleting this version
				// and records the outcome itself.
				Err(Error::Invalid(_)) if active_claim => return Err(plan_unavailable()),
				// The Store rejects this pin for good: a discard destroyed its
				// version but lost the transition, or its Master Key is gone.
				// Record the reconnection instead of failing every call on it.
				Err(Error::Invalid(_)) => {
					let expected_revision = row.revision;
					row.state = State::NeedsReconnection;
					row.revision += 1;
					if boundary
						.save_state(
							self.repository.as_ref(),
							&owner,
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
			if !force && !row.needs_refresh(now) {
				return Ok(tokens.access);
			}
			if active_claim {
				return Err(plan_unavailable());
			}
			let lease = Duration::seconds(REFRESH_LEASE_SECONDS);
			match boundary
				.acquire_refresh_claim(self.repository.as_ref(), &owner, pin, row.revision, lease)
				.await?
			{
				ClaimOutcome::Busy => return Err(plan_unavailable()),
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
							boundary,
							&owner,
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
					return self
						.refresh_claimed(outside, boundary, &owner, row, tokens, claim, lease, now)
						.await;
				}
			}
		}
	}

	async fn recover_snapshot(
		&self,
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		row: &mut PlanConnection,
		claim: Option<&RefreshClaimState>,
		db_now: DateTime<Utc>,
	) -> Result<RecoveryOutcome> {
		if row.state != State::Active {
			return Ok(RecoveryOutcome::Clean);
		}
		match claim {
			Some(RefreshClaimState::Claimed {
				claim: expired,
				lease_until,
			}) if *lease_until <= db_now => {
				if !boundary
					.mark_refresh_uncertain(
						self.repository.as_ref(),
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
					boundary,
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
				if !boundary
					.mark_refresh_uncertain(
						self.repository.as_ref(),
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
					boundary,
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
					boundary,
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
				if !boundary
					.mark_refresh_uncertain(
						self.repository.as_ref(),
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
					boundary,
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
				self.reconcile_store_only(boundary, owner, row, Some(*generation))
					.await
			}
			None => self.reconcile_store_only(boundary, owner, row, None).await,
		}
	}

	async fn scan_recovery(
		&self,
		boundary: &mut TxBoundary<'_>,
		row: &PlanConnection,
	) -> Result<(bool, Vec<String>, Vec<(String, Replacement)>)> {
		let base = RefreshIntent::for_row(row);
		let mut intents = Vec::new();
		let mut replacements = Vec::new();
		let versions = boundary
			.versions(self.store.as_ref(), &row.tenant, &row.secret_resource)
			.await?;
		let pinned_exists = row
			.pinned_version
			.as_ref()
			.is_some_and(|pin| versions.contains(pin));
		for version in versions {
			if row.pinned_version.as_ref() == Some(&version) {
				continue;
			}
			let value = match boundary
				.read_secret(
					self.reader.as_ref(),
					&row.tenant,
					&row.secret_resource,
					&version,
				)
				.await
			{
				Ok(value) => value,
				Err(error @ Error::Invalid(_)) => {
					// A completed refresh cleans up after releasing its claim.
					// Ignore a version it removed after this scan listed it,
					// but keep failures for versions that still exist.
					if !boundary
						.versions(self.store.as_ref(), &row.tenant, &row.secret_resource)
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
				StoredVersion::Intent { refresh_intent } if refresh_intent == base => {
					intents.push(version)
				}
				StoredVersion::Tokens(Stored {
					rotation: Some(rotation),
					..
				}) if rotation.intent == base => replacements.push((version, rotation)),
				_ => {}
			}
		}
		Ok((pinned_exists, intents, replacements))
	}

	/// Reconciles an `uncertain` claim against the Secret Store without ever
	/// re-sending a rotating refresh token.
	async fn reconcile_uncertain(
		&self,
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		row: &mut PlanConnection,
		generation: i64,
		base_revision: i64,
		intent_version: Option<String>,
	) -> Result<RecoveryOutcome> {
		if row.state != State::Active {
			return Ok(RecoveryOutcome::NeedsReconnection);
		}
		if row.revision != base_revision {
			return Ok(RecoveryOutcome::Reload);
		}
		let expected_revision = row.revision;
		let (pinned_exists, intents, mut replacements) = self.scan_recovery(boundary, row).await?;
		// Adopt a replacement only when the old pin still survives and there is
		// an exact single matching intent/replacement pair.
		if pinned_exists
			&& intents.len() == 1
			&& replacements.len() == 1
			&& replacements[0].1.intent_version == intents[0]
		{
			let (version, replacement) = replacements.pop().expect("one replacement");
			row.pinned_version = Some(version);
			row.access_expires_at = replacement.access_expires_at;
			row.earliest_refresh_at = replacement.earliest_refresh_at;
			row.refresh_expires_at = replacement.refresh_expires_at;
			row.refreshed_at = Some(replacement.refreshed_at);
			row.revision += 1;
			return if boundary
				.commit_recovered(
					self.repository.as_ref(),
					owner,
					expected_revision,
					Some(generation),
					row,
					"plan_connection.refreshed",
					SYSTEM_ACTOR,
				)
				.await?
			{
				Ok(RecoveryOutcome::Recovered)
			} else {
				Ok(RecoveryOutcome::Reload)
			};
		}
		// Only a claim that expired before `mark_refresh_dispatched` committed
		// AND has zero intent/replacement records in the Secret Store is proven
		// undispatched and safe to return to `idle`.
		if pinned_exists
			&& intents.is_empty()
			&& replacements.is_empty()
			&& intent_version.is_none()
		{
			return if boundary
				.release_undispatched_expired_claim(
					self.repository.as_ref(),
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
		row.state = State::NeedsReconnection;
		row.revision += 1;
		let update = StateUpdate {
			row: row.clone(),
			event: "plan_connection.needs_reconnection",
			actor: SYSTEM_ACTOR.to_owned(),
		};
		if boundary
			.mark_refresh_uncertain(
				self.repository.as_ref(),
				owner,
				None,
				expected_revision,
				Some(generation),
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

	async fn reconcile_store_only(
		&self,
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		row: &mut PlanConnection,
		expected_generation: Option<i64>,
	) -> Result<RecoveryOutcome> {
		let expected_revision = row.revision;
		let (pinned_exists, intents, mut replacements) = self.scan_recovery(boundary, row).await?;
		if intents.is_empty() && replacements.is_empty() && pinned_exists {
			return Ok(RecoveryOutcome::Clean);
		}
		if pinned_exists
			&& intents.len() == 1
			&& replacements.len() == 1
			&& replacements[0].1.intent_version == intents[0]
		{
			let (version, replacement) = replacements.pop().expect("one replacement");
			row.pinned_version = Some(version);
			row.access_expires_at = replacement.access_expires_at;
			row.earliest_refresh_at = replacement.earliest_refresh_at;
			row.refresh_expires_at = replacement.refresh_expires_at;
			row.refreshed_at = Some(replacement.refreshed_at);
			row.revision += 1;
			return if boundary
				.commit_recovered(
					self.repository.as_ref(),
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
			};
		}
		let intent_version = intents.into_iter().next();
		row.state = State::NeedsReconnection;
		row.revision += 1;
		let update = StateUpdate {
			row: row.clone(),
			event: "plan_connection.needs_reconnection",
			actor: SYSTEM_ACTOR.to_owned(),
		};
		if boundary
			.mark_refresh_uncertain(
				self.repository.as_ref(),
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

	#[allow(clippy::too_many_arguments)]
	async fn refresh_claimed(
		&self,
		outside: &mut crate::OutsideTx,
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		mut row: PlanConnection,
		tokens: Tokens,
		claim: RefreshClaim,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<SecretString> {
		let intent = RefreshIntent::for_row(&row);
		let intent_version = match boundary
			.add_version(
				outside,
				self.store.as_ref(),
				&row.tenant,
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
				let _ = boundary
					.release_refresh_claim(self.repository.as_ref(), owner, claim, None)
					.await;
				return Err(error);
			}
		};
		// Commit dispatch state BEFORE calling the OIDC provider, closing the
		// database transaction completely before any network I/O.
		if !boundary
			.mark_refresh_dispatched(
				self.repository.as_ref(),
				owner,
				claim,
				&intent_version,
				lease,
			)
			.await?
		{
			// Claim was lost before dispatch committed; the provider was never called.
			self.destroy_quietly(boundary, &row.tenant, &intent_version)
				.await;
			return Err(plan_unavailable());
		}
		let issued = match boundary
			.refresh_provider(self.authorization.as_ref(), &row.client_id, &tokens.refresh)
			.await
		{
			Ok(issued) => issued,
			Err(RefreshFailure::Terminal) => {
				if let Err(error) = self
					.discard(
						boundary,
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
					let _ = boundary
						.mark_refresh_uncertain(
							self.repository.as_ref(),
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
				// The provider confirmed it did not rotate. A lost cleanup is
				// conservatively treated like an interrupted request on restart.
				boundary
					.destroy(self.store.as_ref(), &row.tenant, &intent_version)
					.await?;
				let _ = boundary
					.release_refresh_claim(
						self.repository.as_ref(),
						owner,
						claim,
						Some(intent_version),
					)
					.await;
				return Err(error);
			}
			Err(RefreshFailure::Ambiguous(error)) => {
				let expected_revision = row.revision;
				row.state = State::NeedsReconnection;
				row.revision += 1;
				let _ = boundary
					.mark_refresh_uncertain(
						self.repository.as_ref(),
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
					boundary,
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
					.abandon_rotation(boundary, &row, &issued, &intent_version, claim, error)
					.await);
			}
		};
		let stale = self
			.stale_versions(boundary, &row, Some(&intent_version), Unpinned::Superseded)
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
		let version = match boundary
			.add_version(
				outside,
				self.store.as_ref(),
				&row.tenant,
				&row.secret_resource,
				&replacement.seal(),
			)
			.await
		{
			Ok(version) => version,
			Err(error) => {
				return Err(self
					.abandon_rotation(boundary, &row, &issued, &intent_version, claim, error)
					.await);
			}
		};
		row.pinned_version = Some(version);
		row.access_expires_at = now + lifetime;
		row.earliest_refresh_at = earliest_refresh(&issued, row.access_expires_at);
		row.refresh_expires_at = now + domain::refresh_lifetime();
		row.refreshed_at = Some(now);
		row.revision += 1;
		// Fenced metadata commit. If ownership was lost or expired, keep the
		// durable replacement in the Secret Store so recovery or disconnect can
		// adopt or revoke it without replaying the spent token.
		match boundary
			.commit_refreshed(
				self.repository.as_ref(),
				owner,
				claim,
				&intent_version,
				&row,
				"plan_connection.refreshed",
				SYSTEM_ACTOR,
			)
			.await?
		{
			CommitRefreshOutcome::Committed => {
				for version in stale {
					self.destroy_quietly(boundary, &row.tenant, &version).await;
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
	async fn abandon_rotation(
		&self,
		boundary: &mut TxBoundary<'_>,
		spent: &PlanConnection,
		issued: &Issued,
		intent_version: &str,
		claim: RefreshClaim,
		error: Error,
	) -> Error {
		let revoked = boundary
			.revoke_provider(
				self.authorization.as_ref(),
				&spent.client_id,
				&issued.refresh_token,
			)
			.await
			.is_ok();
		let owner = Owner {
			tenant: spent.tenant.clone(),
			subject: spent.subject.clone(),
		};
		let recovered = async {
			let snapshot = boundary
				.read_snapshot(self.repository.as_ref(), &owner)
				.await?;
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
					boundary,
					&owner,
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
				let _ = boundary
					.mark_refresh_uncertain(
						self.repository.as_ref(),
						&owner,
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
	pub async fn mark_ineligible(&self, pin: Pin) -> Result<()> {
		self.mark_ineligible_inner(&mut TxBoundary::ShortTx, pin)
			.await
	}

	/// Capability-bound variant of [`Self::mark_ineligible`].
	pub async fn mark_ineligible_with(&self, outside: &mut OutsideTx, pin: Pin) -> Result<()> {
		self.mark_ineligible_inner(&mut TxBoundary::Token(outside), pin)
			.await
	}

	async fn mark_ineligible_inner(&self, boundary: &mut TxBoundary<'_>, pin: Pin) -> Result<()> {
		let Some(owner) = boundary
			.owner_of(self.repository.as_ref(), pin.connection)
			.await?
		else {
			return Ok(());
		};
		let mut reported = None;
		for _ in 0..MAX_SNAPSHOT_RELOADS {
			let snapshot = boundary
				.read_snapshot(self.repository.as_ref(), &owner)
				.await?;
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
			if boundary
				.save_state(
					self.repository.as_ref(),
					&owner,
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
		owner: &Owner,
	) -> Result<Vec<PlanModel>> {
		let snapshot = self.repository.read_snapshot(owner).await?;
		let pin = snapshot
			.row
			.map(|row| row.pin())
			.ok_or(Error::Plan(Failure::NotConnected))?;
		let access = self.bearer(outside, pin).await?;
		let result = match self.authorization.models(&access).await {
			// OpenAI can reject an access token before its recorded expiry.
			// As for inference, one forced refresh decides whether the owner
			// must reconnect.
			Err(Error::Plan(Failure::NeedsReconnection)) => {
				let access = self
					.access_inner(outside, &mut TxBoundary::ShortTx, pin, true)
					.await?;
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
			self.mark_ineligible(pin).await?;
		}
		result
	}

	/// Ends use after a rejected refresh. Superseded tokens are destroyed;
	/// unresolved grants stay reachable for disconnect. The issued client is
	/// kept for reconnection.
	async fn discard(
		&self,
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		mut row: PlanConnection,
		state: State,
		resolved_intent: Option<&str>,
		claim: Option<RefreshClaim>,
	) -> Result<()> {
		// Recheck claim ownership and revision before deleting any Secret Store
		// version so a stale worker never destroys a replacement grant.
		let snapshot = boundary
			.read_snapshot(self.repository.as_ref(), owner)
			.await?;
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
			.stale_versions(boundary, &row, resolved_intent, Unpinned::Kept)
			.await;
		let pinned = row.pinned_version.take();
		row.revision = expected_revision + 1;
		// Destroy the pinned version last so until then it stays readable for
		// retries if cleanup fails.
		versions.sort_by_key(|version| Some(version) == pinned.as_ref());
		for version in versions {
			gone(
				boundary
					.destroy(self.store.as_ref(), &row.tenant, &version)
					.await,
			)?;
		}
		let _ = boundary
			.finish_discard(
				self.repository.as_ref(),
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
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		ending: &Ending,
	) -> Result<bool> {
		let row = &ending.row;
		let mut versions = self.ending_versions(boundary, owner, ending).await?;
		let mut revoked = true;
		for _ in 0..ENDING_ROUNDS {
			revoked &= self
				.revoke_versions(boundary, owner, ending, &versions)
				.await?;
			self.delete_versions(boundary, owner, ending, versions)
				.await?;
			// A refresh this ending interrupted may have stored its new pair.
			versions = self.ending_versions(boundary, owner, ending).await?;
			if versions.is_empty() {
				break;
			}
		}
		gone(
			self.store
				.delete_emptied(outside, &row.tenant, &row.secret_resource)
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
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
		ending: &Ending,
	) -> Result<Vec<String>> {
		let row = &ending.row;
		let versions = match boundary
			.versions(self.store.as_ref(), &row.tenant, &row.secret_resource)
			.await
		{
			Err(Error::NotFound(_)) => Vec::new(),
			versions => versions?,
		};
		self.repository.extend_ending(owner, ending.claim).await?;
		Ok(versions)
	}

	/// Revokes the grants of `versions`. The claim is renewed before each
	/// revocation, an external call of its own length. Returns whether OpenAI
	/// confirmed all of them.
	async fn revoke_versions(
		&self,
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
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
			let stored = match boundary
				.read_secret(
					self.reader.as_ref(),
					&row.tenant,
					&row.secret_resource,
					version,
				)
				.await
			{
				Ok(value) => StoredVersion::open(&value),
				Err(error) => Err(error),
			};
			match stored {
				Ok(StoredVersion::Tokens(tokens)) => {
					self.repository.extend_ending(owner, ending.claim).await?;
					if boundary
						.revoke_provider(
							self.authorization.as_ref(),
							&row.client_id,
							&tokens.refresh_token.into(),
						)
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
				Ok(StoredVersion::Unconfirmed { .. }) => confirmed = false,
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
		boundary: &mut TxBoundary<'_>,
		client: &str,
		refresh: &SecretString,
	) {
		if boundary
			.revoke_provider(self.authorization.as_ref(), client, refresh)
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
		boundary: &mut TxBoundary<'_>,
		owner: &Owner,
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
			self.repository.extend_ending(owner, ending.claim).await?;
			gone(
				boundary
					.destroy(self.store.as_ref(), &row.tenant, &version)
					.await,
			)?;
		}
		Ok(())
	}

	async fn destroy_quietly(&self, boundary: &mut TxBoundary<'_>, tenant: &str, version: &str) {
		if boundary
			.destroy(self.store.as_ref(), tenant, version)
			.await
			.is_err()
		{
			tracing::warn!("Plan Token version cleanup failed");
		}
	}

	async fn delete_resource(&self, outside: &mut crate::OutsideTx, tenant: &str, resource: &str) {
		if self.store.delete(outside, tenant, resource).await.is_err() {
			tracing::warn!("Plan Token resource cleanup failed");
		}
	}
}

fn shared_subject() -> Error {
	Error::Conflict(
		"a subject that more than one External Identity is mapped to cannot hold a Plan Connection"
			.into(),
	)
}

#[cfg(test)]
mod tests;
