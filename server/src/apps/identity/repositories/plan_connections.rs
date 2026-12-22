//! Native Plan Connection persistence (#159, ADR 0007, ADR 0234).
//!
//! Every repository method runs inside a short `Pool::scoped` or
//! `Pool::scoped_with` transaction that commits or rolls back before
//! returning. Cross-worker OIDC refresh serialization uses a durable row in
//! `plan_connection_refresh_claims` carrying a monotonic fencing generation,
//! owner token, database-clock lease expiry, dispatch phase, and intent
//! version; no transaction or advisory lock ever spans a Secret Store or OIDC
//! HTTP call. Events carry metadata only.
use super::super::models::{
	DashboardIdentity, DashboardMapping, database_time,
	plan_connections::{
		PlanAuthorization, PlanConnection as Record, PlanConnectionRefreshClaim as ClaimRecord,
		RunPlanConnection as RunPin,
	},
};
use super::super::services::plan_connections::loopback;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::database::native::Transaction;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Error, OutsideTx, Result,
	plan_connections::{
		self as plans, ClaimOutcome, CommitRefreshOutcome, Ending, Owner, REFRESH_LEASE_SECONDS,
		RefreshClaim, RefreshClaimState, Repository, Snapshot, StateUpdate,
	},
};
use aidash_domain::plan_connections::{self as domain, MappedIdentity, Pin, PlanConnection};
use aidash_domain::provider_credentials::Provider;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, IntoIden, IntoValue, OnConflict, PostgresQueryBuilder,
	Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};
use uuid::Uuid;

/// Distinct from every other advisory lock namespace in the server.
const OWNER_LOCK: i64 = 159_001;
const CLAIM_IDLE: &str = "idle";
const CLAIM_CLAIMED: &str = "claimed";
const CLAIM_DISPATCHED: &str = "dispatched";
const CLAIM_UNCERTAIN: &str = "uncertain";
const CLAIM_ENDING: &str = "ending";

#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
	pub node: String,
}

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	crate::Error::from(error.into()).into()
}
pub(crate) fn contract(row: Record) -> Result<PlanConnection> {
	Ok(serde_json::from_value(serde_json::to_value(row)?)?)
}
fn record(value: &PlanConnection) -> Result<Record> {
	Ok(serde_json::from_value(serde_json::to_value(value)?)?)
}

fn validate_owner(owner: &Owner) -> Result<TenancyScope> {
	let scope = TenancyScope::tenant(&owner.tenant)?;
	if owner.subject.is_empty() || owner.subject.len() > 256 {
		return Err(Error::Invalid("invalid Plan Connection owner".into()));
	}
	Ok(scope)
}

async fn run_scoped<T>(
	pool: &crate::database::native::Pool,
	outside: Option<&mut OutsideTx>,
	scope: &TenancyScope,
	work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T>,
) -> Result<T> {
	let inner_error: Mutex<Option<Error>> = Mutex::new(None);
	let result = match outside {
		Some(outside) => {
			pool.scoped_with(outside, scope, async |tx| match work(tx).await {
				Ok(value) => Ok(value),
				Err(error) => {
					*inner_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
					// Force rollback while preserving the exact inner error outside.
					Err(crate::Error::Forbidden)
				}
			})
			.await
		}
		None => {
			pool.scoped(scope, async |tx| match work(tx).await {
				Ok(value) => Ok(value),
				Err(error) => {
					*inner_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
					// Force rollback while preserving the exact inner error outside.
					Err(crate::Error::Forbidden)
				}
			})
			.await
		}
	};
	match result {
		Ok(value) => Ok(value),
		Err(error) => {
			if let Some(inner) = inner_error
				.into_inner()
				.unwrap_or_else(PoisonError::into_inner)
			{
				Err(inner)
			} else {
				Err(error.into())
			}
		}
	}
}

/// Locks one owner's Plan Connections for the rest of `tx`.
pub(crate) async fn lock_owner(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> crate::Result<()> {
	let key = serde_json::json!([tenant, subject]).to_string();
	lock_order::advisory_xact(
		tx,
		LockResource::AdvisoryPlanConnection,
		LockKey::Text(key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(key).into(), Expr::value(OWNER_LOCK).into()],
		)],
	)
	.await
}

/// External Identities that hold an enabled Mapping to `subject`, each marked
/// when disabled. A Plan Connection serves calls only while the identity that
/// connected it is the only one not disabled.
pub(crate) async fn mapped_identities(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> crate::Result<Vec<MappedIdentity>> {
	let mut identities: Vec<Uuid> = DashboardMapping::objects()
		.filter(DashboardMapping::field_tenant().eq(tenant))
		.filter(DashboardMapping::field_subject().eq(subject))
		.filter(DashboardMapping::field_enabled().eq(true))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.into_iter()
		.map(|mapping| mapping.identity_id)
		.collect();
	identities.sort_unstable();
	identities.dedup();
	let mut mapped = Vec::with_capacity(identities.len());
	for id in identities {
		// A Mapping always names an existing identity; a missing one counts as
		// disabled, so it never serves or connects anything.
		let disabled = DashboardIdentity::objects()
			.filter(DashboardIdentity::field_id().eq(id))
			.all_with_executor(tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.is_none_or(|row| row.disabled_at.is_some());
		mapped.push(MappedIdentity { id, disabled });
	}
	Ok(mapped)
}

/// The Plan Connection `subject` holds for `provider`, read in the caller's
/// transaction.
pub(crate) async fn held(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	provider: Provider,
) -> crate::Result<Option<PlanConnection>> {
	let row = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_subject().eq(subject))
		.filter(Record::field_provider().eq(provider.id()))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop();
	row.map(contract).transpose().map_err(crate::Error::from)
}

async fn held_for_update(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	provider: Provider,
) -> Result<Option<PlanConnection>> {
	let row = lock_order::queries::query_all_models::<Record>(
		tx,
		LockResource::PlanConnections,
		Vec::new(),
		LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Record::table_name())
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("subject").eq(subject))
			.and_where(Expr::col("provider").eq(provider.id()))
			.to_owned(),
		Some("id"),
	)
	.await?
	.pop();
	row.map(contract).transpose()
}

async fn append_event(
	tx: &mut dyn TransactionExecutor,
	value: &PlanConnection,
	event: &str,
	actor: &str,
) -> Result<()> {
	// No thread stream includes these events; owners read the state
	// through their own connection's endpoint. Never tokens or the client.
	crate::apps::execution::models::event_records::append(
		tx,
		None,
		event,
		json!({
			"tenant": value.tenant,
			"subject": value.subject,
			"id": value.id,
			"provider": value.provider,
			"state": value.state,
			"revision": value.revision,
			"actor": actor,
		}),
	)
	.await?;
	Ok(())
}

fn next_generation(current: i64) -> Result<i64> {
	current
		.checked_add(1)
		.ok_or_else(|| Error::Internal("Plan Connection fencing generation exhausted".into()))
}

fn claim_state_from_row(row: ClaimRecord) -> Result<RefreshClaimState> {
	let invalid = || Error::Internal("corrupt Plan Connection refresh claim state".into());
	match row.state.as_str() {
		CLAIM_IDLE => Ok(RefreshClaimState::Idle {
			generation: row.generation,
		}),
		CLAIM_CLAIMED => Ok(RefreshClaimState::Claimed {
			claim: RefreshClaim {
				connection: row.plan_connection_id,
				owner: row.owner_token.ok_or_else(invalid)?,
				generation: row.generation,
				base_revision: row.base_revision.ok_or_else(invalid)?,
			},
			lease_until: row.lease_until.ok_or_else(invalid)?,
		}),
		CLAIM_DISPATCHED => Ok(RefreshClaimState::Dispatched {
			claim: RefreshClaim {
				connection: row.plan_connection_id,
				owner: row.owner_token.ok_or_else(invalid)?,
				generation: row.generation,
				base_revision: row.base_revision.ok_or_else(invalid)?,
			},
			lease_until: row.lease_until.ok_or_else(invalid)?,
			intent_version: row.intent_version.ok_or_else(invalid)?,
		}),
		CLAIM_UNCERTAIN => Ok(RefreshClaimState::Uncertain {
			generation: row.generation,
			base_revision: row.base_revision.ok_or_else(invalid)?,
			intent_version: row.intent_version,
		}),
		CLAIM_ENDING => Ok(RefreshClaimState::Ending {
			claim: RefreshClaim {
				connection: row.plan_connection_id,
				owner: row.owner_token.ok_or_else(invalid)?,
				generation: row.generation,
				base_revision: row.base_revision.ok_or_else(invalid)?,
			},
			lease_until: row.lease_until.ok_or_else(invalid)?,
			intent_version: row.intent_version,
		}),
		_ => Err(invalid()),
	}
}

async fn read_claim(
	tx: &mut dyn TransactionExecutor,
	connection: Uuid,
) -> Result<Option<ClaimRecord>> {
	Ok(ClaimRecord::objects()
		.filter(ClaimRecord::field_plan_connection_id().eq(connection))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop())
}

/// Locks the refresh claim of `row`, creating it when missing, and returns it
/// with the database time read after the lock was granted: a lease that ran out
/// while this transaction waited for the row is expired, not live.
async fn ensure_claim_for_update(
	tx: &mut dyn TransactionExecutor,
	row: &PlanConnection,
) -> Result<(ClaimRecord, DateTime<Utc>)> {
	let created_at = database_time(tx).await?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new(ClaimRecord::table_name()))
		.columns(
			[
				"plan_connection_id",
				"tenant",
				"subject",
				"provider",
				"state",
				"generation",
				"updated_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(row.id),
			IntoValue::into_value(row.tenant.as_str()),
			IntoValue::into_value(row.subject.as_str()),
			IntoValue::into_value(row.provider.id()),
			IntoValue::into_value(CLAIM_IDLE),
			IntoValue::into_value(1_i64),
			IntoValue::into_value(created_at),
		])
		.on_conflict(
			OnConflict::column(Alias::new("plan_connection_id"))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?;
	let claim = lock_order::queries::query_optional_model::<ClaimRecord>(
		tx,
		LockResource::PlanConnectionRefreshClaims,
		vec![LockKey::Uuid(row.id)],
		LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(ClaimRecord::table_name())
			.and_where(Expr::col("plan_connection_id").eq(Expr::value(row.id)))
			.to_owned(),
	)
	.await?
	.ok_or_else(|| Error::Internal("Plan Connection refresh claim row missing".into()))?;
	Ok((claim, database_time(tx).await?))
}

async fn save_claim(tx: &mut dyn TransactionExecutor, claim: &ClaimRecord) -> Result<()> {
	ClaimRecord::objects()
		.save_with_executor(tx, claim)
		.await
		.map_err(framework)
}

fn set_claim_idle(claim: &mut ClaimRecord, generation: i64, now: DateTime<Utc>) {
	claim.state = CLAIM_IDLE.to_owned();
	claim.generation = generation;
	claim.owner_token = None;
	claim.lease_until = None;
	claim.base_revision = None;
	claim.intent_version = None;
	claim.updated_at = now;
}

fn set_claim_uncertain(
	claim: &mut ClaimRecord,
	generation: i64,
	base_revision: i64,
	intent_version: Option<String>,
	now: DateTime<Utc>,
) {
	claim.state = CLAIM_UNCERTAIN.to_owned();
	claim.generation = generation;
	claim.owner_token = None;
	claim.lease_until = None;
	claim.base_revision = Some(base_revision);
	claim.intent_version = intent_version;
	claim.updated_at = now;
}

/// Whether an unexpired lease of any phase holds the claim at `now`.
fn claim_leased(claim: &ClaimRecord, now: DateTime<Utc>) -> bool {
	matches!(
		claim.state.as_str(),
		CLAIM_CLAIMED | CLAIM_DISPATCHED | CLAIM_ENDING
	) && claim.lease_until.is_some_and(|until| until > now)
}

fn ending_matches(claim: &ClaimRecord, expected: RefreshClaim) -> bool {
	claim.state == CLAIM_ENDING
		&& claim.owner_token == Some(expected.owner)
		&& claim.generation == expected.generation
		&& claim.base_revision == Some(expected.base_revision)
}

/// Takes the claim of `row` for ending the connection, whoever held it: a
/// refresh still in flight can no longer commit, and no reconnection commits
/// while the lease lasts. An ending already under way is joined, so a retried
/// or concurrent disconnect never waits for the earlier one's lease. An expired
/// one is not: a reconnection that saw it expire counts on its generation.
async fn take_ending(tx: &mut dyn TransactionExecutor, row: PlanConnection) -> Result<Ending> {
	let (mut claim, now) = ensure_claim_for_update(tx, &row).await?;
	let joined = claim.state == CLAIM_ENDING
		&& claim_leased(&claim, now)
		&& claim.base_revision == Some(row.revision);
	let (owner, generation) = match claim.owner_token.filter(|_| joined) {
		Some(owner) => (owner, claim.generation),
		None => (Uuid::new_v4(), next_generation(claim.generation)?),
	};
	claim.state = CLAIM_ENDING.to_owned();
	claim.owner_token = Some(owner);
	claim.generation = generation;
	claim.base_revision = Some(row.revision);
	claim.lease_until = Some(now + Duration::seconds(REFRESH_LEASE_SECONDS));
	claim.updated_at = now;
	save_claim(tx, &claim).await?;
	Ok(Ending {
		claim: RefreshClaim {
			connection: row.id,
			owner,
			generation,
			base_revision: row.revision,
		},
		row,
	})
}

fn claim_matches_owned(row: &ClaimRecord, expected: RefreshClaim) -> bool {
	(row.state == CLAIM_CLAIMED || row.state == CLAIM_DISPATCHED)
		&& row.owner_token == Some(expected.owner)
		&& row.generation == expected.generation
		&& row.base_revision == Some(expected.base_revision)
}

const SHARED_HOLDER: &str = "the subject holds a Plan Connection; it must be disconnected \
	before another Mapping is made to it";

/// Whether `error` is [`refuse_shared_holder`]'s refusal.
pub(crate) fn refused_shared_holder(error: &crate::Error) -> bool {
	matches!(error, crate::Error::Conflict(message) if message == SHARED_HOLDER)
}

/// A second Mapping to a subject that holds a Plan Connection is refused
/// until the connection is disconnected (ADR 0007): otherwise another person
/// could spend the owner's plan. Every path that creates or re-enables a
/// Mapping calls this in its transaction. It takes the owner's lock, which a
/// connection's registration also holds, so a connection registered
/// concurrently is either seen here or sees this Mapping.
pub(crate) async fn refuse_shared_holder(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> crate::Result<()> {
	lock_owner(tx, tenant, subject).await?;
	if held(tx, tenant, subject, Provider::Chatgpt)
		.await?
		.is_some()
	{
		return Err(crate::Error::Conflict(SHARED_HOLDER.into()));
	}
	Ok(())
}

impl NativeRepository {
	async fn read_snapshot_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
	) -> Result<Snapshot> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, outside, &scope, async |tx| {
			let db_now = database_time(tx.as_mut()).await?;
			let row = held(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?;
			let mapped = mapped_identities(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let claim = match &row {
				Some(row) => read_claim(tx.as_mut(), row.id)
					.await?
					.map(claim_state_from_row)
					.transpose()?,
				None => None,
			};
			Ok(Snapshot {
				row,
				mapped,
				claim,
				db_now,
			})
		})
		.await
	}

	async fn owner_of_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		id: Uuid,
	) -> Result<Option<Owner>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::PlanConnectionOwner);
		run_scoped(&self.pool, outside, &scope, async |tx| {
			let row = Record::objects()
				.filter(Record::field_id().eq(id))
				.all_with_executor(tx.as_mut())
				.await
				.map_err(framework)?
				.pop();
			Ok(row.map(|row| Owner {
				tenant: row.tenant,
				subject: row.subject,
			}))
		})
		.await
	}

	async fn save_state_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		if value.tenant != owner.tenant || value.subject != owner.subject {
			return Err(Error::Forbidden);
		}
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if current.id != value.id || current.revision != expected_revision {
				return Ok(false);
			}
			Record::objects()
				.save_with_executor(tx.as_mut(), &record(value)?)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			Ok(true)
		})
		.await
	}

	async fn acquire_refresh_claim_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		pin: Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let row = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			.filter(|row| row.holds(pin))
			.ok_or(Error::Plan(domain::Failure::NotConnected))?;
			if row.revision != expected_revision {
				return Ok(ClaimOutcome::Moved);
			}
			if row.state != domain::State::Active {
				let failure = if row.state == domain::State::Ineligible {
					domain::Failure::Ineligible
				} else {
					domain::Failure::NeedsReconnection
				};
				return Err(Error::Plan(failure));
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &row).await?;
			match claim.state.as_str() {
				CLAIM_IDLE => {
					let generation = next_generation(claim.generation)?;
					let token = Uuid::new_v4();
					let lease_until = now + lease;
					claim.state = CLAIM_CLAIMED.to_owned();
					claim.generation = generation;
					claim.owner_token = Some(token);
					claim.lease_until = Some(lease_until);
					claim.base_revision = Some(row.revision);
					claim.intent_version = None;
					claim.updated_at = now;
					save_claim(tx.as_mut(), &claim).await?;
					Ok(ClaimOutcome::Acquired(RefreshClaim {
						connection: row.id,
						owner: token,
						generation,
						base_revision: row.revision,
					}))
				}
				CLAIM_CLAIMED | CLAIM_DISPATCHED | CLAIM_ENDING if claim_leased(&claim, now) => {
					Ok(ClaimOutcome::Busy)
				}
				CLAIM_CLAIMED | CLAIM_DISPATCHED | CLAIM_ENDING => {
					// Never silently re-authorize a second refresh on an expired
					// claim. Advance the fencing generation and enter `uncertain`.
					let generation = next_generation(claim.generation)?;
					let base_revision = claim.base_revision.unwrap_or(row.revision);
					let intent_version = claim.intent_version.clone();
					set_claim_uncertain(
						&mut claim,
						generation,
						base_revision,
						intent_version.clone(),
						now,
					);
					save_claim(tx.as_mut(), &claim).await?;
					Ok(ClaimOutcome::Uncertain {
						generation,
						base_revision,
						intent_version,
					})
				}
				CLAIM_UNCERTAIN => Ok(ClaimOutcome::Uncertain {
					generation: claim.generation,
					base_revision: claim.base_revision.unwrap_or(row.revision),
					intent_version: claim.intent_version,
				}),
				_ => Err(Error::Internal(
					"corrupt Plan Connection refresh claim state".into(),
				)),
			}
		})
		.await
	}

	async fn mark_refresh_dispatched_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(row) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if row.id != expected.connection
				|| row.revision != expected.base_revision
				|| row.state != domain::State::Active
			{
				return Ok(false);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &row).await?;
			if claim.state != CLAIM_CLAIMED
				|| claim.owner_token != Some(expected.owner)
				|| claim.generation != expected.generation
				|| claim.base_revision != Some(expected.base_revision)
			{
				return Ok(false);
			}
			if claim.lease_until.is_none_or(|until| until <= now) {
				let generation = next_generation(claim.generation)?;
				set_claim_uncertain(&mut claim, generation, expected.base_revision, None, now);
				save_claim(tx.as_mut(), &claim).await?;
				return Ok(false);
			}
			claim.state = CLAIM_DISPATCHED.to_owned();
			claim.intent_version = Some(intent_version.to_owned());
			claim.lease_until = Some(now + lease);
			claim.updated_at = now;
			save_claim(tx.as_mut(), &claim).await?;
			Ok(true)
		})
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn commit_refreshed_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<CommitRefreshOutcome> {
		let scope = validate_owner(owner)?;
		if value.tenant != owner.tenant || value.subject != owner.subject {
			return Err(Error::Forbidden);
		}
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(CommitRefreshOutcome::Stale);
			};
			if current.id != expected.connection
				|| current.id != value.id
				|| current.revision != expected.base_revision
				|| current.state != domain::State::Active
			{
				return Ok(CommitRefreshOutcome::Stale);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			if claim.state != CLAIM_DISPATCHED
				|| claim.owner_token != Some(expected.owner)
				|| claim.generation != expected.generation
				|| claim.base_revision != Some(expected.base_revision)
				|| claim.intent_version.as_deref() != Some(intent_version)
			{
				return Ok(CommitRefreshOutcome::Stale);
			}
			if claim.lease_until.is_none_or(|until| until <= now) {
				let generation = next_generation(claim.generation)?;
				set_claim_uncertain(
					&mut claim,
					generation,
					expected.base_revision,
					Some(intent_version.to_owned()),
					now,
				);
				save_claim(tx.as_mut(), &claim).await?;
				return Ok(CommitRefreshOutcome::Expired);
			}
			let generation = next_generation(claim.generation)?;
			Record::objects()
				.save_with_executor(tx.as_mut(), &record(value)?)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			set_claim_idle(&mut claim, generation, now);
			save_claim(tx.as_mut(), &claim).await?;
			Ok(CommitRefreshOutcome::Committed)
		})
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn commit_recovered_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		if value.tenant != owner.tenant || value.subject != owner.subject {
			return Err(Error::Forbidden);
		}
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if current.id != value.id
				|| current.revision != expected_revision
				|| current.state != domain::State::Active
			{
				return Ok(false);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			if claim.state != CLAIM_IDLE && claim.state != CLAIM_UNCERTAIN {
				return Ok(false);
			}
			if let Some(expected_gen) = expected_generation
				&& claim.generation != expected_gen
			{
				return Ok(false);
			}
			let generation = next_generation(claim.generation)?;
			Record::objects()
				.save_with_executor(tx.as_mut(), &record(value)?)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			set_claim_idle(&mut claim, generation, now);
			save_claim(tx.as_mut(), &claim).await?;
			Ok(true)
		})
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn mark_refresh_uncertain_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected_claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		if let Some(update) = &strand
			&& (update.row.tenant != owner.tenant || update.row.subject != owner.subject)
		{
			return Err(Error::Forbidden);
		}
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if current.revision != expected_revision {
				return Ok(false);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			let base_revision = match expected_claim {
				Some(expected) => {
					if current.id != expected.connection || !claim_matches_owned(&claim, expected) {
						return Ok(false);
					}
					expected.base_revision
				}
				None => {
					if let Some(expected_gen) = expected_generation
						&& claim.generation != expected_gen
					{
						return Ok(false);
					}
					if claim_leased(&claim, now) {
						return Ok(false);
					}
					claim.base_revision.unwrap_or(current.revision)
				}
			};
			let generation = next_generation(claim.generation)?;
			let retained_intent = intent_version.or_else(|| claim.intent_version.clone());
			let next_base = strand
				.as_ref()
				.map_or(base_revision, |update| update.row.revision);
			set_claim_uncertain(&mut claim, generation, next_base, retained_intent, now);
			if let Some(update) = strand {
				if update.row.id != current.id {
					return Ok(false);
				}
				Record::objects()
					.save_with_executor(tx.as_mut(), &record(&update.row)?)
					.await
					.map_err(framework)?;
				append_event(tx.as_mut(), &update.row, update.event, &update.actor).await?;
			}
			save_claim(tx.as_mut(), &claim).await?;
			Ok(true)
		})
		.await
	}

	async fn release_refresh_claim_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if current.id != expected.connection {
				return Ok(false);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			if !claim_matches_owned(&claim, expected)
				|| claim.intent_version != intent_version
				|| claim.lease_until.is_none_or(|until| until <= now)
			{
				return Ok(false);
			}
			let generation = next_generation(claim.generation)?;
			set_claim_idle(&mut claim, generation, now);
			save_claim(tx.as_mut(), &claim).await?;
			Ok(true)
		})
		.await
	}

	async fn release_undispatched_expired_claim_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if current.revision != expected_revision {
				return Ok(false);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			if claim.state != CLAIM_UNCERTAIN
				|| claim.generation != expected_generation
				|| claim.base_revision != Some(expected_revision)
				|| claim.intent_version.is_some()
			{
				return Ok(false);
			}
			let generation = next_generation(claim.generation)?;
			set_claim_idle(&mut claim, generation, now);
			save_claim(tx.as_mut(), &claim).await?;
			Ok(true)
		})
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn finish_discard_scoped(
		&self,
		outside: Option<&mut OutsideTx>,
		owner: &Owner,
		expected_claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		let scope = validate_owner(owner)?;
		if value.tenant != owner.tenant || value.subject != owner.subject {
			return Err(Error::Forbidden);
		}
		run_scoped(&self.pool, outside, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(false);
			};
			if current.id != value.id || current.revision != expected_revision {
				return Ok(false);
			}
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			match expected_claim {
				Some(expected) => {
					if current.id != expected.connection
						|| !claim_matches_owned(&claim, expected)
						|| claim.lease_until.is_none_or(|until| until <= now)
					{
						return Ok(false);
					}
				}
				None => {
					if claim_leased(&claim, now) {
						return Ok(false);
					}
				}
			}
			let generation = next_generation(claim.generation)?;
			Record::objects()
				.save_with_executor(tx.as_mut(), &record(value)?)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			set_claim_idle(&mut claim, generation, now);
			save_claim(tx.as_mut(), &claim).await?;
			Ok(true)
		})
		.await
	}
}

async fn delete_pending_attempts(
	tx: &mut dyn TransactionExecutor,
	owner: &Owner,
	provider: Provider,
) -> Result<HashSet<String>> {
	let (sql, values) = Query::delete()
		.from_table(Alias::new(PlanAuthorization::table_name()))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(owner.tenant.clone())))
		.and_where(Expr::col(Alias::new("subject")).eq(Expr::value(owner.subject.clone())))
		.and_where(Expr::col(Alias::new("provider")).eq(Expr::value(provider.id())))
		.returning(["state_hash"])
		.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?
		.into_iter()
		.map(|row| row.get::<String>("state_hash").map_err(framework))
		.collect()
}

#[async_trait]
impl Repository for NativeRepository {
	async fn read_snapshot(&self, owner: &Owner) -> Result<Snapshot> {
		self.read_snapshot_scoped(None, owner).await
	}
	async fn read_snapshot_with(&self, outside: &mut OutsideTx, owner: &Owner) -> Result<Snapshot> {
		self.read_snapshot_scoped(Some(outside), owner).await
	}

	async fn settled_row(&self, owner: &Owner) -> Result<Option<PlanConnection>> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			held(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await
		})
		.await
	}

	async fn owner_of(&self, id: Uuid) -> Result<Option<Owner>> {
		self.owner_of_scoped(None, id).await
	}
	async fn owner_of_with(&self, outside: &mut OutsideTx, id: Uuid) -> Result<Option<Owner>> {
		self.owner_of_scoped(Some(outside), id).await
	}

	async fn owners(&self, tenant: &str) -> Result<Vec<Owner>> {
		let scope = TenancyScope::tenant(tenant)?;
		run_scoped(&self.pool, None, &scope, async |tx| {
			let rows = Record::objects()
				.filter(Record::field_tenant().eq(tenant))
				.all_with_executor(tx.as_mut())
				.await
				.map_err(framework)?;
			let mut owners: Vec<_> = rows
				.into_iter()
				.map(|row| (row.tenant, row.subject))
				.collect();
			owners.sort();
			owners.dedup();
			Ok(owners
				.into_iter()
				.map(|(tenant, subject)| Owner { tenant, subject })
				.collect())
		})
		.await
	}

	async fn insert_registered(
		&self,
		value: &PlanConnection,
		expected_identity: Uuid,
		reconnecting: bool,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		let owner = Owner {
			tenant: value.tenant.clone(),
			subject: value.subject.clone(),
		};
		let scope = validate_owner(&owner)?;
		run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let mapped = mapped_identities(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			if domain::sole_identity(&mapped) != Some(expected_identity) {
				return Err(Error::Conflict(
					"a subject that more than one External Identity is mapped to cannot hold a Plan Connection"
						.into(),
				));
			}
			if held(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			.is_some()
			{
				return Ok(false);
			}
			if reconnecting {
				return Err(Error::Conflict(
					"the Plan Connection was disconnected while reconnecting".into(),
				));
			}
			Record::objects()
				.insert_with_executor(tx.as_mut(), &record(value)?)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			Ok(true)
		})
		.await
	}

	async fn save_reconnected(
		&self,
		owner: &Owner,
		expected_identity: Uuid,
		expected_revision: i64,
		expected_generation: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<()> {
		let scope = validate_owner(owner)?;
		if value.tenant != owner.tenant || value.subject != owner.subject {
			return Err(Error::Forbidden);
		}
		run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let mapped = mapped_identities(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			if domain::sole_identity(&mapped) != Some(expected_identity) {
				return Err(Error::Conflict(
					"a subject that more than one External Identity is mapped to cannot hold a Plan Connection"
						.into(),
				));
			}
			let current = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			.ok_or_else(|| {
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
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			let ending = claim.state == CLAIM_ENDING && claim_leased(&claim, now);
			let ended = claim.generation != expected_generation
				&& (claim.state == CLAIM_ENDING || claim.state == CLAIM_UNCERTAIN);
			if ending || ended {
				return Err(plans::being_disconnected());
			}
			let generation = next_generation(claim.generation)?;
			Record::objects()
				.save_with_executor(tx.as_mut(), &record(value)?)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			set_claim_idle(&mut claim, generation, now);
			save_claim(tx.as_mut(), &claim).await?;
			Ok(())
		})
		.await
	}

	async fn save_state(
		&self,
		owner: &Owner,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		self.save_state_scoped(None, owner, expected_revision, value, event, actor)
			.await
	}
	async fn save_state_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		self.save_state_scoped(Some(outside), owner, expected_revision, value, event, actor)
			.await
	}

	async fn acquire_refresh_claim(
		&self,
		owner: &Owner,
		pin: Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome> {
		self.acquire_refresh_claim_scoped(None, owner, pin, expected_revision, lease)
			.await
	}
	async fn acquire_refresh_claim_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		pin: Pin,
		expected_revision: i64,
		lease: Duration,
	) -> Result<ClaimOutcome> {
		self.acquire_refresh_claim_scoped(Some(outside), owner, pin, expected_revision, lease)
			.await
	}

	async fn mark_refresh_dispatched(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool> {
		self.mark_refresh_dispatched_scoped(None, owner, claim, intent_version, lease)
			.await
	}
	async fn mark_refresh_dispatched_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		lease: Duration,
	) -> Result<bool> {
		self.mark_refresh_dispatched_scoped(Some(outside), owner, claim, intent_version, lease)
			.await
	}

	async fn commit_refreshed(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: &str,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<CommitRefreshOutcome> {
		self.commit_refreshed_scoped(None, owner, claim, intent_version, value, event, actor)
			.await
	}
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
		self.commit_refreshed_scoped(
			Some(outside),
			owner,
			claim,
			intent_version,
			value,
			event,
			actor,
		)
		.await
	}

	async fn commit_recovered(
		&self,
		owner: &Owner,
		expected_revision: i64,
		expected_generation: Option<i64>,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		self.commit_recovered_scoped(
			None,
			owner,
			expected_revision,
			expected_generation,
			value,
			event,
			actor,
		)
		.await
	}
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
		self.commit_recovered_scoped(
			Some(outside),
			owner,
			expected_revision,
			expected_generation,
			value,
			event,
			actor,
		)
		.await
	}

	async fn mark_refresh_uncertain(
		&self,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		expected_generation: Option<i64>,
		intent_version: Option<String>,
		strand: Option<StateUpdate>,
	) -> Result<bool> {
		self.mark_refresh_uncertain_scoped(
			None,
			owner,
			claim,
			expected_revision,
			expected_generation,
			intent_version,
			strand,
		)
		.await
	}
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
		self.mark_refresh_uncertain_scoped(
			Some(outside),
			owner,
			claim,
			expected_revision,
			expected_generation,
			intent_version,
			strand,
		)
		.await
	}

	async fn release_refresh_claim(
		&self,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool> {
		self.release_refresh_claim_scoped(None, owner, claim, intent_version)
			.await
	}
	async fn release_refresh_claim_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		claim: RefreshClaim,
		intent_version: Option<String>,
	) -> Result<bool> {
		self.release_refresh_claim_scoped(Some(outside), owner, claim, intent_version)
			.await
	}

	async fn release_undispatched_expired_claim(
		&self,
		owner: &Owner,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool> {
		self.release_undispatched_expired_claim_scoped(
			None,
			owner,
			expected_generation,
			expected_revision,
		)
		.await
	}
	async fn release_undispatched_expired_claim_with(
		&self,
		outside: &mut OutsideTx,
		owner: &Owner,
		expected_generation: i64,
		expected_revision: i64,
	) -> Result<bool> {
		self.release_undispatched_expired_claim_scoped(
			Some(outside),
			owner,
			expected_generation,
			expected_revision,
		)
		.await
	}

	async fn finish_discard(
		&self,
		owner: &Owner,
		claim: Option<RefreshClaim>,
		expected_revision: i64,
		value: &PlanConnection,
		event: &'static str,
		actor: &str,
	) -> Result<bool> {
		self.finish_discard_scoped(None, owner, claim, expected_revision, value, event, actor)
			.await
	}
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
		self.finish_discard_scoped(
			Some(outside),
			owner,
			claim,
			expected_revision,
			value,
			event,
			actor,
		)
		.await
	}

	async fn begin_disconnect(
		&self,
		owner: &Owner,
		expected_revision: i64,
	) -> Result<Option<Ending>> {
		let scope = validate_owner(owner)?;
		// Acquire the in-process reservation lock before opening a DB
		// transaction when cancelling pending attempts of a missing connection.
		let reservation = loopback::lock_owner(owner).await;
		let (found, deleted) = run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(row) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				let deleted =
					delete_pending_attempts(tx.as_mut(), owner, Provider::Chatgpt).await?;
				return Ok((None, Some(deleted)));
			};
			row.check_revision(expected_revision)?;
			// Fence out any concurrent or in-flight refresh before calling
			// revoke or destroying tokens, without advancing `row.revision`.
			Ok((Some(take_ending(tx.as_mut(), row).await?), None))
		})
		.await?;
		if let Some(deleted) = deleted {
			loopback::disconnect(&deleted);
		}
		drop(reservation);
		Ok(found)
	}

	async fn begin_retire(&self, owner: &Owner, only_if_unmapped: bool) -> Result<Option<Ending>> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(row) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			else {
				return Ok(None);
			};
			if only_if_unmapped
				&& row.owner_mapped(
					&mapped_identities(tx.as_mut(), &owner.tenant, &owner.subject).await?,
				) {
				return Ok(None);
			}
			Ok(Some(take_ending(tx.as_mut(), row).await?))
		})
		.await
	}

	async fn extend_ending(&self, owner: &Owner, expected: RefreshClaim) -> Result<()> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let current = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			.filter(|row| row.id == expected.connection)
			.ok_or_else(|| Error::NotFound("Plan Connection not found".into()))?;
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			if current.revision != expected.base_revision
				|| !ending_matches(&claim, expected)
				|| !claim_leased(&claim, now)
			{
				return Err(Error::Conflict(
					"the Plan Connection changed while it was being disconnected".into(),
				));
			}
			claim.lease_until = Some(now + Duration::seconds(REFRESH_LEASE_SECONDS));
			claim.updated_at = now;
			save_claim(tx.as_mut(), &claim).await
		})
		.await
	}

	async fn release_ending(&self, owner: &Owner, expected: RefreshClaim) -> Result<()> {
		let scope = validate_owner(owner)?;
		run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let Some(current) = held_for_update(
				tx.as_mut(),
				&owner.tenant,
				&owner.subject,
				Provider::Chatgpt,
			)
			.await?
			.filter(|row| row.id == expected.connection) else {
				return Ok(());
			};
			let (mut claim, now) = ensure_claim_for_update(tx.as_mut(), &current).await?;
			if !ending_matches(&claim, expected) {
				return Ok(());
			}
			let generation = next_generation(claim.generation)?;
			let retained_intent = claim.intent_version.clone();
			set_claim_uncertain(
				&mut claim,
				generation,
				current.revision,
				retained_intent,
				now,
			);
			save_claim(tx.as_mut(), &claim).await
		})
		.await
	}

	async fn finish_disconnect(
		&self,
		value: &PlanConnection,
		cancel_attempts: bool,
		event: &'static str,
		actor: &str,
	) -> Result<()> {
		let owner = Owner {
			tenant: value.tenant.clone(),
			subject: value.subject.clone(),
		};
		let scope = validate_owner(&owner)?;
		let reservation = if cancel_attempts {
			Some(loopback::lock_owner(&owner).await)
		} else {
			None
		};
		let deleted = run_scoped(&self.pool, None, &scope, async |tx| {
			lock_owner(tx.as_mut(), &owner.tenant, &owner.subject).await?;
			let deleted = if cancel_attempts {
				let current = held_for_update(
					tx.as_mut(),
					&owner.tenant,
					&owner.subject,
					Provider::Chatgpt,
				)
				.await?
				.ok_or_else(|| Error::NotFound("Plan Connection not found".into()))?;
				if current.id != value.id || current.revision != value.revision {
					return Err(Error::Conflict("stale Plan Connection revision".into()));
				}
				Some(delete_pending_attempts(tx.as_mut(), &owner, Provider::Chatgpt).await?)
			} else {
				let Some(current) = held_for_update(
					tx.as_mut(),
					&owner.tenant,
					&owner.subject,
					Provider::Chatgpt,
				)
				.await?
				else {
					return Ok(None);
				};
				if current.id != value.id || current.revision != value.revision {
					return Err(Error::Conflict("stale Plan Connection revision".into()));
				}
				None
			};
			Record::objects()
				.delete_with_executor(tx.as_mut(), value.id)
				.await
				.map_err(framework)?;
			append_event(tx.as_mut(), value, event, actor).await?;
			Ok(deleted)
		})
		.await?;
		if let Some(deleted) = deleted {
			loopback::disconnect(&deleted);
		}
		drop(reservation);
		Ok(())
	}
}

/// Pins, in the admission transaction, the Plan Connection of the grant's
/// delegation-chain root for every Plan Connection provider the Run's Agent
/// model selects (ADR 0007). A Run whose task arrived through Federation, or
/// whose root holds no usable connection, is refused before it starts.
pub async fn admit(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	grant: &aidash_domain::identity::execution::ExecutionGrant,
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	federated: bool,
) -> crate::Result<()> {
	use aidash_domain::plan_connections::Failure;
	use reinhardt::query::{Alias, IntoValue, OnConflict};
	let plans = super::provider_credentials::selected_providers(snapshot)?.plans;
	if plans.is_empty() {
		return Ok(());
	}
	if federated {
		return Err(crate::Error::Plan(Failure::NotAdmitted));
	}
	store.plan_service().map_err(Failure::from)?;
	let policy = super::data_protection::stored(tx, &grant.tenant)
		.await?
		.with_floor(store.data_protection_floor);
	policy.permits(aidash_domain::data_protection::Destination::PlanConnection)?;
	let (tenant, subject) = (&grant.tenant, &grant.root_subject);
	for provider in plans {
		let provider = Provider::plan(&provider)?;
		// A service subject has no Mapping, so it never holds a connection.
		let row = held(tx, tenant, subject, provider)
			.await?
			.ok_or(crate::Error::Plan(Failure::NotConnected))?;
		if !row.serves(&mapped_identities(tx, tenant, subject).await?) {
			return Err(crate::Error::Plan(Failure::NotConnected));
		}
		row.require_usable(chrono::Utc::now())
			.map_err(crate::Error::Plan)?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new("run_plan_connections"))
			.columns(
				[
					"id",
					"run_id",
					"tenant",
					"subject",
					"provider",
					"plan_connection_id",
					"identity_id",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(format!("{}:{}", grant.run_id, provider.id())),
				IntoValue::into_value(grant.run_id),
				IntoValue::into_value(tenant.as_str()),
				IntoValue::into_value(subject.as_str()),
				IntoValue::into_value(provider.id()),
				IntoValue::into_value(row.id),
				IntoValue::into_value(row.identity_id),
			])
			.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

/// The Plan Connection admission pinned for `run` and `provider`, as the
/// identity it served then.
pub async fn pinned(
	outside: &mut OutsideTx,
	pool: &crate::database::native::Pool,
	tenant: &str,
	run: Uuid,
	provider: Provider,
) -> crate::Result<Pin> {
	// A caller without the Run's Tenant finds the pin by the Run alone.
	let scope = if tenant.is_empty() {
		TenancyScope::Deployment(DeploymentScopeReason::RunTenant)
	} else {
		TenancyScope::tenant(tenant)?
	};
	let pin = pool
		.scoped_with(outside, &scope, async |tx| {
			let pin = RunPin::objects()
				.filter(RunPin::field_id().eq(format!("{run}:{}", provider.id())))
				.all_with_executor(tx.as_mut())
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop();
			Ok(pin)
		})
		.await?
		.ok_or(crate::Error::Plan(
			aidash_domain::plan_connections::Failure::NotConnected,
		))?;
	if !tenant.is_empty() && pin.tenant != tenant {
		return Err(crate::Error::Forbidden);
	}
	Ok(Pin {
		connection: pin.plan_connection_id,
		identity: pin.identity_id,
	})
}
