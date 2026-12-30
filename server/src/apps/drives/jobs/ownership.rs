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
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking, queries};
use aidash_application::{
	TaskGroup,
	task_group::{ChildContext, DrainSupervisor},
};
use aidash_domain::drive::pipeline::{
	PublicationOutcome, PublicationStep, publication as transition,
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
	/// `None` when the publication does not depend on the Run's control.
	pub(super) control_revision: Option<i64>,
	pub(super) attempts: i64,
	pub(super) owner_token: Uuid,
	pub(super) fence: Option<aidash_domain::scratch::execution_pod::ExecutionFence>,
	/// The concurrent transfers and renewals of one claim lock the same rows
	/// without waiting. They take turns here, so that none of them reports
	/// another as a foreign owner.
	turn: Arc<tokio::sync::Mutex<()>>,
}

impl LeaseKey {
	/// Hold this only across one short transaction, never across a transfer.
	pub(super) async fn turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
		self.turn.lock().await
	}
}

/// The context of a child that does part of this publication: it must still
/// find the Visibility Epoch its caller is held to. A renewal is not such work.
pub(super) fn correlated(supervisor: &DrainSupervisor) -> ChildContext {
	let context = ChildContext::new().abort_under(supervisor.clone());
	match crate::database::visibility::inherited() {
		Some(epoch) => context.with_expected_epoch(epoch),
		None => context,
	}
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
	if !crate::database::lock_order::try_advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryDriveJob,
		crate::database::lock_order::LockKey::Uuid(id),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(format!("drive-job:{id}")).into(),
				Expr::value(0_i64).into(),
			],
		)],
	)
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

/// Lock the row of a job if it still matches `query`, without waiting.
async fn lock_job(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	query: reinhardt::query::SelectStatement,
) -> Result<Option<crate::database::native::Row>> {
	lock_order::query_optional(
		tx,
		LockResource::DriveJobs,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		query,
		None,
	)
	.await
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
		.to_owned();
	if lock_job(tx, lease.job_id, query).await?.is_none() {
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
				.to_owned();
			let Some(job) = crate::database::lock_order::queries::query_optional_model::<Job>(
				tx,
				crate::database::lock_order::LockResource::DriveJobs,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::Nowait),
				query,
			)
			.await?
			else {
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
	let _turn = lease.turn().await;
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
				.to_owned();
			if lock_job(tx.as_mut(), lease.job_id, query).await?.is_none() {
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
			let active_staging = Query::select()
				.column("id")
				.from("drive_job_staging")
				.and_where(db::col("tenant").eq(lease.tenant.as_str()))
				.and_where(db::col("job_id").eq(Expr::value(lease.job_id)))
				.and_where(db::col("owner_token").eq(Expr::value(lease.owner_token)))
				.and_where(db::col("lease_until").gt(clock()))
				.to_owned();
			let ids = queries::locked_ids(
				tx.as_mut(),
				LockResource::DriveJobStaging,
				Vec::new(),
				LockMode::Update,
				Some(NonBlocking::Nowait),
				active_staging,
				"id",
			)
			.await?;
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

/// Renew once on a task of its own. A renewal cut short leaves that task's root
/// unusable, never the root the caller settles the job with.
async fn renew_apart(
	outside: &mut OutsideTx,
	supervisor: &DrainSupervisor,
	store: &Store,
	lease: &LeaseKey,
	expected_until: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
	let (store, lease) = (store.clone(), lease.clone());
	let mut group = TaskGroup::<Result<DateTime<Utc>>>::new();
	group
		.try_spawn_root_with_context(
			outside,
			ChildContext::new().abort_under(supervisor.clone()),
			move |child| {
				Box::pin(async move { renew_lease(child, &store, &lease, expected_until).await })
			},
		)
		.map_err(draining)?;
	// Don't let control-pool admission suspend the uploader indefinitely.
	// An unknown renewal outcome is resolved by the fence.
	tokio::time::timeout(Duration::from_secs(5), group.join_first())
		.await
		.map_err(|_| Error::Unavailable("Drive job renewal timed out".into()))?
		.value
}

fn draining(error: aidash_application::task_group::DrainError) -> Error {
	Error::Unavailable(format!("Drive publication draining: {error}"))
}

async fn renew_loop<T>(
	outside: &mut OutsideTx,
	supervisor: DrainSupervisor,
	store: Store,
	lease: LeaseKey,
	latest: Arc<Mutex<(DateTime<Utc>, Instant)>>,
) -> Result<T> {
	loop {
		let (expected_until, next_renew_at) =
			*latest.lock().unwrap_or_else(PoisonError::into_inner);
		tokio::time::sleep_until(next_renew_at).await;
		let next_until = renew_apart(outside, &supervisor, &store, &lease, expected_until).await?;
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
	let renew_store = store.clone();
	let scope = crate::database::task_scope::CapturedTaskScope::capture();
	let mut group = TaskGroup::<Result<T>>::new();
	group
		.try_spawn_root_with_context(outside, correlated(&supervisor), move |child| {
			Box::pin(scope.scope(work(child)))
		})
		.map_err(draining)?;
	let context = ChildContext::new().abort_under(supervisor.clone());
	if let Err(error) = group.try_spawn_root_with_context(outside, context, move |child| {
		Box::pin(renew_loop::<T>(
			child,
			supervisor,
			renew_store,
			lease,
			latest,
		))
	}) {
		group.abort_and_join().await;
		return Err(draining(error));
	}
	let outcome = group.join_first().await;
	outcome.apply_refusal_note();
	if outcome.visibility_stale {
		crate::database::visibility::adopt_stale_child();
	}
	outcome.value
}

pub(super) struct Claim<'a> {
	pub(super) job: &'a Job,
	owner_token: Uuid,
	until: DateTime<Utc>,
	renew_at: Instant,
	turn: Arc<tokio::sync::Mutex<()>>,
}

impl<'a> Claim<'a> {
	pub(super) fn new(job: &'a Job, owner_token: Uuid, until: DateTime<Utc>) -> Self {
		Self {
			job,
			owner_token,
			until,
			renew_at: Instant::now() + RENEW_AFTER,
			turn: Arc::default(),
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
			control_revision: self.job.plan.fenced_revision(),
			attempts: self.job.attempts,
			owner_token: self.owner_token,
			fence: self.job.plan.fence,
			turn: Arc::clone(&self.turn),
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
			.to_owned();
		Ok(lock_job(tx, self.job.id, query).await?.is_some())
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
		// A supervisor of its own, not only the enclosing one: `work` may spawn
		// further tasks, and a job must not be settled before they are gone.
		crate::database::provider_io::with_local_drain(async |supervisor| {
			if Instant::now() >= self.renew_at {
				self.until = renew_apart(outside, &supervisor, store, &lease, self.until).await?;
				self.renew_at = Instant::now() + RENEW_AFTER;
			}
			let latest = Arc::new(Mutex::new((self.until, self.renew_at)));
			let result =
				run_during_group(outside, store, lease, Arc::clone(&latest), supervisor, work)
					.await;
			(self.until, self.renew_at) = *latest.lock().unwrap_or_else(PoisonError::into_inner);
			result
		})
		.await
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

	/// Wait for a transfer slot while this claim keeps renewing. Hold it from
	/// the reservation until adoption.
	pub(super) async fn transfer_slot(
		&mut self,
		outside: &mut OutsideTx,
		store: &Store,
	) -> Result<tokio::sync::OwnedSemaphorePermit> {
		let slots = Arc::clone(&store.scratch_upload_slots);
		if let Ok(slot) = Arc::clone(&slots).try_acquire_owned() {
			return Ok(slot);
		}
		self.during(outside, store, async move {
			slots
				.acquire_owned()
				.await
				.map_err(|error| Error::Internal(error.to_string()))
		})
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
			.to_owned();
		if crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::Drives,
			vec![crate::database::lock_order::LockKey::Uuid(
				self.job.drive_id,
			)],
			crate::database::lock_order::LockMode::Share,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			drive,
			None,
		)
		.await?
		.is_none()
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		self.require(tx).await?;
		if digests.is_empty() {
			return Ok(());
		}
		let mut sorted_digests = digests.to_vec();
		sorted_digests.sort_unstable();
		sorted_digests.dedup();
		let query = db::select("core_blobs", &self.job.tenant)
			.and_where(db::col("digest").is_in(sorted_digests.iter().copied()))
			.order_by("digest", Order::Asc)
			.to_owned();
		let locked = crate::database::lock_order::queries::query_all_models::<Digest>(
			tx,
			crate::database::lock_order::LockResource::CoreBlobs,
			sorted_digests
				.iter()
				.map(|digest| {
					crate::database::lock_order::LockKey::Text(format!(
						"{}:{digest}",
						self.job.tenant
					))
				})
				.collect(),
			crate::database::lock_order::LockMode::Share,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			query,
			None,
		)
		.await?;
		if locked.len() != sorted_digests.len() {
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
		let outcome = if matches!(publication, db::Publication::Published { .. }) {
			PublicationOutcome::Published
		} else {
			PublicationOutcome::Conflict
		};
		let PublicationStep::Finish {
			state,
			release_blobs,
		} = transition(outcome, self.job.attempts)
		else {
			return Err(Error::Conflict("missing Drive publication result".into()));
		};
		let result = serde_json::to_value(publication)?;
		self.finish(tx.as_mut(), state, &result, release_blobs)
			.await?;
		reconcile::expire_job_staging_in(
			store,
			tx,
			&self.job.tenant,
			self.job.id,
			self.owner_token,
		)
		.await?;
		Ok(result)
	}

	/// The caller holds this claim in the same transaction as its manifest
	/// or failure notice. Refuse expiry even during a large manifest write.
	pub(super) async fn finish(
		&self,
		tx: &mut dyn TransactionExecutor,
		state: PublicationState,
		result: &Value,
		release_blobs: bool,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table("drive_jobs")
			.value("state", state.as_str())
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
				let outcome = if permanent_failure(&error) {
					PublicationOutcome::PermanentFailure
				} else if crate::database::sweep::busy(&error)
					|| matches!(error, Error::PlacementContention(_))
				{
					PublicationOutcome::Contention
				} else {
					PublicationOutcome::TransientFailure
				};
				match transition(outcome, job.attempts) {
					PublicationStep::Finish {
						state,
						release_blobs,
					} => {
						report_exchange_issue(store.deployment.as_str(), tx.as_mut(), job).await?;
						let result = failed_publication(job.id, &error);
						self.finish(tx.as_mut(), state, &result, release_blobs)
							.await?;
						reconcile::expire_job_staging_in(
							store,
							tx,
							&job.tenant,
							job.id,
							self.owner_token,
						)
						.await?;
						return Ok(Settled::Failed(result));
					}
					PublicationStep::Yield => {
						// The next pass re-evaluates the job without consuming backoff.
						db::update(
							tx.as_mut(),
							"drive_jobs",
							&job.tenant,
							job.id,
							[("retry_at", clock()), ("owner_token", Expr::null().into())],
						)
						.await?;
					}
					PublicationStep::Retry => {
						db::defer(tx.as_mut(), "drive_jobs", &job.tenant, job.id, job.attempts)
							.await?;
						db::update(
							tx.as_mut(),
							"drive_jobs",
							&job.tenant,
							job.id,
							[("owner_token", Expr::null().into())],
						)
						.await?;
					}
				}
				reconcile::expire_job_staging_in(store, tx, &job.tenant, job.id, self.owner_token)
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
