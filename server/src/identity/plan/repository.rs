//! One Personal Workspace lock serializes registration, refresh and ending.
//! The encrypted journal is separate: the caller can crash after any phase.
use super::super::*;
use crate::models::{PlanConnections as Row, Workspaces};
use aidash_domain::{
	RunAuthority, Workspace,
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

impl Row {
	fn metadata(&self) -> Result<PlanConnection> {
		Ok(serde_json::from_value(serde_json::to_value(self)?)?)
	}
	fn holder(&self) -> Option<RefreshClaim> {
		Some(RefreshClaim {
			connection: self.id,
			owner: self.refresh_owner?,
			generation: self.refresh_generation,
			base_revision: self.refresh_base_revision?,
		})
	}
	fn owned(&self, claim: RefreshClaim) -> bool {
		self.holder() == Some(claim) && self.revision == claim.base_revision
	}
	fn active(&self, now: DateTime<Utc>) -> bool {
		self.refresh_lease_until.is_some_and(|until| now < until)
	}
	fn phase(&self) -> Result<Phase> {
		let generation = self.refresh_generation;
		let intent_version = self.refresh_intent_version.clone();
		Ok(match self.refresh_state.as_str() {
			"idle" => Phase::Idle { generation },
			"uncertain" => Phase::Uncertain {
				generation,
				base_revision: self.refresh_base_revision.ok_or_else(invalid)?,
				intent_version,
			},
			state => {
				let claim = self.holder().ok_or_else(invalid)?;
				let lease_until = self.refresh_lease_until.ok_or_else(invalid)?;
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
		self.refresh_generation += 1;
		self.refresh_state = "idle".into();
		self.refresh_lease_until = None;
		self.refresh_owner = None;
		self.refresh_base_revision = None;
		self.refresh_intent_version = None;
	}
	fn uncertain(&mut self, version: Option<String>) {
		let base = self.refresh_base_revision.unwrap_or(self.revision);
		self.idle();
		self.refresh_state = "uncertain".into();
		self.refresh_base_revision = Some(base);
		self.refresh_intent_version = version;
	}
	fn claim(&mut self, state: &str, until: DateTime<Utc>) -> RefreshClaim {
		self.refresh_generation += 1;
		self.refresh_state = state.into();
		self.refresh_lease_until = Some(until);
		self.refresh_owner = Some(Uuid::now_v7());
		self.refresh_base_revision = Some(self.revision);
		self.holder().expect("newly held claim")
	}
	fn apply(&mut self, value: &PlanConnection) -> Result<()> {
		if self.id != value.id
			|| self.workspace_id != value.workspace_id.get()
			|| self.owner_identity_id != value.owner_identity_id.get()
			|| self.client_id != value.client_id
			|| self.account != value.account
			|| self.secret_resource != value.secret_resource
			|| self.provider != value.provider.id()
			|| value.revision != self.revision + 1
		{
			return Err(moved());
		}
		self.pinned_version = value.pinned_version.clone();
		self.state = match value.state {
			State::Active => "active",
			State::NeedsReconnection => "needs_reconnection",
			State::Ineligible => "ineligible",
		}
		.into();
		self.revision = value.revision;
		self.access_expires_at = value.access_expires_at;
		self.refresh_expires_at = value.refresh_expires_at;
		self.earliest_refresh_at = value.earliest_refresh_at;
		self.refreshed_at = value.refreshed_at;
		self.connected_at = value.connected_at;
		Ok(())
	}
}

async fn locked<T: Send>(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	cancel_when_absent: bool,
	change: impl FnOnce(&mut Option<Row>, DateTime<Utc>) -> Result<T> + Send,
) -> PortResult<T> {
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async move |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let workspace: Workspace = serde_json::from_value(serde_json::to_value(
				Workspaces::rows(tx, ws.get())
					.await?
					.pop()
					.ok_or_else(absent)?,
			)?)?;
			Scope::of(&workspace, person).map_err(|_| connections::denied())?;
			let original = Row::rows(tx, ws.get()).await?.pop();
			let mut next = original.clone();
			let result = change(&mut next, now)?;
			if cancel_when_absent && next.is_none() {
				super::cancel_attempt(tx, ws).await?;
			}
			if next != original {
				match next {
					Some(mut row) => {
						row.updated_at = now;
						if original.is_none() {
							row.add(tx).await?;
						} else {
							row.put(tx).await?;
						}
					}
					None => original.ok_or_else(absent)?.remove(tx).await?,
				}
			}
			Ok(result)
		})
		.await
		.map_err(Into::into)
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
		owner.workspace_id(),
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
		owner.workspace_id(),
		owner.owner_identity_id(),
		true,
		|row, now| {
			let Some(row) = row else { return Ok(None) };
			if expected.is_some_and(|revision| revision != row.revision) {
				return Err(moved());
			}
			let claim = if row.refresh_state == "ending" && row.active(now) {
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
		let ws = owner.workspace_id();
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
				Scope::of(&state.workspace, owner.owner_identity_id())
					.map_err(|_| connections::denied())?;
				state.access(owner.owner_identity_id())?.require_owner(ws)?;
				state.admit(authority, now)?;
				if state.task(authority.task_id)?.task.requester_identity_id
					!= owner.owner_identity_id()
				{
					return Err(connections::denied());
				}
				let row = Row::rows(tx, ws.get()).await?.pop().ok_or_else(absent)?;
				if !row.metadata()?.holds(pin) || row.refresh_state == "ending" {
					return Err(connections::denied());
				}
				row.metadata()?
					.require_usable(*owner, now)
					.map_err(app::Error::Plan)?;
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
	async fn read_snapshot(&self, outside: &mut OutsideTx, owner: &Scope) -> PortResult<Snapshot> {
		locked(
			self,
			outside,
			owner.workspace_id(),
			owner.owner_identity_id(),
			false,
			|row, db_now| {
				Ok(Snapshot {
					row: row.as_ref().map(Row::metadata).transpose()?,
					claim: row.as_ref().map(Row::phase).transpose()?,
					db_now,
				})
			},
		)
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
			value.workspace_id,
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
					workspace_id: value.workspace_id.get(),
					workspace_kind: "personal".into(),
					owner_identity_id: value.owner_identity_id.get(),
					provider: value.provider.id().into(),
					account: value.account.clone(),
					client_id: value.client_id.clone(),
					state: "needs_reconnection".into(),
					secret_resource: value.secret_resource.clone(),
					pinned_version: None,
					access_expires_at: value.access_expires_at,
					refresh_expires_at: value.refresh_expires_at,
					earliest_refresh_at: None,
					refreshed_at: None,
					connected_at: value.connected_at,
					revision: value.revision,
					refresh_state: "idle".into(),
					refresh_generation: 1,
					refresh_owner: None,
					refresh_lease_until: None,
					refresh_base_revision: None,
					refresh_intent_version: None,
					created_at: now,
					updated_at: now,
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
			if row.refresh_generation != generation
				|| row.refresh_state == "ending" && row.active(now)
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
			if row.id != value.id || row.revision != revision || row.refresh_state != "idle" {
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
			if row.refresh_state == "idle" {
				return Ok(ClaimOutcome::Acquired(row.claim("claimed", now + lease)));
			}
			if row.refresh_state != "uncertain" {
				row.uncertain(row.refresh_intent_version.clone())
			}
			Ok(ClaimOutcome::Uncertain {
				generation: row.refresh_generation,
				base_revision: row.refresh_base_revision.ok_or_else(invalid)?,
				intent_version: row.refresh_intent_version.clone(),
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
			if row.refresh_state != "claimed" || !row.owned(claim) || !row.active(now) {
				return Ok(false);
			}
			row.refresh_state = "dispatched".into();
			row.refresh_intent_version = Some(intent.into());
			row.refresh_lease_until = Some(now + lease);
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
			if row.refresh_state != "dispatched"
				|| !row.owned(claim)
				|| row.refresh_intent_version.as_deref() != Some(intent)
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
				|| Some(row.refresh_generation) != generation
				|| !matches!(row.refresh_state.as_str(), "idle" | "uncertain")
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
					None => row.active(now) || generation != Some(row.refresh_generation),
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
				|| row.refresh_intent_version != intent
				|| !matches!(row.refresh_state.as_str(), "claimed" | "dispatched")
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
				|| row.refresh_generation != generation
				|| row.refresh_state != "uncertain"
				|| row.refresh_intent_version.is_some()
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
			if row.refresh_state != "ending" || !row.owned(claim) || !row.active(now) {
				return Err(moved());
			}
			row.refresh_lease_until = Some(until(now));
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
			if row.refresh_state == "ending" && row.owned(claim) {
				row.uncertain(row.refresh_intent_version.clone())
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
			value.workspace_id,
			value.owner_identity_id,
			cancel_attempts,
			|current, now| {
				let row = current.as_ref().ok_or_else(absent)?;
				if row.id != value.id
					|| row.revision != value.revision
					|| row.refresh_state != "ending"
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
