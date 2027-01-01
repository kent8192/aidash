use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use tokio::sync::Mutex;

mod recovery;

const TENANT: TenantId = TenantId::new(Uuid::from_u128(8));
/// The Workspace of that Tenant whose Runs use the plan.
const WORKSPACE: aidash_domain::WorkspaceId = aidash_domain::WorkspaceId::new(Uuid::from_u128(9));
const HOST: &str = "urn:uuid:0d5c0e5e-5d5a-4c4b-9a8e-1b2c3d4e5f60";
/// The External Identity whose session connects in these tests.
const IDENTITY: Uuid = Uuid::from_u128(1);
/// How often a refresh tries to commit its rotated metadata.
const COMMIT_ATTEMPTS: usize = 3;
#[derive(Clone, Default)]
struct Data {
	rows: BTreeMap<Uuid, PlanConnection>,
	claims: BTreeMap<Uuid, RefreshClaimState>,
	events: Vec<String>,
	/// Pending attempts ended by a committed disconnect.
	cancelled_attempts: usize,
	/// Commits that fail before applying anything, as a lost database would.
	failing_commits: usize,
	/// Commits that succeed before `failing_commits` take effect.
	passing_commits: usize,
	/// Commits that apply and then fail, as a connection lost before the
	/// answer would.
	unanswered_commits: usize,
	/// Refresh dispatch records that fail before applying anything.
	failing_dispatches: usize,
	/// The read that settles a failed commit is not answered either.
	unsettled: bool,
	/// What another worker commits right after the next snapshot is read.
	after_snapshot: Option<fn(&mut PlanConnection)>,
	/// Claim releases that fail before applying anything.
	failing_releases: usize,
	/// An adapter that answers with whatever row it holds, whoever owns it.
	unfiltered: bool,
}
impl Data {
	fn owned(&self, owner: &Scope, provider: Provider) -> Option<PlanConnection> {
		self.rows
			.values()
			.find(|row| {
				self.unfiltered
					|| row.tenant_id == owner.tenant_id()
						&& row.owner_identity_id == owner.owner_identity_id()
						&& row.provider == provider
			})
			.cloned()
	}
	fn claim_generation(&self, id: Uuid) -> i64 {
		self.claims
			.get(&id)
			.map_or(1, RefreshClaimState::generation)
	}
	fn claim_matches(&self, id: Uuid, expected: RefreshClaim) -> bool {
		matches!(
			self.claims.get(&id),
			Some(RefreshClaimState::Claimed { claim, .. })
				| Some(RefreshClaimState::Dispatched { claim, .. })
				if *claim == expected
		)
	}
	fn claim_active(&self, id: Uuid, now: DateTime<Utc>) -> bool {
		claim_is_active(self.claims.get(&id), now)
	}
	fn retained_intent(&self, id: Uuid) -> Option<String> {
		match self.claims.get(&id) {
			Some(RefreshClaimState::Dispatched { intent_version, .. }) => {
				Some(intent_version.clone())
			}
			Some(
				RefreshClaimState::Uncertain { intent_version, .. }
				| RefreshClaimState::Ending { intent_version, .. },
			) => intent_version.clone(),
			_ => None,
		}
	}
	fn ending_matches(&self, expected: RefreshClaim) -> bool {
		matches!(
			self.claims.get(&expected.connection),
			Some(RefreshClaimState::Ending { claim, .. }) if *claim == expected
		)
	}
	fn take_ending(&mut self, row: PlanConnection) -> Ending {
		let claim = match self.claims.get(&row.id) {
			Some(RefreshClaimState::Ending { claim, .. })
				if claim.base_revision == row.revision && self.claim_active(row.id, Utc::now()) =>
			{
				*claim
			}
			_ => RefreshClaim {
				connection: row.id,
				owner: Uuid::new_v4(),
				generation: self.claim_generation(row.id) + 1,
				base_revision: row.revision,
			},
		};
		let intent_version = self.retained_intent(row.id);
		self.claims.insert(
			row.id,
			RefreshClaimState::Ending {
				claim,
				lease_until: Utc::now() + Duration::seconds(REFRESH_LEASE_SECONDS),
				intent_version,
			},
		);
		Ending { row, claim }
	}
	fn check_commit(&mut self) -> Result<()> {
		if self.passing_commits > 0 {
			self.passing_commits -= 1;
			Ok(())
		} else if self.failing_commits > 0 {
			self.failing_commits -= 1;
			Err(Error::Internal("database unavailable".into()))
		} else {
			Ok(())
		}
	}
	fn answer_commit(&mut self) -> Result<()> {
		if self.unanswered_commits == 0 {
			return Ok(());
		}
		self.unanswered_commits -= 1;
		Err(Error::Internal("connection lost".into()))
	}
	fn check_release(&mut self) -> Result<()> {
		if self.failing_releases == 0 {
			return Ok(());
		}
		self.failing_releases -= 1;
		Err(Error::Internal("database unavailable".into()))
	}
	fn expire_claims(&mut self) {
		let past = Utc::now() - Duration::seconds(1);
		for state in self.claims.values_mut() {
			match state {
				RefreshClaimState::Claimed { lease_until, .. }
				| RefreshClaimState::Dispatched { lease_until, .. }
				| RefreshClaimState::Ending { lease_until, .. } => {
					*lease_until = past;
				}
				RefreshClaimState::Idle { .. } | RefreshClaimState::Uncertain { .. } => {}
			}
		}
	}
}
#[derive(Clone)]
struct Repo(Arc<Mutex<Data>>);
impl Repo {
	fn new() -> Self {
		Self(Arc::new(Mutex::new(Data::default())))
	}
}
#[async_trait]
impl Repository for Repo {
	async fn check_run(
		&self,
		_: &mut crate::OutsideTx,
		owner: &Scope,
		authority: aidash_domain::RunAuthority,
		pin: &Pin,
	) -> Result<()> {
		if authority.workspace_id == WORKSPACE
			&& owner.tenant_id() == TENANT
			&& authority.generation.get() == 1
			&& self
				.0
				.lock()
				.await
				.owned(owner, Provider::Chatgpt)
				.is_some_and(|row| row.holds(pin))
		{
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		}
	}

	async fn read_snapshot(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Snapshot> {
		let mut data = self.0.lock().await;
		let row = data.owned(owner, Provider::Chatgpt);
		let claim = row
			.as_ref()
			.and_then(|row| data.claims.get(&row.id).cloned());
		if let Some(row) = &row
			&& let Some(commit) = data.after_snapshot.take()
		{
			let stored = data.rows.get_mut(&row.id).unwrap();
			commit(stored);
			stored.revision += 1;
		}
		Ok(Snapshot {
			row,
			claim,
			db_now: Utc::now(),
		})
	}
	async fn settled_row(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Option<PlanConnection>> {
		let data = self.0.lock().await;
		if data.unsettled {
			return Err(Error::Internal("database unavailable".into()));
		}
		Ok(data.owned(owner, Provider::Chatgpt))
	}
	async fn insert_registered(
		&self,
		_outside: &mut crate::OutsideTx,
		value: &PlanConnection,
		reconnecting: bool,
		event: &'static str,
		_: &str,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let owner = owner();
		assert_eq!(value.tenant_id, owner.tenant_id());
		assert_eq!(value.owner_identity_id, owner.owner_identity_id());
		if data.owned(&owner, Provider::Chatgpt).is_some() {
			return Ok(false);
		}
		if reconnecting {
			return Err(Error::Conflict(
				"the Plan Connection was disconnected while reconnecting".into(),
			));
		}
		data.check_commit()?;
		assert!(data.rows.insert(value.id, value.clone()).is_none());
		data.events.push(event.into());
		data.answer_commit()?;
		Ok(true)
	}
	async fn save_reconnected(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		expected_generation: i64,
		value: &PlanConnection,
		event: &'static str,
		_: &str,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		let current = data.owned(owner, Provider::Chatgpt).ok_or_else(|| {
			Error::Conflict("the Plan Connection was disconnected while connecting".into())
		})?;
		if current.id != value.id || current.revision != expected_revision {
			return Err(Error::Conflict("stale Plan Connection revision".into()));
		}
		if current.client_id != value.client_id {
			return Err(Error::Invalid(
				"Sign in with ChatGPT returned a different client".into(),
			));
		}
		if current.account != value.account {
			return Err(Error::Conflict(
				"Sign in with ChatGPT authenticated a different ChatGPT account; \
				 disconnect this Plan Connection before connecting another account"
					.into(),
			));
		}
		let ending = matches!(
			data.claims.get(&current.id),
			Some(RefreshClaimState::Ending { .. })
		);
		let uncertain = matches!(
			data.claims.get(&current.id),
			Some(RefreshClaimState::Uncertain { .. })
		);
		if ending && data.claim_active(current.id, Utc::now())
			|| (ending || uncertain) && data.claim_generation(current.id) != expected_generation
		{
			return Err(being_disconnected());
		}
		data.check_commit()?;
		let next_gen = data.claim_generation(current.id) + 1;
		data.rows.insert(value.id, value.clone());
		data.claims.insert(
			current.id,
			RefreshClaimState::Idle {
				generation: next_gen,
			},
		);
		data.events.push(event.into());
		data.answer_commit()
	}
	async fn save_state(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		_: &str,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if current.id != value.id || current.revision != expected_revision {
			return Ok(false);
		}
		data.check_commit()?;
		data.rows.insert(value.id, value.clone());
		data.events.push(event.into());
		Ok(true)
	}
	async fn acquire_refresh_claim(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		pin: &Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome> {
		let mut data = self.0.lock().await;
		let now = Utc::now();
		let row = data
			.owned(owner, Provider::Chatgpt)
			.filter(|row| row.holds(pin))
			.ok_or(Error::Plan(Failure::NotConnected))?;
		if row.revision != expected_revision {
			return Ok(ClaimOutcome::Moved);
		}
		let current = data
			.claims
			.get(&row.id)
			.cloned()
			.unwrap_or(RefreshClaimState::Idle { generation: 1 });
		match current {
			RefreshClaimState::Idle { generation } => {
				let claim = RefreshClaim {
					connection: row.id,
					owner: Uuid::new_v4(),
					generation: generation + 1,
					base_revision: row.revision,
				};
				data.claims.insert(
					row.id,
					RefreshClaimState::Claimed {
						claim,
						lease_until: now + lease,
					},
				);
				Ok(ClaimOutcome::Acquired(claim))
			}
			RefreshClaimState::Claimed { lease_until, .. }
			| RefreshClaimState::Dispatched { lease_until, .. }
			| RefreshClaimState::Ending { lease_until, .. }
				if lease_until > now =>
			{
				Ok(ClaimOutcome::Busy)
			}
			RefreshClaimState::Claimed { claim, .. } => {
				let generation = claim.generation + 1;
				data.claims.insert(
					row.id,
					RefreshClaimState::Uncertain {
						generation,
						base_revision: claim.base_revision,
						intent_version: None,
					},
				);
				Ok(ClaimOutcome::Uncertain {
					generation,
					base_revision: claim.base_revision,
					intent_version: None,
				})
			}
			RefreshClaimState::Dispatched {
				claim,
				intent_version,
				..
			} => {
				let generation = claim.generation + 1;
				data.claims.insert(
					row.id,
					RefreshClaimState::Uncertain {
						generation,
						base_revision: claim.base_revision,
						intent_version: Some(intent_version.clone()),
					},
				);
				Ok(ClaimOutcome::Uncertain {
					generation,
					base_revision: claim.base_revision,
					intent_version: Some(intent_version),
				})
			}
			RefreshClaimState::Ending {
				claim,
				intent_version,
				..
			} => {
				let generation = claim.generation + 1;
				data.claims.insert(
					row.id,
					RefreshClaimState::Uncertain {
						generation,
						base_revision: claim.base_revision,
						intent_version: intent_version.clone(),
					},
				);
				Ok(ClaimOutcome::Uncertain {
					generation,
					base_revision: claim.base_revision,
					intent_version,
				})
			}
			RefreshClaimState::Uncertain {
				generation,
				base_revision,
				intent_version,
			} => Ok(ClaimOutcome::Uncertain {
				generation,
				base_revision,
				intent_version,
			}),
		}
	}
	async fn mark_refresh_dispatched(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let now = Utc::now();
		let Some(row) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if row.id != expected.connection
			|| row.revision != expected.base_revision
			|| row.state != State::Active
		{
			return Ok(false);
		}
		let Some(RefreshClaimState::Claimed { claim, lease_until }) =
			data.claims.get(&row.id).cloned()
		else {
			return Ok(false);
		};
		if claim != expected {
			return Ok(false);
		}
		if data.failing_dispatches > 0 {
			data.failing_dispatches -= 1;
			return Err(Error::Internal("database unavailable".into()));
		}
		if lease_until <= now {
			data.claims.insert(
				row.id,
				RefreshClaimState::Uncertain {
					generation: claim.generation + 1,
					base_revision: claim.base_revision,
					intent_version: None,
				},
			);
			return Ok(false);
		}
		data.claims.insert(
			row.id,
			RefreshClaimState::Dispatched {
				claim,
				lease_until: now + lease,
				intent_version: intent_version.to_owned(),
			},
		);
		Ok(true)
	}
	async fn commit_refreshed(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		_: &str,
	) -> Result<CommitRefreshOutcome> {
		let mut data = self.0.lock().await;
		let now = Utc::now();
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(CommitRefreshOutcome::Stale);
		};
		if current.id != expected.connection
			|| current.id != value.id
			|| current.revision != expected.base_revision
			|| current.state != State::Active
		{
			return Ok(CommitRefreshOutcome::Stale);
		}
		let Some(RefreshClaimState::Dispatched {
			claim,
			lease_until,
			intent_version: stored_intent,
		}) = data.claims.get(&current.id).cloned()
		else {
			return Ok(CommitRefreshOutcome::Stale);
		};
		if claim != expected || stored_intent != intent_version {
			return Ok(CommitRefreshOutcome::Stale);
		}
		if lease_until <= now {
			data.claims.insert(
				current.id,
				RefreshClaimState::Uncertain {
					generation: claim.generation + 1,
					base_revision: claim.base_revision,
					intent_version: Some(stored_intent),
				},
			);
			return Ok(CommitRefreshOutcome::Expired);
		}
		data.check_commit()?;
		let next_gen = claim.generation + 1;
		data.rows.insert(value.id, value.clone());
		data.claims.insert(
			current.id,
			RefreshClaimState::Idle {
				generation: next_gen,
			},
		);
		data.events.push(event.into());
		data.answer_commit()?;
		Ok(CommitRefreshOutcome::Committed)
	}
	async fn commit_recovered(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		_: &str,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if current.id != value.id || current.revision != expected_revision {
			return Ok(false);
		}
		let cur_state = data
			.claims
			.get(&current.id)
			.cloned()
			.unwrap_or(RefreshClaimState::Idle { generation: 1 });
		let generation = match cur_state {
			RefreshClaimState::Idle { generation }
			| RefreshClaimState::Uncertain { generation, .. } => generation,
			_ => return Ok(false),
		};
		if expected_generation.is_some_and(|expected| expected != generation) {
			return Ok(false);
		}
		data.check_commit()?;
		data.rows.insert(value.id, value.clone());
		data.claims.insert(
			current.id,
			RefreshClaimState::Idle {
				generation: generation + 1,
			},
		);
		data.events.push(event.into());
		Ok(true)
	}
	async fn mark_refresh_uncertain(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let now = Utc::now();
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if current.revision != expected_revision {
			return Ok(false);
		}
		let (generation, base_revision, existing_intent) = match expected_claim {
			Some(expected) => {
				if current.id != expected.connection || !data.claim_matches(current.id, expected) {
					return Ok(false);
				}
				let existing_intent = match data.claims.get(&current.id) {
					Some(RefreshClaimState::Dispatched { intent_version, .. }) => {
						Some(intent_version.clone())
					}
					_ => None,
				};
				(expected.generation, expected.base_revision, existing_intent)
			}
			None => {
				let cur_gen = data.claim_generation(current.id);
				if expected_generation.is_some_and(|expected| expected != cur_gen) {
					return Ok(false);
				}
				if data.claim_active(current.id, now) {
					return Ok(false);
				}
				let (base_revision, existing_intent) = match data.claims.get(&current.id) {
					Some(RefreshClaimState::Uncertain {
						base_revision,
						intent_version,
						..
					}) => (*base_revision, intent_version.clone()),
					Some(RefreshClaimState::Dispatched {
						claim,
						intent_version,
						..
					}) => (claim.base_revision, Some(intent_version.clone())),
					Some(RefreshClaimState::Claimed { claim, .. }) => (claim.base_revision, None),
					Some(RefreshClaimState::Ending {
						claim,
						intent_version,
						..
					}) => (claim.base_revision, intent_version.clone()),
					_ => (current.revision, None),
				};
				(cur_gen, base_revision, existing_intent)
			}
		};
		if let Some(update) = strand {
			data.check_commit()?;
			data.rows.insert(update.row.id, update.row);
			data.events.push(update.event.into());
		}
		data.claims.insert(
			current.id,
			RefreshClaimState::Uncertain {
				generation: generation + 1,
				base_revision,
				intent_version: intent_version.or(existing_intent),
			},
		);
		Ok(true)
	}
	async fn release_refresh_claim(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		data.check_release()?;
		let now = Utc::now();
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if current.id != expected.connection || !data.claim_matches(current.id, expected) {
			return Ok(false);
		}
		let (stored_intent, lease_until) = match data.claims.get(&current.id) {
			Some(RefreshClaimState::Claimed { lease_until, .. }) => (None, *lease_until),
			Some(RefreshClaimState::Dispatched {
				lease_until,
				intent_version,
				..
			}) => (Some(intent_version.clone()), *lease_until),
			_ => return Ok(false),
		};
		if stored_intent != intent_version || lease_until <= now {
			return Ok(false);
		}
		data.claims.insert(
			current.id,
			RefreshClaimState::Idle {
				generation: expected.generation + 1,
			},
		);
		Ok(true)
	}
	async fn release_undispatched_expired_claim(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if current.revision != expected_revision {
			return Ok(false);
		}
		let Some(RefreshClaimState::Uncertain {
			generation,
			base_revision,
			intent_version,
		}) = data.claims.get(&current.id).cloned()
		else {
			return Ok(false);
		};
		if generation != expected_generation
			|| base_revision != expected_revision
			|| intent_version.is_some()
		{
			return Ok(false);
		}
		data.claims.insert(
			current.id,
			RefreshClaimState::Idle {
				generation: generation + 1,
			},
		);
		Ok(true)
	}
	async fn finish_discard(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		_: &str,
	) -> Result<bool> {
		let mut data = self.0.lock().await;
		let now = Utc::now();
		let Some(current) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(false);
		};
		if current.id != value.id || current.revision != expected_revision {
			return Ok(false);
		}
		match expected_claim {
			Some(expected) => {
				if current.id != expected.connection
					|| !data.claim_matches(current.id, expected)
					|| !data.claim_active(current.id, now)
				{
					return Ok(false);
				}
			}
			None => {
				if data.claim_active(current.id, now) {
					return Ok(false);
				}
			}
		}
		data.check_commit()?;
		let next_gen = data.claim_generation(current.id) + 1;
		data.rows.insert(value.id, value.clone());
		data.claims.insert(
			current.id,
			RefreshClaimState::Idle {
				generation: next_gen,
			},
		);
		data.events.push(event.into());
		Ok(true)
	}
	async fn begin_disconnect(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected_revision: i64,
	) -> Result<Option<Ending>> {
		let mut data = self.0.lock().await;
		let Some(row) = data.owned(owner, Provider::Chatgpt) else {
			data.cancelled_attempts += 1;
			return Ok(None);
		};
		row.check_revision(expected_revision)?;
		Ok(Some(data.take_ending(row)))
	}
	async fn begin_retire(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
	) -> Result<Option<Ending>> {
		let mut data = self.0.lock().await;
		let Some(row) = data.owned(owner, Provider::Chatgpt) else {
			return Ok(None);
		};
		Ok(Some(data.take_ending(row)))
	}
	async fn extend_ending(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &Scope,
		expected: RefreshClaim,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		let current = data
			.owned(owner, Provider::Chatgpt)
			.filter(|row| row.id == expected.connection)
			.ok_or_else(|| Error::NotFound("Plan Connection not found".into()))?;
		if current.revision != expected.base_revision
			|| !data.ending_matches(expected)
			|| !data.claim_active(current.id, Utc::now())
		{
			return Err(Error::Conflict("the Plan Connection changed".into()));
		}
		data.take_ending(current);
		Ok(())
	}
	async fn release_ending(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Scope,
		expected: RefreshClaim,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		data.check_release()?;
		if data.ending_matches(expected) {
			let intent_version = data.retained_intent(expected.connection);
			data.claims.insert(
				expected.connection,
				RefreshClaimState::Uncertain {
					generation: expected.generation + 1,
					base_revision: expected.base_revision,
					intent_version,
				},
			);
		}
		Ok(())
	}
	async fn finish_disconnect(
		&self,
		_outside: &mut crate::OutsideTx,
		value: &PlanConnection,
		cancel_attempts: bool,
		event: &'static str,
		_: &str,
	) -> Result<()> {
		let mut data = self.0.lock().await;
		if cancel_attempts {
			let Some(current) = data.rows.get(&value.id) else {
				return Err(Error::NotFound("Plan Connection not found".into()));
			};
			if current.revision != value.revision {
				return Err(Error::Conflict("stale Plan Connection revision".into()));
			}
			data.cancelled_attempts += 1;
		} else if data
			.rows
			.get(&value.id)
			.is_some_and(|current| current.revision != value.revision)
		{
			return Err(Error::Conflict("stale Plan Connection revision".into()));
		}
		data.check_commit()?;
		data.rows.remove(&value.id);
		data.claims.remove(&value.id);
		data.events.push(event.into());
		Ok(())
	}
}

/// Plan Token versions by resource, and Store operations set to fail.
#[derive(Clone, Default)]
struct FakeStore(
	Arc<StdMutex<BTreeMap<String, BTreeMap<u32, String>>>>,
	Arc<StdMutex<Failing>>,
);
#[derive(Default)]
struct Failing {
	add_version: bool,
	passing_versions: usize,
	/// Writes that fail after `passing_versions`, before later ones succeed.
	failing_versions: usize,
	/// The failing writes land all the same: only their answer is lost.
	unanswered_versions: bool,
	destroy: bool,
	passing_destroys: usize,
	/// Destroys that fail before later ones succeed.
	failing_destroys: usize,
	delete: bool,
	/// Fail a version read, optionally removing it after it was listed.
	read: Option<(String, bool)>,
	/// Runs to its end before the next listing, read or deletion.
	during_versions: Option<futures_util::future::BoxFuture<'static, ()>>,
	during_read: Option<futures_util::future::BoxFuture<'static, ()>>,
	during_destroy: Option<futures_util::future::BoxFuture<'static, ()>>,
	/// Runs to its end before the next resource or the next version is written.
	during_create: Option<futures_util::future::BoxFuture<'static, ()>>,
	during_add_version: Option<futures_util::future::BoxFuture<'static, ()>>,
	/// No version can be read for now.
	unreachable: bool,
	/// A resource that is gone is reported as missing, not as empty.
	reports_missing: bool,
}
impl FakeStore {
	fn plaintexts(&self) -> Vec<String> {
		self.0
			.lock()
			.unwrap()
			.values()
			.flat_map(|versions| versions.values().cloned())
			.collect()
	}
	fn resources(&self) -> usize {
		self.0.lock().unwrap().len()
	}
}
fn split(version: &str) -> (&str, u32) {
	let (resource, n) = version.rsplit_once("/versions/").unwrap();
	(resource, n.parse().unwrap())
}
#[async_trait]
impl Store for FakeStore {
	fn resource(&self, id: Uuid) -> String {
		format!("fake/{id}")
	}
	async fn create(&self, _outside: &mut crate::OutsideTx, _: TenantId, _: Uuid) -> Result<()> {
		unreachable!("Plan Connections never create Provider Credential resources")
	}
	async fn create_plan(
		&self,
		_outside: &mut crate::OutsideTx,
		_: TenantId,
		id: Uuid,
	) -> Result<()> {
		let during = self.1.lock().unwrap().during_create.take();
		if let Some(during) = during {
			// Another caller runs on a task of its own, with its own root.
			tokio::spawn(during).await.unwrap();
		}
		self.0
			.lock()
			.unwrap()
			.insert(self.plan_resource(id), BTreeMap::new());
		Ok(())
	}
	async fn add_version(
		&self,
		_outside: &mut crate::OutsideTx,
		_: TenantId,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		let during = self.1.lock().unwrap().during_add_version.take();
		if let Some(during) = during {
			// Another caller runs on a task of its own, with its own root.
			tokio::spawn(during).await.unwrap();
		}
		let lost = || {
			Error::upstream(
				crate::upstream::Service::SecretStore,
				"write secret",
				"store unavailable",
			)
		};
		let mut unanswered = false;
		{
			let mut faults = self.1.lock().unwrap();
			if faults.passing_versions > 0 {
				faults.passing_versions -= 1;
			} else if faults.add_version {
				return Err(lost());
			} else if faults.failing_versions > 0 {
				faults.failing_versions -= 1;
				unanswered = faults.unanswered_versions;
				if !unanswered {
					return Err(lost());
				}
			}
		}
		let mut state = self.0.lock().unwrap();
		let versions = state.get_mut(resource).unwrap();
		let n = versions.keys().max().copied().unwrap_or(0) + 1;
		versions.insert(n, key.expose_secret().to_owned());
		if unanswered {
			return Err(lost());
		}
		Ok(format!("{resource}/versions/{n}"))
	}
	async fn versions(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant_id: TenantId,
		resource: &str,
	) -> Result<Vec<String>> {
		let during = self.1.lock().unwrap().during_versions.take();
		if let Some(during) = during {
			// Another caller runs on a task of its own, with its own root.
			tokio::spawn(during).await.unwrap();
		}
		if self.1.lock().unwrap().reports_missing && !self.0.lock().unwrap().contains_key(resource)
		{
			return Err(Error::NotFound("no such resource".into()));
		}
		Ok(self
			.0
			.lock()
			.unwrap()
			.get(resource)
			.map(|versions| {
				versions
					.keys()
					.map(|n| format!("{resource}/versions/{n}"))
					.collect()
			})
			.unwrap_or_default())
	}
	async fn disable(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant_id: TenantId,
		_: &str,
	) -> Result<()> {
		Ok(())
	}
	async fn destroy(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant_id: TenantId,
		version: &str,
	) -> Result<()> {
		let during = self.1.lock().unwrap().during_destroy.take();
		if let Some(during) = during {
			// Another caller runs on a task of its own, with its own root.
			tokio::spawn(during).await.unwrap();
		}
		{
			let mut faults = self.1.lock().unwrap();
			if faults.passing_destroys > 0 {
				faults.passing_destroys -= 1;
			} else if faults.destroy || faults.failing_destroys > 0 {
				faults.failing_destroys = faults.failing_destroys.saturating_sub(1);
				return Err(Error::upstream(
					crate::upstream::Service::SecretStore,
					"write secret",
					"store unavailable",
				));
			}
		}
		let (resource, n) = split(version);
		if let Some(versions) = self.0.lock().unwrap().get_mut(resource) {
			versions.remove(&n);
		}
		Ok(())
	}
	async fn delete(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant_id: TenantId,
		resource: &str,
	) -> Result<()> {
		if self.1.lock().unwrap().delete {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"write secret",
				"store unavailable",
			));
		}
		self.0.lock().unwrap().remove(resource);
		Ok(())
	}
}
#[async_trait]
impl KeyMaterialReader for FakeStore {
	async fn read(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant_id: TenantId,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		self.read_isolated(tenant_id, resource, version).await
	}
	async fn read_isolated(
		&self,
		_: TenantId,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		let during = self.1.lock().unwrap().during_read.take();
		if let Some(during) = during {
			// Another caller runs on a task of its own, with its own root.
			tokio::spawn(during).await.unwrap();
		}
		let (pinned, n) = split(version);
		assert_eq!(pinned, resource);
		if self.1.lock().unwrap().unreachable {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"read secret",
				"store unavailable",
			));
		}
		let failure = self.1.lock().unwrap().read.clone();
		if let Some((failed, deleted)) = failure
			&& failed == version
		{
			if deleted {
				self.0.lock().unwrap().get_mut(resource).unwrap().remove(&n);
			}
			return Err(Error::Invalid("version unavailable".into()));
		}
		self.0
			.lock()
			.unwrap()
			.get(resource)
			.and_then(|versions| versions.get(&n))
			.map(|value| SecretString::from(value.clone()))
			.ok_or_else(|| Error::Invalid("missing version".into()))
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
	Ok,
	Terminal,
	Unavailable,
	Ambiguous,
	WithoutPlanScope,
}
struct Calls {
	exchanges: usize,
	refreshes: usize,
	revoked: Vec<String>,
}
#[derive(Default)]
struct Gate {
	arrived: tokio::sync::Notify,
	answer: tokio::sync::Notify,
}
struct FakeAuthorization {
	scope: Option<String>,
	id_token_valid: bool,
	/// The verified ChatGPT account of each exchange.
	account: StdMutex<String>,
	/// `/models` rejects this many access tokens like an early expiry.
	models_reject: StdMutex<usize>,
	/// `/models` reports that the owner's plan is not eligible.
	models_ineligible: bool,
	/// A reconnect that completes while the next revocation is in flight.
	reconnect_during_revoke: StdMutex<Option<Repo>>,
	/// Runs to its end while the next revocation is in flight.
	during_revoke: StdMutex<Option<futures_util::future::BoxFuture<'static, ()>>>,
	refresh: RefreshMode,
	/// Changes what the exchange, or the refresh, issues.
	exchanged: Option<fn(&mut Issued)>,
	refreshed: Option<fn(&mut Issued)>,
	/// Each refresh reports its arrival here and waits to be answered.
	gate: Option<Arc<Gate>>,
	revoke_fails: bool,
	calls: StdMutex<Calls>,
}
impl Default for FakeAuthorization {
	fn default() -> Self {
		Self {
			scope: Some(aidash_domain::plan_connections::SCOPES.into()),
			id_token_valid: true,
			account: StdMutex::new("user-1".into()),
			models_reject: StdMutex::new(0),
			models_ineligible: false,
			reconnect_during_revoke: StdMutex::new(None),
			during_revoke: StdMutex::new(None),
			refresh: RefreshMode::Ok,
			exchanged: None,
			refreshed: None,
			gate: None,
			revoke_fails: false,
			calls: StdMutex::new(Calls {
				exchanges: 0,
				refreshes: 0,
				revoked: Vec::new(),
			}),
		}
	}
}
fn issued(access: &str, refresh: &str, scope: Option<&str>) -> Issued {
	Issued {
		access_token: access.to_owned().into(),
		refresh_token: refresh.to_owned().into(),
		id_token: Some("id-token-canary".to_owned().into()),
		expires_in: 3600,
		scope: scope.map(str::to_owned),
		earliest_refresh_at: None,
	}
}
#[async_trait]
impl Authorization for FakeAuthorization {
	async fn exchange(&self, request: ExchangeRequest<'_>) -> Result<Issued> {
		assert_eq!(request.code, "code-1");
		assert_eq!(request.redirect_uri, "http://127.0.0.1:43123/auth/callback");
		assert_ne!(
			request.client_id,
			aidash_domain::plan_connections::DYNAMIC_CLIENT
		);
		self.calls.lock().unwrap().exchanges += 1;
		let mut issued = issued("access-1", "refresh-1", self.scope.as_deref());
		if let Some(change) = self.exchanged {
			change(&mut issued);
		}
		Ok(issued)
	}
	async fn verify_id_token(
		&self,
		_: &SecretString,
		client_id: &str,
		nonce: &str,
	) -> Result<String> {
		assert_eq!(nonce, "nonce-1");
		assert!(client_id.starts_with("oaiapp_"));
		if self.id_token_valid {
			Ok(self.account.lock().unwrap().clone())
		} else {
			Err(Error::Unauthorized)
		}
	}
	async fn refresh(
		&self,
		_: &str,
		refresh_token: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		let n = {
			let mut calls = self.calls.lock().unwrap();
			calls.refreshes += 1;
			calls.refreshes
		};
		assert!(refresh_token.expose_secret().starts_with("refresh-"));
		if let Some(gate) = &self.gate {
			gate.arrived.notify_one();
			gate.answer.notified().await;
		}
		match self.refresh {
			RefreshMode::Ok => {
				let mut issued = issued(&format!("access-r{n}"), &format!("refresh-r{n}"), None);
				if let Some(change) = self.refreshed {
					change(&mut issued);
				}
				Ok(issued)
			}
			RefreshMode::WithoutPlanScope => Ok(issued(
				"access-x",
				"refresh-x",
				Some("openid offline_access"),
			)),
			RefreshMode::Terminal => Err(RefreshFailure::Terminal),
			RefreshMode::Ambiguous => Err(RefreshFailure::Ambiguous(Error::upstream(
				crate::upstream::Service::OAuth,
				"refresh token",
				"lost refresh response",
			))),
			RefreshMode::Unavailable => Err(RefreshFailure::Unavailable(Error::ProviderRejected {
				status: 503,
				reason: "unavailable".into(),
			})),
		}
	}
	async fn revoke(&self, _: &str, refresh_token: &SecretString) -> Result<()> {
		let reconnect = self.reconnect_during_revoke.lock().unwrap().take();
		if let Some(repo) = reconnect {
			let mut data = repo.0.lock().await;
			let row = data.rows.values_mut().next().unwrap();
			row.revision += 1;
			row.pinned_version = Some(format!("{}/versions/99", row.secret_resource));
		}
		let during = self.during_revoke.lock().unwrap().take();
		if let Some(during) = during {
			// Another caller runs on a task of its own, with its own root.
			tokio::spawn(during).await.unwrap();
		}
		self.calls
			.lock()
			.unwrap()
			.revoked
			.push(refresh_token.expose_secret().to_owned());
		if self.revoke_fails {
			return Err(Error::upstream(
				crate::upstream::Service::OAuth,
				"revoke token",
				"revocation unavailable",
			));
		}
		Ok(())
	}
	async fn models(&self, access_token: &SecretString) -> Result<Vec<PlanModel>> {
		assert!(access_token.expose_secret().starts_with("access-"));
		if self.models_ineligible {
			return Err(Error::Plan(Failure::Ineligible));
		}
		{
			let mut rejections = self.models_reject.lock().unwrap();
			if *rejections > 0 {
				*rejections -= 1;
				return Err(Error::Plan(Failure::NeedsReconnection));
			}
		}
		Ok(vec![PlanModel {
			slug: "gpt-fixture".into(),
			display_name: "GPT Fixture".into(),
			context_window: 128_000,
			max_context_window: None,
			max_output_tokens: 16_384,
			defaulted: true,
		}])
	}
}

struct Fixture {
	repo: Repo,
	store: FakeStore,
	authorization: Arc<FakeAuthorization>,
	service: Service,
}
fn fixture(authorization: FakeAuthorization) -> Fixture {
	let repo = Repo::new();
	let store = FakeStore::default();
	let authorization = Arc::new(authorization);
	let service = Service {
		repository: Arc::new(repo.clone()),
		store: Arc::new(store.clone()),
		reader: Arc::new(store.clone()),
		authorization: authorization.clone(),
	};
	Fixture {
		repo,
		store,
		authorization,
		service,
	}
}
fn personal() -> aidash_domain::Tenant {
	aidash_domain::Tenant::new(
		TENANT,
		aidash_domain::TenantKind::Personal,
		IDENTITY.into(),
		aidash_domain::tenant::TenantSlug::parse("alice").unwrap(),
		"Alice",
		Utc::now(),
	)
	.unwrap()
}
fn owner() -> Scope {
	Scope::of(&personal(), IDENTITY.into()).unwrap()
}
fn callback(client_id: Option<&str>) -> Callback {
	Callback {
		state: "state-1".into(),
		result: CallbackResult::Code {
			code: "code-1".into(),
			client_id: client_id.map(str::to_owned),
		},
	}
}
async fn connect(
	fixture: &Fixture,
	saved: Option<&str>,
	returned: Option<&str>,
) -> Result<Outcome> {
	let verifier = SecretString::from("verifier-1".to_owned());
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.complete(
				outside,
				&owner(),
				Pending {
					scope: owner(),
					state: "state-1",
					verifier: &verifier,
					nonce: "nonce-1",
					redirect_uri: "http://127.0.0.1:43123/auth/callback",
					saved_client: saved,
				},
				&callback(returned),
				"alice",
			)
			.await
	})
	.await
}
async fn only_row(fixture: &Fixture) -> PlanConnection {
	let data = fixture.repo.0.lock().await;
	assert_eq!(data.rows.len(), 1);
	data.rows.values().next().unwrap().clone()
}
async fn set_row(fixture: &Fixture, change: impl FnOnce(&mut PlanConnection)) {
	let mut data = fixture.repo.0.lock().await;
	change(data.rows.values_mut().next().unwrap());
}

#[test]
fn first_authorizations_register_a_client_for_this_host() {
	let request = begin(owner(), HOST, 43123, None).unwrap();
	assert_eq!(request.scope, owner());
	let url = url::Url::parse(&request.url).unwrap();
	assert_eq!(url.host_str(), Some("auth.openai.com"));
	assert_eq!(url.path(), "/api/accounts/authorize");
	let query: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
	assert_eq!(query["response_type"], "code");
	assert_eq!(query["client_id"], "dynamic_agent_client");
	assert_eq!(query["agent_name_hint"], "Aidash");
	assert_eq!(
		query["redirect_uri"],
		"http://127.0.0.1:43123/auth/callback"
	);
	assert_eq!(query["redirect_uri"], request.redirect_uri);
	assert_eq!(
		query["scope"],
		"openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
	);
	assert_eq!(query["resource"], "https://api.openai.com/v1");
	assert_eq!(query["ext_agent_host_id"], HOST);
	assert_eq!(query["state"], request.state.expose_secret());
	assert_eq!(query["nonce"], request.nonce.expose_secret());
	assert_eq!(query["code_challenge_method"], "S256");
	assert_eq!(query["code_challenge"], challenge(&request.verifier));
	// The verifier stays on the host.
	assert!(!request.url.contains(request.verifier.expose_secret()));
	assert_ne!(request.state.expose_secret(), request.nonce.expose_secret());
}

#[test]
fn reauthorizations_reuse_the_issued_client() {
	let request = begin(
		owner(),
		HOST,
		aidash_domain::plan_connections::PASTE_PORT,
		Some("oaiapp_1"),
	)
	.unwrap();
	let url = url::Url::parse(&request.url).unwrap();
	let query: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
	assert_eq!(query["client_id"], "oaiapp_1");
	assert!(!query.contains_key("agent_name_hint"));
	assert_eq!(query["redirect_uri"], "http://127.0.0.1:1457/auth/callback");
	assert!(begin(owner(), HOST, 0, None).is_err());
}

#[tokio::test]
async fn connecting_stores_only_the_access_and_refresh_tokens() {
	let fixture = fixture(FakeAuthorization::default());
	assert_eq!(
		connect(&fixture, None, Some("oaiapp_1")).await.unwrap(),
		Outcome::Connected
	);
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	assert_eq!(row.client_id, "oaiapp_1");
	assert_eq!(row.owner_identity_id, IDENTITY.into());
	assert!(
		row.secret_resource
			.starts_with("aidash-store/plan-connections/")
	);
	let stored = fixture.store.plaintexts();
	assert_eq!(stored.len(), 1);
	assert!(stored[0].contains("access-1") && stored[0].contains("refresh-1"));
	// The ID token is verified, never kept.
	assert!(!stored[0].contains("id-token-canary"));
	assert!(
		fixture
			.authorization
			.calls
			.lock()
			.unwrap()
			.revoked
			.is_empty()
	);
	let status = crate::OutsideTx::test_root(async |outside| {
		fixture.service.status(outside, &owner()).await
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(status.state, State::Active);
	// Registered first, then pinned to its tokens.
	assert_eq!(status.revision, 2);
	assert_eq!(
		fixture.repo.0.lock().await.events,
		vec!["plan_connection.registered", "plan_connection.connected"]
	);
}

#[tokio::test]
async fn declined_and_failed_consents_never_reach_the_exchange() {
	let fixture = fixture(FakeAuthorization::default());
	let verifier = SecretString::from("verifier-1".to_owned());
	for (result, outcome) in [
		(CallbackResult::Denied, Outcome::Denied),
		(CallbackResult::Failed, Outcome::Failed),
	] {
		let value = crate::OutsideTx::test_root(async |outside| {
			fixture
				.service
				.complete(
					outside,
					&owner(),
					Pending {
						scope: owner(),
						state: "state-1",
						verifier: &verifier,
						nonce: "nonce-1",
						redirect_uri: "http://127.0.0.1:43123/auth/callback",
						saved_client: None,
					},
					&Callback {
						state: "state-1".into(),
						result,
					},
					"alice",
				)
				.await
		})
		.await
		.unwrap();
		assert_eq!(value, outcome);
	}
	assert_eq!(fixture.authorization.calls.lock().unwrap().exchanges, 0);
	assert_eq!(fixture.store.resources(), 0);
}

/// OpenAI's recovery guidance keeps a sign-in without plan usage: its tokens
/// are revoked, but the issued client is kept for the next authorization.
#[tokio::test]
async fn grants_without_plan_usage_keep_only_the_issued_client() {
	let fixture = fixture(FakeAuthorization {
		scope: Some("openid profile email offline_access".into()),
		..FakeAuthorization::default()
	});
	assert_eq!(
		connect(&fixture, None, Some("oaiapp_1")).await.unwrap(),
		Outcome::PlanUsageNotGranted
	);
	assert!(fixture.store.plaintexts().is_empty());
	assert_eq!(
		fixture.authorization.calls.lock().unwrap().revoked,
		vec!["refresh-1"]
	);
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::NeedsReconnection);
	assert!(row.pinned_version.is_none());
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| fixture.service.check(outside, &owner()).await)
			.await
			.unwrap()
			.as_deref(),
		Some("oaiapp_1")
	);
	// Asking again reuses the same client and row.
	assert_eq!(
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap(),
		Outcome::PlanUsageNotGranted
	);
	assert_eq!(only_row(&fixture).await.id, row.id);
}

#[tokio::test]
async fn unverified_id_tokens_are_revoked_and_not_stored() {
	let fixture = fixture(FakeAuthorization {
		id_token_valid: false,
		..FakeAuthorization::default()
	});
	assert!(connect(&fixture, None, Some("oaiapp_1")).await.is_err());
	assert_eq!(fixture.store.resources(), 0);
	assert_eq!(
		fixture.authorization.calls.lock().unwrap().revoked,
		vec!["refresh-1"]
	);
}

#[test]
fn a_shared_tenant_or_a_different_identity_has_no_plan_scope() {
	let mut tenant = personal();
	assert!(Scope::of(&tenant, Uuid::new_v4().into()).is_err());
	tenant.kind = aidash_domain::TenantKind::Shared;
	assert!(Scope::of(&tenant, IDENTITY.into()).is_err());
}

#[tokio::test]
async fn first_registrations_must_return_an_issued_client() {
	let fixture = fixture(FakeAuthorization::default());
	assert!(connect(&fixture, None, None).await.is_err());
	assert_eq!(fixture.authorization.calls.lock().unwrap().exchanges, 0);
}

#[tokio::test]
async fn reconnecting_rotates_tokens_in_place_and_keeps_the_client() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let first = only_row(&fixture).await;
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| fixture.service.check(outside, &owner()).await)
			.await
			.unwrap()
			.as_deref(),
		Some("oaiapp_1")
	);
	assert_eq!(
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap(),
		Outcome::Reconnected
	);
	let second = only_row(&fixture).await;
	assert_eq!(second.id, first.id);
	assert_eq!(second.revision, 3);
	assert_ne!(second.pinned_version, first.pinned_version);
	// The replaced version is destroyed; one version remains.
	assert_eq!(fixture.store.plaintexts().len(), 1);
	// A different client returned on reauthorization is refused.
	assert!(
		connect(&fixture, Some("oaiapp_1"), Some("oaiapp_2"))
			.await
			.is_err()
	);
}

#[tokio::test]
async fn fresh_tokens_serve_calls_without_a_refresh() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let row = only_row(&fixture).await;
	let bearer = crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &row.pin()).await
	})
	.await
	.unwrap();
	assert_eq!(bearer.expose_secret(), "access-1");
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
}

#[tokio::test]
async fn expiring_tokens_are_refreshed_and_rotated() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let row = only_row(&fixture).await;
	let bearer = crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &row.pin()).await
	})
	.await
	.unwrap();
	assert_eq!(bearer.expose_secret(), "access-r1");
	let refreshed = only_row(&fixture).await;
	assert!(refreshed.refreshed_at.is_some());
	assert!(refreshed.access_expires_at > Utc::now() + Duration::minutes(50));
	let stored = fixture.store.plaintexts();
	assert_eq!(stored.len(), 1);
	assert!(stored[0].contains("refresh-r1"));
	assert!(
		fixture
			.repo
			.0
			.lock()
			.await
			.events
			.contains(&"plan_connection.refreshed".to_owned())
	);
	// The new token serves the next call without another refresh.
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &row.pin())
			.await)
		.await
		.unwrap()
		.expose_secret(),
		"access-r1"
	);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// Cleanup from a completed refresh may remove a stale version after the
/// next call lists it. Only confirmed deletion may bypass a failed read.
#[rstest::rstest]
#[case::deleted_version_uses_current_pin(true)]
#[case::unreadable_version_still_fails(false)]
#[tokio::test]
async fn stale_version_read_failures_are_reconciled(#[case] deleted: bool) {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let before = only_row(&fixture).await;
	fixture.store.1.lock().unwrap().destroy = true;
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.bearer(outside, &owner(), &before.pin())
			.await
	})
	.await
	.unwrap();
	let refreshed = only_row(&fixture).await;
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.destroy = false;
		faults.read = Some((before.pinned_version.unwrap(), deleted));
	}
	let bearer = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.bearer(outside, &owner(), &refreshed.pin())
			.await
	})
	.await;
	if deleted {
		assert_eq!(bearer.unwrap().expose_secret(), "access-r1");
	} else {
		assert!(matches!(bearer, Err(Error::Invalid(_))));
	}
	let after = only_row(&fixture).await;
	assert_eq!(after.state, State::Active);
	assert_eq!(after.pinned_version, refreshed.pinned_version);
	assert_eq!(after.revision, refreshed.revision);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

#[tokio::test]
async fn rejected_refreshes_discard_tokens_and_ask_for_reconnection() {
	let fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::Terminal,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	// A reconnection stored its grant and has not committed its pin yet: the
	// discard, which destroys before it commits, must leave that grant alone.
	let connecting = Tokens::seal(&issued("access-2", "refresh-2", None));
	let before = only_row(&fixture).await.secret_resource;
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.store
			.add_version(outside, TENANT, &before, &connecting)
			.await
	})
	.await
	.unwrap();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::NeedsReconnection);
	assert!(row.pinned_version.is_none());
	assert_eq!(
		fixture.store.plaintexts(),
		vec![connecting.expose_secret().to_owned()]
	);
	assert!(
		fixture
			.repo
			.0
			.lock()
			.await
			.events
			.contains(&"plan_connection.needs_reconnection".to_owned())
	);
	// Reconnecting makes it usable again.
	assert_eq!(
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap(),
		Outcome::Reconnected
	);
	assert_eq!(only_row(&fixture).await.state, State::Active);
}

#[tokio::test]
async fn refreshes_that_drop_plan_usage_end_the_connection() {
	let fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::WithoutPlanScope,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	assert_eq!(
		fixture.authorization.calls.lock().unwrap().revoked,
		vec!["refresh-x"]
	);
}

#[tokio::test]
async fn unavailable_refreshes_keep_the_tokens() {
	let fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::Unavailable,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let before = only_row(&fixture).await;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &before.pin())
			.await)
		.await,
		Err(Error::ProviderRejected { status: 503, .. })
	));
	let after = only_row(&fixture).await;
	assert_eq!(after.state, State::Active);
	assert_eq!(after.pinned_version, before.pinned_version);
	assert_eq!(fixture.store.plaintexts().len(), 1);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &before.pin())
			.await)
		.await,
		Err(Error::ProviderRejected { status: 503, .. })
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 2);
}

#[tokio::test]
async fn unusable_connections_never_serve_calls() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	set_row(&fixture, |row| {
		row.refresh_expires_at = Utc::now() - Duration::seconds(1)
	})
	.await;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	// An expired connection records that it needs reconnection.
	let expired = only_row(&fixture).await;
	assert_eq!(expired.state, State::NeedsReconnection);
	assert!(expired.pinned_version.is_none());
	assert!(fixture.store.plaintexts().is_empty());
	assert!(
		fixture
			.repo
			.0
			.lock()
			.await
			.events
			.contains(&"plan_connection.needs_reconnection".to_owned())
	);
	set_row(&fixture, |row| {
		row.refresh_expires_at = Utc::now() + Duration::days(1);
		row.state = State::Ineligible;
	})
	.await;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::Ineligible))
	));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(
				outside,
				&owner(),
				&Pin {
					connection: Uuid::now_v7(),
					account: "user-1".into(),
				}
			)
			.await)
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
}

#[tokio::test]
async fn another_personal_tenant_cannot_redeem_a_known_pin() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	let mut other = personal();
	other.id = Uuid::new_v4().into();
	let scope = Scope::of(&other, IDENTITY.into()).unwrap();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &scope, &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
}

#[tokio::test]
async fn rejected_access_tokens_force_one_refresh() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	assert!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.refresh_rejected(outside, &owner(), &pin)
			.await)
		.await
		.unwrap()
	);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await
		.unwrap()
		.expose_secret(),
		"access-r1"
	);
}

#[tokio::test]
async fn ineligible_plans_mark_the_connection_once() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	// A grant connected after the report was never reported.
	fixture.repo.0.lock().await.after_snapshot =
		Some(|row| row.connected_at += Duration::seconds(1));
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_ineligible(outside, &owner(), &pin)
			.await
	})
	.await
	.unwrap();
	assert_eq!(only_row(&fixture).await.state, State::Active);
	// A refresh of the reported grant commits first: the mark is retried.
	fixture.repo.0.lock().await.after_snapshot = Some(|row| row.refreshed_at = Some(Utc::now()));
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_ineligible(outside, &owner(), &pin)
			.await
	})
	.await
	.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_ineligible(outside, &owner(), &pin)
			.await
	})
	.await
	.unwrap();
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Ineligible);
	assert_eq!(row.revision, 5);
	let events = fixture.repo.0.lock().await.events.clone();
	assert_eq!(
		events
			.iter()
			.filter(|event| *event == "plan_connection.ineligible")
			.count(),
		1
	);
}

/// A reconnection that completes after its connection was disconnected must
/// not bring it back: the owner ended the grant meanwhile.
#[tokio::test]
async fn a_reconnection_completed_after_a_disconnect_is_refused() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	// The reconnect started while the connection existed, so it carries the
	// saved client; the owner disconnects before its callback completes.
	let saved =
		crate::OutsideTx::test_root(async |outside| fixture.service.check(outside, &owner()).await)
			.await
			.unwrap();
	assert_eq!(saved.as_deref(), Some("oaiapp_1"));
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(matches!(
		connect(&fixture, saved.as_deref(), None).await,
		Err(Error::Conflict(_))
	));
	assert!(fixture.repo.0.lock().await.rows.is_empty());
	assert_eq!(fixture.store.resources(), 0);
	// The tokens the late exchange issued are revoked, not left live.
	assert_eq!(
		fixture.authorization.calls.lock().unwrap().revoked,
		vec!["refresh-1", "refresh-1"]
	);
}

#[tokio::test]
async fn a_disconnect_without_a_connection_still_ends_pending_attempts() {
	let fixture = fixture(FakeAuthorization::default());
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), 1, "alice")
			.await)
		.await,
		Err(Error::NotFound(_))
	));
	assert_eq!(fixture.repo.0.lock().await.cancelled_attempts, 1);
}

#[tokio::test]
async fn disconnecting_revokes_the_grant_and_deletes_every_copy() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), 1, "alice")
			.await)
		.await,
		Err(Error::Domain(aidash_domain::Error::Conflict(_)))
	));
	// A refused disconnect leaves pending attempts to their callbacks.
	assert_eq!(fixture.repo.0.lock().await.cancelled_attempts, 0);
	let result = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(result.revoked);
	assert_eq!(fixture.repo.0.lock().await.cancelled_attempts, 1);
	assert_eq!(
		fixture.authorization.calls.lock().unwrap().revoked,
		vec!["refresh-1"]
	);
	assert!(fixture.repo.0.lock().await.rows.is_empty());
	assert_eq!(fixture.store.resources(), 0);
	assert!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.status(outside, &owner())
			.await)
		.await
		.unwrap()
		.is_none()
	);
}

#[tokio::test]
async fn unconfirmed_revocations_still_delete_aidashs_copy() {
	let fixture = fixture(FakeAuthorization {
		revoke_fails: true,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let result = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(!result.revoked);
	assert_eq!(fixture.store.resources(), 0);
}

#[tokio::test]
async fn owners_who_lose_access_lose_their_connection() {
	let fixture = fixture(FakeAuthorization::default());
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.retire(outside, &owner(), "deployment_administrator")
			.await
	})
	.await
	.unwrap();
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.retire(outside, &owner(), "deployment_administrator")
			.await
	})
	.await
	.unwrap();
	assert!(fixture.repo.0.lock().await.rows.is_empty());
	assert_eq!(fixture.store.resources(), 0);
	assert!(
		fixture
			.repo
			.0
			.lock()
			.await
			.events
			.contains(&"plan_connection.retired".to_owned())
	);
}

#[tokio::test]
async fn usability_checks_read_no_tokens() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.usable(outside, &owner(), &pin).await
	})
	.await
	.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	// An expired access token is refreshed by a call, not by a check.
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.usable(outside, &owner(), &pin).await
	})
	.await
	.unwrap();
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
	set_row(&fixture, |row| row.state = State::Ineligible).await;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.usable(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::Ineligible))
	));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.usable(
				outside,
				&owner(),
				&Pin {
					connection: Uuid::now_v7(),
					account: "user-1".into(),
				}
			)
			.await)
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
}

#[tokio::test]
async fn unreadable_tokens_ask_for_reconnection() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_unreadable(
				outside,
				&owner(),
				pin.connection,
				true,
				"secret-store-recovery",
			)
			.await
	})
	.await
	.unwrap();
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::NeedsReconnection);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	// A second recovery run changes nothing.
	let revision = row.revision;
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_unreadable(
				outside,
				&owner(),
				pin.connection,
				true,
				"secret-store-recovery",
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(only_row(&fixture).await.revision, revision);
	// The Store removed the lost version, so the grant could not be revoked
	// at OpenAI, and disconnecting says so.
	let lost = row.pinned_version.clone().expect("the lost pin is kept");
	crate::OutsideTx::test_root(async |outside| {
		fixture.store.destroy(outside, TENANT, &lost).await
	})
	.await
	.unwrap();
	let result = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), revision, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(!result.revoked);
	assert!(
		fixture
			.authorization
			.calls
			.lock()
			.unwrap()
			.revoked
			.is_empty()
	);
}

#[tokio::test]
async fn model_lists_use_the_owners_own_connection() {
	let fixture = fixture(FakeAuthorization::default());
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.models(outside, &owner())
			.await)
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let models = crate::OutsideTx::test_root(async |outside| {
		fixture.service.models(outside, &owner()).await
	})
	.await
	.unwrap();
	assert_eq!(models[0].slug, "gpt-fixture");
}

/// RFC 6749 §5.1: a token response may omit `scope` when it equals the
/// requested one, which includes plan usage.
#[tokio::test]
async fn an_omitted_scope_inherits_the_requested_plan_usage() {
	let fixture = fixture(FakeAuthorization {
		scope: None,
		..FakeAuthorization::default()
	});
	assert_eq!(
		connect(&fixture, None, Some("oaiapp_1")).await.unwrap(),
		Outcome::Connected
	);
	assert!(
		fixture
			.authorization
			.calls
			.lock()
			.unwrap()
			.revoked
			.is_empty()
	);
}

/// A reconnection must authenticate the account the connection was issued
/// for; another account's grant is revoked and nothing changes.
#[tokio::test]
async fn reconnecting_another_chatgpt_account_is_refused() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let before = only_row(&fixture).await;
	assert_eq!(before.account, "user-1");
	*fixture.authorization.account.lock().unwrap() = "user-2".into();
	assert!(matches!(
		connect(&fixture, Some("oaiapp_1"), None).await,
		Err(Error::Conflict(_))
	));
	let after = only_row(&fixture).await;
	assert_eq!(after.pinned_version, before.pinned_version);
	assert_eq!(after.revision, before.revision);
	assert_eq!(
		fixture.authorization.calls.lock().unwrap().revoked,
		vec!["refresh-1"]
	);
}

/// The registration and the grant are committed although neither commit is
/// answered: the pinned version must not be destroyed as a refused one.
#[tokio::test]
async fn an_unanswered_commit_keeps_the_version_it_pinned() {
	let fixture = fixture(FakeAuthorization::default());
	fixture.repo.0.lock().await.unanswered_commits = 2;
	assert_eq!(
		connect(&fixture, None, Some("oaiapp_1")).await.unwrap(),
		Outcome::Connected
	);
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	assert_eq!(fixture.store.plaintexts().len(), 1);
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &row.pin()).await
	})
	.await
	.unwrap();
}

/// Neither the commit nor the read after it is answered: the row may name the
/// grant, so it is neither destroyed nor revoked.
#[tokio::test]
async fn an_unconfirmed_commit_does_not_revoke_the_grant() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let old = only_row(&fixture).await;
	{
		let mut data = fixture.repo.0.lock().await;
		data.unanswered_commits = 1;
		data.unsettled = true;
	}
	assert!(connect(&fixture, Some("oaiapp_1"), None).await.is_err());
	fixture.repo.0.lock().await.unsettled = false;
	let row = only_row(&fixture).await;
	assert_ne!(row.pinned_version, old.pinned_version);
	assert!(
		fixture
			.authorization
			.calls
			.lock()
			.unwrap()
			.revoked
			.is_empty()
	);
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &row.pin()).await
	})
	.await
	.unwrap();
}

/// A connection whose access token must be refreshed, and its pin.
async fn expiring(authorization: FakeAuthorization) -> (Fixture, Pin) {
	let fixture = fixture(authorization);
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	(fixture, pin)
}
async fn bearer(fixture: &Fixture, pin: &Pin) -> Result<String> {
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), pin).await
	})
	.await
	.map(|token| token.expose_secret().to_owned())
}

/// The provider spends the old refresh token when it answers, so a caller that
/// is gone by then must not take the only copy of the new one with it.
#[tokio::test(start_paused = true)]
async fn a_cancelled_caller_does_not_lose_the_rotated_tokens() {
	let gate = Arc::new(Gate::default());
	let (fixture, pin) = expiring(FakeAuthorization {
		gate: Some(gate.clone()),
		..FakeAuthorization::default()
	})
	.await;
	{
		let mut call = Box::pin(bearer(&fixture, &pin));
		tokio::select! {
			_ = &mut call => panic!("the refresh is still unanswered"),
			() = gate.arrived.notified() => {}
		}
	}
	gate.answer.notify_one();
	tokio::time::timeout(std::time::Duration::from_secs(5), async {
		while only_row(&fixture).await.refreshed_at.is_none() {
			tokio::time::sleep(std::time::Duration::from_millis(1)).await;
		}
	})
	.await
	.expect("the refresh goes on without its caller");
	assert!(
		fixture
			.repo
			.0
			.lock()
			.await
			.events
			.contains(&"plan_connection.refreshed".to_owned())
	);
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	assert_eq!(only_row(&fixture).await.state, State::Active);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// A refresh whose lease ran out while OpenAI had not answered: another caller
/// recorded that the connection needs reconnection before the pair was stored.
/// `land` then lets the answer arrive, so that the refresh stores its pair.
async fn stranded(land: bool) -> (Fixture, Pin) {
	let gate = Arc::new(Gate::default());
	let (fixture, pin) = expiring(FakeAuthorization {
		gate: Some(gate.clone()),
		..FakeAuthorization::default()
	})
	.await;
	let before = only_row(&fixture).await;
	// Another caller runs on a task of its own, with its own root.
	let refresh = tokio::spawn({
		let (service, pin) = (fixture.service.clone(), before.pin());
		async move {
			crate::OutsideTx::test_root(async |outside| {
				service.bearer(outside, &owner(), &pin).await
			})
			.await
		}
	});
	gate.arrived.notified().await;
	fixture.repo.0.lock().await.expire_claims();
	assert!(matches!(
		bearer(&fixture, &pin).await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::NeedsReconnection);
	assert_eq!(row.revision, before.revision + 1);
	assert_eq!(row.pinned_version, before.pinned_version);
	assert!(matches!(
		fixture.repo.0.lock().await.claims.get(&row.id),
		Some(RefreshClaimState::Uncertain {
			base_revision,
			intent_version: Some(_),
			..
		}) if *base_revision == before.revision
	));
	if land {
		gate.answer.notify_one();
		assert!(matches!(refresh.await.unwrap(), Err(Error::Upstream(_))));
		assert_eq!(only_row(&fixture).await.revision, row.revision);
	}
	(fixture, pin)
}
async fn state(fixture: &Fixture) -> State {
	crate::OutsideTx::test_root(async |outside| fixture.service.status(outside, &owner()).await)
		.await
		.unwrap()
		.unwrap()
		.state
}
/// Neither reading the connection nor calling with it changes what is stored.
async fn assert_stays_stranded(fixture: &Fixture, pin: &Pin) {
	let before = only_row(fixture).await;
	let events = fixture.repo.0.lock().await.events.clone();
	let stored = fixture.store.plaintexts();
	for _ in 0..2 {
		assert_eq!(state(fixture).await, State::NeedsReconnection);
		assert!(matches!(
			bearer(fixture, pin).await,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
	}
	let after = only_row(fixture).await;
	assert_eq!(after.revision, before.revision);
	assert_eq!(after.pinned_version, before.pinned_version);
	assert_eq!(fixture.repo.0.lock().await.events, events);
	assert_eq!(fixture.store.plaintexts(), stored);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// The pair OpenAI issued is the only usable copy of the grant, so one stored
/// after its refresh was given up still renews the connection.
#[rstest::rstest]
#[case::status(true)]
#[case::bearer(false)]
#[tokio::test]
async fn a_pair_stored_after_its_refresh_was_given_up_is_recovered(#[case] with_status: bool) {
	let (fixture, pin) = stranded(true).await;
	let given_up = only_row(&fixture).await;
	if with_status {
		assert_eq!(state(&fixture).await, State::Active);
	}
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	assert_eq!(row.revision, given_up.revision + 1);
	assert_ne!(row.pinned_version, given_up.pinned_version);
	assert!(row.refreshed_at.is_some());
	assert!(row.access_expires_at > Utc::now());
	assert!(matches!(
		fixture.repo.0.lock().await.claims.get(&row.id),
		Some(RefreshClaimState::Idle { .. })
	));
	assert_eq!(state(&fixture).await, State::Active);
	assert_eq!(only_row(&fixture).await.revision, row.revision);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// Only one pair of exactly the refresh that was given up proves its outcome.
#[rstest::rstest]
#[case::nothing_stored("nothing")]
#[case::two_pairs("two pairs")]
#[case::another_refresh("another refresh")]
#[case::another_revision("another revision")]
#[case::lost_pin("lost pin")]
#[case::unreadable("unreadable")]
#[case::ineligible("ineligible")]
#[tokio::test]
async fn a_given_up_refresh_without_its_own_pair_stays_given_up(#[case] stored: &str) {
	let (fixture, pin) = stranded(stored != "nothing").await;
	let row = only_row(&fixture).await;
	let (_, pinned) = split(row.pinned_version.as_ref().unwrap());
	{
		let mut resources = fixture.store.0.lock().unwrap();
		let versions = resources.get_mut(&row.secret_resource).unwrap();
		let last = *versions.keys().max().unwrap();
		match stored {
			"two pairs" => {
				let pair = versions[&last].clone();
				versions.insert(last + 1, pair);
			}
			"lost pin" => {
				versions.remove(&pinned);
			}
			"unreadable" => {
				versions.insert(last + 1, "not a journal entry".into());
			}
			_ => {}
		}
	}
	match stored {
		"another refresh" | "another revision" => {
			let mut data = fixture.repo.0.lock().await;
			let Some(RefreshClaimState::Uncertain {
				base_revision,
				intent_version,
				..
			}) = data.claims.get_mut(&row.id)
			else {
				panic!("the refresh is uncertain");
			};
			if stored == "another refresh" {
				*intent_version = Some(format!("{}/versions/99", row.secret_resource));
			} else {
				*base_revision -= 1;
			}
		}
		"ineligible" => {
			set_row(&fixture, |row| row.state = State::Ineligible).await;
			assert_eq!(state(&fixture).await, State::Ineligible);
			assert!(matches!(
				bearer(&fixture, &pin).await,
				Err(Error::Plan(Failure::Ineligible))
			));
			assert_eq!(only_row(&fixture).await.revision, row.revision);
			return;
		}
		_ => {}
	}
	assert_stays_stranded(&fixture, &pin).await;
}

/// OpenAI's refusal, or an answer that was lost, leaves nothing to recover.
#[rstest::rstest]
#[case::refused(RefreshMode::Terminal)]
#[case::unanswered(RefreshMode::Ambiguous)]
#[tokio::test]
async fn a_failed_refresh_is_recorded_once(#[case] mode: RefreshMode) {
	let (fixture, pin) = expiring(FakeAuthorization {
		refresh: mode,
		..FakeAuthorization::default()
	})
	.await;
	assert!(bearer(&fixture, &pin).await.is_err());
	assert_stays_stranded(&fixture, &pin).await;
}

/// What the owner does while a late pair is being recovered wins.
#[rstest::rstest]
#[case::reconnect(true)]
#[case::disconnect(false)]
#[tokio::test]
async fn recovering_a_late_pair_never_overwrites_the_owner(#[case] reconnect: bool) {
	let (fixture, pin) = stranded(true).await;
	let revision = only_row(&fixture).await.revision;
	let other = Fixture {
		repo: fixture.repo.clone(),
		store: fixture.store.clone(),
		authorization: fixture.authorization.clone(),
		service: fixture.service.clone(),
	};
	// Once the pair is listed, only the commit can notice the change.
	fixture.store.1.lock().unwrap().during_read = Some(Box::pin(async move {
		if reconnect {
			connect(&other, Some("oaiapp_1"), None).await.unwrap();
		} else {
			// Only its beginning: the pair is still there to be found.
			crate::OutsideTx::test_root(async |outside| {
				other
					.repo
					.begin_disconnect(outside, &owner(), revision)
					.await
			})
			.await
			.unwrap()
			.unwrap();
		}
	}));
	let served = bearer(&fixture, &pin).await;
	let row = only_row(&fixture).await;
	if reconnect {
		assert_eq!(served.unwrap(), "access-1");
		assert_eq!(row.state, State::Active);
	} else {
		assert!(matches!(
			served,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
		assert_eq!(row.state, State::NeedsReconnection);
		assert_eq!(row.revision, revision);
		assert!(matches!(
			fixture.repo.0.lock().await.claims.get(&row.id),
			Some(RefreshClaimState::Ending { .. })
		));
	}
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// A Run that loses its lease is drained before its successor starts: the
/// drain waits for the refresh and does not abort it.
#[tokio::test(start_paused = true)]
async fn draining_a_run_waits_for_its_refresh() {
	use crate::task_group::{CleanupOwner, DrainSupervisor, try_spawn_independent_root};
	let gate = Arc::new(Gate::default());
	let (fixture, pin) = expiring(FakeAuthorization {
		gate: Some(gate.clone()),
		..FakeAuthorization::default()
	})
	.await;
	let fixture = Arc::new(fixture);
	let run = DrainSupervisor::new(1);
	let called = fixture.clone();
	let call = try_spawn_independent_root(
		|_| {},
		CleanupOwner::AbortUnder(run.clone()),
		None,
		move |outside| {
			Box::pin(async move { called.service.bearer(outside, &owner(), &pin).await })
		},
	)
	.unwrap();
	gate.arrived.notified().await;
	let mut drained = Box::pin(run.abort_and_drain());
	assert!(
		tokio::time::timeout(std::time::Duration::from_secs(1), &mut drained)
			.await
			.is_err(),
		"the drain waits for the refresh"
	);
	gate.answer.notify_one();
	drained.await;
	assert!(call.try_join().await.is_err(), "the Run itself was aborted");
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	assert!(row.refreshed_at.is_some());
}

/// The rotated pair exists only in memory until the Store has it, so a
/// failing write is tried again before the grant is given up.
#[rstest::rstest]
#[case::refused(false, 0)]
#[case::unanswered(true, 0)]
// One stored copy only: recovery refuses to choose between two.
#[case::unanswered_then_recovered(true, COMMIT_ATTEMPTS)]
#[tokio::test(start_paused = true)]
async fn a_failing_store_write_is_retried_before_the_grant_is_revoked(
	#[case] unanswered: bool,
	#[case] failing_commits: usize,
) {
	let (fixture, pin) = expiring(FakeAuthorization::default()).await;
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.passing_versions = 1; // the intent
		faults.failing_versions = 2;
		faults.unanswered_versions = unanswered;
	}
	fixture.repo.0.lock().await.failing_commits = failing_commits;
	let first = bearer(&fixture, &pin).await;
	if failing_commits == 0 {
		assert_eq!(first.unwrap(), "access-r1");
	} else {
		assert!(first.is_err());
		fixture.repo.0.lock().await.expire_claims();
	}
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	assert_eq!(only_row(&fixture).await.state, State::Active);
	let calls = fixture.authorization.calls.lock().unwrap();
	assert!(calls.revoked.is_empty());
	assert_eq!(calls.refreshes, 1);
}

/// A commit that failed, or whose answer was lost, still serves this call.
#[rstest::rstest]
#[case::refused(COMMIT_ATTEMPTS - 1, 0)]
#[case::unanswered(0, 1)]
#[tokio::test(start_paused = true)]
async fn a_failing_metadata_commit_is_retried(#[case] failing: usize, #[case] unanswered: usize) {
	let (fixture, pin) = expiring(FakeAuthorization::default()).await;
	{
		let mut data = fixture.repo.0.lock().await;
		data.failing_commits = failing;
		data.unanswered_commits = unanswered;
	}
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	assert_eq!(fixture.store.plaintexts().len(), 1);
}

/// The old refresh token is unspent, so a database that fails while the
/// refresh is taken back must not cost the connection.
#[rstest::rstest]
#[case::dispatch_record(RefreshMode::Ok, 1, 0)]
#[case::intent_cleanup(RefreshMode::Unavailable, 0, 2)]
#[tokio::test(start_paused = true)]
async fn an_unspent_token_survives_a_failing_database(
	#[case] refresh: RefreshMode,
	#[case] failing_dispatches: usize,
	#[case] failing_destroys: usize,
) {
	let (fixture, pin) = expiring(FakeAuthorization {
		refresh,
		..FakeAuthorization::default()
	})
	.await;
	fixture.repo.0.lock().await.failing_dispatches = failing_dispatches;
	fixture.store.1.lock().unwrap().failing_destroys = failing_destroys;
	assert!(bearer(&fixture, &pin).await.is_err());
	fixture.repo.0.lock().await.expire_claims();
	let next = bearer(&fixture, &pin).await;
	assert!(
		!matches!(next, Err(Error::Plan(Failure::NeedsReconnection))),
		"{next:?}"
	);
	assert_eq!(only_row(&fixture).await.state, State::Active);
}

/// A failed replacement Store write is gracefully revoked and discarded.
/// A metadata commit failure leaves the durable replacement recoverable.
#[rstest::rstest]
#[case::store_write(true, 0, false)]
#[case::unconfirmed_revoke(true, 0, true)]
#[case::metadata_commit(false, COMMIT_ATTEMPTS, false)]
#[tokio::test]
async fn rotated_tokens_are_abandoned_only_before_local_durability(
	#[case] store_fails: bool,
	#[case] failing_commits: usize,
	#[case] revoke_fails: bool,
) {
	let fixture = fixture(FakeAuthorization {
		revoke_fails,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.add_version = store_fails;
		faults.passing_versions = 1; // intent durability succeeds
	}
	fixture.repo.0.lock().await.failing_commits = failing_commits;
	let result = crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &pin).await
	})
	.await;
	if store_fails {
		assert!(matches!(
			result,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
		assert_eq!(
			fixture.authorization.calls.lock().unwrap().revoked,
			vec!["refresh-r1"]
		);
		let row = only_row(&fixture).await;
		assert_eq!(row.state, State::NeedsReconnection);
		if revoke_fails {
			assert!(row.pinned_version.is_some());
			assert!(
				!crate::OutsideTx::test_root(async |outside| fixture
					.service
					.disconnect(outside, &owner(), row.revision, "alice")
					.await)
				.await
				.unwrap()
				.revoked
			);
		} else {
			assert!(row.pinned_version.is_none());
		}
		assert!(fixture.store.plaintexts().is_empty());
	} else {
		assert!(matches!(result, Err(Error::Internal(_))));
		fixture.repo.0.lock().await.expire_claims();
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.bearer(outside, &owner(), &pin)
				.await)
			.await
			.unwrap()
			.expose_secret(),
			"access-r1"
		);
		assert!(
			fixture
				.authorization
				.calls
				.lock()
				.unwrap()
				.revoked
				.is_empty()
		);
		assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	}
}

#[tokio::test]
async fn a_refresh_requires_durable_intent_before_dispatch() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let before = only_row(&fixture).await;
	fixture.store.1.lock().unwrap().add_version = true;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &before.pin())
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
	assert_eq!(
		only_row(&fixture).await.pinned_version,
		before.pinned_version
	);
}

#[rstest::rstest]
#[case::disconnect(false, false, false)]
#[case::reconnect(true, false, false)]
#[case::reconnect_then_expire(true, true, false)]
#[case::interrupted_cleanup_then_reconnect(true, false, true)]
#[case::interrupted_expired_cleanup_then_reconnect(true, true, true)]
#[tokio::test]
async fn an_unknown_refresh_result_is_never_replayed_or_reported_revoked(
	#[case] reconnect: bool,
	#[case] expire: bool,
	#[case] interrupt_cleanup: bool,
) {
	let fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::Ambiguous,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	for _ in 0..2 {
		assert!(matches!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.bearer(outside, &owner(), &pin)
				.await)
			.await,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
	}
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	if reconnect {
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap();
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.bearer(outside, &owner(), &pin)
				.await)
			.await
			.unwrap()
			.expose_secret(),
			"access-1"
		);
	}
	if expire {
		set_row(&fixture, |row| row.refresh_expires_at = Utc::now()).await;
		assert!(matches!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.bearer(outside, &owner(), &pin)
				.await)
			.await,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
	}
	if interrupt_cleanup {
		// Every version was durably destroyed, but resource deletion fails
		// and the independent metadata transaction rolls back. Reconnecting
		// must not overwrite the remaining evidence: its missing old pin.
		fixture.store.1.lock().unwrap().delete = true;
		let row = only_row(&fixture).await;
		assert!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.disconnect(outside, &owner(), row.revision, "alice")
				.await)
			.await
			.is_err()
		);
		assert!(fixture.store.plaintexts().is_empty());
		fixture.store.1.lock().unwrap().delete = false;
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap();
	}
	let row = only_row(&fixture).await;
	assert!(
		!crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), row.revision, "alice")
			.await)
		.await
		.unwrap()
		.revoked
	);
	assert!(fixture.store.plaintexts().is_empty());
}

/// A matching durable receipt cannot erase evidence of an older unknown grant
/// after disconnect has destroyed both that grant's intent and the current pin.
#[rstest::rstest]
#[case::status(true)]
#[case::bearer(false)]
#[tokio::test]
async fn recovery_after_partial_disconnect_keeps_revocation_unconfirmed(
	#[case] recover_with_status: bool,
) {
	let mut fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::Ambiguous,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	connect(&fixture, Some("oaiapp_1"), None).await.unwrap();

	// The next upstream refresh returns normally, but its independently durable
	// intent and replacement outlive the failed connection metadata commit.
	fixture.authorization = Arc::new(FakeAuthorization::default());
	fixture.service.authorization = fixture.authorization.clone();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let before = only_row(&fixture).await;
	fixture.repo.0.lock().await.failing_commits = COMMIT_ATTEMPTS;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Internal(_))
	));
	// The older unknown intent, the marker the reconnection kept for it, the
	// reconnected pin, and the newer intent with its replacement.
	assert_eq!(fixture.store.plaintexts().len(), 5);

	// Pin-first cleanup destroys the reconnected pin and both records of the
	// older unknown grant, then fails with the matching newer intent/receipt still present.
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.destroy = true;
		faults.passing_destroys = 3;
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), before.revision, "alice")
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	let retained = fixture.store.plaintexts();
	assert_eq!(retained.len(), 2);
	assert_eq!(
		only_row(&fixture).await.pinned_version,
		before.pinned_version
	);
	fixture.store.1.lock().unwrap().destroy = false;

	let recovered_as_usable = if recover_with_status {
		crate::OutsideTx::test_root(async |outside| fixture.service.status(outside, &owner()).await)
			.await
			.unwrap()
			.unwrap()
			.state == State::Active
	} else {
		match crate::OutsideTx::test_root(async |outside| {
			fixture.service.bearer(outside, &owner(), &pin).await
		})
		.await
		{
			Ok(_) => true,
			Err(Error::Plan(Failure::NeedsReconnection)) => false,
			Err(error) => panic!("unexpected recovery failure: {error}"),
		}
	};
	assert_eq!(fixture.store.plaintexts(), retained);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	let recovered = only_row(&fixture).await;
	let disconnected = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), recovered.revision, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(
		!disconnected.revoked,
		"recovery must preserve uncertainty from the interrupted disconnect"
	);
	assert!(!recovered_as_usable);
	assert_eq!(recovered.state, State::NeedsReconnection);
	assert_eq!(recovered.pinned_version, before.pinned_version);
	assert!(fixture.store.plaintexts().is_empty());
}

/// `/models` can reject an access token before its recorded expiry; one
/// forced refresh lets the owner list models without reconnecting.
#[tokio::test]
async fn model_lists_refresh_once_after_an_early_rejection() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	*fixture.authorization.models_reject.lock().unwrap() = 1;
	let models = crate::OutsideTx::test_root(async |outside| {
		fixture.service.models(outside, &owner()).await
	})
	.await
	.unwrap();
	assert_eq!(models[0].slug, "gpt-fixture");
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// The row is the only pointer to the Plan Tokens: a failed cleanup keeps it,
/// so a retried disconnect finishes the deletion.
#[tokio::test]
async fn failed_token_cleanup_keeps_the_connection_for_a_retry() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	fixture.store.1.lock().unwrap().delete = true;
	assert!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await)
		.await
		.is_err()
	);
	assert_eq!(only_row(&fixture).await.revision, 2);
	fixture.store.1.lock().unwrap().delete = false;
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(fixture.repo.0.lock().await.rows.is_empty());
	assert_eq!(fixture.store.resources(), 0);
}

/// The grant a reconnection issues while the old one is being revoked is
/// refused and revoked: the disconnect neither deletes it unrevoked nor leaves
/// a connection whose tokens it deleted.
#[rstest::rstest]
#[case::completed(false)]
#[case::interrupted(true)]
#[tokio::test]
async fn a_reconnection_during_a_disconnect_is_refused_and_revoked(#[case] interrupted: bool) {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let authorization = Arc::new(FakeAuthorization::default());
	let other = Fixture {
		repo: fixture.repo.clone(),
		store: fixture.store.clone(),
		service: Service {
			repository: Arc::new(fixture.repo.clone()),
			store: Arc::new(fixture.store.clone()),
			reader: Arc::new(fixture.store.clone()),
			authorization: authorization.clone(),
		},
		authorization: authorization.clone(),
	};
	*fixture.authorization.during_revoke.lock().unwrap() = Some(Box::pin(async move {
		assert!(matches!(
			connect(&other, Some("oaiapp_1"), None).await,
			Err(Error::Conflict(_))
		));
		assert_eq!(other.store.plaintexts().len(), 1);
	}));
	fixture.store.1.lock().unwrap().delete = interrupted;
	let disconnected = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await
	})
	.await;
	assert_eq!(
		authorization.calls.lock().unwrap().revoked,
		vec!["refresh-1"]
	);
	assert!(fixture.store.plaintexts().is_empty());
	if interrupted {
		assert!(matches!(disconnected, Err(Error::Upstream(_))));
		fixture.store.1.lock().unwrap().delete = false;
		// An interrupted disconnect gives the connection up at once.
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap();
		let pin = only_row(&fixture).await.pin();
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.bearer(outside, &owner(), &pin)
				.await)
			.await
			.unwrap()
			.expose_secret(),
			"access-1"
		);
	} else {
		assert!(disconnected.unwrap().revoked);
		assert!(fixture.repo.0.lock().await.rows.is_empty());
	}
}

/// A disconnect that stalls beyond its lease touches nothing of the grant that
/// a reconnection stores meanwhile: neither its tokens nor its record that the
/// earlier grant was never confirmed as revoked.
#[rstest::rstest]
#[case::listing(0)]
#[case::revoking(1)]
#[case::deleting(2)]
#[tokio::test]
async fn an_expired_disconnect_leaves_a_later_grant_alone(#[case] stalled: usize) {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let authorization = Arc::new(FakeAuthorization::default());
	let other = Fixture {
		repo: fixture.repo.clone(),
		store: fixture.store.clone(),
		service: Service {
			repository: Arc::new(fixture.repo.clone()),
			store: Arc::new(fixture.store.clone()),
			reader: Arc::new(fixture.store.clone()),
			authorization: authorization.clone(),
		},
		authorization: authorization.clone(),
	};
	let later: Arc<StdMutex<Vec<String>>> = Arc::default();
	let stored = later.clone();
	let reconnection: futures_util::future::BoxFuture<'static, ()> = Box::pin(async move {
		other.repo.0.lock().await.expire_claims();
		connect(&other, Some("oaiapp_1"), None).await.unwrap();
		*stored.lock().unwrap() = other.store.plaintexts();
	});
	match stalled {
		0 => fixture.store.1.lock().unwrap().during_versions = Some(reconnection),
		1 => *fixture.authorization.during_revoke.lock().unwrap() = Some(reconnection),
		_ => fixture.store.1.lock().unwrap().during_destroy = Some(reconnection),
	}

	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), 2, "alice")
			.await)
		.await,
		Err(Error::Conflict(_))
	));
	// Only the grant it was asked to end was ever revoked.
	assert!(
		fixture.authorization.calls.lock().unwrap().revoked.len() <= 1,
		"the later grant was revoked"
	);
	assert!(authorization.calls.lock().unwrap().revoked.is_empty());
	let kept = fixture.store.plaintexts();
	assert_eq!(kept, *later.lock().unwrap());
	assert_eq!(
		kept.iter()
			.filter(|value| value.contains("revocation_unconfirmed"))
			.count(),
		1
	);
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &row.pin()).await
	})
	.await
	.unwrap();
	let ended = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), row.revision, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(!ended.revoked);
}

/// A call that read the connection just before another worker's refresh
/// committed serves the refreshed connection: it neither fails for good nor
/// marks the renewed grant.
#[rstest::rstest]
#[case::before_its_own_claim(false)]
#[case::while_reading_the_replaced_version(true)]
#[tokio::test]
async fn a_refresh_finished_by_another_worker_serves_this_call(#[case] replaced: bool) {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let row = only_row(&fixture).await;
	if replaced {
		crate::OutsideTx::test_root(async |outside| {
			fixture
				.store
				.add_version(
					outside,
					TENANT,
					&row.secret_resource,
					&Tokens::seal(&issued("access-2", "refresh-2", None)),
				)
				.await
		})
		.await
		.unwrap();
		fixture.store.1.lock().unwrap().read = Some((row.pinned_version.clone().unwrap(), true));
		fixture.repo.0.lock().await.after_snapshot = Some(|row| {
			row.pinned_version = Some(format!("{}/versions/2", row.secret_resource));
		});
	} else {
		set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
		fixture.repo.0.lock().await.after_snapshot =
			Some(|row| row.access_expires_at = Utc::now() + Duration::hours(1));
	}
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &row.pin())
			.await)
		.await
		.unwrap()
		.expose_secret(),
		if replaced { "access-2" } else { "access-1" }
	);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
	assert_eq!(only_row(&fixture).await.state, State::Active);
}

/// A connection whose refresh another call has sent and OpenAI has not answered.
async fn refreshing(
	access_left: Duration,
	refresh: RefreshMode,
) -> (Arc<Fixture>, Pin, Arc<Gate>, Called<String>) {
	let gate = Arc::new(Gate::default());
	let (fixture, pin) = expiring(FakeAuthorization {
		gate: Some(gate.clone()),
		refresh,
		..FakeAuthorization::default()
	})
	.await;
	set_row(&fixture, |row| {
		row.access_expires_at = Utc::now() + access_left;
	})
	.await;
	let fixture = Arc::new(fixture);
	let leader = spawn_bearer(&fixture, &pin);
	gate.arrived.notified().await;
	(fixture, pin, gate, leader)
}
type Called<T> = tokio::task::JoinHandle<Result<T>>;
fn spawn_bearer(fixture: &Arc<Fixture>, pin: &Pin) -> Called<String> {
	let (fixture, pin) = (fixture.clone(), pin.clone());
	tokio::spawn(async move { bearer(&fixture, &pin).await })
}

/// While one call refreshes ahead of the expiry, the token it replaces still
/// serves every other call.
#[tokio::test(start_paused = true)]
async fn a_token_that_still_works_serves_calls_during_its_refresh() {
	let (fixture, pin, gate, leader) = refreshing(Duration::seconds(60), RefreshMode::Ok).await;
	let asked = tokio::time::Instant::now();
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-1");
	assert_eq!(asked.elapsed(), std::time::Duration::ZERO);
	gate.answer.notify_one();
	assert_eq!(leader.await.unwrap().unwrap(), "access-r1");
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// Calls that need the new token wait for the one refresh that is under way,
/// also a call whose token OpenAI has just rejected.
#[rstest::rstest]
#[case::expired(Duration::zero(), false)]
#[case::about_to_expire(Duration::seconds(10), false)]
#[case::rejected(Duration::seconds(60), true)]
#[tokio::test(start_paused = true)]
async fn concurrent_calls_share_the_refresh_under_way(
	#[case] access_left: Duration,
	#[case] rejected: bool,
) {
	let (fixture, pin, gate, leader) = refreshing(access_left, RefreshMode::Ok).await;
	let followers: Vec<Called<()>> = (0..28)
		.map(|_| {
			let (fixture, pin) = (fixture.clone(), pin.clone());
			tokio::spawn(async move {
				if rejected {
					let renewed = crate::OutsideTx::test_root(async |outside| {
						fixture
							.service
							.refresh_rejected(outside, &owner(), &pin)
							.await
					})
					.await?;
					assert!(renewed);
				}
				assert_eq!(bearer(&fixture, &pin).await?, "access-r1");
				Ok(())
			})
		})
		.collect();
	// Longer than a conflict's reloads would last.
	tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	gate.answer.notify_one();
	assert_eq!(leader.await.unwrap().unwrap(), "access-r1");
	for follower in followers {
		follower.await.unwrap().unwrap();
	}
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// The refresh under way may delete the version a call is about to read.
#[tokio::test(start_paused = true)]
async fn a_version_replaced_during_a_refresh_is_read_again() {
	let (fixture, pin, gate, leader) = refreshing(Duration::seconds(60), RefreshMode::Ok).await;
	let row = only_row(&fixture).await;
	fixture.store.1.lock().unwrap().read = Some((row.pinned_version.unwrap(), true));
	let follower = spawn_bearer(&fixture, &pin);
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	gate.answer.notify_one();
	leader.await.unwrap().unwrap();
	assert_eq!(follower.await.unwrap().unwrap(), "access-r1");
	assert_eq!(only_row(&fixture).await.state, State::Active);
}

/// A waiting call learns the end of the grant, and one whose refresh never
/// finishes gives up before the claim's lease does.
#[rstest::rstest]
#[case::terminal(true)]
#[case::stuck(false)]
#[tokio::test(start_paused = true)]
async fn waiting_for_a_refresh_ends_with_it_or_at_its_limit(#[case] answered: bool) {
	let (fixture, pin, gate, _leader) = refreshing(Duration::zero(), RefreshMode::Terminal).await;
	let asked = tokio::time::Instant::now();
	let follower = spawn_bearer(&fixture, &pin);
	if answered {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		gate.answer.notify_one();
		assert!(matches!(
			follower.await.unwrap(),
			Err(Error::Plan(
				Failure::NeedsReconnection | Failure::NotConnected
			))
		));
	} else {
		assert!(matches!(follower.await.unwrap(), Err(Error::Upstream(_))));
		let waited = asked.elapsed().as_secs();
		assert!((15..=25).contains(&waited), "waited {waited} s");
	}
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// A callback is bound to the attempt whose `state` it returns; another
/// attempt's callback, even a denial, is refused before any exchange.
#[tokio::test]
async fn callbacks_from_another_attempt_are_refused() {
	let fixture = fixture(FakeAuthorization::default());
	let verifier = SecretString::from("verifier-1".to_owned());
	for result in [
		CallbackResult::Denied,
		CallbackResult::Code {
			code: "code-1".into(),
			client_id: Some("oaiapp_1".into()),
		},
	] {
		let outcome = crate::OutsideTx::test_root(async |outside| {
			fixture
				.service
				.complete(
					outside,
					&owner(),
					Pending {
						scope: owner(),
						state: "state-2",
						verifier: &verifier,
						nonce: "nonce-1",
						redirect_uri: "http://127.0.0.1:43123/auth/callback",
						saved_client: None,
					},
					&Callback {
						state: "state-1".into(),
						result,
					},
					"alice",
				)
				.await
		})
		.await;
		assert!(matches!(outcome, Err(Error::Invalid(_))), "{outcome:?}");
	}
	assert_eq!(fixture.authorization.calls.lock().unwrap().exchanges, 0);
	assert_eq!(fixture.store.resources(), 0);
}

/// A reconnect that completes while an unusable rotation is abandoned keeps
/// its fresh grant: only the state whose token was spent is discarded.
#[tokio::test]
async fn abandoning_a_rotation_preserves_a_concurrent_reconnect() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.add_version = true;
		faults.passing_versions = 1;
	}
	*fixture
		.authorization
		.reconnect_during_revoke
		.lock()
		.unwrap() = Some(fixture.repo.clone());
	assert!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await
		.is_err()
	);
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	assert_eq!(row.revision, 3);
	assert!(row.pinned_version.unwrap().ends_with("/versions/99"));
}

/// The connection row is written before any token, so tokens a first
/// connection could not pin stay reachable: a disconnect deletes them.
#[rstest::rstest]
#[case::store_write(true, 0)]
#[case::metadata_commit(false, 1)]
#[tokio::test]
async fn failed_first_connections_leave_a_row_that_finds_their_tokens(
	#[case] store_fails: bool,
	#[case] failing_commits: usize,
) {
	let fixture = fixture(FakeAuthorization::default());
	fixture.store.1.lock().unwrap().add_version = store_fails;
	fixture.store.1.lock().unwrap().destroy = true;
	{
		// The registration commits; pinning the tokens does not.
		let mut data = fixture.repo.0.lock().await;
		data.passing_commits = 1;
		data.failing_commits = failing_commits;
	}
	assert!(connect(&fixture, None, Some("oaiapp_1")).await.is_err());
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::NeedsReconnection);
	assert!(row.pinned_version.is_none());
	fixture.store.1.lock().unwrap().add_version = false;
	fixture.store.1.lock().unwrap().destroy = false;
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), row.revision, "alice")
			.await
	})
	.await
	.unwrap();
	assert!(fixture.store.plaintexts().is_empty());
	assert_eq!(fixture.store.resources(), 0);
}

/// Discarded tokens that the Store could not destroy keep the connection as
/// it was, so the next call retries the transition instead of losing them.
#[tokio::test]
async fn failed_discards_are_retried_by_the_next_call() {
	let fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::Terminal,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	fixture.store.1.lock().unwrap().destroy = true;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::Active);
	assert!(row.pinned_version.is_some());
	assert_eq!(fixture.store.plaintexts().len(), 2);
	fixture.store.1.lock().unwrap().destroy = false;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	assert_eq!(only_row(&fixture).await.state, State::NeedsReconnection);
	let row = only_row(&fixture).await;
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	assert!(
		!crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), row.revision, "alice")
			.await)
		.await
		.unwrap()
		.revoked
	);
	assert!(fixture.store.plaintexts().is_empty());
}

/// A discard that destroyed the tokens but could not record its transition
/// leaves a pin the Store rejects; the next call records the reconnection
/// instead of failing the same read every time.
#[tokio::test]
async fn discards_lost_after_their_cleanup_are_recorded_by_the_next_call() {
	let fixture = fixture(FakeAuthorization {
		refresh: RefreshMode::Terminal,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	fixture.repo.0.lock().await.failing_commits = 1;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Internal(_))
	));
	fixture.repo.0.lock().await.expire_claims();
	assert_eq!(only_row(&fixture).await.state, State::Active);
	assert!(fixture.store.plaintexts().is_empty());
	for _ in 0..2 {
		assert!(matches!(
			crate::OutsideTx::test_root(async |outside| fixture
				.service
				.bearer(outside, &owner(), &pin)
				.await)
			.await,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
	}
	let row = only_row(&fixture).await;
	assert_eq!(row.state, State::NeedsReconnection);
	assert!(row.pinned_version.is_some());
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// A model list that reports an ineligible plan marks the connection, as an
/// inference rejection does.
#[tokio::test]
async fn ineligible_model_lists_mark_the_connection() {
	let fixture = fixture(FakeAuthorization {
		models_ineligible: true,
		..FakeAuthorization::default()
	});
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.models(outside, &owner())
			.await)
		.await,
		Err(Error::Plan(Failure::Ineligible))
	));
	assert_eq!(only_row(&fixture).await.state, State::Ineligible);
}

/// OpenAI asks for a new sign-in only after a terminal refresh error or a
/// confirmed revocation, so a freshly refreshed token that is rejected again
/// is unavailability, not a reason to reconnect.
#[tokio::test]
async fn rejected_refreshed_tokens_are_unavailability() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	*fixture.authorization.models_reject.lock().unwrap() = 2;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.models(outside, &owner())
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	assert_eq!(only_row(&fixture).await.state, State::Active);
}

/// A forced refresh waits for OpenAI's `earliest_refresh_at` instead of
/// risking a refused refresh that would end the grant.
#[tokio::test]
async fn forced_refreshes_wait_for_the_earliest_refresh_time() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| {
		row.earliest_refresh_at = Some(Utc::now() + Duration::seconds(60));
	})
	.await;
	let pin = only_row(&fixture).await.pin();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.refresh_rejected(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Upstream(_))
	));
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 0);
	set_row(&fixture, |row| row.earliest_refresh_at = Some(Utc::now())).await;
	assert!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.refresh_rejected(outside, &owner(), &pin)
			.await)
		.await
		.unwrap()
	);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
}

/// An interrupted rotation's unpinned receipt must not overwrite a reconnect.
/// Its grant remains reachable for revocation through later refresh cleanup.
#[tokio::test]
async fn a_stale_rotation_receipt_never_replaces_a_reconnected_grant() {
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	let pin = only_row(&fixture).await.pin();
	fixture.repo.0.lock().await.failing_commits = COMMIT_ATTEMPTS;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await,
		Err(Error::Internal(_))
	));
	connect(&fixture, Some("oaiapp_1"), None).await.unwrap();
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.bearer(outside, &owner(), &pin)
			.await)
		.await
		.unwrap()
		.expose_secret(),
		"access-1"
	);
	assert_eq!(fixture.authorization.calls.lock().unwrap().refreshes, 1);
	assert_eq!(only_row(&fixture).await.revision, 3);
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	crate::OutsideTx::test_root(async |outside| {
		fixture.service.bearer(outside, &owner(), &pin).await
	})
	.await
	.unwrap();
	let row = only_row(&fixture).await;
	assert!(
		crate::OutsideTx::test_root(async |outside| fixture
			.service
			.disconnect(outside, &owner(), row.revision, "alice")
			.await)
		.await
		.unwrap()
		.revoked
	);
	assert!(
		fixture
			.authorization
			.calls
			.lock()
			.unwrap()
			.revoked
			.contains(&"refresh-r1".into())
	);
	assert!(fixture.store.plaintexts().is_empty());
}

#[tokio::test]
async fn plan_access_rechecks_workspace_generation_account_and_source_on_every_use() {
	use crate::provider_access::{Context, PlanAccess, ProviderAccess as _, Source};
	let fixture = fixture(FakeAuthorization::default());
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let pin = only_row(&fixture).await.pin();
	let authority = aidash_domain::RunAuthority {
		workspace_id: WORKSPACE,
		task_id: Uuid::new_v4().into(),
		run_id: Uuid::new_v4().into(),
		generation: 1.try_into().unwrap(),
	};
	let mut access = PlanAccess {
		service: Arc::new(fixture.service),
		scope: owner(),
		pin,
		authority: Some(authority),
	};
	let mut context = Context {
		tenant_id: TENANT,
		workspace_id: Some(WORKSPACE),
		run: Some(authority),
		..Default::default()
	};
	let source = Source::Plan {
		provider: "chatgpt".into(),
	};
	let endpoint = Provider::Chatgpt.base_url();
	crate::OutsideTx::test_root(async |outside| {
		let token = access
			.resolve(outside, &context, endpoint, &source)
			.await
			.unwrap();
		assert_eq!(token.bearer.expose_secret(), "access-1");
		assert!(
			access
				.check(outside, &context, endpoint, &Source::Keyless)
				.await
				.is_err()
		);
		assert!(
			access
				.check(outside, &context, "https://other.example/v1", &source)
				.await
				.is_err()
		);
		context.workspace_id = Some(Uuid::new_v4().into());
		assert!(matches!(
			access.resolve(outside, &context, endpoint, &source).await,
			Err(Error::Plan(Failure::PersonalTenantOnly))
		));
		context.workspace_id = Some(WORKSPACE);
		context.tenant_id = Uuid::new_v4().into();
		assert!(matches!(
			access.resolve(outside, &context, endpoint, &source).await,
			Err(Error::Plan(Failure::PersonalTenantOnly))
		));
		context.tenant_id = TENANT;
		context.data_protection.forbid_plan_connections = true;
		assert!(
			access
				.check(outside, &context, endpoint, &source)
				.await
				.is_err()
		);
		context.data_protection.forbid_plan_connections = false;
		access.pin.account = "other".into();
		assert!(
			access
				.check(outside, &context, endpoint, &source)
				.await
				.is_err()
		);
		access.pin.account = fixture
			.repo
			.0
			.lock()
			.await
			.owned(&owner(), Provider::Chatgpt)
			.unwrap()
			.account;
		access.authority.as_mut().unwrap().generation = 2.try_into().unwrap();
		context.run = access.authority;
		assert!(
			access
				.resolve(outside, &context, endpoint, &source)
				.await
				.is_err()
		);
	})
	.await;
}

#[tokio::test]
async fn plan_callback_cannot_connect_a_different_personal_tenant() {
	let fixture = fixture(FakeAuthorization::default());
	let mut tenant = personal();
	tenant.id = Uuid::new_v4().into();
	let other = Scope::of(&tenant, IDENTITY.into()).unwrap();
	let verifier = SecretString::from("verifier-1");
	let pending = Pending {
		scope: owner(),
		state: "state-1",
		verifier: &verifier,
		nonce: "nonce-1",
		redirect_uri: "http://127.0.0.1:43123/auth/callback",
		saved_client: None,
	};
	let outcome = crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.complete(
				outside,
				&other,
				pending,
				&callback(Some("oaiapp_1")),
				"alice",
			)
			.await
	})
	.await;
	assert!(matches!(outcome, Err(Error::Invalid(_))));
	assert_eq!(fixture.authorization.calls.lock().unwrap().exchanges, 0);
}
