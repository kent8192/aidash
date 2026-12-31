//! The lock of one Personal Tenant serializes registration, refresh and ending.
//! The encrypted journal is separate: the caller can crash after any phase.
use super::super::*;
use crate::{models::PlanConnections, store::tenants};
use aidash_domain::{
	RunAuthority,
	plan_connections::{Pin, PlanConnection, Scope, State},
};
use app::{
	Result as PortResult,
	plan_connections::{
		self as plan, ClaimOutcome, CommitRefreshOutcome as Commit, Ending, RefreshClaim,
		RefreshClaimState as Phase, Repository, Snapshot, StateUpdate,
	},
};

fn invalid() -> Error {
	Error::Internal("Invalid Plan Connection journal".into())
}
fn moved() -> Error {
	Error::Conflict("Plan Connection changed".into())
}
fn absent() -> Error {
	Error::NotFound("Plan Connection".into())
}

/// What `claim_state` keeps beside the columns: where the tokens are, and who refreshes them.
#[derive(Clone, PartialEq, serde::Serialize, Deserialize)]
struct Claim {
	client_id: String,
	secret_resource: String,
	pinned_version: Option<String>,
	refresh_expires_at: DateTime<Utc>,
	earliest_refresh_at: Option<DateTime<Utc>>,
	refreshed_at: Option<DateTime<Utc>>,
	connected_at: DateTime<Utc>,
	refresh_state: String,
	refresh_generation: i64,
	refresh_owner: Option<Uuid>,
	refresh_lease_until: Option<DateTime<Utc>>,
	refresh_base_revision: Option<i64>,
	refresh_intent_version: Option<String>,
}

#[derive(Clone, PartialEq)]
struct Row {
	id: Uuid,
	tenant_id: Uuid,
	owner_identity_id: Uuid,
	provider: String,
	account: String,
	state: String,
	revision: i64,
	access_expires_at: DateTime<Utc>,
	created_at: DateTime<Utc>,
	updated_at: DateTime<Utc>,
	claim: Claim,
}

impl TryFrom<PlanConnections> for Row {
	type Error = Error;
	fn try_from(row: PlanConnections) -> Result<Self> {
		Ok(Self {
			id: row.id,
			tenant_id: row.tenant_id,
			owner_identity_id: row.owner_identity_id,
			provider: row.provider,
			account: row.account_subject.ok_or_else(invalid)?,
			state: row.state,
			revision: row.revision,
			access_expires_at: row.access_expires_at.ok_or_else(invalid)?,
			created_at: row.created_at,
			updated_at: row.updated_at,
			claim: serde_json::from_value(row.claim_state).map_err(|_| invalid())?,
		})
	}
}

impl Row {
	fn stored(self) -> Result<PlanConnections> {
		Ok(PlanConnections {
			id: self.id,
			tenant_id: self.tenant_id,
			owner_identity_id: self.owner_identity_id,
			provider: self.provider,
			account_subject: Some(self.account),
			account_email: None,
			state: self.state,
			revision: self.revision,
			claim_state: serde_json::to_value(self.claim)?,
			access_expires_at: Some(self.access_expires_at),
			created_at: self.created_at,
			updated_at: self.updated_at,
		})
	}
	async fn of(tx: &mut AtomicTransaction, tenant: TenantId) -> Result<Option<Self>> {
		PlanConnections::rows(tx, tenant.get())
			.await?
			.pop()
			.map(Self::try_from)
			.transpose()
	}
	fn metadata(&self) -> Result<PlanConnection> {
		Ok(PlanConnection {
			id: self.id,
			tenant_id: self.tenant_id.into(),
			owner_identity_id: self.owner_identity_id.into(),
			provider: serde_json::from_value(json!(self.provider))?,
			client_id: self.claim.client_id.clone(),
			account: self.account.clone(),
			secret_resource: self.claim.secret_resource.clone(),
			pinned_version: self.claim.pinned_version.clone(),
			state: serde_json::from_value(json!(self.state))?,
			access_expires_at: self.access_expires_at,
			earliest_refresh_at: self.claim.earliest_refresh_at,
			refresh_expires_at: self.claim.refresh_expires_at,
			connected_at: self.claim.connected_at,
			refreshed_at: self.claim.refreshed_at,
			revision: self.revision,
		})
	}
	fn holder(&self) -> Option<RefreshClaim> {
		Some(RefreshClaim {
			connection: self.id,
			owner: self.claim.refresh_owner?,
			generation: self.claim.refresh_generation,
			base_revision: self.claim.refresh_base_revision?,
		})
	}
	fn owned(&self, claim: RefreshClaim) -> bool {
		self.holder() == Some(claim) && self.revision == claim.base_revision
	}
	fn active(&self, now: DateTime<Utc>) -> bool {
		self.claim
			.refresh_lease_until
			.is_some_and(|until| now < until)
	}
	fn phase(&self) -> Result<Phase> {
		let generation = self.claim.refresh_generation;
		let intent_version = self.claim.refresh_intent_version.clone();
		Ok(match self.claim.refresh_state.as_str() {
			"idle" => Phase::Idle { generation },
			"uncertain" => Phase::Uncertain {
				generation,
				base_revision: self.claim.refresh_base_revision.ok_or_else(invalid)?,
				intent_version,
			},
			state => {
				let claim = self.holder().ok_or_else(invalid)?;
				let lease_until = self.claim.refresh_lease_until.ok_or_else(invalid)?;
				match state {
					"claimed" => Phase::Claimed { claim, lease_until },
					"dispatched" => Phase::Dispatched {
						claim,
						lease_until,
						intent_version: intent_version.ok_or_else(invalid)?,
					},
					"ending" => Phase::Ending {
						claim,
						lease_until,
						intent_version,
					},
					_ => return Err(invalid()),
				}
			}
		})
	}
	fn idle(&mut self) {
		self.claim.refresh_generation += 1;
		self.claim.refresh_state = "idle".into();
		self.claim.refresh_lease_until = None;
		self.claim.refresh_owner = None;
		self.claim.refresh_base_revision = None;
		self.claim.refresh_intent_version = None;
	}
	fn uncertain(&mut self, version: Option<String>) {
		let base = self.claim.refresh_base_revision.unwrap_or(self.revision);
		self.idle();
		self.claim.refresh_state = "uncertain".into();
		self.claim.refresh_base_revision = Some(base);
		self.claim.refresh_intent_version = version;
	}
	fn claim(&mut self, state: &str, until: DateTime<Utc>) -> RefreshClaim {
		self.claim.refresh_generation += 1;
		self.claim.refresh_state = state.into();
		self.claim.refresh_lease_until = Some(until);
		self.claim.refresh_owner = Some(Uuid::now_v7());
		self.claim.refresh_base_revision = Some(self.revision);
		self.holder().expect("newly held claim")
	}
	fn apply(&mut self, value: &PlanConnection) -> Result<()> {
		if self.id != value.id
			|| self.tenant_id != value.tenant_id.get()
			|| self.owner_identity_id != value.owner_identity_id.get()
			|| self.claim.client_id != value.client_id
			|| self.account != value.account
			|| self.claim.secret_resource != value.secret_resource
			|| self.provider != value.provider.id()
			|| value.revision != self.revision + 1
		{
			return Err(moved());
		}
		self.claim.pinned_version = value.pinned_version.clone();
		self.state = match value.state {
			State::Active => "active",
			State::NeedsReconnection => "needs_reconnection",
			State::Ineligible => "ineligible",
		}
		.into();
		self.revision = value.revision;
		self.access_expires_at = value.access_expires_at;
		self.claim.refresh_expires_at = value.refresh_expires_at;
		self.claim.earliest_refresh_at = value.earliest_refresh_at;
		self.claim.refreshed_at = value.refreshed_at;
		self.claim.connected_at = value.connected_at;
		Ok(())
	}
}

async fn locked<T: Send>(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	cancel_when_absent: bool,
	change: impl FnOnce(&mut Option<Row>, DateTime<Utc>) -> Result<T> + Send,
) -> PortResult<T> {
	store
		.in_tenant(outside, tenant, async move |tx| {
			let now = crate::store::clock(tx).await?;
			let owned = tenants::read_tenant(tx, tenant).await?;
			Scope::of(&owned, person).map_err(|_| connections::denied())?;
			let original = Row::of(tx, tenant).await?;
			let mut next = original.clone();
			let result = change(&mut next, now)?;
			if cancel_when_absent && next.is_none() {
				super::cancel_attempt(tx, tenant).await?;
			}
			if next != original {
				match next {
					Some(mut row) => {
						row.updated_at = now;
						let row = row.stored()?;
						if original.is_none() {
							row.add(tx).await?;
						} else {
							row.put(tx).await?;
						}
					}
					None => original.ok_or_else(absent)?.stored()?.remove(tx).await?,
				}
			}
			Ok(result)
		})
		.await
}

async fn change<T: Send>(
	store: &Store,
	outside: &mut OutsideTx,
	owner: &Scope,
	work: impl FnOnce(&mut Row, DateTime<Utc>) -> Result<T> + Send,
) -> PortResult<T> {
	locked(
		store,
		outside,
		owner.tenant_id(),
		owner.owner_identity_id(),
		false,
		move |o, now| work(o.as_mut().ok_or_else(absent)?, now),
	)
	.await
}

fn until(now: DateTime<Utc>) -> DateTime<Utc> {
	now + Duration::seconds(plan::REFRESH_LEASE_SECONDS)
}

async fn begin_end(
	store: &Store,
	outside: &mut OutsideTx,
	owner: &Scope,
	expected: Option<i64>,
) -> PortResult<Option<Ending>> {
	locked(
		store,
		outside,
		owner.tenant_id(),
		owner.owner_identity_id(),
		true,
		|row, now| {
			let Some(row) = row else { return Ok(None) };
			if expected.is_some_and(|revision| revision != row.revision) {
				return Err(moved());
			}
			let claim = if row.claim.refresh_state == "ending" && row.active(now) {
				row.holder().ok_or_else(invalid)?
			} else {
				row.claim("ending", until(now))
			};
			Ok(Some(Ending {
				row: row.metadata()?,
				claim,
			}))
		},
	)
	.await
}

#[async_trait]
impl Repository for Store {
	async fn check_run(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		authority: RunAuthority,
		pin: &Pin,
	) -> PortResult<()> {
		let (tenant, ws) = (owner.tenant_id(), authority.workspace_id);
		// In the scope of the Run's Workspace, which shows the rows of its Tenant as well. This
		// runs before every model call, so it does not wait for the others of the Tenant.
		Ok(self
			.look(outside, ws, async |tx, now| {
				let (state, _) = Box::pin(crate::store::load_unlocked(tx, ws)).await?;
				let person = owner.owner_identity_id();
				let owned = tenants::read_tenant(tx, tenant).await?;
				Scope::of(&owned, person)
					.and_then(|scope| scope.require_workspace(&state.workspace))
					.map_err(|_| connections::denied())?;
				state.admit(authority, now)?;
				if state.task(authority.task_id)?.task.requester_identity_id != person {
					return Err(connections::denied());
				}
				let row = Row::of(tx, tenant).await?.ok_or_else(absent)?;
				if !row.metadata()?.holds(pin) || row.claim.refresh_state == "ending" {
					return Err(connections::denied());
				}
				row.metadata()?
					.require_usable(*owner, now)
					.map_err(app::Error::Plan)?;
				Ok(())
			})
			.await?)
	}
	async fn read_snapshot(&self, outside: &mut OutsideTx, owner: &Scope) -> PortResult<Snapshot> {
		let tenant = owner.tenant_id();
		// One row holds all of it. Whoever acts on a snapshot takes the lock and compares the
		// revision and the claim again.
		self.tenant_tx(outside, tenant, async |tx| {
			let db_now = crate::store::clock(tx).await?;
			let owned = tenants::read_tenant(tx, tenant).await?;
			Scope::of(&owned, owner.owner_identity_id()).map_err(|_| connections::denied())?;
			let row = Row::of(tx, tenant).await?;
			Ok(Snapshot {
				row: row.as_ref().map(Row::metadata).transpose()?,
				claim: row.as_ref().map(Row::phase).transpose()?,
				db_now,
			})
		})
		.await
	}
	async fn settled_row(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
	) -> PortResult<Option<PlanConnection>> {
		Ok(self.read_snapshot(outside, owner).await?.row)
	}
	async fn insert_registered(
		&self,
		outside: &mut OutsideTx,
		value: &PlanConnection,
		reconnecting: bool,
		_: &'static str,
		_: &str,
	) -> PortResult<bool> {
		locked(
			self,
			outside,
			value.tenant_id,
			value.owner_identity_id,
			false,
			|row, now| {
				if row.is_some() {
					return Ok(false);
				}
				if reconnecting {
					return Err(moved());
				}
				*row = Some(Row {
					id: value.id,
					tenant_id: value.tenant_id.get(),
					owner_identity_id: value.owner_identity_id.get(),
					provider: value.provider.id().into(),
					account: value.account.clone(),
					state: "needs_reconnection".into(),
					revision: value.revision,
					access_expires_at: value.access_expires_at,
					created_at: now,
					updated_at: now,
					claim: Claim {
						client_id: value.client_id.clone(),
						secret_resource: value.secret_resource.clone(),
						pinned_version: None,
						refresh_expires_at: value.refresh_expires_at,
						earliest_refresh_at: None,
						refreshed_at: None,
						connected_at: value.connected_at,
						refresh_state: "idle".into(),
						refresh_generation: 1,
						refresh_owner: None,
						refresh_lease_until: None,
						refresh_base_revision: None,
						refresh_intent_version: None,
					},
				});
				Ok(true)
			},
		)
		.await
	}
	async fn save_reconnected(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		revision: i64,
		generation: i64,
		value: &PlanConnection,
		_: &'static str,
		_: &str,
	) -> PortResult<()> {
		change(self, outside, owner, |row, now| {
			if row.claim.refresh_generation != generation
				|| row.claim.refresh_state == "ending" && row.active(now)
			{
				return Err(plan::being_disconnected().into());
			}
			if row.revision != revision {
				return Err(moved());
			}
			row.apply(value)?;
			row.idle();
			Ok(())
		})
		.await
	}
	async fn save_state(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		revision: i64,
		value: &PlanConnection,
		_: &'static str,
		_: &str,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, _| {
			if row.id != value.id || row.revision != revision || row.claim.refresh_state != "idle" {
				return Ok(false);
			}
			row.apply(value)?;
			Ok(true)
		})
		.await
	}
	async fn acquire_refresh_claim(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		pin: &Pin,
		revision: i64,
		lease: Duration,
	) -> PortResult<ClaimOutcome> {
		change(self, outside, owner, |row, now| {
			if row.revision != revision || !row.metadata()?.holds(pin) {
				return Ok(ClaimOutcome::Moved);
			}
			if row.active(now) {
				return Ok(ClaimOutcome::Busy);
			}
			if row.claim.refresh_state == "idle" {
				return Ok(ClaimOutcome::Acquired(row.claim("claimed", now + lease)));
			}
			if row.claim.refresh_state != "uncertain" {
				row.uncertain(row.claim.refresh_intent_version.clone())
			}
			Ok(ClaimOutcome::Uncertain {
				generation: row.claim.refresh_generation,
				base_revision: row.claim.refresh_base_revision.ok_or_else(invalid)?,
				intent_version: row.claim.refresh_intent_version.clone(),
			})
		})
		.await
	}
	async fn mark_refresh_dispatched(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent: &str,
		lease: Duration,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, now| {
			if row.claim.refresh_state != "claimed" || !row.owned(claim) || !row.active(now) {
				return Ok(false);
			}
			row.claim.refresh_state = "dispatched".into();
			row.claim.refresh_intent_version = Some(intent.into());
			row.claim.refresh_lease_until = Some(now + lease);
			Ok(true)
		})
		.await
	}
	async fn commit_refreshed(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent: &str,
		value: &PlanConnection,
		_: &'static str,
		_: &str,
	) -> PortResult<Commit> {
		change(self, outside, owner, |row, now| {
			if row.claim.refresh_state != "dispatched"
				|| !row.owned(claim)
				|| row.claim.refresh_intent_version.as_deref() != Some(intent)
			{
				return Ok(Commit::Stale);
			}
			if !row.active(now) {
				row.uncertain(Some(intent.into()));
				return Ok(Commit::Expired);
			}
			row.apply(value)?;
			row.idle();
			Ok(Commit::Committed)
		})
		.await
	}
	async fn commit_recovered(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		revision: i64,
		generation: Option<i64>,
		value: &PlanConnection,
		_: &'static str,
		_: &str,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, _| {
			if row.revision != revision
				|| Some(row.claim.refresh_generation) != generation
				|| !matches!(row.claim.refresh_state.as_str(), "idle" | "uncertain")
			{
				return Ok(false);
			}
			row.apply(value)?;
			row.idle();
			Ok(true)
		})
		.await
	}
	async fn mark_refresh_uncertain(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: Option<RefreshClaim>,
		revision: i64,
		generation: Option<i64>,
		intent: Option<String>,
		strand: Option<StateUpdate>,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, now| {
			if row.revision != revision
				|| match claim {
					Some(held) => !row.owned(held),
					None => row.active(now) || generation != Some(row.claim.refresh_generation),
				} {
				return Ok(false);
			}
			row.uncertain(intent);
			if let Some(update) = strand {
				row.apply(&update.row)?
			}
			Ok(true)
		})
		.await
	}
	async fn release_refresh_claim(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
		intent: Option<String>,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, _| {
			if !row.owned(claim)
				|| row.claim.refresh_intent_version != intent
				|| !matches!(row.claim.refresh_state.as_str(), "claimed" | "dispatched")
			{
				return Ok(false);
			}
			row.idle();
			Ok(true)
		})
		.await
	}
	async fn release_undispatched_expired_claim(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		generation: i64,
		revision: i64,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, _| {
			if row.revision != revision
				|| row.claim.refresh_generation != generation
				|| row.claim.refresh_state != "uncertain"
				|| row.claim.refresh_intent_version.is_some()
			{
				return Ok(false);
			}
			row.idle();
			Ok(true)
		})
		.await
	}
	async fn finish_discard(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: Option<RefreshClaim>,
		revision: i64,
		value: &PlanConnection,
		_: &'static str,
		_: &str,
	) -> PortResult<bool> {
		change(self, outside, owner, |row, now| {
			if row.revision != revision
				|| match claim {
					Some(held) => !row.owned(held) || !row.active(now),
					None => row.active(now),
				} {
				return Ok(false);
			}
			row.apply(value)?;
			row.idle();
			Ok(true)
		})
		.await
	}
	async fn begin_disconnect(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		revision: i64,
	) -> PortResult<Option<Ending>> {
		begin_end(self, outside, owner, Some(revision)).await
	}
	async fn begin_retire(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
	) -> PortResult<Option<Ending>> {
		begin_end(self, outside, owner, None).await
	}
	async fn extend_ending(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
	) -> PortResult<()> {
		change(self, outside, owner, |row, now| {
			if row.claim.refresh_state != "ending" || !row.owned(claim) || !row.active(now) {
				return Err(moved());
			}
			row.claim.refresh_lease_until = Some(until(now));
			Ok(())
		})
		.await
	}
	async fn release_ending(
		&self,
		outside: &mut OutsideTx,
		owner: &Scope,
		claim: RefreshClaim,
	) -> PortResult<()> {
		change(self, outside, owner, |row, _| {
			if row.claim.refresh_state == "ending" && row.owned(claim) {
				row.uncertain(row.claim.refresh_intent_version.clone())
			}
			Ok(())
		})
		.await
	}
	async fn finish_disconnect(
		&self,
		outside: &mut OutsideTx,
		value: &PlanConnection,
		cancel_attempts: bool,
		_: &'static str,
		_: &str,
	) -> PortResult<()> {
		locked(
			self,
			outside,
			value.tenant_id,
			value.owner_identity_id,
			cancel_attempts,
			|current, now| {
				let row = current.as_ref().ok_or_else(absent)?;
				if row.id != value.id
					|| row.revision != value.revision
					|| row.claim.refresh_state != "ending"
					|| !row.active(now)
				{
					return Err(moved());
				}
				*current = None;
				Ok(())
			},
		)
		.await
	}
}
