//! Home-owned bounded engine jobs. Claims, attempts and outcomes survive process cuts.
//! Inputs contain exact evidence identities, never a second copy of memory bodies.
use super::{access::Lease, memory_documents::phase2, native_memory as repository, units};
use crate::database::leased_settlement::{
	self, SettlementDeadline, SettlementError, SettlementPolicy,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::{
	Error, Result,
	apps::knowledge::services::{
		memory_learning::{self, DutyPin, LearningStage},
		memory_lookup::live::LiveSources,
	},
	database::native,
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{memory::*, registry::EntityRef};
use chrono::{Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
pub(crate) mod closing;
mod episodes;
mod managed;
pub(crate) mod offloads;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
#[cfg(test)]
mod tests;
pub(crate) use managed::{credential, queue_drive_revision};
const MAX_VERSIONED_SOURCE_BYTES: usize = 1024 * 1024;
const DUTY_AUTHORITY_UNAVAILABLE: &str = "memory_duty_authority_unavailable";
/// The error of a job that waits for the daily allowance of its route.
const ALLOWANCE_EXHAUSTED: &str = "allowance_exhausted";
pub(super) const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;
use offloads::OffloadVersion;

pub(super) async fn lock_thread_with_deadline(
	lease: &mut Lease<'_>,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
	thread: Uuid,
	exclusive: bool,
) -> Result<()> {
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, lease.tx().as_mut()).await?),
		None => None,
	};
	let held = repository::lock_thread(lease, thread, exclusive).await;
	match guard {
		Some(guard) => guard.settle(lease.tx().as_mut(), held).await,
		None => held,
	}
}

pub(super) async fn lock_job_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
	id: Uuid,
	claim: Option<Uuid>,
	behavior: Option<NonBlocking>,
) -> Result<Option<native::Row>> {
	let mut job_query = Query::select();
	job_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_engine_jobs"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	if let Some(claim) = claim {
		job_query
			.and_where(Expr::col("claim").eq(Expr::value(claim)))
			.and_where(Expr::col("state").eq("running"));
	}
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, &mut *tx).await?),
		None => None,
	};
	let held = lock_order::query_optional(
		&mut *tx,
		LockResource::MemoryEngineJobs,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		behavior,
		job_query,
		None,
	)
	.await;
	match guard {
		Some(guard) => guard.settle(&mut *tx, held).await,
		None => held,
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
	VersionedSource {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		episode: Option<episodes::Source>,
		duty: DutyPin,
		source: Evidence,
		source_key: String,
		part: usize,
		partition: Option<OffloadVersion>,
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		priority: bool,
	},
	ClosingRun {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		episode: Option<episodes::Source>,
		duty: DutyPin,
		run: Uuid,
		revision: i64,
		ranges: Vec<aidash_domain::memory::closing::Citation>,
	},
}
impl Input {
	/// The rows behind the job's own input, to be taken before its bank. Only
	/// their identities matter here; the job proves each source when it reads it.
	fn sources(&self) -> Vec<Evidence> {
		match self {
			Self::ClosingRun { run, ranges, .. } => ranges
				.iter()
				.map(|range| Evidence::JournalRange {
					run_id: *run,
					from_seq: range.from_seq,
					through_seq: range.through_seq,
				})
				.collect(),
			Self::VersionedSource { source, .. } => vec![source.clone()],
		}
	}
	fn episode(&self) -> Option<&episodes::Source> {
		match self {
			Self::ClosingRun { episode, .. } | Self::VersionedSource { episode, .. } => {
				episode.as_ref()
			}
		}
	}
	/// Recompute the publishable scope from live sources, including on reentry
	/// after a provider call. Sharing may have changed while the lease was away.
	async fn checked_episode(
		&self,
		lease: &mut Lease<'_>,
		bank: &Bank,
	) -> Result<Option<&episodes::Source>> {
		let (source, run, proof) = match self {
			Self::ClosingRun {
				episode: Some(source),
				run,
				..
			} => (source, Some(*run), None),
			Self::VersionedSource {
				episode: Some(source),
				source: proof,
				..
			} => (source, None, Some(proof)),
			_ => return Ok(None),
		};
		if episodes::describe(lease, bank, run, proof).await? != *source {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(Some(source))
	}
	/// The work part of `application_name` while the job runs (#1823).
	fn work(&self) -> &'static str {
		match self {
			Self::VersionedSource { .. } => "memory:versioned_source",
			Self::ClosingRun { .. } => "memory:closing_extraction",
		}
	}
	fn kind(&self) -> &'static str {
		match self {
			Self::VersionedSource { .. } | Self::ClosingRun { .. } => "learn",
		}
	}
}

#[allow(clippy::too_many_arguments)] // Persist independent scope, policy, receipt, input and outcome fields.
async fn enqueue_with_deadline(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	policy: &Policy,
	id: Uuid,
	input: Input,
	state: pipeline::EngineState,
	error: Option<&str>,
	deadline: Option<&SettlementDeadline>,
) -> Result<()> {
	let bank_id = repository::require_bank_id(lease, bank).await?;
	let mut job_query = Query::select();
	job_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_engine_jobs"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	let guard = match deadline {
		Some(deadline) => Some(
			deadline
				.begin_lock("engine_job_enqueue", lease.tx().as_mut())
				.await?,
		),
		None => None,
	};
	let held = lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryEngineJobs,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		None,
		job_query,
		None,
	)
	.await;
	let existing = match guard {
		Some(guard) => guard.settle(lease.tx().as_mut(), held).await?,
		None => held?,
	};
	if let Some(existing) = existing {
		if existing.try_get::<Uuid>("bank_id")? != bank_id
			|| existing.try_get::<String>("provider_id")? != provider.id
			|| existing.try_get::<String>("provider_version")? != provider.version
		{
			return Err(Error::Conflict("engine job scope changed".into()));
		}
		let previous: Input = serde_json::from_value(existing.try_get("input")?)?;
		if matches!(input, Input::VersionedSource { .. }) && previous != input {
			return Err(Error::Conflict("versioned source job changed".into()));
		}
		if previous == input
			&& state == pipeline::EngineState::Pending
			&& existing.try_get::<pipeline::EngineState>("state")? == pipeline::EngineState::Blocked
		{
			// Discovery has verified the same enrollment and source again.
			// Keep the job and model-operation IDs so completed calls replay.
			// orm-query-exception: Partial column reset on blocked engine job revival without overwriting immutable job fields.
			native::query(
				&Query::update()
					.table(Alias::new("memory_engine_jobs"))
					.value(Alias::new("state"), state.as_str())
					.value(Alias::new("claim"), None::<Uuid>)
					.value(Alias::new("attempts"), 0_i32)
					.value(Alias::new("next_attempt"), Utc::now())
					.value(Alias::new("last_error"), None::<String>)
					.value(Alias::new("last_error_detail"), None::<String>)
					.value(Alias::new("updated_at"), Utc::now())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
		}
		return Ok(());
	}
	repository::record_capacity(
		lease,
		bank_id,
		"memory_engine_jobs",
		policy.retention.max_model_operations,
	)
	.await?;
	let now = Utc::now();
	let authority = lease.saved()?;
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_engine_jobs"))
			.columns(
				[
					"id",
					"bank_id",
					"provider_id",
					"provider_version",
					"kind",
					"input",
					"authority",
					"state",
					"attempts",
					"claim",
					"next_attempt",
					"last_error",
					"created_at",
					"updated_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.expr(Expr::value(bank_id))
					.expr(Expr::value(&provider.id))
					.expr(Expr::value(&provider.version))
					.expr(Expr::value(input.kind()))
					.expr(Expr::value(serde_json::to_value(input)?))
					.expr(Expr::value(authority))
					.expr(Expr::value(state.as_str()))
					.expr(Expr::value(0_i32))
					.expr(Expr::value(None::<Uuid>))
					.expr(Expr::value(now))
					.expr(Expr::value(error))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(crate::database::scope::tenant_of(
						"memory_banks",
						"id",
						bank_id,
					))
					.to_owned(),
			)
			.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	Ok(())
}

/// Safe to run from both the janitor and deterministic recovery tests.
pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<usize> {
	use reinhardt::query::{BinOper, Func, types::PgBinOper};
	managed::schedule(outside, store).await?;
	super::closing_prefixes::prune(outside, store).await?;
	let rows = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("state").is_in(["pending", "running"]))
			.and_where(Expr::col("next_attempt").lte(Expr::value(Utc::now())))
			.order_by_expr(
				Func::coalesce(vec![
					Expr::col("input")
						.binary(
							BinOper::PgOperator(PgBinOper::JsonGetAsText),
							Expr::value("priority"),
						)
						.eq("true"),
					Expr::value(false).into(),
				]),
				Order::Desc,
			)
			.order_by(Alias::new("next_attempt"), Order::Asc)
			.limit(32)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.in_scope_with(outside, &MAINTENANCE))
	.await?;
	let ids = rows
		.iter()
		.map(|r| r.try_get::<Uuid>("id"))
		.collect::<Result<Vec<_>>>()?;
	// Each job waits for providers between its own transactions, so each one runs
	// on a capability root of its own (ADR 0234).
	let outcomes = crate::database::provider_io::map_isolated_roots(
		ids,
		aidash_application::memory::dreaming::PARALLELISM,
		|id| {
			let store = store.clone();
			move |outside| Box::pin(async move { process(outside, &store, id).await })
		},
	)
	.await;
	super::memory_documents::phase2::sweep(outside, &store.pool).await?;
	let reconciled =
		crate::apps::knowledge::services::memory_reconciliation::sweep(outside, store).await;
	match reconciled {
		Ok(_) => {}
		Err(error) if !outside.is_usable() => return Err(error),
		// What the jobs above achieved does not depend on it.
		Err(error) => tracing::warn!(%error, "memory reconciliation failed"),
	}
	let mut processed = 0;
	for outcome in outcomes {
		if outcome.map_err(|error| Error::Internal(error.to_string()))?? {
			processed += 1;
		}
	}
	Ok(processed)
}

async fn process(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
) -> Result<bool> {
	let started = tokio::time::Instant::now();
	let Some((input, provider, bank, attempts, limit, claim, authority, timeout)) =
		leased_settlement::settle!("engine_job_claim", SETTLE_POLICY, |deadline| {
			store
				.pool
				.scoped_with(outside, &MAINTENANCE, async |claim_tx| {
					let mut claim_query = Query::select();
					claim_query
						.column(ColumnRef::Asterisk)
						.from(Alias::new("memory_engine_jobs"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.and_where(Expr::col("state").is_in(["pending", "running"]))
						.and_where(Expr::col("next_attempt").lte(Expr::value(Utc::now())));
					let guard = deadline
						.begin_lock("engine_job_claim", claim_tx.as_mut())
						.await?;
					let held = lock_order::query_optional(
						claim_tx.as_mut(),
						LockResource::MemoryEngineJobs,
						vec![LockKey::Uuid(id)],
						LockMode::Update,
						Some(NonBlocking::SkipLocked),
						claim_query,
						None,
					)
					.await;
					let Some(row) = guard.settle(claim_tx.as_mut(), held).await? else {
						return Ok(None);
					};
					let input: Input = row.try_get("input")?;
					let provider = EntityRef {
						id: row.try_get("provider_id")?,
						version: row.try_get("provider_version")?,
					};
					let bank_row = native::query(
						&Query::select()
							.column(ColumnRef::Asterisk)
							.from(Alias::new("memory_banks"))
							.and_where(
								Expr::col("id").eq(Expr::value(row.try_get::<Uuid>("bank_id")?)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_one(&mut **claim_tx)
					.await?;
					let bank = Bank {
						home: bank_row.try_get("home")?,
						tenant: bank_row.try_get("tenant")?,
						thread: bank_row.try_get("thread_id")?,
						participant: bank_row.try_get("participant_id")?,
					};
					let entry = crate::apps::registry::models::Definition::read_of(
						&mut **claim_tx,
						&bank.tenant,
						&provider.id,
						&provider.version,
					)
					.await?;
					let policy: ProviderConfig = serde_json::from_value(entry.config)?;
					policy.policy.validate()?;
					let limit = policy.policy.bounds.max_retries;
					let attempts = row.try_get::<i32>("attempts")? as usize;
					if attempts >= limit {
						// orm-query-exception: Partial column update marking retry-exhausted engine job under row lock.
						native::query(
							&Query::update()
								.table(Alias::new("memory_engine_jobs"))
								.value(Alias::new("state"), pipeline::EngineState::Failed.as_str())
								.value(Alias::new("last_error"), "retry_limit_exhausted")
								.and_where(Expr::col("id").eq(Expr::value(id)))
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **claim_tx)
						.await?;
						if let Input::ClosingRun { run, .. } = &input {
							super::closing_prefixes::discard(&mut **claim_tx, *run).await?;
						}
						return Ok(None);
					}
					let claim = Uuid::now_v7();
					// Several bounded model calls may be needed; an abandoned claim becomes due again.
					let timeout = i64::try_from(policy.policy.bounds.max_model_calls)
						.unwrap()
						.saturating_mul(i64::from(policy.policy.bounds.max_call_seconds))
						.saturating_add(30);
					let authority: serde_json::Value = row.try_get("authority")?;
					// orm-query-exception: Partial column update claiming engine job lease and incrementing attempts.
					native::query(
						&Query::update()
							.table(Alias::new("memory_engine_jobs"))
							.value(Alias::new("state"), pipeline::EngineState::Running.as_str())
							.value(Alias::new("claim"), claim)
							.value(Alias::new("attempts"), (attempts + 1) as i32)
							.value(
								Alias::new("next_attempt"),
								Utc::now() + Duration::seconds(timeout),
							)
							.value(Alias::new("updated_at"), Utc::now())
							.and_where(Expr::col("id").eq(Expr::value(id)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **claim_tx)
					.await?;
					Ok(Some((
						input, provider, bank, attempts, limit, claim, authority, timeout,
					)))
				})
		})
		.map_err(SettlementError::into_error)?
	else {
		return Ok(false);
	};
	let claimed_until =
		started + std::time::Duration::from_secs(u64::try_from(timeout).unwrap_or_default());
	let route = input
		.episode()
		.map(|source| -> Result<_> {
			let saved: crate::apps::knowledge::serializers::service::SavedAuthority =
				serde_json::from_value(authority.clone())?;
			let owner = source.route_owner(&saved.subject);
			Ok((saved.tenant, owner))
		})
		.transpose()?;
	let personal = input
		.episode()
		.is_some_and(|source| source.scope() == "personal");
	let outcome = crate::database::labels::work(
		input.work(),
		execute(
			store, outside, &bank, &provider, id, claim, &input, authority,
		),
	)
	.await;
	if !outside.is_usable() {
		// Like a crash, this leaves the attempt counted and the claim to lapse.
		return outcome.map(|()| true);
	}
	let (state, error, consumed) =
		if input.episode().is_some() && matches!(outcome, Err(Error::Plan(_))) {
			(
				pipeline::EngineState::Blocked,
				Some("dreaming_route_unavailable"),
				false,
			)
		} else {
			settled(&outcome, attempts + 1 >= limit)
		};
	let settlement = std::sync::Arc::new(Settlement {
		id,
		claim,
		state,
		error,
		detail: outcome.as_ref().err().map(error_detail),
		attempts: (attempts + usize::from(consumed)) as i32,
		closing: match &input {
			Input::ClosingRun { run, .. } => Some(*run),
			_ => None,
		},
		route,
		deferral: error.filter(|_| personal).and_then(deferral),
	});
	// Only this write restores an attempt the outcome did not use, and a crash leaves
	// the attempt counted. Outages wait in bounded LeasedSettlement passes while
	// lock contention respects the single deadline (#728, #2016).
	let settled = settle_while_claimed_with_deadline(SETTLE_POLICY, |deadline| {
		settlement.clone().store(store, deadline)
	})
	.await;
	match settled {
		Ok(()) => Ok(outcome.is_ok()),
		// The row is only busy, or the commit reply was lost. The claim fences the same
		// write, so it goes on beside the sweep until the claim lapses instead of leaving
		// the job `running` with an attempt it may never have used (ADR 0233 §2.3).
		Err(error) if is_unsettled(&error) => {
			let store = store.clone();
			let window = claimed_until.saturating_duration_since(tokio::time::Instant::now());
			let slot = store.run_drains.service_slot("engine_job_settlement");
			let _ = crate::database::provider_io::spawn_detached_under(slot, async move {
				let stored = leased_settlement::persist_result(
					"engine_job_settlement",
					SETTLE_POLICY,
					window,
					|deadline| settlement.clone().store(&store, deadline),
				)
				.await;
				if let Err(error) = stored {
					tracing::warn!(job = %settlement.id, %error, "memory job outcome was not stored");
				}
			});
			Ok(false)
		}
		Err(error) => Err(error),
	}
}

/// Whether the outcome of a claimed job may still be missing from its row.
fn is_unsettled(error: &Error) -> bool {
	crate::database::retry::is_transient(error) || error.has_database_code("08007")
}

/// What a finished attempt leaves on its job, written only while the claim stands.
struct Settlement {
	id: Uuid,
	claim: Uuid,
	state: pipeline::EngineState,
	error: Option<&'static str>,
	detail: Option<String>,
	attempts: i32,
	/// The closing Run whose kept prefix goes once the job is no longer pending.
	closing: Option<Uuid>,
	/// Tenant and owner of the Dreaming route that the job uses.
	route: Option<(String, String)>,
	/// Why the personal route could not serve the job.
	deferral: Option<&'static str>,
}

/// Why a personal episode waits, as its route shows it.
fn deferral(error: &str) -> Option<&'static str> {
	match error {
		"budget_exhausted" => Some("budget_exhausted"),
		"dreaming_route_unavailable" => Some("pinned_route_unavailable"),
		_ => None,
	}
}

impl Settlement {
	/// Store the outcome in one short transaction on a root of its own, so that
	/// the same write can go on beside the sweep after the job's root has ended.
	async fn store(
		self: std::sync::Arc<Self>,
		store: &Store,
		deadline: SettlementDeadline,
	) -> Result<()> {
		let pool = store.pool.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &MAINTENANCE, async |tx| {
					self.write(tx, deadline).await
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Internal(error.to_string()))?
		.value
	}

	async fn write(
		&self,
		tx: &mut native::Transaction,
		deadline: SettlementDeadline,
	) -> Result<()> {
		if lock_job_with_deadline(
			tx.as_mut(),
			Some(&deadline),
			"engine_job_settlement",
			self.id,
			Some(self.claim),
			None,
		)
		.await?
		.is_none()
		{
			return Ok(());
		}
		let next_attempt = match (self.error, &self.route) {
			(Some(ALLOWANCE_EXHAUSTED), Some((tenant, owner))) => {
				memory_learning::dreaming::renewal(tx.as_mut(), tenant, owner).await?
			}
			// Nobody tells the job when a Budget has room again. A Run that waits
			// for one asks every hour as well (ADR 0143).
			(Some("budget_exhausted"), _) => Some(Utc::now() + Duration::hours(1)),
			_ => None,
		}
		.unwrap_or_else(|| Utc::now() + Duration::seconds(30));
		// orm-query-exception: Claim-fenced conditional UPDATE returning rows_affected() for engine job settlement.
		let written = native::query(
			&Query::update()
				.table(Alias::new("memory_engine_jobs"))
				.value(Alias::new("state"), self.state.as_str())
				.value(Alias::new("last_error"), self.error)
				.value(Alias::new("last_error_detail"), self.detail.clone())
				.value(Alias::new("attempts"), self.attempts)
				.value(Alias::new("next_attempt"), next_attempt)
				.value(Alias::new("updated_at"), Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.and_where(Expr::col("claim").eq(Expr::value(self.claim)))
				.and_where(Expr::col("state").eq("running"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if written == 1
			&& let (Some((tenant, owner)), Some(reason)) = (&self.route, &self.deferral)
		{
			// The job row is held already, so a busy route is refused and the
			// settlement runs again (ADR 0256 section 1.8).
			lock_order::late::query_optional(
				tx.as_mut(),
				LockResource::MemoryDreamingRoutes,
				vec![LockKey::Text(format!("{tenant}\0{owner}"))],
				LockMode::Update,
				Query::select()
					.column(Alias::new("owner"))
					.from(Alias::new("memory_dreaming_routes"))
					.and_where(Expr::col("tenant").eq(tenant.as_str()))
					.and_where(Expr::col("owner").eq(owner.as_str()))
					.to_owned(),
			)
			.await?;
			native::query(
				&Query::update()
					.table(Alias::new("memory_dreaming_routes"))
					.value(Alias::new("deferral"), *reason)
					.and_where(Expr::col("tenant").eq(tenant.as_str()))
					.and_where(Expr::col("owner").eq(owner.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		if written == 1
			&& self.state != pipeline::EngineState::Pending
			&& let Some(run) = self.closing
		{
			super::closing_prefixes::discard(&mut **tx, run).await?;
		}
		Ok(())
	}
}

/// Let the jobs of a Tenant ask again that wait for a daily allowance to renew.
/// The caller changed a route in this transaction and takes no lock after this.
pub(crate) async fn retry_refused(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	let waiting = lock_order::late::query_all(
		&mut *tx,
		LockResource::MemoryEngineJobs,
		vec![LockKey::All],
		LockMode::Update,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("state").eq(pipeline::EngineState::Pending.as_str()))
			.and_where(Expr::col("last_error").eq(ALLOWANCE_EXHAUSTED))
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?
	.iter()
	.map(|row| row.try_get::<Uuid>("id"))
	.collect::<Result<Vec<_>>>()?;
	if waiting.is_empty() {
		return Ok(());
	}
	// orm-query-exception: One column of the rows locked above, without reading their input.
	native::query(
		&Query::update()
			.table(Alias::new("memory_engine_jobs"))
			.value(Alias::new("next_attempt"), Utc::now())
			.and_where(Expr::col("id").is_in(waiting.into_iter().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

fn is_outage_error(error: &Error) -> bool {
	crate::database::retry::is_transient(error)
		&& !error.has_database_code("55P03")
		&& !error.has_database_code("40P01")
		&& !error.has_database_code("40001")
		&& !matches!(error, Error::SweepBusy(_))
}

/// Run a single short bounded settlement pass through `LeasedSettlement`.
/// Lost commit replies (`08007`) and unconfirmed rollbacks halt immediately.
async fn settle_claim_once<T, Write, Fut>(
	policy: SettlementPolicy,
	write: Write,
) -> std::result::Result<T, SettlementError>
where
	Write: FnMut(SettlementDeadline) -> Fut,
	Fut: std::future::Future<Output = Result<T>>,
{
	leased_settlement::retry_settlement("engine_job_settlement", policy, write).await
}

/// Run a settlement write through `LeasedSettlement`.
/// - Each pass enforces one absolute wall-clock deadline across retries and locks.
/// - An ambiguous outcome ends the pass and delays the handoff to a fenced save.
/// - Lock contention (`55P03` / `40P01` / `40001`) stops once `policy` expires.
/// - Connection/pool outages keep waiting in fresh bounded passes under claim fencing (#728).
async fn settle_while_claimed_with_deadline<Write, Fut>(
	policy: SettlementPolicy,
	mut write: Write,
) -> Result<()>
where
	Write: FnMut(SettlementDeadline) -> Fut,
	Fut: std::future::Future<Output = Result<()>>,
{
	let started = tokio::time::Instant::now();
	let mut reported = started;
	let mut ceiling = std::time::Duration::from_millis(50);
	loop {
		match settle_claim_once(policy, &mut write).await {
			Ok(()) => return Ok(()),
			Err(SettlementError::AmbiguousCommit { error, .. }) => {
				// persist_result spaces its retries, but starts its first write
				// immediately on a fresh root. Pace that handoff too.
				tokio::time::sleep(std::time::Duration::from_millis(250)).await;
				return Err(error);
			}
			Err(SettlementError::NonRetryable { error, .. }) => return Err(error),
			Err(SettlementError::RetryExhausted { error, .. }) if is_outage_error(&error) => {
				let now = tokio::time::Instant::now();
				if now.duration_since(reported) >= std::time::Duration::from_secs(60) {
					reported = now;
					tracing::warn!(
						what = "engine_job_settlement",
						waited_seconds = now.duration_since(started).as_secs(),
						%error,
						"still waiting for the database"
					);
				} else {
					tracing::debug!(
						what = "engine_job_settlement",
						%error,
						"waiting for the database"
					);
				}
				let fraction = (Uuid::new_v4().as_u128() % 1_000_001) as f64 / 1_000_000.0;
				tokio::time::sleep(ceiling.mul_f64(0.5 + fraction / 2.0)).await;
				ceiling = ceiling
					.saturating_mul(2)
					.min(std::time::Duration::from_secs(2));
			}
			Err(SettlementError::RetryExhausted { error, .. }) => return Err(error),
		}
	}
}

/// Compatibility wrapper for closure callers without explicit lock deadlines.
#[cfg(test)]
async fn settle_while_claimed<Write, Fut>(mut write: Write) -> Result<()>
where
	Write: FnMut() -> Fut,
	Fut: std::future::Future<Output = Result<()>>,
{
	settle_while_claimed_with_deadline(SETTLE_POLICY, |_| write()).await
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn ambiguous_engine_settlement_waits_before_the_next_fenced_save() {
	use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
	use std::time::Duration;

	for code in ["08007", "transaction_rollback_unconfirmed"] {
		let started = tokio::time::Instant::now();
		let mut attempts = 0;
		let mut policy = SETTLE_POLICY;
		policy.retry.max_attempts = 1;
		let error = settle_while_claimed_with_deadline(policy, |_| {
			attempts += 1;
			async {
				Err(Error::Framework(
					DatabaseError::new(DatabaseErrorKind::Connection, "no answer")
						.with_code(code)
						.into(),
				))
			}
		})
		.await
		.unwrap_err();
		assert!(error.has_database_code(code) && is_unsettled(&error));
		assert_eq!(attempts, 1);
		assert!((Duration::from_millis(100)..=Duration::from_secs(2)).contains(&started.elapsed()));
	}
}

/// The most bytes of an error's text a job keeps in `last_error_detail`.
const ERROR_DETAIL_BYTES: usize = 512;

/// The text of the error that ended an attempt, cut on a character boundary to
/// at most [`ERROR_DETAIL_BYTES`]. `last_error` keeps only a fixed code, which
/// cannot tell, for example, which extraction rule refused a model's answer
/// (#1163).
fn error_detail(error: &Error) -> String {
	let mut text = error.to_string();
	if text.len() > ERROR_DETAIL_BYTES {
		let mut end = ERROR_DETAIL_BYTES;
		while !text.is_char_boundary(end) {
			end -= 1;
		}
		text.truncate(end);
	}
	text
}

/// The job state and error an execution outcome leaves, and whether it used up
/// one of the job's model attempts. `last` is true on the job's final attempt.
fn settled(
	outcome: &Result<()>,
	last: bool,
) -> (pipeline::EngineState, Option<&'static str>, bool) {
	use aidash_domain::memory::pipeline::EngineOutcome as Outcome;
	let (result, error, consumed) = match outcome {
		Ok(()) => (Outcome::Completed, None, true),
		// An earlier model attempt is still inside its call deadline. Waiting
		// for it makes no provider call, so it does not consume one either.
		Err(Error::RemoteSemantic(crate::semantic::remote::Failure::Pending)) => {
			(Outcome::Waiting, Some("model_call_pending"), false)
		}
		// The route has no call left today. The allowance renews by itself.
		Err(Error::BudgetExhausted { message, .. })
			if message == memory_learning::dreaming::ALLOWANCE_EXHAUSTED =>
		{
			(Outcome::Waiting, Some(ALLOWANCE_EXHAUSTED), false)
		}
		// A Budget at its Hard Limit refused the model call before it was
		// sent (#1012): the job waits for the Budget without using an attempt.
		Err(Error::BudgetExhausted { .. }) => (Outcome::Waiting, Some("budget_exhausted"), false),
		Err(Error::Conflict(message)) if message == "dreaming_route_unavailable" => {
			(Outcome::Blocked, Some("dreaming_route_unavailable"), false)
		}
		Err(Error::Conflict(message)) if message == DUTY_AUTHORITY_UNAVAILABLE => {
			(Outcome::Blocked, Some(DUTY_AUTHORITY_UNAVAILABLE), false)
		}
		// Another writer moved the job's sources while it was away from the
		// database. The next attempt reads them again; a change that makes the
		// job ineligible blocks it there. Sources that are still changing on
		// the last attempt block the job, as a change found before any call
		// does, so the discovery that revives blocked jobs can retry it.
		Err(Error::Conflict(message)) if message == CHANGED_DURING_CALL => {
			if last {
				(Outcome::Blocked, Some("authority_or_source_changed"), true)
			} else {
				(Outcome::Waiting, Some("sources_changed_during_call"), true)
			}
		}
		Err(Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::Conflict(_)) => {
			(Outcome::Blocked, Some("authority_or_source_changed"), true)
		}
		// A model call whose retry ledger is spent cannot succeed on a later claim.
		Err(
			Error::Invalid(_)
			| Error::RemoteSemantic(
				crate::semantic::remote::Failure::RetriesExhausted
				| crate::semantic::remote::Failure::DurableMemoryBudget,
			),
		) => (
			Outcome::PermanentFailure,
			Some("invalid_or_exhausted_work"),
			true,
		),
		// The embedding model cannot meet the Tenant's Data Protection Level:
		// no retry helps until the model is switched or the level lowered (#963).
		Err(Error::RemoteSemantic(crate::semantic::remote::Failure::DataProtection)) => {
			(Outcome::PermanentFailure, Some("data_protection"), true)
		}
		// The database, not the engine, stopped this attempt (#728).
		Err(error) if error.is_transient_database() => {
			(Outcome::Waiting, Some("database_unavailable"), false)
		}
		Err(_) => (Outcome::Unavailable, Some("engine_unavailable"), true),
	};
	(result.settle(last), error, consumed)
}

/// A conflict found after the job left its first transaction: rows it read
/// there changed while it was away from the database (ADR 0224). The next
/// attempt reads them again and replays any recorded model answer.
pub(crate) const CHANGED_DURING_CALL: &str = "memory_sources_changed_during_call";

/// The outcome of an error met once `job` had reopened the database after a
/// provider call. Waiting for the pinned route or for the Duty's
/// authority keeps its own.
fn changed_during_call(job: Uuid, error: Error) -> Error {
	match error {
		Error::Conflict(message)
			if message != "dreaming_route_unavailable" && message != DUTY_AUTHORITY_UNAVAILABLE =>
		{
			tracing::info!(%job, %message, "memory job sources changed while it was away from the database");
			Error::Conflict(CHANGED_DURING_CALL.into())
		}
		error => error,
	}
}

/// A claimed job's way into the database around its provider calls
/// (ADR 0224). The read transaction takes the Thread's shared lock first
/// (preserving the `threads` -> `memory_banks` lock order of every memory
/// writer) and checks the claim and the job's authority without the Thread's
/// write lock. Each write transaction takes that write lock and the bank first,
/// then inherits the job's authority again, and locks the claim before it
/// commits, so nothing the job publishes rests on a lock it held across a call.
struct Claimed<'a> {
	store: &'a Store,
	bank: &'a Bank,
	provider: &'a EntityRef,
	id: Uuid,
	claim: Uuid,
	authority: &'a serde_json::Value,
	/// The Duty that pays for and authorizes the job.
	duty: &'a DutyPin,
	/// What the job reads beyond the sources of the bank's Units.
	sources: Vec<Evidence>,
	episode: Option<&'a episodes::Source>,
}

impl Claimed<'_> {
	/// The locks and checks every phase opens with. A phase that `writes` claims
	/// the bank for update here, because checking its provider would only share
	/// it and a held lock is never strengthened. It leaves the enrollments and
	/// the job row for [`Self::confirm`], which the Units come before.
	///
	/// One deadline bounds the waits. A phase that cannot open ends the attempt
	/// as a temporary database failure, which costs the job no model attempt.
	async fn enter(&self, lease: &mut Lease<'_>, writes: bool) -> Result<()> {
		let stage = if writes {
			"engine_job_write"
		} else {
			"engine_job_read"
		};
		let deadline = SettlementDeadline::from_policy(SETTLE_POLICY);
		// Lock the Thread before reading bank rows or Units so a concurrent memory
		// writer (`threads` -> `memory_banks`) cannot deadlock with `units::load`
		// (`memory_banks`) followed by `repository::list` (`threads`) (#1932).
		lock_thread_with_deadline(lease, Some(&deadline), stage, self.bank.thread, writes).await?;
		if !writes {
			self.require_claim(lease, false).await?;
			return self.hold_bank(lease, &deadline, stage, false).await;
		}
		self.hold_bank(lease, &deadline, stage, true).await?;
		self.require_claim(lease, false).await
	}

	async fn with_phase<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		writes: bool,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Lease::scoped_restore(
			outside,
			self.store,
			self.authority.clone(),
			self.bank.thread,
			async |lease| {
				self.enter(lease, writes).await?;
				work(lease).await
			},
		)
		.await
	}

	async fn with_read<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		self.with_phase(outside, false, work).await
	}

	/// Run `work` in a write phase and confirm the job before it commits.
	async fn with_write<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		self.with_phase(outside, true, async |lease| {
			let value = work(lease).await?;
			self.confirm(lease).await?;
			Ok(value)
		})
		.await
	}

	/// The job's sources, then its bank, in the order every memory writer uses.
	/// A write claims the bank for update here, because checking its provider
	/// would only share it and a held lock is never strengthened.
	async fn hold_bank(
		&self,
		lease: &mut Lease<'_>,
		deadline: &SettlementDeadline,
		stage: &'static str,
		writes: bool,
	) -> Result<()> {
		let guard = deadline.begin_lock(stage, lease.tx().as_mut()).await?;
		let held = repository::hold_bank(lease, self.bank, &self.sources, writes).await;
		guard.settle(lease.tx().as_mut(), held).await?;
		crate::semantic::native_memory::require_builtin(self.provider)
	}

	async fn require_claim(&self, lease: &mut Lease<'_>, lock: bool) -> Result<()> {
		self.require_claim_with_deadline(lease, lock, None).await
	}

	async fn require_claim_with_deadline(
		&self,
		lease: &mut Lease<'_>,
		lock: bool,
		deadline: Option<&SettlementDeadline>,
	) -> Result<()> {
		let mut select = Query::select();
		select
			.column(Alias::new("id"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("id").eq(Expr::value(self.id)))
			.and_where(Expr::col("claim").eq(Expr::value(self.claim)))
			.and_where(Expr::col("state").eq("running"));
		let found = if lock {
			let behavior = lock_order::below_high_water(
				lease.tx(),
				LockResource::MemoryEngineJobs,
				Some(&LockKey::Uuid(self.id)),
			)
			.then_some(NonBlocking::Nowait);
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("engine_job_require_claim", lease.tx().as_mut())
						.await?,
				),
				None => None,
			};
			let held = lock_order::query_optional(
				lease.tx().as_mut(),
				LockResource::MemoryEngineJobs,
				vec![LockKey::Uuid(self.id)],
				LockMode::Update,
				behavior,
				select,
				None,
			)
			.await;
			match guard {
				Some(guard) => guard.settle(lease.tx().as_mut(), held).await?,
				None => held?,
			}
		} else {
			native::query(&select.to_string(PostgresQueryBuilder))
				.fetch_optional(&mut **lease.tx())
				.await?
		};
		found
			.map(|_| ())
			.ok_or_else(|| Error::Conflict("engine claim was replaced".into()))
	}

	/// The default Personal route can be pinned even without an explicit Duty.
	/// A completed call may have spent the remaining budget before publication.
	async fn authorize_duty(
		&self,
		lease: &mut Lease<'_>,
		duty: &DutyPin,
		admit: bool,
	) -> Result<memory_learning::AuthorizedDuty> {
		let access = lease.require_access()?;
		let node = access.thread_node(self.bank.thread).await?;
		let authorized = if let Some(source) = self.episode {
			memory_learning::dreaming::authorize(self.store, access, &node, duty, source.scope())
				.await
		} else if admit {
			memory_learning::authorize_duty(self.store, access, &node, duty).await
		} else {
			memory_learning::duty_authority(self.store, access, &node, duty).await
		};
		match authorized {
			Err(Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::Plan(_)) => {
				Err(Error::Conflict(DUTY_AUTHORITY_UNAVAILABLE.into()))
			}
			result => result,
		}
	}

	/// What a transaction of this job must still hold when it commits: the
	/// Duty's current authority, and the exact claim, locked until the commit so
	/// an expired worker cannot publish (ADR 0224).
	async fn confirm(&self, lease: &mut Lease<'_>) -> Result<()> {
		self.authorize_duty(lease, self.duty, false).await?;
		let deadline = SettlementDeadline::from_policy(SETTLE_POLICY);
		self.require_claim_with_deadline(lease, true, Some(&deadline))
			.await
	}
}

impl super::memory_scope::PhaseLease for Claimed<'_> {
	/// Work publishes facts between model calls, so every write phase is
	/// confirmed like the last one.
	fn with_lease<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		writes: bool,
		work: Box<
			dyn for<'l, 'a> FnOnce(
					&'l mut Lease<'a>,
					aidash_application::outside_tx::Within<'a, 'o>,
				) -> futures_util::future::BoxFuture<'l, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Lease::scoped_restore_boxed(
			outside,
			self.store,
			self.authority.clone(),
			self.bank.thread,
			false,
			move |lease, within| {
				Box::pin(async move {
					self.enter(lease, writes).await?;
					work(lease, within).await?;
					if writes {
						self.confirm(lease).await?;
					}
					Ok(())
				})
			},
		)
	}
}

/// Authorizes the source of one learning call under the job's own claim.
struct Sources<'a> {
	claimed: &'a Claimed<'a>,
	max_visits: usize,
	/// Set once the model may have been called. A refusal after that means the
	/// source or its authority changed during the call.
	reopened: bool,
}

#[async_trait::async_trait]
impl aidash_application::ports::memory::LearningSources for Sources<'_> {
	async fn authorize(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		bank: &Bank,
		provider: &EntityRef,
		source: &Evidence,
	) -> aidash_application::Result<()> {
		let Self {
			claimed,
			max_visits,
			..
		} = *self;
		super::memory_scope::with_phase(claimed, outside, false, move |lease, _within| {
			Box::pin(async move {
				crate::semantic::native_memory::scope(claimed.store, lease, bank, "memory.write")
					.await?;
				crate::semantic::native_memory::require_builtin(provider)?;
				units::current(lease, bank.thread, std::slice::from_ref(source), max_visits)
					.await?;
				Ok(())
			})
		})
		.await?;
		Ok(())
	}
}

/// Topic hints that the subjects of this job may still read. The models remember
/// what the hints rest on, for [`require_hints`] and for a later attempt.
async fn topic_hints(
	lease: &mut Lease<'_>,
	models: &crate::semantic::services::memory_models::Models,
	tenant: &str,
	target: &aidash_domain::memory::documents::MemoryScope,
) -> Result<Vec<aidash_domain::memory::dreaming::TopicHint>> {
	let subjects = lease.require_access()?.subjects.clone();
	let mut live = LiveSources::default();
	let mut hints =
		phase2::scope_topic_hints(lease.tx(), tenant, target, &subjects, live.lost()).await?;
	live.check(lease.require_access()?, hints.sources.iter().copied())
		.await?;
	// Leaving a row out can let another one in, which has to be checked as well.
	while hints
		.sources
		.iter()
		.any(|source| live.lost().contains(&source.source_id))
	{
		hints =
			phase2::scope_topic_hints(lease.tx(), tenant, target, &subjects, live.lost()).await?;
		live.check(lease.require_access()?, hints.sources.iter().copied())
			.await?;
	}
	models.offer_hints(phase2::Audience::new(target, &subjects), hints.sources);
	Ok(hints.topics)
}

/// Refuse to write anything from an answer that saw a topic hint whose source was
/// withdrawn in the meantime. A withdrawal that comes later waits for the caller's
/// transaction. The next attempt asks the model again, without that hint.
async fn require_hints(
	lease: &mut Lease<'_>,
	models: &crate::semantic::services::memory_models::Models,
) -> Result<()> {
	let Some((audience, seen)) = models.hints_seen() else {
		return Ok(());
	};
	let seen: Vec<_> = seen.into_iter().collect();
	let authority = LiveSources::default()
		.authority(lease.require_access()?, &seen)
		.await?;
	if audience.may_read(&authority, &seen) {
		Ok(())
	} else {
		Err(Error::Conflict(CHANGED_DURING_CALL.into()))
	}
}

#[allow(clippy::too_many_arguments)]
async fn execute(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	bank: &Bank,
	provider: &EntityRef,
	id: Uuid,
	claim: Uuid,
	input: &Input,
	authority: serde_json::Value,
) -> Result<()> {
	let duty = match input {
		Input::VersionedSource { duty, .. } | Input::ClosingRun { duty, .. }
			if duty.stage == LearningStage::Extraction =>
		{
			duty
		}
		Input::VersionedSource { .. } | Input::ClosingRun { .. } => {
			return Err(Error::Internal(
				"engine job stage does not match its input".into(),
			));
		}
	};
	let claimed = Claimed {
		store,
		bank,
		provider,
		id,
		claim,
		authority: &authority,
		duty,
		sources: input.sources(),
		episode: input.episode(),
	};
	let mut prepared = None;
	if let Input::VersionedSource {
		source: Evidence::DriveFile { file },
		..
	} = input
	{
		let (tenant, drive_file) = claimed
			.with_read(outside, async |lease| {
				claimed.authorize_duty(lease, duty, true).await?;
				super::learning::prepare_drive_file(lease, bank.thread, file).await
			})
			.await?;
		prepared = Some(
			super::learning::drive_text_outside(
				store,
				outside,
				&tenant,
				&drive_file,
				file,
				MAX_VERSIONED_SOURCE_BYTES,
			)
			.await?,
		);
	}
	let Some((policy, models)) = claimed
		.with_read(outside, async |lease| {
			let policy =
				crate::semantic::native_memory::policy(lease, &bank.tenant, provider).await?;
			let digest =
				aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(input)?);
			let operation = crate::semantic::native_memory::request_id(id, "engine-operation")?;
			// Another job has already published this source at this scope.
			if let Some(source) = input.checked_episode(lease, bank).await?
				&& source.open(lease).await?.is_none()
			{
				return Ok(None);
			}
			let duty = claimed.authorize_duty(lease, duty, true).await?;
			let models = crate::semantic::services::memory_models::Models::resolve(
				store,
				lease,
				provider.clone(),
				bank.clone(),
				policy.clone(),
				operation,
				digest,
				duty,
			)
			.await?;
			Ok(Some((policy, models)))
		})
		.await?
	else {
		return Ok(());
	};
	let engine = aidash_application::memory::Engine {
		provider,
		policy: &policy,
		models: &models,
	};
	let mut sources = Sources {
		claimed: &claimed,
		max_visits: policy.bounds.max_graph_visits,
		reopened: false,
	};
	let learned = async {
		// Extracted facts the host could not admit.
		let mut dropped = 0_usize;
		match input {
			Input::ClosingRun {
				run,
				revision,
				ranges,
				..
			} => {
				if !policy.learn_from_runs {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				let hints = claimed
					.with_read(outside, async |lease| {
						let Some(source) = input.checked_episode(lease, bank).await? else {
							return Ok(Vec::new());
						};
						topic_hints(lease, &models, &bank.tenant, &source.origin.scope).await
					})
					.await?;
				let result = closing::learn(
					outside, &claimed, &models, bank, *run, *revision, ranges, &hints,
				)
				.await?;
				dropped = usize::from(result.incomplete);
				sources.reopened = true;
				claimed
					.with_write(outside, async |lease| {
						if let Some(source) = input.checked_episode(lease, bank).await? {
							source
								.publish(lease, &models, result, (0, 1), &Default::default())
								.await?;
						}
						super::closing_prefixes::discard(&mut **lease.tx(), *run).await
					})
					.await?;
			}
			Input::VersionedSource {
				source,
				part,
				partition,
				..
			} => {
				if let Evidence::ExternalCall {
					scope: external, ..
				} = source && !models.may_learn_external(external)
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				let text = claimed
					.with_read(outside, async |lease| {
						super::learning::versioned_text(
							prepared,
							lease,
							bank,
							source,
							MAX_VERSIONED_SOURCE_BYTES,
						)
						.await
					})
					.await?;
				let text = text.as_deref().filter(|text| !text.trim().is_empty());
				let mut result = aidash_domain::memory::dreaming::Episode::default();
				let rationale = if matches!(source, Evidence::HumanResponse { .. }) {
					text.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
						.and_then(|v| serde_json::from_value(v["rationale"].clone()).ok())
						.unwrap_or_default()
				} else {
					Default::default()
				};
				let hints = claimed
					.with_read(outside, async |lease| {
						let Some(episode) = input.checked_episode(lease, bank).await? else {
							return Ok(Vec::new());
						};
						topic_hints(lease, &models, &bank.tenant, &episode.origin.scope).await
					})
					.await?;
				match (text, partition) {
					(Some(text), Some(partition)) => {
						let parts = partition.parts(text)?;
						let text = parts.get(*part).ok_or_else(|| {
							Error::Conflict("versioned memory source part changed".into())
						})?;
						let learned = engine
							.learn(outside, &mut sources, bank, source, text, &hints)
							.await?;
						dropped = learned.dropped;
						result.merge(learned.facts, dropped > 0);
						result.merge_meta(learned.topic_slug, learned.title, learned.summary);
					}
					(None, None) if *part == 0 => {}
					_ => return Err(Error::Conflict("versioned memory source changed".into())),
				}
				sources.reopened = true;
				claimed
					.with_write(outside, async |lease| {
						let Some(episode) = input.checked_episode(lease, bank).await? else {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
						};
						units::current(
							lease,
							bank.thread,
							std::slice::from_ref(source),
							policy.bounds.max_graph_visits,
						)
						.await?;
						episode
							.publish(
								lease,
								&models,
								result,
								(
									*part,
									partition.as_ref().map_or(1, OffloadVersion::part_count),
								),
								&rationale,
							)
							.await?;
						Ok(())
					})
					.await?;
			}
		}
		Ok(dropped)
	}
	.await;
	let dropped = match learned {
		Ok(dropped) => dropped,
		Err(error) if sources.reopened => return Err(changed_during_call(id, error)),
		Err(error) => return Err(error),
	};
	// Claim outcome and publication commit together; a crash after commit is idempotent.
	claimed
		.with_phase(outside, true, async |lease| {
			claimed.confirm(lease).await?;
			let rows = native::query(
				&Query::update()
					.table(Alias::new("memory_engine_jobs"))
					.value(Alias::new("state"), "complete")
					.value(Alias::new("last_error"), None::<String>)
					.value(Alias::new("last_error_detail"), None::<String>)
					.value(
						Alias::new("dropped_facts"),
						i32::try_from(dropped).unwrap_or(i32::MAX),
					)
					.value(Alias::new("updated_at"), Utc::now())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("claim").eq(Expr::value(claim)))
					.and_where(Expr::col("state").eq("running"))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
			.rows_affected();
			if rows != 1 {
				return Err(Error::Conflict("engine claim was replaced".into()));
			}
			Ok(())
		})
		.await
}
