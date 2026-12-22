//! A pending job's retry time is also its takeover deadline. Takeovers
//! require a due row, so the next deadline strictly exceeds the previous
//! one. Every claim also receives a fresh immutable `owner_token` UUID so
//! staging reservations and concurrent lease renewals stay unambiguously bound
//! to one claim generation across renewals. A failed attempt changes the
//! attempt count even if its backoff lands on the same timestamp. Never charge
//! a crash or contention as a failure.
//!
//! Keep the legacy per-job key for each transition. Drain legacy publishers
//! (including inline calls) before cutover or rollback. They can ignore a
//! future retry time after an earlier scan and write an unfenced failure.
use super::*;
use aidash_application::{
	TaskGroup,
	task_group::{ChildContext, DrainSupervisor, current_drain_supervisor},
};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use reinhardt::{
	db::orm::execution::convert_values,
	query::{IntoIden, PostgresQueryBuilder, QueryStatementBuilder},
};
use std::{
	sync::{Arc, Mutex, PoisonError},
	time::Duration,
};
use tokio::time::Instant;

pub(super) const LEASE: chrono::Duration = chrono::Duration::minutes(2);
const RENEW_AFTER: Duration = Duration::from_secs(30);

/// Immutable identity of one claimed job generation. Passed to isolated upload
/// tasks so renewals that advance `drive_jobs.retry_at` never invalidate live
/// staging checks belonging to the same claim owner.
#[derive(Clone)]
pub(super) struct LeaseKey {
	pub(super) tenant: String,
	pub(super) job_id: Uuid,
	pub(super) run_id: Uuid,
	pub(super) task_id: Uuid,
	pub(super) control_revision: i64,
	pub(super) attempts: i64,
	pub(super) owner_token: Uuid,
	pub(super) fence: Option<aidash_domain::scratch::execution_pod::ExecutionFence>,
}

pub(super) fn clock() -> SimpleExpr {
	SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![])
}

pub(super) async fn now(tx: &mut dyn TransactionExecutor) -> Result<DateTime<Utc>> {
	let query = Query::select()
		.expr(clock())
		.to_string(PostgresQueryBuilder);
	crate::database::native::query_scalar(&query)
		.scalar_one(tx)
		.await
}

async fn try_key(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
	let query = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_try_advisory_xact_lock".into_iden(),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![
					Expr::value(format!("drive-job:{id}")).into(),
					Expr::value(0_i64).into(),
				],
			)],
		))
		.to_string(PostgresQueryBuilder);
	if !crate::database::native::query_scalar::<bool>(&query)
		.scalar_one(tx)
		.await?
	{
		return Err(Error::SweepBusy("Drive job"));
	}
	Ok(())
}

fn live_predicate(tenant: &str, job_id: Uuid, attempts: i64, owner_token: Uuid) -> SimpleExpr {
	db::col("tenant")
		.eq(tenant)
		.and(db::col("id").eq(Expr::value(job_id)))
		.and(db::col("state").eq("pending"))
		.and(db::col("attempts").eq(attempts))
		.and(db::col("owner_token").eq(Expr::value(owner_token)))
		.and(db::col("retry_at").gt(clock()))
}

pub(super) async fn require_token(
	tx: &mut dyn TransactionExecutor,
	lease: &LeaseKey,
) -> Result<()> {
	try_key(tx, lease.job_id).await?;
	let query = Query::select()
		.column("id")
		.from("drive_jobs")
		.and_where(live_predicate(
			&lease.tenant,
			lease.job_id,
			lease.attempts,
			lease.owner_token,
		))
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::Nowait)
		.to_owned();
	if db::rows::<Value>(tx, &query).await?.is_empty() {
		return Err(Error::Unavailable("Drive job lease lost".into()));
	}
	Ok(())
}

pub(super) async fn claim(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	id: Uuid,
) -> Result<Option<(Job, Uuid, DateTime<Utc>)>> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			try_key(tx, id).await?;
			let query = db::select("drive_jobs", tenant)
				.and_where(db::col("id").eq(Expr::value(id)))
				.and_where(db::col("state").eq("pending"))
				.and_where(db::due())
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::Nowait)
				.to_owned();
			let Some(job) = db::rows::<Job>(tx, &query).await?.pop() else {
				return Ok(None);
			};
			let owner_token = Uuid::new_v4();
			let until = now(tx).await? + LEASE;
			db::update(
				tx,
				"drive_jobs",
				tenant,
				id,
				[
					("retry_at", Expr::value(until).into()),
					("owner_token", Expr::value(owner_token).into()),
				],
			)
			.await?;
			Ok(Some((job, owner_token, until)))
		})
		.await
}

async fn renew_lease(
	outside: &mut OutsideTx,
	store: &Store,
	lease: &LeaseKey,
	expected_until: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
	let scope = TenancyScope::tenant(&lease.tenant)?;
	store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			check_run_fence_fields(
				tx.as_mut(),
				&lease.tenant,
				lease.run_id,
				lease.task_id,
				lease.control_revision,
			)
			.await?;
			try_key(tx.as_mut(), lease.job_id).await?;
			let query = Query::select()
				.column("id")
				.from("drive_jobs")
				.and_where(
					live_predicate(
						&lease.tenant,
						lease.job_id,
						lease.attempts,
						lease.owner_token,
					)
					.and(db::col("retry_at").eq(Expr::value(expected_until))),
				)
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::Nowait)
				.to_owned();
			if db::rows::<Value>(tx.as_mut(), &query).await?.is_empty() {
				return Err(Error::Unavailable("Drive job lease lost".into()));
			}
			let until = now(tx.as_mut()).await? + LEASE;
			db::update(
				tx.as_mut(),
				"drive_jobs",
				&lease.tenant,
				lease.job_id,
				[("retry_at", Expr::value(until).into())],
			)
			.await?;
			#[derive(Deserialize)]
			struct StagingId {
				id: Uuid,
			}
			let active_staging = Query::select()
				.column("id")
				.from("drive_job_staging")
				.and_where(db::col("tenant").eq(lease.tenant.as_str()))
				.and_where(db::col("job_id").eq(Expr::value(lease.job_id)))
				.and_where(db::col("owner_token").eq(Expr::value(lease.owner_token)))
				.and_where(db::col("lease_until").gt(clock()))
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::Nowait)
				.to_owned();
			let ids: Vec<Uuid> = db::rows::<StagingId>(tx.as_mut(), &active_staging)
				.await?
				.into_iter()
				.map(|row| row.id)
				.collect();
			if !ids.is_empty() {
				let (sql, values) = Query::update()
					.table("drive_job_staging")
					.value("lease_until", until)
					.and_where(db::col("tenant").eq(lease.tenant.as_str()))
					.and_where(db::col("id").is_in(ids.iter().copied().map(Expr::value)))
					.and_where(db::col("owner_token").eq(Expr::value(lease.owner_token)))
					.and_where(db::col("lease_until").gt(clock()))
					.build(PostgresQueryBuilder);
				tx.execute(&sql, convert_values(values)).await?;
				store
					.capabilities
					.renew_drive_staging_leases(tx, &lease.tenant, &ids, until)
					.await?;
			}
			Ok(until)
		})
		.await
}

async fn renew_with_timeout(
	outside: &mut OutsideTx,
	store: &Store,
	lease: &LeaseKey,
	expected_until: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
	// Don't let control-pool admission suspend the uploader indefinitely.
	// An unknown renewal outcome is resolved by the fence.
	tokio::time::timeout(
		Duration::from_secs(5),
		renew_lease(outside, store, lease, expected_until),
	)
	.await
	.map_err(|_| Error::Unavailable("Drive job renewal timed out".into()))?
}

async fn renew_loop<T>(
	outside: &mut OutsideTx,
	store: Store,
	lease: LeaseKey,
	latest: Arc<Mutex<(DateTime<Utc>, Instant)>>,
) -> Result<T> {
	loop {
		let next_renew_at = latest.lock().unwrap_or_else(PoisonError::into_inner).1;
		tokio::time::sleep_until(next_renew_at).await;
		let expected_until = latest.lock().unwrap_or_else(PoisonError::into_inner).0;
		let next_until = renew_with_timeout(outside, &store, &lease, expected_until).await?;
		let next_at = Instant::now() + RENEW_AFTER;
		*latest.lock().unwrap_or_else(PoisonError::into_inner) = (next_until, next_at);
	}
}

async fn run_during_group<T: Send + 'static>(
	outside: &mut OutsideTx,
	store: &Store,
	lease: LeaseKey,
	latest: Arc<Mutex<(DateTime<Utc>, Instant)>>,
	supervisor: DrainSupervisor,
	work: impl for<'w> FnOnce(&'w mut OutsideTx) -> BoxFuture<'w, Result<T>> + Send + 'static,
) -> Result<T> {
	let context = || ChildContext::new().abort_under(supervisor.clone());
	let renew_latest = Arc::clone(&latest);
	let renew_store = store.clone();
	let mut group = TaskGroup::<Result<T>>::new();
	if let Err(error) = group.try_spawn_root_with_context(outside, context(), work) {
		return Err(Error::Unavailable(format!(
			"Drive publication draining: {error}"
		)));
	}
	if let Err(error) =
		group.try_spawn_root_with_context(outside, context(), move |renew_outside| {
			Box::pin(renew_loop::<T>(
				renew_outside,
				renew_store,
				lease,
				renew_latest,
			))
		}) {
		group.abort_and_join().await;
		return Err(Error::Unavailable(format!(
			"Drive publication draining: {error}"
		)));
	}
	let outcome = group.join_first().await;
	outcome.apply_refusal_note();
	outcome.value
}

pub(super) struct Claim<'a> {
	pub(super) job: &'a Job,
	owner_token: Uuid,
	until: DateTime<Utc>,
	renew_at: Instant,
}

impl<'a> Claim<'a> {
	pub(super) fn new(job: &'a Job, owner_token: Uuid, until: DateTime<Utc>) -> Self {
		Self {
			job,
			owner_token,
			until,
			renew_at: Instant::now() + RENEW_AFTER,
		}
	}

	pub(super) fn owner_token(&self) -> Uuid {
		self.owner_token
	}

	pub(super) fn lease_key(&self) -> LeaseKey {
		LeaseKey {
			tenant: self.job.tenant.clone(),
			job_id: self.job.id,
			run_id: self.job.run_id,
			task_id: self.job.task_id,
			control_revision: self.job.plan.control_revision,
			attempts: self.job.attempts,
			owner_token: self.owner_token,
			fence: self.job.plan.fence,
		}
	}

	fn live(&self) -> SimpleExpr {
		live_predicate(
			&self.job.tenant,
			self.job.id,
			self.job.attempts,
			self.owner_token,
		)
		.and(db::col("retry_at").eq(Expr::value(self.until)))
	}

	/// Lock the exact live generation, never a replacement. Call only in a
	/// short transaction that will commit or roll back the protected change.
	async fn lock(&self, tx: &mut dyn TransactionExecutor) -> Result<bool> {
		try_key(tx, self.job.id).await?;
		let query = Query::select()
			.column("id")
			.from("drive_jobs")
			.and_where(self.live())
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_owned();
		Ok(!db::rows::<Value>(tx, &query).await?.is_empty())
	}

	pub(super) async fn require(&self, tx: &mut dyn TransactionExecutor) -> Result<()> {
		if !self.lock(tx).await? {
			return Err(Error::Unavailable("Drive job lease lost".into()));
		}
		Ok(())
	}

	/// Run `work` on an isolated task with its own `&mut OutsideTx` while an
	/// isolated heartbeat task renews the job and active staging leases in
	/// short control-pool transactions. Both tasks abort and join before
	/// returning, keeping the latest committed deadline on `self`.
	pub(super) async fn during_root<T: Send + 'static>(
		&mut self,
		outside: &mut OutsideTx,
		store: &Store,
		work: impl for<'w> FnOnce(&'w mut OutsideTx) -> BoxFuture<'w, Result<T>> + Send + 'static,
	) -> Result<T> {
		let lease = self.lease_key();
		if Instant::now() >= self.renew_at {
			let next = renew_with_timeout(outside, store, &lease, self.until).await?;
			self.until = next;
			self.renew_at = Instant::now() + RENEW_AFTER;
		}
		let latest = Arc::new(Mutex::new((self.until, self.renew_at)));
		let result = match current_drain_supervisor() {
			Some(supervisor) => {
				run_during_group(outside, store, lease, Arc::clone(&latest), supervisor, work).await
			}
			None => {
				crate::database::provider_io::with_local_drain(async |supervisor| {
					run_during_group(outside, store, lease, Arc::clone(&latest), supervisor, work)
						.await
				})
				.await
			}
		};
		let (until, renew_at) = *latest.lock().unwrap_or_else(PoisonError::into_inner);
		self.until = until;
		self.renew_at = renew_at;
		result
	}

	pub(super) async fn during<T: Send + 'static>(
		&mut self,
		outside: &mut OutsideTx,
		store: &Store,
		work: impl Future<Output = Result<T>> + Send + 'static,
	) -> Result<T> {
		self.during_root(outside, store, move |_child| Box::pin(work))
			.await
	}

	/// Original files and optimistic merges use exactly the same handoff.
	/// Keep GC excluded from each catalogue entry through the reference commit.
	pub(super) async fn lock_staging(
		&self,
		tx: &mut dyn TransactionExecutor,
		digests: &[&str],
	) -> Result<()> {
		check_run_fence(tx, self.job).await?;
		lock_source(tx, self.job).await?;
		let drive = Query::select()
			.column("id")
			.from("drives")
			.and_where(db::col("tenant").eq(self.job.tenant.as_str()))
			.and_where(db::col("id").eq(Expr::value(self.job.drive_id)))
			.and_where(db::col("node").eq(self.job.plan.node.as_str()))
			.lock(LockType::Share)
			.lock_behavior(LockBehavior::Nowait)
			.to_owned();
		if db::rows::<Value>(tx, &drive).await?.is_empty() {
			return Err(Error::Forbidden);
		}
		self.require(tx).await?;
		if digests.is_empty() {
			return Ok(());
		}
		let query = db::select("core_blobs", &self.job.tenant)
			.and_where(db::col("digest").is_in(digests.iter().copied()))
			.order_by("digest", Order::Asc)
			.lock(LockType::Share)
			.lock_behavior(LockBehavior::Nowait)
			.to_owned();
		if db::rows::<Digest>(tx, &query).await?.len() != digests.len() {
			return Err(Error::Internal("A reused Drive blob was collected".into()));
		}
		Ok(())
	}

	pub(super) async fn published(
		&self,
		tx: &mut crate::database::native::Transaction,
		store: &Store,
		publication: db::Publication,
	) -> Result<Value> {
		// Conflict evidence can still refer to the staged proposal.
		let release = matches!(publication, db::Publication::Published { .. });
		let result = serde_json::to_value(publication)?;
		self.finish(tx.as_mut(), "finished", &result, release)
			.await?;
		reconcile::release_job_staging_in(
			store,
			tx,
			&self.job.tenant,
			self.job.id,
			self.owner_token,
			false,
		)
		.await?;
		Ok(result)
	}

	/// The caller holds this claim in the same transaction as its manifest
	/// or failure notice. Refuse expiry even during a large manifest write.
	async fn finish(
		&self,
		tx: &mut dyn TransactionExecutor,
		state: &str,
		result: &Value,
		release_blobs: bool,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table("drive_jobs")
			.value("state", state)
			.value("result", result.to_string())
			.value_expr("retry_at", Expr::null())
			.value_expr("owner_token", Expr::null())
			.and_where(self.live())
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Unavailable("Drive job lease lost".into()));
		}
		if release_blobs {
			db::delete(
				tx,
				"drive_job_blobs",
				&self.job.tenant,
				db::col("job_id").eq(Expr::value(self.job.id)),
			)
			.await?;
		}
		Ok(())
	}

	/// A stale worker cannot report a failure, notify the Conductor, or
	/// reschedule work owned by its successor. Only return a permanent
	/// failure inline after committing that very result.
	pub(super) async fn settle_error(
		&self,
		outside: &mut OutsideTx,
		store: &Store,
		error: Error,
	) -> Result<Option<Value>> {
		enum Settled {
			Lost,
			Failed(Value),
			Retry(Error),
		}
		let job = self.job;
		let scope = TenancyScope::tenant(&job.tenant)?;
		let outcome = store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				if !self.lock(tx.as_mut()).await? {
					return Ok(Settled::Lost);
				}
				if permanent_failure(&error) {
					report_exchange_issue(store.deployment.as_str(), tx.as_mut(), job).await?;
					let result = failed_publication(job.id, &error);
					self.finish(tx.as_mut(), "failed", &result, true).await?;
					reconcile::release_job_staging_in(
						store,
						tx,
						&job.tenant,
						job.id,
						self.owner_token,
						false,
					)
					.await?;
					return Ok(Settled::Failed(result));
				}
				if crate::database::sweep::busy(&error)
					|| matches!(error, Error::PlacementContention(_))
				{
					// The next pass re-evaluates the job without consuming backoff.
					db::update(
						tx.as_mut(),
						"drive_jobs",
						&job.tenant,
						job.id,
						[("retry_at", clock()), ("owner_token", Expr::null().into())],
					)
					.await?;
				} else {
					db::defer(tx.as_mut(), "drive_jobs", &job.tenant, job.id, job.attempts).await?;
					db::update(
						tx.as_mut(),
						"drive_jobs",
						&job.tenant,
						job.id,
						[("owner_token", Expr::null().into())],
					)
					.await?;
				}
				// Release this attempt's staging reservations before clearing
				// `owner_token`, so an immediate retry never waits on its own lease.
				reconcile::release_job_staging_in(
					store,
					tx,
					&job.tenant,
					job.id,
					self.owner_token,
					true,
				)
				.await?;
				Ok(Settled::Retry(error))
			})
			.await?;
		match outcome {
			Settled::Lost => Ok(None),
			Settled::Failed(result) => Ok(Some(result)),
			Settled::Retry(error) => Err(error),
		}
	}
}
