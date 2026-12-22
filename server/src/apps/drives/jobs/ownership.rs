//! A pending job's retry time is also its takeover deadline. Takeovers
//! require a due row, so the next deadline strictly exceeds the previous
//! one. A failed attempt changes the attempt count even if its backoff lands
//! on the same timestamp. Never charge a crash or contention as a failure.
//!
//! Keep the legacy per-job key for each transition. Drain legacy publishers
//! (including inline calls) before cutover or rollback. They can ignore a
//! future retry time after an earlier scan and write an unfenced failure.
use super::*;
use chrono::{DateTime, Utc};
use reinhardt::{
	db::orm::execution::convert_values,
	query::{IntoIden, PostgresQueryBuilder, QueryStatementBuilder},
};
use std::time::Duration;
use tokio::time::Instant;

const LEASE: chrono::Duration = chrono::Duration::minutes(2);
const RENEW_AFTER: Duration = Duration::from_secs(30);

fn clock() -> SimpleExpr {
	SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![])
}

async fn now(tx: &mut dyn TransactionExecutor) -> Result<DateTime<Utc>> {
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

pub(super) async fn claim(
	store: &Store,
	tenant: &str,
	id: Uuid,
) -> Result<Option<(Job, DateTime<Utc>)>> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.atomic(&scope, async |tx| {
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
			let until = now(tx).await? + LEASE;
			db::update(
				tx,
				"drive_jobs",
				tenant,
				id,
				[("retry_at", Expr::value(until).into())],
			)
			.await?;
			Ok(Some((job, until)))
		})
		.await
}

pub(super) struct Claim<'a> {
	pub(super) job: &'a Job,
	until: DateTime<Utc>,
	renew_at: Instant,
}

impl<'a> Claim<'a> {
	pub(super) fn new(job: &'a Job, until: DateTime<Utc>) -> Self {
		Self {
			job,
			until,
			renew_at: Instant::now() + RENEW_AFTER,
		}
	}

	fn live(&self) -> SimpleExpr {
		let job = self.job;
		db::col("tenant")
			.eq(job.tenant.as_str())
			.and(db::col("id").eq(Expr::value(job.id)))
			.and(db::col("state").eq("pending"))
			.and(db::col("attempts").eq(job.attempts))
			.and(db::col("retry_at").eq(Expr::value(self.until)))
			.and(db::col("retry_at").gt(clock()))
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
		Ok(crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::DriveJobs,
			vec![crate::database::lock_order::LockKey::Uuid(self.job.id)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			query,
			None,
		)
		.await?
		.is_some())
	}

	pub(super) async fn require(&self, tx: &mut dyn TransactionExecutor) -> Result<()> {
		if !self.lock(tx).await? {
			return Err(Error::Unavailable("Drive job lease lost".into()));
		}
		Ok(())
	}

	/// No job lock or Access spans the copy. The uploader retains its
	/// separate private object IDs. A heartbeat takes only short, nonblocking
	/// Run and job locks, so a cancelled Run cannot keep renewing a slow copy.
	async fn renew(&mut self, store: &Store) -> Result<()> {
		let job = self.job;
		let scope = TenancyScope::tenant(&job.tenant)?;
		let next = store
			.control_pool
			.atomic(&scope, async |tx| {
				check_run_fence(tx, job).await?;
				self.require(tx).await?;
				let until = now(tx).await? + LEASE;
				db::update(
					tx,
					"drive_jobs",
					&job.tenant,
					job.id,
					[("retry_at", Expr::value(until).into())],
				)
				.await?;
				Ok(until)
			})
			.await?;
		self.until = next;
		self.renew_at = Instant::now() + RENEW_AFTER;
		Ok(())
	}

	pub(super) async fn during<T>(
		&mut self,
		store: &Store,
		work: impl Future<Output = Result<T>>,
	) -> Result<T> {
		tokio::pin!(work);
		loop {
			tokio::select! {
				biased;
				_ = tokio::time::sleep_until(self.renew_at) => {
					// Don't let control-pool admission suspend the uploader
					// indefinitely. An unknown renewal is resolved by the fence.
					tokio::time::timeout(Duration::from_secs(5), self.renew(store))
						.await.map_err(|_| Error::Unavailable("Drive job renewal timed out".into()))??;
				}
				result = &mut work => return result,
			}
		}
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
			return Err(Error::Forbidden);
		}
		self.require(tx).await?;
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
		tx: &mut dyn TransactionExecutor,
		publication: db::Publication,
	) -> Result<Value> {
		// Conflict evidence can still refer to the staged proposal.
		let release = matches!(publication, db::Publication::Published { .. });
		let result = serde_json::to_value(publication)?;
		self.finish(tx, "finished", &result, release).await?;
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
	pub(super) async fn settle_error(&self, store: &Store, error: Error) -> Result<Option<Value>> {
		let job = self.job;
		let scope = TenancyScope::tenant(&job.tenant)?;
		let mut tx = store.pool.begin(&scope).await?;
		if !self.lock(tx.as_mut()).await? {
			tx.rollback().await?;
			return Ok(None);
		}
		if permanent_failure(&error) {
			report_exchange_issue(store.deployment.as_str(), tx.as_mut(), job).await?;
			let result = failed_publication(job.id, &error);
			self.finish(tx.as_mut(), "failed", &result, true).await?;
			tx.commit().await?;
			return Ok(Some(result));
		}
		if crate::database::sweep::busy(&error) || matches!(error, Error::PlacementContention(_)) {
			// The next pass re-evaluates the job without consuming backoff.
			db::update(
				tx.as_mut(),
				"drive_jobs",
				&job.tenant,
				job.id,
				[("retry_at", clock())],
			)
			.await?;
		} else {
			db::defer(tx.as_mut(), "drive_jobs", &job.tenant, job.id, job.attempts).await?;
		}
		tx.commit().await?;
		Err(error)
	}
}
