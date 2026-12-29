//! Tenant-owned Profile Coordinator repository (ADR 0252 §6).
//!
//! Coordinates credential generations, coalesced sign-in / missing-API-key /
//! allowance-outage holds, durable per-Run / per-Work-Queue wait subscriptions,
//! and uncertain-Operation reconciliation requests.
//!
//! Lock order: Card, Run, profile, then human request, outage and wait rows
//! (`LockResource` keeps the ranks, ADR 0256). A caller that holds a later lock
//! already is refused instead of waiting. Coordinator changes never take a Card
//! lock. The Card-locked wake drainer only reads `external_agent_profile_waits`,
//! applies `JournalChange::ProfileHoldResolved` under the Card lock, and then
//! marks each row delivered as it saw it ([`SeenWait`]).
//!
//! Every open hold names in `due_at` when [`tick`] must look at it again. The
//! tick is what opens a person's request, hands a sign-in over and tries an
//! account again, so nothing depends on a callback that may be lost.

use super::super::models::{
	HumanRequest as HumanRequestRecord, Run as RunRecord,
	external_agent_profiles::{ExternalAgentProfile, ExternalAgentProfileWait},
	subnodes::SubnodeRecord,
};
use super::outages;
use crate::{
	Error, Result,
	authorization::access::Access,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	domain::{HumanRequest, Run},
	store::Store,
};
use aidash_application::{
	ports::{
		capabilities::reconciliation::{SignInEnd, SignInStart, SignInWait},
		execution::ExternalAgentSeatHoldState,
	},
	tenancy::TenancyScope,
};
use aidash_domain::{
	external_agent::{
		AcpProfileKey, CLAUDE_API_KEY_SECRET, CLAUDE_API_ORIGIN, Harness, HoldChoice, HoldPrompt,
		ProfileHoldKind, ProfileHoldResolution, RECONCILIATION_CHOICES, RECONCILIATION_PROMPT_KIND,
		SIGN_IN_REQUEST_KIND, SIGN_IN_SECONDS, SecretOwnerScope,
	},
	topology::work_queue::ProfileHoldRecord,
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{
		backends::TransactionExecutor,
		orm::{Json, Model, execution::convert_values},
	},
	query::{
		Alias, ColumnRef, Expr, ExprTrait as _, IntoValue, OnConflict, Order, PostgresQueryBuilder,
		Query, QueryStatementBuilder, SelectStatement,
	},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Wakes the loop that hands holds' outcomes to their Cards. The rows it reads are
/// durable, so a wake lost with this process only costs the time to the next sweep.
static CARD_WAKES: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Whether a change left something for the loop that moves holds on and tells the
/// Card Writer. Deliver it after the commit: the Card lock is never taken inside a
/// Coordinator change (ADR 0252 §6).
#[must_use = "deliver the Card Writer's wake after committing the transaction"]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CardWakes(bool);

impl CardWakes {
	pub(crate) fn extend(&mut self, other: Self) {
		self.0 |= other.0;
	}

	pub(crate) fn deliver(self) {
		if self.0 {
			CARD_WAKES.notify_one();
		}
	}

	/// The caller cannot see the commit, or drains the Cards itself.
	pub(crate) fn defer_to_sweep(self) {}

	pub(crate) fn any(self) -> bool {
		self.0
	}
}

/// Resolves once a committed change left something for the Card Writer.
pub(crate) async fn card_wake() {
	CARD_WAKES.notified().await;
}

const WAIT_WAITING: &str = "waiting";
const WAIT_READY: &str = "ready";
const WAIT_DELIVERED: &str = "delivered";

const HOLD_KIND_SIGN_IN: &str = "sign_in";
const HOLD_KIND_API_KEY: &str = "api_key";
const HOLD_KIND_ALLOWANCE_OUTAGE: &str = "allowance_outage";

/// How often an open hold that needs a person is looked at again: its request may
/// have closed with its Run, and its secret may have changed.
const RECHECK_SECS: i64 = 60;
/// A sign-in job ends by itself after `SIGN_IN_SECONDS`. One that is silent for
/// longer has lost its Operation.
const LOGIN_GRACE_SECS: i64 = 300;
/// Back-off between trials of an allowance whose reset time nobody reported.
const FIRST_PROBE_SECS: i64 = 300;
const MAX_PROBE_SECS: i64 = 3_600;

/// Deterministic namespace for `external_agent_profile_waits.id`.
const WAIT_ID_NAMESPACE: Uuid = Uuid::from_u128(0x2076_0238_0002_4000_8000_0000_0000_0001);
/// Deterministic namespace for `external_agent_profiles.id`.
const PROFILE_ID_NAMESPACE: Uuid = Uuid::from_u128(0x2076_0238_0001_4000_8000_0000_0000_0001);

pub(crate) fn hold_kind_str(kind: ProfileHoldKind) -> &'static str {
	match kind {
		ProfileHoldKind::SignIn => HOLD_KIND_SIGN_IN,
		ProfileHoldKind::ApiKey => HOLD_KIND_API_KEY,
		ProfileHoldKind::AllowanceOutage => HOLD_KIND_ALLOWANCE_OUTAGE,
	}
}

pub(crate) fn parse_hold_kind(raw: &str) -> Result<ProfileHoldKind> {
	match raw {
		HOLD_KIND_SIGN_IN => Ok(ProfileHoldKind::SignIn),
		HOLD_KIND_API_KEY => Ok(ProfileHoldKind::ApiKey),
		HOLD_KIND_ALLOWANCE_OUTAGE => Ok(ProfileHoldKind::AllowanceOutage),
		other => Err(Error::Invalid(format!(
			"Unknown external agent profile hold kind: {other}"
		))),
	}
}

fn parse_harness(raw: &str) -> Result<Harness> {
	match raw {
		"claude_code" => Ok(Harness::ClaudeCode),
		"codex" => Ok(Harness::Codex),
		"antigravity" => Ok(Harness::Antigravity),
		other => Err(Error::Invalid(format!(
			"Unknown external agent harness: {other}"
		))),
	}
}

/// One open hold in `external_agent_profiles.state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileHoldEntry {
	pub hold_id: Uuid,
	pub hold_generation: u64,
	pub credential_generation: u64,
	pub kind: ProfileHoldKind,
	pub reason: String,
	/// The one request a person can act on: the sign-in job's own request, or a
	/// [`HoldPrompt`].
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub human_request_id: Option<Uuid>,
	/// How many [`HoldPrompt`] requests this hold opened, for their keys.
	#[serde(default)]
	pub asked: u32,
	/// A person just answered, or a sign-in was just handed over. Ask nobody
	/// again before the waiter that was let through reports back.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ask_after: Option<DateTime<Utc>>,
	/// The job that drives the sign-in now, and since when.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub login: Option<LoginOwner>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resets_at: Option<DateTime<Utc>>,
	/// When to let one waiter try the account without asking anyone.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub probe_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub probes: u32,
	#[serde(default)]
	pub expired: bool,
	pub opened_at: DateTime<Utc>,
	/// When [`tick`] looks at this hold again.
	pub check_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LoginOwner {
	pub job: Uuid,
	pub since: DateTime<Utc>,
}

impl ProfileHoldEntry {
	fn open(
		kind: ProfileHoldKind,
		hold_generation: u64,
		credential_generation: u64,
		reason: String,
		now: DateTime<Utc>,
	) -> Self {
		Self {
			hold_id: Uuid::new_v4(),
			hold_generation,
			credential_generation,
			kind,
			reason,
			human_request_id: None,
			asked: 0,
			ask_after: None,
			login: None,
			resets_at: None,
			probe_at: None,
			probes: 0,
			expired: false,
			opened_at: now,
			check_at: now,
		}
	}

	pub(crate) fn to_record(&self, profile: &AcpProfileKey) -> ProfileHoldRecord {
		ProfileHoldRecord {
			hold_id: self.hold_id,
			profile: profile.clone(),
			kind: self.kind,
			hold_generation: self.hold_generation,
			credential_generation: self.credential_generation,
			reason: self.reason.clone(),
			resets_at: self.resets_at,
			expired: self.expired,
		}
	}

	/// Whether only a person can end this hold. A running sign-in has its own
	/// request, and an outage with a known reset ends by itself.
	fn needs_person(&self) -> bool {
		match self.kind {
			ProfileHoldKind::SignIn => self.login.is_none(),
			ProfileHoldKind::ApiKey => true,
			ProfileHoldKind::AllowanceOutage => self.resets_at.is_none(),
		}
	}

	/// Let a waiter through now, and give it a moment before asking a person.
	fn hand_over(&mut self, now: DateTime<Utc>) {
		self.human_request_id = None;
		self.probe_at = Some(now);
		self.check_at = now;
	}

	/// Take the hold's due trial, and schedule the next one if it retries alone.
	fn take_probe(&mut self, now: DateTime<Utc>) -> bool {
		if self.probe_at.is_none_or(|at| at > now) {
			return false;
		}
		self.probes = self.probes.saturating_add(1);
		self.ask_after = Some(now + Duration::seconds(RECHECK_SECS));
		self.probe_at = (self.kind == ProfileHoldKind::AllowanceOutage && self.resets_at.is_none())
			.then(|| now + probe_delay(self.probes));
		true
	}

	fn login_deadline(&self) -> Option<DateTime<Utc>> {
		self.login
			.as_ref()
			.map(|login| login.since + Duration::seconds(SIGN_IN_SECONDS + LOGIN_GRACE_SECS))
	}

	/// The next moment at which something about this hold can change by itself.
	fn next_check(&self, now: DateTime<Utc>) -> DateTime<Utc> {
		if let Some(deadline) = self.login_deadline() {
			return deadline;
		}
		let recheck = now + Duration::seconds(RECHECK_SECS);
		if self.needs_person() {
			[self.probe_at, self.ask_after.filter(|at| *at > now)]
				.into_iter()
				.flatten()
				.fold(recheck, DateTime::min)
		} else {
			self.resets_at.unwrap_or(recheck)
		}
	}
}

/// 5, 10, 20, 40, then 60 minutes.
fn probe_delay(probes: u32) -> Duration {
	Duration::seconds((FIRST_PROBE_SECS << probes.min(4)).min(MAX_PROBE_SECS))
}

/// Reference to an AES-256-GCM encrypted `/profile` credential bundle or
/// `/session` archive stored in `BlobStore` (ADR 0279).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EncryptedBundleRef {
	pub digest: String,
	pub bytes: u64,
	pub nonce_b64: String,
	pub generation: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub storage_generation: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub saved_by_operation_id: Option<Uuid>,
	pub updated_at: DateTime<Utc>,
}

/// PostgreSQL-backed exclusive checkout lease for unverified OAuth harnesses
/// whose token rotation is not verified concurrent-safe (ADR 0279).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileCheckoutLease {
	pub operation_id: Uuid,
	pub fencing_epoch: u64,
	pub expires_at: DateTime<Utc>,
}

/// Reference to an encrypted `/session` archive stored in `BlobStore` and tied
/// to one completed ACP exchange (ADR 0279).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredSessionArchive {
	pub bundle: EncryptedBundleRef,
	pub owner: String,
}

/// Content-addressed blob reference in `BlobStore` for an admitted ACP input or
/// uploaded ACP output file (ADR 0279).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredBlobEntry {
	pub digest: String,
	pub size: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub storage_generation: Option<i64>,
}

/// One bidirectional `session/request_permission` request raised by a live
/// trusted ACP Pod and persisted in PostgreSQL across server/worker replicas.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredControlPermission {
	pub id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub kind: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub title: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub locations: Vec<String>,
	pub wait_seconds: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub answer: Option<String>,
}

/// Cross-replica direct ACP control state persisted inside
/// `external_agent_profiles.state` for one in-flight ACP job (ADR 0279).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DirectControlJobState {
	/// AES-256-GCM encrypted JSON manifest in `BlobStore` (contains `job`,
	/// `files`, optional prior session ref, and writability flags).
	pub manifest: EncryptedBundleRef,
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub input_blobs: std::collections::BTreeMap<Uuid, StoredBlobEntry>,
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub staged_outputs: std::collections::BTreeMap<Uuid, StoredBlobEntry>,
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub staged_output_chunks:
		std::collections::BTreeMap<Uuid, std::collections::BTreeMap<u64, StoredBlobEntry>>,
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub permissions: std::collections::BTreeMap<String, StoredControlPermission>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_challenge: Option<aidash_domain::external_agent::sign_in::Challenge>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in_callback: Option<String>,
	#[serde(default)]
	pub sign_in_callback_delivered: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub completion: Option<Value>,
	/// Exchange ID of the prior `/session` archive referenced by `manifest`,
	/// pinning it against eviction while this job has no `completion` (ADR 0279).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub prior_session_exchange: Option<Uuid>,
	pub updated_at: DateTime<Utc>,
}

/// Coordinator state stored in `external_agent_profiles.state`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileCoordinatorState {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in: Option<ProfileHoldEntry>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub api_key: Option<ProfileHoldEntry>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowance_outage: Option<ProfileHoldEntry>,
	/// The secret version that last released an API-key hold. One that is listed
	/// but cannot be used must not release the hold over and over.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub api_key_tried: Option<EffectiveKey>,
	/// Latest encrypted `/profile` credential bundle stored in `BlobStore` (ADR 0279).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile_bundle: Option<EncryptedBundleRef>,
	/// Active exclusive lease for unverified OAuth harnesses or sign-in jobs (ADR 0279).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub checkout_lease: Option<ProfileCheckoutLease>,
	/// Monotonic fencing epoch for `checkout_lease`.
	#[serde(default)]
	pub next_checkout_epoch: u64,
	/// Active direct-control ACP jobs keyed by job Operation ID (ADR 0279).
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub direct_control_jobs: std::collections::BTreeMap<Uuid, DirectControlJobState>,
	/// Direct-control ACP job IDs awaiting durable `core_blob_references`
	/// cleanup after settlement, cancellation, or stale reaping (ADR 0279).
	#[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
	pub pending_cleanup_jobs: std::collections::BTreeSet<Uuid>,
	/// Completed encrypted `/session` archives keyed by exchange ID so follow-up
	/// turns can resume on any Cluster Node (ADR 0279).
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub session_archives: std::collections::BTreeMap<Uuid, StoredSessionArchive>,
	/// Highest generation ever assigned per hold kind so reopening after
	/// resolution always advances strictly monotonically.
	#[serde(default)]
	pub next_sign_in_generation: u64,
	#[serde(default)]
	pub next_api_key_generation: u64,
	#[serde(default)]
	pub next_allowance_generation: u64,
}

const KINDS: [ProfileHoldKind; 3] = [
	ProfileHoldKind::SignIn,
	ProfileHoldKind::ApiKey,
	ProfileHoldKind::AllowanceOutage,
];

impl ProfileCoordinatorState {
	fn allocate_generation(&mut self, kind: ProfileHoldKind) -> u64 {
		let slot = match kind {
			ProfileHoldKind::SignIn => &mut self.next_sign_in_generation,
			ProfileHoldKind::ApiKey => &mut self.next_api_key_generation,
			ProfileHoldKind::AllowanceOutage => &mut self.next_allowance_generation,
		};
		let next = slot.saturating_add(1).max(1);
		*slot = next;
		next
	}

	fn hold(&self, kind: ProfileHoldKind) -> Option<&ProfileHoldEntry> {
		match kind {
			ProfileHoldKind::SignIn => self.sign_in.as_ref(),
			ProfileHoldKind::ApiKey => self.api_key.as_ref(),
			ProfileHoldKind::AllowanceOutage => self.allowance_outage.as_ref(),
		}
	}

	fn slot(&mut self, kind: ProfileHoldKind) -> &mut Option<ProfileHoldEntry> {
		match kind {
			ProfileHoldKind::SignIn => &mut self.sign_in,
			ProfileHoldKind::ApiKey => &mut self.api_key,
			ProfileHoldKind::AllowanceOutage => &mut self.allowance_outage,
		}
	}

	/// The open hold of `kind`, opened first when there is none.
	fn join(
		&mut self,
		kind: ProfileHoldKind,
		credential_generation: u64,
		reason: &str,
		now: DateTime<Utc>,
	) -> (&mut ProfileHoldEntry, bool) {
		let is_new = self.hold(kind).is_none();
		if is_new {
			let generation = self.allocate_generation(kind);
			*self.slot(kind) = Some(ProfileHoldEntry::open(
				kind,
				generation,
				credential_generation,
				reason.to_owned(),
				now,
			));
		}
		let hold = self.slot(kind).as_mut().expect("hold is open");
		// Whoever was let through is back, so a person may be asked at once.
		hold.ask_after = None;
		hold.check_at = hold.check_at.min(now);
		(hold, is_new)
	}

	fn due_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
		let holds = KINDS
			.into_iter()
			.filter_map(|kind| self.hold(kind))
			.map(|hold| hold.check_at)
			.min();
		if self.pending_cleanup_jobs.is_empty() {
			holds
		} else {
			Some(holds.map_or(now, |at| at.min(now)))
		}
	}
}

/// Per-Run and/or per-Work-Queue target subscribed to a profile hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WaitSubscriptionTarget {
	pub run_id: Option<Uuid>,
	pub card_thread_id: Option<Uuid>,
	pub queue_name: Option<String>,
	pub item_id: Option<String>,
	pub attempt: Option<u32>,
	pub participant: Option<String>,
	/// The Operation that was refused. A worker that stops before it saves the
	/// Run's wait finds the subscription, and any answer to it, by this.
	pub operation_id: Option<Uuid>,
	/// The Operation itself waits, and not its Run: a Run can delegate twice.
	pub delegated: bool,
}

impl WaitSubscriptionTarget {
	pub(crate) fn run(run: Uuid) -> Self {
		Self {
			run_id: Some(run),
			..Self::default()
		}
	}

	pub(crate) fn seat(run: Uuid, operation: Uuid) -> Self {
		Self {
			operation_id: Some(operation),
			..Self::run(run)
		}
	}

	pub(crate) fn delegation(run: Uuid, operation: Uuid) -> Self {
		Self {
			delegated: true,
			..Self::seat(run, operation)
		}
	}

	/// The same target of the same hold is one subscription, however often it is
	/// registered.
	fn wait_id(&self, profile: &AcpProfileKey, hold: &ProfileHoldEntry) -> Uuid {
		Uuid::new_v5(
			&WAIT_ID_NAMESPACE,
			json!([
				profile.tenant,
				profile.scope_key(),
				hold.hold_id,
				hold.hold_generation,
				// A Card's item keeps its place when another Run continues it.
				self.card_thread_id.is_none().then_some(self.run_id),
				self.card_thread_id,
				self.queue_name,
				self.item_id,
				self.attempt,
				self.participant,
				self.delegated.then_some(self.operation_id),
			])
			.to_string()
			.as_bytes(),
		)
	}
}

/// Result of attempting to open or join a coalesced `SignIn` hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SignInHoldJoin {
	StaleGeneration { current_generation: u64 },
	Opened(HoldJoin),
}

/// The hold a target subscribed to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HoldJoin {
	pub hold: ProfileHoldRecord,
	pub is_new_hold: bool,
	/// Tells this subscription from the target's earlier ones to the same hold.
	pub subscription: i64,
}

fn profile_row_id(tenant: &str, scope_key: &str) -> Uuid {
	Uuid::new_v5(
		&PROFILE_ID_NAMESPACE,
		format!("{tenant}\0{scope_key}").as_bytes(),
	)
}

fn db_err(error: impl Into<FrameworkError>) -> Error {
	Error::from(error.into())
}

fn stored_generation(generation: u64) -> i64 {
	i64::try_from(generation).unwrap_or(i64::MAX)
}

/// Lock the profile rows that `query` selects. One row has the key [`profile_row_id`].
async fn lock_profiles(
	tx: &mut dyn TransactionExecutor,
	keys: Vec<LockKey>,
	query: SelectStatement,
) -> Result<Vec<ExternalAgentProfile>> {
	lock_order::late::query_all_models(
		tx,
		LockResource::ExternalAgentProfiles,
		keys,
		LockMode::Update,
		query,
		Some("id"),
	)
	.await
}

/// Lock the subscriptions that `query` selects.
async fn lock_waits(
	tx: &mut dyn TransactionExecutor,
	keys: Vec<LockKey>,
	query: SelectStatement,
) -> Result<Vec<ExternalAgentProfileWait>> {
	lock_order::late::query_all_models(
		tx,
		LockResource::ExternalAgentProfileWaits,
		keys,
		LockMode::Update,
		query,
		Some("id"),
	)
	.await
}

/// All columns of the rows of `table` that belong to `tenant`.
fn rows_of(table: &str, tenant: &str) -> SelectStatement {
	Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new(table))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.to_owned()
}

fn credential_generation(row: &ExternalAgentProfile) -> u64 {
	u64::try_from(row.credential_generation.max(1)).unwrap_or(1)
}

fn profile_of(row: &ExternalAgentProfile) -> Result<AcpProfileKey> {
	AcpProfileKey::new(
		row.tenant.clone(),
		row.requester_subject.clone(),
		parse_harness(&row.harness)?,
	)
	.map_err(Into::into)
}

/// A profile whose row this transaction has locked.
struct Locked {
	row: ExternalAgentProfile,
	state: ProfileCoordinatorState,
	profile: AcpProfileKey,
}

impl Locked {
	async fn load(
		tx: &mut dyn TransactionExecutor,
		profile: &AcpProfileKey,
	) -> Result<Option<Self>> {
		profile.validate()?;
		let scope_key = profile.scope_key();
		let id = profile_row_id(&profile.tenant, &scope_key);
		let query = rows_of(ExternalAgentProfile::table_name(), &profile.tenant)
			.and_where(Expr::col("scope_key").eq(Expr::value(scope_key)))
			.to_owned();
		let row = lock_profiles(tx, vec![LockKey::Uuid(id)], query)
			.await?
			.pop();
		row.map(|row| {
			Ok(Self {
				state: serde_json::from_value(row.state.0.clone())?,
				row,
				profile: profile.clone(),
			})
		})
		.transpose()
	}

	async fn load_or_create(
		tx: &mut dyn TransactionExecutor,
		profile: &AcpProfileKey,
	) -> Result<Self> {
		if let Some(found) = Self::load(&mut *tx, profile).await? {
			return Ok(found);
		}
		let scope_key = profile.scope_key();
		let (sql, values) = Query::insert()
			.into_table(Alias::new(ExternalAgentProfile::table_name()))
			.columns(
				[
					"id",
					"tenant",
					"scope_key",
					"requester_subject",
					"harness",
					"credential_generation",
					"state",
					"updated_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(profile_row_id(&profile.tenant, &scope_key)),
				IntoValue::into_value(profile.tenant.as_str()),
				IntoValue::into_value(scope_key.as_str()),
				IntoValue::into_value(profile.requester_subject.as_str()),
				IntoValue::into_value(profile.harness.as_str()),
				IntoValue::into_value(1_i64),
				IntoValue::into_value(serde_json::to_value(ProfileCoordinatorState::default())?),
				IntoValue::into_value(Utc::now()),
			])
			.on_conflict(
				OnConflict::columns([Alias::new("tenant"), Alias::new("scope_key")])
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Self::load(tx, profile)
			.await?
			.ok_or_else(|| Error::Conflict("External Agent profile row missing".into()))
	}

	async fn save(mut self, tx: &mut dyn TransactionExecutor, now: DateTime<Utc>) -> Result<()> {
		self.row.state = Json(serde_json::to_value(&self.state)?);
		self.row.due_at = self.state.due_at(now);
		self.row.updated_at = now;
		ExternalAgentProfile::objects()
			.save_with_executor(tx, &self.row)
			.await
			.map_err(db_err)?;
		Ok(())
	}

	/// Settle every subscription of the open hold of `kind` and forget the hold.
	/// The profile lock covers joins, so nobody can subscribe in between.
	async fn close_hold(
		&mut self,
		store: &Store,
		tx: &mut dyn TransactionExecutor,
		kind: ProfileHoldKind,
		resolution: &ProfileHoldResolution,
		now: DateTime<Utc>,
	) -> Result<CardWakes> {
		let Some(hold) = self.state.slot(kind).take() else {
			return Ok(CardWakes::default());
		};
		if let Some(request) = hold.human_request_id {
			let done = matches!(resolution, ProfileHoldResolution::Released { .. });
			close_request(store, &mut *tx, request, done).await?;
		}
		if kind == ProfileHoldKind::AllowanceOutage {
			outages::resolve_allowance_in(
				&mut *tx,
				&self.profile.tenant,
				&self.profile.scope_key(),
			)
			.await?;
		}
		let waits = waiting(&mut *tx, &self.profile, &hold, true).await?;
		wake(tx, waits, resolution, now).await
	}

	fn released(&self) -> ProfileHoldResolution {
		ProfileHoldResolution::Released {
			credential_generation: credential_generation(&self.row),
		}
	}

	/// Let the oldest waiter that can try the account do so. The others keep waiting
	/// for it. A finished delegation is never let through, because it proves nothing.
	async fn elect(
		&self,
		tx: &mut dyn TransactionExecutor,
		hold: &ProfileHoldEntry,
		now: DateTime<Utc>,
	) -> Result<CardWakes> {
		let mut waits = waiting(&mut *tx, &self.profile, hold, true).await?;
		let Some(first) = waits
			.iter()
			.find(|wait| !self.finished_delegation(hold, wait))
		else {
			return Ok(CardWakes::default());
		};
		let (id, card) = (first.id, first.card_thread_id);
		let item = (first.queue_name.clone(), first.item_id.clone());
		// Every Participant of an item goes on together with it.
		waits.retain(|wait| {
			wait.id == id
				|| card.is_some()
					&& wait.card_thread_id == card
					&& (&wait.queue_name, &wait.item_id) == (&item.0, &item.1)
		});
		let trial = ProfileHoldResolution::Trial {
			credential_generation: credential_generation(&self.row),
		};
		wake(tx, waits, &trial, now).await
	}

	/// Whether one of `waits` can show that the account works again.
	fn can_try(&self, hold: &ProfileHoldEntry, waits: &[ExternalAgentProfileWait]) -> bool {
		waits
			.iter()
			.any(|wait| !self.finished_delegation(hold, wait))
	}

	/// Whether `wait` is that of a delegation with a finished exchange, which sends
	/// nothing when its Run goes on. Only the subscription's ID tells it from the wait
	/// of a seat's Run.
	fn finished_delegation(
		&self,
		hold: &ProfileHoldEntry,
		wait: &ExternalAgentProfileWait,
	) -> bool {
		hold.kind == ProfileHoldKind::AllowanceOutage
			&& wait
				.run_id
				.zip(wait.operation_id)
				.is_some_and(|(run, operation)| {
					WaitSubscriptionTarget::delegation(run, operation).wait_id(&self.profile, hold)
						== wait.id
				})
	}
}

/// The subscriptions of one hold that are still waiting, oldest first. Only a
/// caller that holds the profile lock may `lock` them (see the lock order above).
async fn waiting(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	hold: &ProfileHoldEntry,
	lock: bool,
) -> Result<Vec<ExternalAgentProfileWait>> {
	if lock {
		let query = rows_of(ExternalAgentProfileWait::table_name(), &profile.tenant)
			.and_where(Expr::col("scope_key").eq(Expr::value(profile.scope_key())))
			.and_where(Expr::col("hold_id").eq(Expr::value(hold.hold_id)))
			.and_where(
				Expr::col("hold_generation")
					.eq(Expr::value(stored_generation(hold.hold_generation))),
			)
			.and_where(Expr::col("status").eq(Expr::value(WAIT_WAITING)))
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned();
		return lock_waits(tx, vec![LockKey::All], query).await;
	}
	ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_tenant().eq(profile.tenant.clone()))
		.filter(ExternalAgentProfileWait::field_scope_key().eq(profile.scope_key()))
		.filter(ExternalAgentProfileWait::field_hold_id().eq(hold.hold_id))
		.filter(
			ExternalAgentProfileWait::field_hold_generation()
				.eq(stored_generation(hold.hold_generation)),
		)
		.filter(ExternalAgentProfileWait::field_status().eq(WAIT_WAITING))
		.order_by(&["created_at", "id"])
		.all_with_executor(tx)
		.await
		.map_err(db_err)
}

/// Record the outcome on each subscription and, for a Run of its own, ask for the
/// Run in the same transaction. A Card's rows wait for the Card Writer.
async fn wake(
	tx: &mut dyn TransactionExecutor,
	waits: Vec<ExternalAgentProfileWait>,
	resolution: &ProfileHoldResolution,
	now: DateTime<Utc>,
) -> Result<CardWakes> {
	let Some(first) = waits.first() else {
		return Ok(CardWakes::default());
	};
	let cards = CardWakes(waits.iter().any(|wait| wait.card_thread_id.is_some()));
	let (sql, values) = Query::update()
		.table(Alias::new(ExternalAgentProfileWait::table_name()))
		.value_expr(Alias::new("status"), Expr::value(WAIT_READY))
		.value_expr(
			Alias::new("resolution"),
			Expr::value(serde_json::to_value(resolution)?),
		)
		.value_expr(Alias::new("resolved_at"), Expr::value(now))
		.and_where(Expr::col("tenant").eq(Expr::value(first.tenant.clone())))
		.and_where(Expr::col("id").is_in(waits.iter().map(|wait| Expr::value(wait.id))))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	for wait in waits {
		if wait.card_thread_id.is_none()
			&& let Some(run) = wait.run_id
		{
			match crate::apps::execution::activation::repositories::durable::request_native(
				&mut *tx, run,
			)
			.await
			{
				// The Run is gone, so nobody is left to wake.
				Ok(_) | Err(Error::NotFound(_)) => {}
				Err(error) => return Err(error),
			}
		}
	}
	Ok(cards)
}

/// Close a request that no longer matters. The caller holds the profile lock, so
/// this never locks the request's Run (see the lock order above).
async fn close_request(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	request: Uuid,
	done: bool,
) -> Result<()> {
	let Some(open) = HumanRequestRecord::read_in(&mut *tx, request, true)
		.await?
		.filter(|request| request.response.is_none())
	else {
		return Ok(());
	};
	let thread = RunRecord::read_in(&mut *tx, open.run_id, None)
		.await?
		.filter(|run| run.is_local(store.deployment.as_str()))
		.map(|run| run.thread_id);
	HumanRequestRecord::record_answer(tx, request, json!({"done": done}), "system", thread).await?;
	Ok(())
}

/// Subscribe `target` to `hold`. A target that was let through and is back waits
/// again, behind the others. Returns what tells this subscription from its
/// earlier ones, for the Journal's keys.
async fn subscribe(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	hold: &ProfileHoldEntry,
	target: WaitSubscriptionTarget,
	now: DateTime<Utc>,
) -> Result<i64> {
	let subscription = now.timestamp_micros();
	// PostgreSQL keeps microseconds, and `subscription` must match the row.
	let created_at = DateTime::from_timestamp_micros(subscription).unwrap_or(now);
	let id = target.wait_id(profile, hold);
	let query = rows_of(ExternalAgentProfileWait::table_name(), &profile.tenant)
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	let existing = lock_waits(&mut *tx, vec![LockKey::Uuid(id)], query)
		.await?
		.pop();
	if let Some(mut wait) = existing {
		if wait.status == WAIT_READY {
			// Its answer is on the way.
			return Ok(wait.created_at.timestamp_micros());
		}
		wait.status = WAIT_WAITING.into();
		wait.run_id = target.run_id;
		wait.operation_id = target.operation_id;
		wait.resolution = None;
		wait.resolved_at = None;
		wait.delivered_at = None;
		wait.created_at = created_at;
		ExternalAgentProfileWait::objects()
			.save_with_executor(tx, &wait)
			.await
			.map_err(db_err)?;
		return Ok(subscription);
	}
	let row = ExternalAgentProfileWait {
		id,
		tenant: profile.tenant.clone(),
		scope_key: profile.scope_key(),
		hold_id: hold.hold_id,
		hold_generation: stored_generation(hold.hold_generation),
		hold_kind: hold_kind_str(hold.kind).to_owned(),
		run_id: target.run_id,
		card_thread_id: target.card_thread_id,
		queue_name: target.queue_name,
		item_id: target.item_id,
		attempt: target.attempt.and_then(|a| i32::try_from(a).ok()),
		participant: target.participant,
		operation_id: target.operation_id,
		status: WAIT_WAITING.to_owned(),
		resolution: None,
		created_at,
		resolved_at: None,
		delivered_at: None,
	};
	ExternalAgentProfileWait::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(db_err)?;
	Ok(subscription)
}

/// Returns the profile's current `credential_generation` (defaulting to `1`).
pub(crate) async fn current_credential_generation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	profile: &AcpProfileKey,
) -> Result<u64> {
	profile.validate()?;
	Ok(ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_scope_key().eq(profile.scope_key()))
		.all_with_executor(tx)
		.await
		.map_err(db_err)?
		.pop()
		.map_or(1, |row| credential_generation(&row)))
}

/// The current generation of the credentials `access`'s person uses for `harness`.
pub(crate) async fn credential_generation_for(
	access: &mut Access,
	harness: Harness,
) -> Result<u64> {
	let tenant = access.identity.tenant.clone();
	let profile = AcpProfileKey::new(tenant.clone(), access.identity.subject.clone(), harness)?;
	current_credential_generation(access.tx.as_mut(), &tenant, &profile).await
}

/// Claim the account's one sign-in for `job`.
pub(crate) async fn begin_sign_in(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	job: Uuid,
	observed_generation: u64,
) -> Result<SignInStart> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	let current = credential_generation(&locked.row);
	if observed_generation < current {
		return Ok(SignInStart::Renewed);
	}
	let now = Utc::now();
	let (hold, _) = locked.state.join(
		ProfileHoldKind::SignIn,
		current,
		&sign_in_reason(profile),
		now,
	);
	if hold.login.as_ref().is_some_and(|login| login.job != job) {
		return Ok(SignInStart::Busy);
	}
	let replaced = hold.human_request_id.take();
	hold.login = Some(LoginOwner { job, since: now });
	hold.expired = false;
	hold.probe_at = None;
	hold.check_at = hold.next_check(now);
	if let Some(request) = replaced {
		close_request(store, &mut *tx, request, false).await?;
	}
	locked.save(tx, now).await?;
	Ok(SignInStart::Own)
}

/// Bind the request in which the person signs in to the hold everyone waits for.
pub(crate) async fn sign_in_asked(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	job: Uuid,
	request: Uuid,
) -> Result<()> {
	let Some(mut locked) = Locked::load(&mut *tx, profile).await? else {
		return Ok(());
	};
	if let Some(hold) = locked.state.sign_in.as_mut()
		&& hold.login.as_ref().is_some_and(|login| login.job == job)
	{
		hold.human_request_id = Some(request);
		locked.save(tx, Utc::now()).await?;
	}
	Ok(())
}

/// Settle the hold that `job` drove. A success renews the account whichever job
/// reports it. Every other end counts only for the job that owns the sign-in.
pub(crate) async fn sign_in_ended(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	job: Uuid,
	request: Option<Uuid>,
	end: SignInEnd,
) -> Result<CardWakes> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	let now = Utc::now();
	let mut wakes = CardWakes::default();
	let owns = locked
		.state
		.sign_in
		.as_ref()
		.and_then(|hold| hold.login.as_ref())
		.is_some_and(|login| login.job == job);
	match end {
		SignInEnd::SignedIn => {
			let next = credential_generation(&locked.row).saturating_add(1);
			locked.row.credential_generation = stored_generation(next);
			let released = locked.released();
			wakes = locked
				.close_hold(store, &mut *tx, ProfileHoldKind::SignIn, &released, now)
				.await?;
		}
		SignInEnd::Declined if owns => {
			wakes = locked
				.close_hold(
					store,
					&mut *tx,
					ProfileHoldKind::SignIn,
					&sign_in_declined(),
					now,
				)
				.await?;
		}
		SignInEnd::Expired if owns => wakes = locked.expire_sign_in(&mut *tx, now).await?,
		SignInEnd::Abandoned if owns => {
			let hold = locked.state.sign_in.as_mut().expect("owner has a hold");
			hold.login = None;
			hold.hand_over(now);
			wakes = CardWakes(true);
		}
		SignInEnd::Declined | SignInEnd::Expired | SignInEnd::Abandoned => {}
	}
	if let Some(request) = request {
		close_request(store, &mut *tx, request, end == SignInEnd::SignedIn).await?;
	}
	locked.save(tx, now).await?;
	Ok(wakes)
}

/// The newest subscription a refused Operation of `run` made for itself.
async fn operation_wait(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	operation: Uuid,
) -> Result<Option<ExternalAgentProfileWait>> {
	Ok(ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfileWait::field_run_id().eq(run))
		.filter(ExternalAgentProfileWait::field_operation_id().eq(operation))
		.filter(ExternalAgentProfileWait::field_card_thread_id().is_null())
		.order_by(&["created_at", "id"])
		.all_with_executor(tx)
		.await
		.map_err(db_err)?
		.pop())
}

/// Take over the sign-in wait that a refused seat `run` made before the Card Writer
/// learned of the refusal, and tell how that sign-in was answered meanwhile. The
/// caller subscribes the item instead when there is no answer yet. The profile
/// stays locked, so none can come in between.
pub(crate) async fn take_seat_sign_in(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	run: Uuid,
) -> Result<Option<ProfileHoldResolution>> {
	lock_profile(&mut *tx, profile).await?;
	let query = rows_of(ExternalAgentProfileWait::table_name(), &profile.tenant)
		.and_where(Expr::col("scope_key").eq(Expr::value(profile.scope_key())))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("card_thread_id").is_null())
		.and_where(Expr::col("hold_kind").eq(Expr::value(HOLD_KIND_SIGN_IN)))
		.and_where(Expr::col("status").ne(Expr::value(WAIT_DELIVERED)))
		.order_by(Alias::new("created_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let waits = lock_waits(&mut *tx, vec![LockKey::All], query).await?;
	let Some(newest) = waits.last() else {
		return Ok(None);
	};
	let answer = newest
		.resolution
		.as_ref()
		.filter(|_| newest.status == WAIT_READY)
		.map(|resolution| serde_json::from_value(resolution.0.clone()))
		.transpose()?;
	end_waits(
		tx,
		&profile.tenant,
		[Expr::col("id").is_in(waits.iter().map(|wait| Expr::value(wait.id)))],
	)
	.await?;
	Ok(answer)
}

/// How the sign-in that another job drives went on for a delegated Operation,
/// which is subscribed to it first when it is not yet. `Own` means that this
/// Operation was let through and that `job` now drives the sign-in.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn await_sign_in(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	run: Uuid,
	operation: Uuid,
	job: Uuid,
	observed_generation: u64,
) -> Result<SignInWait> {
	let wait = operation_wait(&mut *tx, &profile.tenant, run, operation).await?;
	if let Some(wait) = &wait {
		if wait.status == WAIT_WAITING {
			return Ok(SignInWait::Waiting);
		}
		match wait
			.resolution
			.as_ref()
			.map(|resolution| serde_json::from_value::<ProfileHoldResolution>(resolution.0.clone()))
			.transpose()?
		{
			Some(ProfileHoldResolution::Declined { .. }) => return Ok(SignInWait::Declined),
			Some(ProfileHoldResolution::Released { .. }) => return Ok(SignInWait::Renewed),
			_ => {}
		}
	}
	let start = begin_sign_in(store, &mut *tx, profile, job, observed_generation).await?;
	if let Some(wait) = &wait {
		let seen = [SeenWait::from(wait)];
		mark_waits_delivered(&mut *tx, &profile.tenant, &seen, Utc::now()).await?;
	}
	match start {
		SignInStart::Own => Ok(SignInWait::Own),
		SignInStart::Renewed => Ok(SignInWait::Renewed),
		SignInStart::Busy => {
			let target = WaitSubscriptionTarget::delegation(run, operation);
			match open_or_join_sign_in(tx, profile, observed_generation, target).await? {
				SignInHoldJoin::StaleGeneration { .. } => Ok(SignInWait::Renewed),
				SignInHoldJoin::Opened(_) => Ok(SignInWait::Waiting),
			}
		}
	}
}

/// Let `run`, which waits after a delegated Operation used up the allowance, share
/// the outage of that account. The Operation is over and is never sent again.
pub(crate) async fn await_allowance(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	operation: Uuid,
	resets_at: Option<DateTime<Utc>>,
) -> Result<()> {
	use crate::apps::execution::capabilities::models::CoreOperations;
	let Some(row) = CoreOperations::objects()
		.filter(CoreOperations::field_id().eq(operation))
		.filter(CoreOperations::field_run_id().eq(run))
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop()
	else {
		return Ok(());
	};
	let harness = parse_harness(row.input.0["job"]["harness"].as_str().unwrap_or_default())?;
	let profile = AcpProfileKey::new(row.tenant, row.principal, harness)?;
	open_or_join_allowance_outage(
		tx,
		&profile,
		resets_at,
		"The External Agent's allowance is used up.",
		Some(run),
		WaitSubscriptionTarget::delegation(run, operation),
	)
	.await?;
	Ok(())
}

/// How the outage that `run` joined with [`await_allowance`] ended, or `None` when
/// something else woke the Run. This changes nothing: the subscription keeps waking
/// the Run until [`leave_allowance`] ends it with the save that goes on.
pub(crate) async fn allowance_end(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	operation: Uuid,
) -> Result<Option<ExternalAgentSeatHoldState>> {
	let resolution = operation_wait(tx, tenant, run, operation)
		.await?
		.filter(|wait| wait.hold_kind == HOLD_KIND_ALLOWANCE_OUTAGE)
		.and_then(|wait| wait.resolution)
		.map(|resolution| serde_json::from_value::<ProfileHoldResolution>(resolution.0))
		.transpose()?;
	Ok(match resolution {
		Some(ProfileHoldResolution::Declined { reason }) => {
			Some(ExternalAgentSeatHoldState::Declined { reason })
		}
		Some(ProfileHoldResolution::Released { .. }) => Some(ExternalAgentSeatHoldState::Released),
		// Nobody lets a finished delegation try the account, and a trial is no release.
		Some(ProfileHoldResolution::Trial { .. } | ProfileHoldResolution::Expired { .. })
		| None => None,
	})
}

/// End the wait that [`await_allowance`] made. The caller saves in the same
/// transaction that `run` goes on, so a stop in between loses no wake.
pub(crate) async fn leave_allowance(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	operation: Uuid,
) -> Result<()> {
	let waits = ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_run_id().eq(run))
		.filter(ExternalAgentProfileWait::field_operation_id().eq(operation))
		.filter(ExternalAgentProfileWait::field_hold_kind().eq(HOLD_KIND_ALLOWANCE_OUTAGE))
		.filter(ExternalAgentProfileWait::field_status().ne(WAIT_DELIVERED))
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?;
	for wait in waits {
		let row = Expr::col("id").eq(Expr::value(wait.id));
		end_waits(&mut *tx, &wait.tenant, [row]).await?;
	}
	Ok(())
}

/// End the subscriptions that `rows` selects. Nobody is woken: the waiter itself
/// is gone. The next [`tick`] closes a hold that has no other waiter.
async fn end_waits(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	rows: impl IntoIterator<Item = reinhardt::query::SimpleExpr>,
) -> Result<()> {
	let mut query = Query::update();
	query
		.table(Alias::new(ExternalAgentProfileWait::table_name()))
		.value_expr(Alias::new("status"), Expr::value(WAIT_DELIVERED))
		.value_expr(Alias::new("delivered_at"), Expr::value(Utc::now()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("status").is_in([WAIT_WAITING, WAIT_READY]));
	for row in rows {
		query.and_where(row);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// A delegated Operation no longer waits, because it was cancelled.
pub(crate) async fn end_operation_wait(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	operation: Uuid,
) -> Result<()> {
	end_waits(
		tx,
		tenant,
		[Expr::col("operation_id").eq(Expr::value(operation))],
	)
	.await
}

/// A Work Queue item ended while it waited. The caller holds the Card lock.
pub(crate) async fn end_item_waits(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	card: Uuid,
	queue: &str,
	item: &str,
) -> Result<()> {
	end_waits(
		tx,
		tenant,
		[
			Expr::col("card_thread_id").eq(Expr::value(card)),
			Expr::col("queue_name").eq(Expr::value(queue.to_owned())),
			Expr::col("item_id").eq(Expr::value(item.to_owned())),
		],
	)
	.await
}

/// The hold a seat's refused Operation already subscribed its Run to, also when it
/// was answered since. A worker can stop between that commit and the Run's own.
pub(crate) async fn seat_operation_hold(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	operation: Uuid,
) -> Result<Option<(Uuid, u64, ProfileHoldKind)>> {
	let Some(wait) = operation_wait(&mut *tx, tenant, run, operation).await? else {
		return Ok(None);
	};
	if wait.status != WAIT_WAITING {
		// Its wake may be used up, and the Run is about to wait for it.
		crate::apps::execution::activation::repositories::durable::request_native(tx, run).await?;
	}
	Ok(Some((
		wait.hold_id,
		u64::try_from(wait.hold_generation.max(1)).unwrap_or(1),
		parse_hold_kind(&wait.hold_kind)?,
	)))
}

impl Locked {
	/// Nobody signed in. The waiters stay, and a person decides how to go on.
	async fn expire_sign_in(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		now: DateTime<Utc>,
	) -> Result<CardWakes> {
		let Some(hold) = self.state.sign_in.as_mut() else {
			return Ok(CardWakes::default());
		};
		hold.login = None;
		hold.human_request_id = None;
		hold.expired = true;
		hold.reason = format!("External Agent sign-in expired after {SIGN_IN_SECONDS} seconds.");
		hold.check_at = now;
		let notice = ProfileHoldResolution::Expired {
			reason: hold.reason.clone(),
		};
		// A notice on a row that keeps waiting: the Card shows the expiry, and the
		// subscription itself is not consumed.
		let (sql, values) = Query::update()
			.table(Alias::new(ExternalAgentProfileWait::table_name()))
			.value_expr(
				Alias::new("resolution"),
				Expr::value(serde_json::to_value(notice)?),
			)
			.and_where(Expr::col("tenant").eq(Expr::value(self.profile.tenant.clone())))
			.and_where(Expr::col("hold_id").eq(Expr::value(hold.hold_id)))
			.and_where(
				Expr::col("hold_generation")
					.eq(Expr::value(stored_generation(hold.hold_generation))),
			)
			.and_where(Expr::col("status").eq(Expr::value(WAIT_WAITING)))
			.and_where(Expr::col("card_thread_id").is_not_null())
			.build(PostgresQueryBuilder);
		let noticed = tx.execute(&sql, convert_values(values)).await?;
		Ok(CardWakes(noticed.rows_affected > 0))
	}
}

fn sign_in_reason(profile: &AcpProfileKey) -> String {
	format!(
		"Sign in required for External Agent {}.",
		profile.harness.as_str()
	)
}

fn sign_in_declined() -> ProfileHoldResolution {
	ProfileHoldResolution::Declined {
		reason: "The requester declined the External Agent sign-in.".into(),
	}
}

/// Subscribe to the account's sign-in. A refusal of older credentials opens no
/// hold, because the account signed in again since.
pub(crate) async fn open_or_join_sign_in(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	observed_credential_generation: u64,
	target: WaitSubscriptionTarget,
) -> Result<SignInHoldJoin> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	let current_generation = credential_generation(&locked.row);
	if observed_credential_generation < current_generation {
		return Ok(SignInHoldJoin::StaleGeneration { current_generation });
	}
	let now = Utc::now();
	let (hold, is_new_hold) = locked.state.join(
		ProfileHoldKind::SignIn,
		current_generation,
		&sign_in_reason(profile),
		now,
	);
	let hold = hold.clone();
	let subscription = subscribe(&mut *tx, profile, &hold, target, now).await?;
	locked.save(tx, now).await?;
	Ok(SignInHoldJoin::Opened(HoldJoin {
		hold: hold.to_record(profile),
		is_new_hold,
		subscription,
	}))
}

/// Subscribe to a hold for a missing secret (ADR 0188). The next [`tick`] checks
/// the secret again, so a key saved just before this commit is not missed.
pub(crate) async fn open_or_join_api_key_hold(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	reason: &str,
	target: WaitSubscriptionTarget,
) -> Result<HoldJoin> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	let now = Utc::now();
	let generation = credential_generation(&locked.row);
	let (hold, is_new_hold) = locked
		.state
		.join(ProfileHoldKind::ApiKey, generation, reason, now);
	let hold = hold.clone();
	let subscription = subscribe(&mut *tx, profile, &hold, target, now).await?;
	locked.save(tx, now).await?;
	Ok(HoldJoin {
		hold: hold.to_record(profile),
		is_new_hold,
		subscription,
	})
}

/// Subscribe to a shared `AllowanceOutage` hold and its ADR 0184
/// `dependency_outages` record inside the caller's transaction (ADR 0252).
pub(crate) async fn open_or_join_allowance_outage(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	resets_at: Option<DateTime<Utc>>,
	reason: &str,
	run_id: Option<Uuid>,
	target: WaitSubscriptionTarget,
) -> Result<HoldJoin> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	if let Some(run) = run_id {
		outages::refused_allowance_in(
			&mut *tx,
			&profile.tenant,
			&profile.scope_key(),
			run,
			reason,
			resets_at,
		)
		.await?;
	}
	let now = Utc::now();
	let generation = credential_generation(&locked.row);
	let (hold, is_new_hold) =
		locked
			.state
			.join(ProfileHoldKind::AllowanceOutage, generation, reason, now);
	reason.clone_into(&mut hold.reason);
	hold.resets_at = match (hold.resets_at.filter(|at| *at > now), resets_at) {
		(Some(known), Some(reported)) => Some(known.max(reported)),
		(known, reported) => reported.or(known),
	};
	hold.probe_at = hold.resets_at.is_none().then(|| {
		hold.probe_at
			.unwrap_or_else(|| now + probe_delay(hold.probes))
	});
	hold.check_at = if hold.resets_at.is_some() {
		hold.next_check(now)
	} else {
		now
	};
	let hold = hold.clone();
	let subscription = subscribe(&mut *tx, profile, &hold, target, now).await?;
	locked.save(tx, now).await?;
	Ok(HoldJoin {
		hold: hold.to_record(profile),
		is_new_hold,
		subscription,
	})
}

/// The secret a call for one person uses now: whose it is and which version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EffectiveKey {
	pub owner: SecretOwnerScope,
	pub secret: Uuid,
	pub version: String,
}

/// Resolve `anthropic_api_key` for `subject` from its metadata, exactly as a call
/// does: the person's own secret hides the Tenant's even when it cannot be used.
pub(crate) async fn effective_api_key(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> Result<Option<EffectiveKey>> {
	use crate::apps::identity::models::tenant_secrets::TenantSecret;
	use aidash_domain::tenant_secrets::{self, State};
	let rows = TenantSecret::objects()
		.filter(TenantSecret::field_tenant().eq(tenant.to_owned()))
		.filter(TenantSecret::field_name().eq(CLAUDE_API_KEY_SECRET))
		.filter(TenantSecret::field_state().ne("deleted"))
		.all_with_executor(tx)
		.await
		.map_err(db_err)?
		.into_iter()
		.map(|row| Ok(serde_json::from_value(serde_json::to_value(row)?)?))
		.collect::<Result<Vec<tenant_secrets::TenantSecret>>>()?;
	let personal = rows
		.iter()
		.find(|row| row.owner.as_deref() == Some(subject));
	let shared = rows.iter().find(|row| row.owner.is_none());
	Ok(
		tenant_secrets::pick_secret(personal, shared, aidash_domain::tool::SecretOwner::Any)
			.filter(|row| {
				row.state == State::Active
					&& tenant_secrets::permits(&row.hosts, CLAUDE_API_ORIGIN).unwrap_or(false)
			})
			.and_then(|row| {
				Some(EffectiveKey {
					owner: if row.owner.is_some() {
						SecretOwnerScope::Personal
					} else {
						SecretOwnerScope::Tenant
					},
					secret: row.id,
					version: row.pinned_version.clone()?,
				})
			}),
	)
}

/// Look at the Tenant's API-key holds now. The [`tick`] that this wakes checks the
/// effective secret in the transaction that releases them, so this is only a hint.
pub(crate) async fn api_key_changed(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
) -> Result<()> {
	let mut tx = store
		.pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let due = rows_of(ExternalAgentProfile::table_name(), tenant)
		.and_where(Expr::col("due_at").is_not_null())
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let profiles = lock_profiles(tx.as_mut(), vec![LockKey::All], due).await?;
	let now = Utc::now();
	let mut wakes = CardWakes::default();
	for row in profiles {
		let mut locked = Locked {
			state: serde_json::from_value(row.state.0.clone())?,
			profile: profile_of(&row)?,
			row,
		};
		if let Some(hold) = locked.state.api_key.as_mut() {
			hold.check_at = now;
			locked.save(tx.as_mut(), now).await?;
			wakes = CardWakes(true);
		}
	}
	tx.commit().await?;
	wakes.deliver();
	Ok(())
}

/// How the hold a seat's Run subscribed to was resolved. The answer stays the
/// same until the Run joins the hold again.
pub(crate) async fn run_hold(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	hold_id: Uuid,
	hold_generation: u64,
	now: DateTime<Utc>,
) -> Result<ExternalAgentSeatHoldState> {
	let query = rows_of(ExternalAgentProfileWait::table_name(), tenant)
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("card_thread_id").is_null())
		.and_where(Expr::col("hold_id").eq(Expr::value(hold_id)))
		.and_where(Expr::col("hold_generation").eq(Expr::value(stored_generation(hold_generation))))
		.to_owned();
	let Some(mut wait) = lock_waits(&mut *tx, vec![LockKey::All], query).await?.pop() else {
		// Without a subscription nothing would ever wake the Run.
		return Ok(ExternalAgentSeatHoldState::Released);
	};
	if wait.status == WAIT_WAITING {
		return Ok(ExternalAgentSeatHoldState::Open);
	}
	let state = match wait
		.resolution
		.as_ref()
		.map(|resolution| serde_json::from_value::<ProfileHoldResolution>(resolution.0.clone()))
		.transpose()?
	{
		Some(ProfileHoldResolution::Declined { reason }) => {
			ExternalAgentSeatHoldState::Declined { reason }
		}
		_ => ExternalAgentSeatHoldState::Released,
	};
	if wait.status == WAIT_READY {
		wait.status = WAIT_DELIVERED.into();
		wait.delivered_at = Some(now);
		ExternalAgentProfileWait::objects()
			.save_with_executor(tx, &wait)
			.await
			.map_err(db_err)?;
	}
	Ok(state)
}

/// The account whose hold an answer to `request` decides. The caller locks it
/// before the request (see the lock order above).
pub(crate) async fn answered_profile(
	tx: &mut dyn TransactionExecutor,
	request: &HumanRequest,
) -> Result<Option<AcpProfileKey>> {
	if let Some(prompt) = HoldPrompt::parse(&request.prompt) {
		return Ok(Some(prompt.profile));
	}
	if request.kind != SIGN_IN_REQUEST_KIND {
		return Ok(None);
	}
	use crate::apps::execution::capabilities::models::CoreOperations;
	let facts = crate::apps::execution::services::human_interaction::external_agent_sign_in(
		&request.prompt,
	)?;
	CoreOperations::objects()
		.filter(CoreOperations::field_id().eq(facts.external_agent_operation))
		.filter(CoreOperations::field_run_id().eq(request.run_id))
		.all_with_executor(tx)
		.await
		.map_err(db_err)?
		.pop()
		.map(|row| AcpProfileKey::new(row.tenant, row.principal, facts.harness).map_err(Into::into))
		.transpose()
}

pub(crate) async fn lock_profile(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
) -> Result<()> {
	Locked::load(tx, profile).await.map(|_| ())
}

/// Apply a person's answer to the hold it belongs to, in the transaction that
/// saves the answer. An answer to a hold that ended meanwhile changes nothing.
pub(crate) async fn apply_answer(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	request: &HumanRequest,
	response: &Value,
) -> Result<CardWakes> {
	let Some(mut locked) = Locked::load(&mut *tx, profile).await? else {
		return Ok(CardWakes::default());
	};
	let Some(kind) = KINDS.into_iter().find(|kind| {
		locked
			.state
			.hold(*kind)
			.is_some_and(|hold| hold.human_request_id == Some(request.id))
	}) else {
		return Ok(CardWakes::default());
	};
	let now = Utc::now();
	let choice = if HoldPrompt::parse(&request.prompt).is_some() {
		HoldChoice::from_response(response)?
	} else {
		HoldChoice::Decline
	};
	let wakes = match choice {
		HoldChoice::Decline => {
			let resolution = if kind == ProfileHoldKind::SignIn {
				sign_in_declined()
			} else {
				ProfileHoldResolution::Declined {
					reason: "The requester declined to continue this External Agent work.".into(),
				}
			};
			locked
				.close_hold(store, &mut *tx, kind, &resolution, now)
				.await?
		}
		HoldChoice::Retry => {
			if kind == ProfileHoldKind::ApiKey {
				locked.state.api_key_tried = None;
			}
			let hold = locked.state.hold(kind).expect("hold is open").clone();
			prune_ended_runs(&mut *tx, profile, &hold, now).await?;
			let waits = waiting(&mut *tx, profile, &hold, true).await?;
			if waits.is_empty() || locked.can_try(&hold, &waits) {
				locked
					.state
					.slot(kind)
					.as_mut()
					.expect("hold is open")
					.hand_over(now);
				CardWakes(true)
			} else {
				// Nobody here can try the account, so the person's word ends the outage.
				let released = locked.released();
				locked
					.close_hold(store, &mut *tx, kind, &released, now)
					.await?
			}
		}
	};
	locked.save(tx, now).await?;
	Ok(wakes)
}

/// An Operation admitted while a hold was open finished its work, so the account
/// answers again and everyone may go on.
pub(crate) async fn account_answered(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	operation: Uuid,
) -> Result<CardWakes> {
	use crate::apps::execution::capabilities::models::CoreOperations;
	let mut wakes = CardWakes::default();
	let open = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(profile.tenant.clone()))
		.filter(ExternalAgentProfile::field_scope_key().eq(profile.scope_key()))
		.filter(ExternalAgentProfile::field_due_at().is_not_null())
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?;
	if open.is_empty() {
		return Ok(wakes);
	}
	let Some(admitted_at) = CoreOperations::objects()
		.filter(CoreOperations::field_id().eq(operation))
		.filter(CoreOperations::field_tenant().eq(profile.tenant.clone()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop()
		.map(|row| row.created_at)
	else {
		return Ok(wakes);
	};
	let Some(mut locked) = Locked::load(&mut *tx, profile).await? else {
		return Ok(wakes);
	};
	let now = Utc::now();
	let released = locked.released();
	for kind in KINDS {
		// A running sign-in belongs to the person who is completing it.
		if locked
			.state
			.hold(kind)
			.is_some_and(|hold| hold.opened_at < admitted_at && hold.login.is_none())
		{
			wakes.extend(
				locked
					.close_hold(store, &mut *tx, kind, &released, now)
					.await?,
			);
		}
	}
	locked.save(tx, now).await?;
	Ok(wakes)
}

/// Profiles whose holds need attention, in the order they became due.
pub(crate) async fn due_profiles(
	tx: &mut dyn TransactionExecutor,
	now: DateTime<Utc>,
	after: Option<(DateTime<Utc>, Uuid)>,
	limit: u64,
) -> Result<Vec<(DateTime<Utc>, Uuid, String)>> {
	let mut query = Query::select();
	query
		.columns(["due_at", "id", "tenant"].map(Alias::new))
		.from(Alias::new(ExternalAgentProfile::table_name()))
		.and_where(Expr::col("due_at").lte(Expr::value(now)))
		.order_by(Alias::new("due_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(limit);
	if let Some((due_at, id)) = after {
		query.and_where(
			Expr::col("due_at")
				.gt(Expr::value(due_at))
				.or(Expr::col("due_at")
					.eq(Expr::value(due_at))
					.and(Expr::col("id").gt(Expr::value(id)))),
		);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	rows.into_iter()
		.map(|row| {
			let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
			Ok((
				serde_json::from_value(data["due_at"].clone())?,
				serde_json::from_value(data["id"].clone())?,
				serde_json::from_value(data["tenant"].clone())?,
			))
		})
		.collect()
}

/// The Run in whose Thread a person sees the hold's request, and the subscription
/// it speaks for: a waiter itself, or the Conductor of the Card whose item waits.
/// Its caller holds no profile lock yet, so this reads the subscriptions without
/// locking them. The caller checks the subscription again under the lock.
async fn asking_run(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	hold: &ProfileHoldEntry,
) -> Result<Option<(Run, Uuid)>> {
	for wait in waiting(&mut *tx, profile, hold, false).await? {
		let conductor = match wait.card_thread_id {
			Some(card) => SubnodeRecord::creator_of_thread(&mut *tx, &profile.tenant, card).await?,
			None => None,
		};
		for id in [conductor, wait.run_id].into_iter().flatten() {
			if let Some(run) = RunRecord::read_in(&mut *tx, id, None).await?
				&& !run.phase().is_terminal()
			{
				return Ok(Some((run, wait.id)));
			}
		}
	}
	Ok(None)
}

/// End the subscriptions of Runs and Cards that ended while they waited. A Card
/// ends those of a single item itself ([`end_item_waits`]).
async fn prune_ended_runs(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	hold: &ProfileHoldEntry,
	now: DateTime<Utc>,
) -> Result<()> {
	let live = Query::select()
		.expr(Expr::value(1_i64))
		.from(Alias::new("task_executions"))
		.and_where(
			Expr::col(("task_executions", "id")).equals(("external_agent_profile_waits", "run_id")),
		)
		.and_where(Expr::col(("task_executions", "phase")).is_not_in([
			"COMPLETED",
			"FAILED",
			"CANCELLED",
		]))
		.to_owned();
	// An item waits under the Thread that keeps its queue's Journal. That is not the
	// Thread of the team's Subnode row, which the Journal names (see the drain).
	// orm-query-exception: a correlated subquery inside the UPDATE below.
	let live_team = Query::select()
		.column(("subnode_journal_events", "management_subnode"))
		.from(Alias::new("subnode_journal_events"))
		.and_where(
			Expr::col(("subnode_journal_events", "subnode"))
				.equals(("external_agent_profile_waits", "card_thread_id")),
		)
		.and_where(Expr::col(("subnode_journal_events", "management_subnode")).is_not_null())
		.to_owned();
	let open_card = Query::select()
		.expr(Expr::value(1_i64))
		.from(Alias::new("threads"))
		.and_where(
			Expr::col(("threads", "id")).equals(("external_agent_profile_waits", "card_thread_id")),
		)
		.and_where(Expr::col(("threads", "deleted_at")).is_null())
		.and_where(Expr::col(("threads", "closed_at")).is_null())
		.and_where(Expr::col(("threads", "archived_at")).is_null())
		.and_where(Expr::exists(
			Query::select()
				.expr(Expr::value(1_i64))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col(("subnodes", "state")).eq(Expr::value("active")))
				.and_where(Expr::col(("subnodes", "id")).in_subquery(live_team))
				.to_owned(),
		))
		.to_owned();
	let (sql, values) = Query::update()
		.table(Alias::new(ExternalAgentProfileWait::table_name()))
		.value_expr(Alias::new("status"), Expr::value(WAIT_DELIVERED))
		.value_expr(Alias::new("delivered_at"), Expr::value(now))
		.and_where(Expr::col("tenant").eq(Expr::value(profile.tenant.clone())))
		.and_where(Expr::col("hold_id").eq(Expr::value(hold.hold_id)))
		.and_where(Expr::col("status").eq(Expr::value(WAIT_WAITING)))
		.and_where(
			Expr::col("card_thread_id")
				.is_null()
				.and(Expr::not_exists(live))
				.or(Expr::col("card_thread_id")
					.is_not_null()
					.and(Expr::not_exists(open_card))),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

async fn request_open(tx: &mut dyn TransactionExecutor, request: Option<Uuid>) -> Result<bool> {
	let Some(request) = request else {
		return Ok(false);
	};
	Ok(HumanRequestRecord::read_in(tx, request, false)
		.await?
		.is_some_and(|request| request.response.is_none()))
}

/// Move one profile's holds on: release what is over, hand a sign-in over, try an
/// account again, and keep one open request wherever only a person can help.
pub(crate) async fn tick(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut tx = store
		.pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let Some(row) = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_id().eq(id))
		.all_with_executor(tx.as_mut())
		.await
		.map_err(db_err)?
		.pop()
	else {
		return tx.commit().await;
	};
	let profile = profile_of(&row)?;
	let seen: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
	// Runs are locked before the profile, so choose them from an unlocked read.
	let mut askers = Vec::new();
	for hold in KINDS.into_iter().filter_map(|kind| seen.hold(kind)) {
		let expires = hold
			.login_deadline()
			.is_some_and(|deadline| deadline <= now);
		if (hold.needs_person() || expires)
			&& !request_open(tx.as_mut(), hold.human_request_id).await?
			&& let Some(asker) = asking_run(tx.as_mut(), &profile, hold).await?
		{
			askers.push((hold.kind, asker));
		}
	}
	askers.sort_by_key(|(_, (run, _))| run.id);
	let mut locked_askers = Vec::with_capacity(askers.len());
	for (kind, asker) in askers {
		match HumanRequestRecord::require_active_run(tx.as_mut(), asker.0.id).await {
			Ok(()) => locked_askers.push((kind, asker)),
			// It ended meanwhile. The next look chooses another waiter.
			Err(Error::Conflict(_)) => {}
			Err(error) => return Err(error),
		}
	}
	let Some(mut locked) = Locked::load(tx.as_mut(), &profile).await? else {
		return tx.commit().await;
	};
	for kind in KINDS {
		let asker = locked_askers
			.iter()
			.find(|(asked, _)| *asked == kind)
			.map(|(_, asker)| asker);
		// The sweep that called this drains the Cards next.
		locked
			.tick_hold(store, tx.as_mut(), kind, asker, now)
			.await?
			.defer_to_sweep();
	}
	locked.save(tx.as_mut(), now).await?;
	tx.commit().await?;
	if !seen.pending_cleanup_jobs.is_empty() {
		crate::apps::execution::services::acp_control::flush_pending_cleanup(
			outside, store, &profile,
		)
		.await?;
	}
	Ok(())
}

/// Remove `job_id` from active direct-control state, release its checkout
/// lease if still owned, and durably queue its blob-reference cleanup inside
/// the caller's transaction (respects lock order: Card, Run, profile).
pub(crate) async fn enqueue_cleanup(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	job_id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let Some(mut locked) = Locked::load(tx, profile).await? else {
		return Ok(());
	};
	let removed = locked.state.direct_control_jobs.remove(&job_id).is_some();
	let released_lease = locked
		.state
		.checkout_lease
		.as_ref()
		.is_some_and(|lease| lease.operation_id == job_id);
	if released_lease {
		locked.state.checkout_lease = None;
	}
	if removed || released_lease {
		locked.state.pending_cleanup_jobs.insert(job_id);
		locked.save(tx, now).await?;
	}
	Ok(())
}

impl Locked {
	async fn tick_hold(
		&mut self,
		store: &Store,
		tx: &mut dyn TransactionExecutor,
		kind: ProfileHoldKind,
		asker: Option<&(Run, Uuid)>,
		now: DateTime<Utc>,
	) -> Result<CardWakes> {
		let mut wakes = CardWakes::default();
		let Some(hold) = self
			.state
			.slot(kind)
			.as_mut()
			.filter(|hold| hold.check_at <= now)
		else {
			return Ok(wakes);
		};
		if let Some(deadline) = hold.login_deadline() {
			if deadline > now {
				// Someone joined. The sign-in itself goes on.
				hold.check_at = deadline;
				return Ok(wakes);
			}
			if let Some(request) = hold.human_request_id {
				close_request(store, &mut *tx, request, false).await?;
			}
			wakes.extend(self.expire_sign_in(&mut *tx, now).await?);
		}
		let mut hold = self.state.hold(kind).expect("hold is open").clone();
		prune_ended_runs(&mut *tx, &self.profile, &hold, now).await?;
		let released = self.released();
		let over = match kind {
			ProfileHoldKind::SignIn => false,
			ProfileHoldKind::ApiKey => {
				let key = effective_api_key(
					&mut *tx,
					&self.profile.tenant,
					&self.profile.requester_subject,
				)
				.await?;
				let usable = key.is_some() && key != self.state.api_key_tried;
				if usable {
					self.state.api_key_tried = key;
				}
				usable
			}
			ProfileHoldKind::AllowanceOutage => hold.resets_at.is_some_and(|at| at <= now),
		};
		// Without waiters the hold has nobody left to protect or to ask.
		let waits = waiting(&mut *tx, &self.profile, &hold, true).await?;
		if over || waits.is_empty() {
			wakes.extend(self.close_hold(store, tx, kind, &released, now).await?);
			return Ok(wakes);
		}
		if self.can_try(&hold, &waits) {
			if hold.take_probe(now) {
				wakes.extend(self.elect(&mut *tx, &hold, now).await?);
			}
		} else {
			// Only finished delegations wait. A person or somebody's completed work ends
			// the outage, and the next waiter that can try the account sets a new time.
			hold.probe_at = hold.probe_at.filter(|at| *at > now);
		}
		// The subscription that chose the asker may have ended since. Its Card has
		// nothing to do with the hold any more, so the next look chooses again.
		let mut choose_again = false;
		if hold.needs_person()
			&& hold.ask_after.is_none_or(|at| at <= now)
			&& !request_open(&mut *tx, hold.human_request_id).await?
			&& let Some((run, wait)) = asker
		{
			if waits.iter().any(|waiting| waiting.id == *wait) {
				hold.asked = hold.asked.saturating_add(1);
				let prompt = HoldPrompt::new(
					hold.hold_id,
					hold.hold_generation,
					kind,
					self.profile.clone(),
					hold.reason.clone(),
				);
				let request = store
					.human_request_in(
						&mut *tx,
						run,
						"CONFIRMATION",
						&serde_json::to_string(&prompt)?,
						&format!(
							"external-agent-hold:{}:{}:{}",
							hold.hold_id, hold.hold_generation, hold.asked
						),
					)
					.await?;
				hold.human_request_id = Some(request.id);
				hold.ask_after = None;
			} else {
				choose_again = true;
			}
		}
		hold.check_at = if choose_again {
			now
		} else {
			hold.next_check(now)
		};
		*self.state.slot(kind) = Some(hold);
		Ok(wakes)
	}
}

/// Open a person-owned `HumanRequest` offering `ReconciliationChoice` for an
/// uncertain External Agent Operation (ADR 0252 §4).
pub(crate) async fn open_reconciliation_request(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
	operation_id: Uuid,
	exchange_id: Uuid,
	profile: &AcpProfileKey,
	detail: &str,
) -> Result<HumanRequest> {
	profile.validate()?;
	let prompt = json!({
		"kind": RECONCILIATION_PROMPT_KIND,
		"operation_id": operation_id,
		"exchange_id": exchange_id,
		"profile": profile,
		"detail": detail,
		"choices": RECONCILIATION_CHOICES,
	});
	crate::apps::execution::models::HumanRequest::require_active_run(tx, run.id).await?;
	store
		.human_request_in(
			tx,
			run,
			"CONFIRMATION",
			&serde_json::to_string(&prompt)?,
			&format!("external-agent-reconcile:{operation_id}"),
		)
		.await
}

/// Look up the concrete [`AcpProfileKey`] for `(tenant, scope_key)` without
/// taking a row lock (safe to call under a Card lock).
pub(crate) async fn profile_key_for_scope(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	scope_key: &str,
) -> Result<Option<AcpProfileKey>> {
	let row = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_scope_key().eq(scope_key.to_owned()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop();
	let Some(row) = row else {
		return Ok(None);
	};
	Ok(Some(AcpProfileKey::new(
		row.tenant,
		row.requester_subject,
		parse_harness(&row.harness)?,
	)?))
}

/// A row the Card Writer still has to apply: a resolution, or the notice that a
/// sign-in expired while its subscription keeps waiting.
fn undelivered() -> reinhardt::query::SimpleExpr {
	Expr::col("status")
		.eq(Expr::value(WAIT_READY))
		.or(Expr::col("status")
			.eq(Expr::value(WAIT_WAITING))
			.and(Expr::col("resolution").is_not_null()))
}

/// Cards with undelivered rows, after `after` in `(tenant, card)` order.
pub(crate) async fn list_ready_cards(
	tx: &mut dyn TransactionExecutor,
	after: Option<&(String, Uuid)>,
	limit: u64,
) -> Result<Vec<(String, Uuid)>> {
	let mut query = Query::select();
	query
		.distinct()
		.columns(["tenant", "card_thread_id"].map(Alias::new))
		.from(Alias::new(ExternalAgentProfileWait::table_name()))
		.and_where(undelivered())
		.and_where(Expr::col("card_thread_id").is_not_null())
		.order_by(Alias::new("tenant"), Order::Asc)
		.order_by(Alias::new("card_thread_id"), Order::Asc)
		.limit(limit);
	if let Some((tenant, card)) = after {
		query.and_where(
			Expr::col("tenant")
				.gt(Expr::value(tenant.clone()))
				.or(Expr::col("tenant")
					.eq(Expr::value(tenant.clone()))
					.and(Expr::col("card_thread_id").gt(Expr::value(*card)))),
		);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	rows.into_iter()
		.map(|row| {
			let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
			Ok((
				serde_json::from_value(data["tenant"].clone())?,
				serde_json::from_value(data["card_thread_id"].clone())?,
			))
		})
		.collect()
}

/// A subscription as the Card Writer read it. The Coordinator can resolve a
/// waiting one meanwhile, and that answer is not delivered with the notice.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SeenWait {
	id: Uuid,
	resolved: bool,
}

impl From<&ExternalAgentProfileWait> for SeenWait {
	fn from(wait: &ExternalAgentProfileWait) -> Self {
		Self {
			id: wait.id,
			resolved: wait.status == WAIT_READY,
		}
	}
}

/// The undelivered rows of one Card. The caller holds the Card lock, which keeps
/// another drainer out. The rows are not locked: Card effects take earlier locks.
pub(crate) async fn ready_waits_for_card(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	card_thread_id: Uuid,
) -> Result<Vec<ExternalAgentProfileWait>> {
	ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfileWait::field_card_thread_id().eq(card_thread_id))
		.filter(
			ExternalAgentProfileWait::field_status().eq(WAIT_READY).or(
				ExternalAgentProfileWait::field_status()
					.eq(WAIT_WAITING)
					.and(ExternalAgentProfileWait::field_resolution().is_not_null()),
			),
		)
		.order_by(&["created_at", "id"])
		.all_with_executor(tx)
		.await
		.map_err(db_err)
}

/// Record that the Card Writer applied these rows. A resolved subscription ends,
/// and one that only carried a notice waits on without it.
pub(crate) async fn mark_waits_delivered(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	seen: &[SeenWait],
	now: DateTime<Utc>,
) -> Result<()> {
	let ids = |resolved: bool| -> Vec<_> {
		seen.iter()
			.filter(|wait| wait.resolved == resolved)
			.map(|wait| Expr::value(wait.id))
			.collect()
	};
	let (noticed, resolved) = (ids(false), ids(true));
	if !noticed.is_empty() {
		let (sql, values) = Query::update()
			.table(Alias::new(ExternalAgentProfileWait::table_name()))
			.value_expr(Alias::new("resolution"), Expr::null())
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.and_where(Expr::col("id").is_in(noticed))
			.and_where(Expr::col("status").eq(Expr::value(WAIT_WAITING)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	if !resolved.is_empty() {
		let (sql, values) = Query::update()
			.table(Alias::new(ExternalAgentProfileWait::table_name()))
			.value_expr(Alias::new("status"), Expr::value(WAIT_DELIVERED))
			.value_expr(Alias::new("delivered_at"), Expr::value(now))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.and_where(Expr::col("id").is_in(resolved))
			.and_where(Expr::col("status").eq(Expr::value(WAIT_READY)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

/// Acquire or renew an exclusive PostgreSQL Profile Coordinator checkout lease
/// for an unverified OAuth harness or sign-in job (ADR 0279).
///
/// Verified `snapshot_harnesses` and API-key Gateway jobs skip this lease and
/// run concurrently from unpacked read-only `/profile` bundles.
pub(crate) async fn acquire_profile_checkout_lease(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	operation_id: Uuid,
	ttl_seconds: i64,
	now: DateTime<Utc>,
) -> Result<u64> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	if let Some(existing) = &locked.state.checkout_lease
		&& existing.operation_id != operation_id
		&& existing.expires_at > now
	{
		return Err(Error::Conflict("PROFILE_CHECKOUT_LEASE_HELD".into()));
	}
	let epoch = match &locked.state.checkout_lease {
		Some(existing) if existing.operation_id == operation_id => existing.fencing_epoch,
		_ => {
			locked.state.next_checkout_epoch =
				locked.state.next_checkout_epoch.saturating_add(1).max(1);
			locked.state.next_checkout_epoch
		}
	};
	locked.state.checkout_lease = Some(ProfileCheckoutLease {
		operation_id,
		fencing_epoch: epoch,
		expires_at: now + Duration::seconds(ttl_seconds.clamp(30, 7200)),
	});
	locked.save(&mut *tx, now).await?;
	Ok(epoch)
}

/// Read the latest encrypted `/profile` bundle reference for `profile` (ADR 0279).
pub(crate) async fn load_profile_bundle(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
) -> Result<Option<(u64, EncryptedBundleRef)>> {
	let Some(locked) = Locked::load(&mut *tx, profile).await? else {
		return Ok(None);
	};
	let generation = credential_generation(&locked.row);
	Ok(locked
		.state
		.profile_bundle
		.map(|bundle| (generation, bundle)))
}

pub(crate) enum ProfileBundleSaveResult {
	Saved(u64),
	AlreadySaved(u64),
}

/// Persist an updated encrypted `/profile` bundle reference atomically with
/// caller-supplied blob/quota conversion while holding the Profile row lock
/// (`ExternalAgentProfiles`, rank 2005). Preserves checkout-lease ownership
/// checks, refuses stale `expected_generation` writes before `on_replace`,
/// keeps `bundle.generation` equal to the generation used to seal the
/// ciphertext, and treats a repeated sign-in upload for the same
/// `operation_id` as an idempotent no-op (ADR 0279).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn save_profile_bundle_with(
	tx: &mut crate::database::native::Transaction,
	profile: &AcpProfileKey,
	operation_id: Uuid,
	mut bundle: EncryptedBundleRef,
	expected_generation: u64,
	bump_generation: bool,
	now: DateTime<Utc>,
	on_replace: impl for<'a> FnOnce(
		&'a mut crate::database::native::Transaction,
		Option<String>,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<Option<i64>>> + Send + 'a>,
	>,
) -> Result<ProfileBundleSaveResult> {
	let mut locked = Locked::load_or_create(tx.as_mut(), profile).await?;
	let current_generation = credential_generation(&locked.row);
	let expected_after_save = if bump_generation {
		expected_generation.saturating_add(1)
	} else {
		expected_generation
	};
	// Check idempotency before the checkout-lease guard so a retry after a lost
	// response still returns AlreadySaved even if a later job acquired a lease.
	if current_generation == expected_after_save
		&& locked.state.profile_bundle.as_ref().is_some_and(|b| {
			b.generation == current_generation && b.saved_by_operation_id == Some(operation_id)
		}) {
		return Ok(ProfileBundleSaveResult::AlreadySaved(current_generation));
	}
	if let Some(existing) = &locked.state.checkout_lease
		&& existing.operation_id != operation_id
		&& existing.expires_at > now
	{
		return Err(Error::Conflict("PROFILE_CHECKOUT_LEASE_HELD".into()));
	}
	if current_generation != expected_generation {
		return Err(Error::Conflict("PROFILE_GENERATION_STALE".into()));
	}
	let next_generation = if bump_generation {
		current_generation.saturating_add(1)
	} else {
		current_generation
	};
	if bundle.generation != next_generation {
		return Err(Error::Conflict("PROFILE_GENERATION_MISMATCH".into()));
	}
	if bump_generation {
		locked.row.credential_generation = stored_generation(next_generation);
	}
	let previous_digest = locked
		.state
		.profile_bundle
		.as_ref()
		.map(|b| b.digest.clone());
	if let Some(storage_generation) = on_replace(tx, previous_digest).await? {
		bundle.storage_generation = Some(storage_generation);
	}
	bundle.saved_by_operation_id = Some(operation_id);
	bundle.updated_at = now;
	locked.state.profile_bundle = Some(bundle);
	if locked
		.state
		.checkout_lease
		.as_ref()
		.is_some_and(|lease| lease.operation_id == operation_id)
	{
		locked.state.checkout_lease = None;
	}
	locked.save(tx.as_mut(), now).await?;
	Ok(ProfileBundleSaveResult::Saved(next_generation))
}

/// Persist an updated encrypted `/session` archive reference (evicting oldest
/// archives past `max_archives`) atomically with caller-supplied blob/quota
/// conversion while holding the Profile row lock (`ExternalAgentProfiles`,
/// rank 2005) (ADR 0279).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn save_session_archive_with(
	tx: &mut crate::database::native::Transaction,
	profile: &AcpProfileKey,
	operation_id: Uuid,
	owner: String,
	mut bundle: EncryptedBundleRef,
	max_archives: usize,
	now: DateTime<Utc>,
	on_replace: impl for<'a> FnOnce(
		&'a mut crate::database::native::Transaction,
		Option<String>,
		Vec<(String, String)>,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<Option<i64>>> + Send + 'a>,
	>,
) -> Result<EncryptedBundleRef> {
	let mut locked = Locked::load_or_create(tx.as_mut(), profile).await?;
	let previous_digest = locked
		.state
		.session_archives
		.get(&operation_id)
		.map(|entry| entry.bundle.digest.clone());
	let mut evicted = Vec::new();
	let pinned: std::collections::BTreeSet<Uuid> = locked
		.state
		.direct_control_jobs
		.values()
		.filter(|job| job.completion.is_none())
		.filter_map(|job| job.prior_session_exchange)
		.collect();
	let mut probe_times: Vec<(Uuid, DateTime<Utc>)> = locked
		.state
		.session_archives
		.iter()
		.filter(|(id, _)| **id != operation_id && !pinned.contains(*id))
		.map(|(id, entry)| (*id, entry.bundle.updated_at))
		.collect();
	probe_times.sort_by_key(|(_, at)| *at);
	let total_after = locked.state.session_archives.len()
		+ usize::from(!locked.state.session_archives.contains_key(&operation_id));
	if total_after > max_archives {
		let drop_count = (total_after - max_archives).min(probe_times.len());
		for (old_id, _) in probe_times.into_iter().take(drop_count) {
			if let Some(removed) = locked.state.session_archives.remove(&old_id) {
				evicted.push((removed.owner, removed.bundle.digest));
			}
		}
	}
	if let Some(storage_generation) = on_replace(tx, previous_digest, evicted).await? {
		bundle.storage_generation = Some(storage_generation);
	}
	bundle.updated_at = now;
	let saved = bundle.clone();
	locked
		.state
		.session_archives
		.insert(operation_id, StoredSessionArchive { bundle, owner });
	locked.save(tx.as_mut(), now).await?;
	Ok(saved)
}

pub(crate) enum CommitStagedOutputResult {
	Committed(StoredBlobEntry),
	AlreadyCommitted(StoredBlobEntry),
}

/// Atomically publish an assembled ACP output blob, convert its chunk
/// references, record `staged_outputs[file_id]`, and remove
/// `staged_output_chunks[file_id]` while holding the Profile row lock
/// (`ExternalAgentProfiles`, rank 2005) before blob/quota conversion (ADR 0279).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn commit_staged_output_with(
	tx: &mut crate::database::native::Transaction,
	profile: &AcpProfileKey,
	operation_id: Uuid,
	file_id: Uuid,
	expected_chunks: &std::collections::BTreeMap<u64, StoredBlobEntry>,
	mut entry: StoredBlobEntry,
	now: DateTime<Utc>,
	on_publish: impl for<'a> FnOnce(
		&'a mut crate::database::native::Transaction,
		String,
		std::collections::BTreeSet<String>,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<Option<i64>>> + Send + 'a>,
	>,
) -> Result<CommitStagedOutputResult> {
	let Some(mut locked) = Locked::load(tx.as_mut(), profile).await? else {
		return Err(Error::NotFound("ACP control job not registered".into()));
	};
	let job = locked
		.state
		.direct_control_jobs
		.get_mut(&operation_id)
		.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
	let Some(current_chunks) = job.staged_output_chunks.get(&file_id) else {
		if let Some(existing) = job.staged_outputs.get(&file_id)
			&& existing.size == entry.size
			&& existing.digest == entry.digest
		{
			return Ok(CommitStagedOutputResult::AlreadyCommitted(existing.clone()));
		}
		return Err(Error::NotFound("no staged chunks for ACP output".into()));
	};
	if current_chunks != expected_chunks {
		return Err(Error::Conflict("ACP_OUTPUT_CHUNKS_CHANGED".into()));
	}
	let chunk_prefix = format!("{operation_id}/{file_id}/%");
	let chunk_digests: std::collections::BTreeSet<String> =
		current_chunks.values().map(|c| c.digest.clone()).collect();
	if let Some(storage_generation) = on_publish(tx, chunk_prefix, chunk_digests).await? {
		entry.storage_generation = Some(storage_generation);
	}
	let saved = entry.clone();
	job.staged_outputs.insert(file_id, entry);
	job.staged_output_chunks.remove(&file_id);
	job.updated_at = now;
	locked.save(tx.as_mut(), now).await?;
	Ok(CommitStagedOutputResult::Committed(saved))
}

/// Read the current `ProfileCoordinatorState` and `credential_generation` under
/// the Profile row lock without creating a row if none exists.
pub(crate) async fn read_profile_state<T>(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	read: impl FnOnce(&ProfileCoordinatorState, u64) -> Result<T>,
) -> Result<Option<T>> {
	let Some(locked) = Locked::load(&mut *tx, profile).await? else {
		return Ok(None);
	};
	let generation = credential_generation(&locked.row);
	read(&locked.state, generation).map(Some)
}

/// Atomically mutate `ProfileCoordinatorState` under the Profile row lock,
/// creating the Profile row if needed.
pub(crate) async fn mutate_profile_state<T>(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	now: DateTime<Utc>,
	mutate: impl FnOnce(&mut ProfileCoordinatorState, u64) -> Result<T>,
) -> Result<T> {
	let mut locked = Locked::load_or_create(&mut *tx, profile).await?;
	let generation = credential_generation(&locked.row);
	let output = mutate(&mut locked.state, generation)?;
	locked.save(&mut *tx, now).await?;
	Ok(output)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn at(seconds: i64) -> DateTime<Utc> {
		DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
	}

	fn entry(kind: ProfileHoldKind) -> ProfileHoldEntry {
		ProfileHoldEntry::open(kind, 1, 1, "reason".into(), at(0))
	}

	#[test]
	fn coordinator_state_allocates_monotonic_generations_per_kind() {
		let mut state = ProfileCoordinatorState::default();
		assert_eq!(state.allocate_generation(ProfileHoldKind::SignIn), 1);
		assert_eq!(state.allocate_generation(ProfileHoldKind::SignIn), 2);
		assert_eq!(state.allocate_generation(ProfileHoldKind::ApiKey), 1);
		assert_eq!(
			state.allocate_generation(ProfileHoldKind::AllowanceOutage),
			1
		);
		let encoded = serde_json::to_value(&state).unwrap();
		let decoded: ProfileCoordinatorState = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded, state);
	}

	#[test]
	fn a_profile_is_due_when_its_earliest_hold_is() {
		let mut state = ProfileCoordinatorState::default();
		assert_eq!(state.due_at(at(0)), None);
		let (hold, is_new) = state.join(ProfileHoldKind::SignIn, 1, "sign in", at(0));
		assert!(is_new);
		hold.check_at = at(90);
		let (hold, _) = state.join(ProfileHoldKind::ApiKey, 1, "key", at(0));
		hold.check_at = at(30);
		assert_eq!(state.due_at(at(0)), Some(at(30)));
		// A second waiter joins the same hold and has it looked at again.
		let first = state.sign_in.clone().unwrap();
		let (hold, is_new) = state.join(ProfileHoldKind::SignIn, 1, "again", at(10));
		assert!(!is_new);
		assert_eq!(hold.hold_id, first.hold_id);
		assert_eq!(state.due_at(at(10)), Some(at(10)));
	}

	#[test]
	fn an_unknown_reset_is_tried_with_a_growing_delay_and_a_known_one_is_not() {
		let mut hold = entry(ProfileHoldKind::AllowanceOutage);
		hold.probe_at = Some(at(300));
		assert!(!hold.take_probe(at(299)));
		assert!(hold.take_probe(at(300)));
		assert_eq!(hold.probe_at, Some(at(300 + 600)));
		assert_eq!(hold.ask_after, Some(at(360)));
		assert_eq!(
			(0..6)
				.map(|n| probe_delay(n).num_minutes())
				.collect::<Vec<_>>(),
			[5, 10, 20, 40, 60, 60]
		);
		assert!(hold.needs_person());
		hold.resets_at = Some(at(5_000));
		assert!(!hold.needs_person());
		assert_eq!(hold.next_check(at(400)), at(5_000));
	}

	#[test]
	fn a_sign_in_needs_a_person_only_while_no_job_drives_it() {
		let mut hold = entry(ProfileHoldKind::SignIn);
		assert!(hold.needs_person());
		hold.login = Some(LoginOwner {
			job: Uuid::from_u128(1),
			since: at(0),
		});
		assert!(!hold.needs_person());
		assert_eq!(
			hold.next_check(at(1)),
			at(SIGN_IN_SECONDS + LOGIN_GRACE_SECS)
		);
		// Its owner stops: one waiter takes over at once, and only one.
		hold.login = None;
		hold.hand_over(at(5));
		assert!(hold.take_probe(at(5)));
		assert!(!hold.take_probe(at(6)));
	}

	#[test]
	fn one_target_has_one_subscription_per_hold() {
		let profile = AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap();
		let hold = entry(ProfileHoldKind::SignIn);
		let run = WaitSubscriptionTarget::run(Uuid::from_u128(1));
		assert_eq!(run.wait_id(&profile, &hold), run.wait_id(&profile, &hold));
		let other = WaitSubscriptionTarget::run(Uuid::from_u128(2));
		assert_ne!(run.wait_id(&profile, &hold), other.wait_id(&profile, &hold));
		let mut next = hold.clone();
		next.hold_generation = 2;
		assert_ne!(run.wait_id(&profile, &hold), run.wait_id(&profile, &next));
		let item = |run| WaitSubscriptionTarget {
			run_id: Some(run),
			card_thread_id: Some(Uuid::from_u128(9)),
			queue_name: Some("pages".into()),
			item_id: Some("a".into()),
			attempt: Some(1),
			participant: Some("worker".into()),
			..WaitSubscriptionTarget::default()
		};
		// A readmitted item has a new Run and keeps its subscription.
		assert_eq!(
			item(Uuid::from_u128(1)).wait_id(&profile, &hold),
			item(Uuid::from_u128(2)).wait_id(&profile, &hold)
		);
	}

	#[test]
	fn coordinator_state_persists_encrypted_profile_bundle_and_checkout_lease() {
		let mut state = ProfileCoordinatorState {
			profile_bundle: Some(EncryptedBundleRef {
				digest: "a".repeat(64),
				bytes: 128,
				nonce_b64: "AAAAAAAAAAAAAAAA".into(),
				generation: 3,
				storage_generation: None,
				saved_by_operation_id: None,
				updated_at: at(10),
			}),
			checkout_lease: Some(ProfileCheckoutLease {
				operation_id: Uuid::from_u128(42),
				fencing_epoch: 7,
				expires_at: at(600),
			}),
			next_checkout_epoch: 7,
			..ProfileCoordinatorState::default()
		};
		let encoded = serde_json::to_value(&state).unwrap();
		let decoded: ProfileCoordinatorState = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded, state);
		state.checkout_lease = None;
		assert!(
			serde_json::to_value(&state)
				.unwrap()
				.get("checkout_lease")
				.is_none()
		);
	}
}
