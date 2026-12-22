//! A transfer can outlive its admitting transaction. Its random reservation
//! ID is a fencing token. Only the owner of a live token can exchange it for
//! a reference, in the same transaction as the charge and the reference.
use super::{
	Late, MAINTENANCE, Placed, Release, Runtime, Target, Transfer, delete_released, insert_blob,
};
use crate::{
	Error, Result,
	apps::execution::repositories::blob_fencing,
	database::native::{self, Pool, Transaction},
};
use aidash_application::tenancy::TenancyScope;
use futures_util::StreamExt as _;
use reinhardt::query::{
	Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use std::time::Duration;
use uuid::Uuid;

const TABLE: &str = "core_blob_uploads";

fn now() -> SimpleExpr {
	SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![])
}

fn deadline() -> SimpleExpr {
	// Use the writer's clock on all replicas. The heartbeat runs every 30s.
	now().add(SimpleExpr::FunctionCall(
		"make_interval".into_iden(),
		vec![
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(2).into(),
		],
	))
}

pub(crate) fn active() -> SimpleExpr {
	Expr::col("lease_until").gt(now())
}

pub(super) fn expired() -> SimpleExpr {
	Expr::col("lease_until").lte(now())
}

pub(crate) fn busy() -> Error {
	Error::Conflict(
		"UPLOAD_BUSY: another request or the upload's assembly holds it; ask again shortly".into(),
	)
}

fn changed() -> Error {
	Error::Conflict("UPLOAD_RESERVATION_CHANGED".into())
}

/// Don't wait behind an earlier collector or another publisher while
/// holding the upload row. The client can resume from the committed offset.
async fn try_blob(
	tx: &mut Transaction,
	tenant: &str,
	hash: &str,
) -> Result<Option<blob_fencing::Catalogued>> {
	let acquired: bool = native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock".into_iden(),
				vec![SimpleExpr::FunctionCall(
					"hashtextextended".into_iden(),
					vec![
						Expr::value(format!("core-blob:{tenant}:{hash}")).into(),
						Expr::value(0_i64).into(),
					],
				)],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	if !acquired {
		return Err(busy());
	}
	// A digest being collected cannot be republished until its marker
	// clears (ADR 0255 §1a). The client resumes once it has.
	if blob_fencing::deleting(tx, tenant, hash).await? {
		return Err(busy());
	}
	blob_fencing::catalogued(tx, tenant, hash).await
}

/// The store acknowledged a conditional write or a verified reuse.
pub(crate) struct Stored {
	id: Uuid,
	hash: String,
	placed: Placed,
}

struct Bound {
	hash: String,
	target: Target,
}

pub(crate) struct Reservation {
	bound: Option<Bound>,
	committed: bool,
	runtime: Runtime,
	pool: Pool,
	tenant: String,
	id: Uuid,
	upload: Uuid,
	size: i64,
	assembling: bool,
}

impl Drop for Reservation {
	fn drop(&mut self) {
		// A commit with an unknown outcome is safe: cleanup locks the
		// reservation and will find it gone if publication succeeded.
		if !self.committed {
			self.runtime.schedule_release(
				self.pool.clone(),
				self.tenant.clone(),
				self.id,
				self.bound.take().map(|bound| Late {
					digest: bound.hash,
					generation: bound.target.writes_at(),
				}),
			);
		}
	}
}

impl Runtime {
	/// The caller locks the upload and, for assembly, takes the Tenant's
	/// turn before checking for an existing live reservation.
	pub(crate) async fn reserve_tus(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		upload: Uuid,
		size: i64,
		assembling: bool,
	) -> Result<Reservation> {
		let id = Uuid::new_v4();
		if !assembling {
			self.check_upload_quota(tx, tenant, size, false, 0).await?;
		}
		native::query(
			&Query::insert()
				.into_table(TABLE)
				.columns([
					"id",
					"tenant",
					"size",
					"tus_id",
					"assembling",
					"lease_until",
					"purpose",
				])
				.values_expr(vec![
					Expr::value(id).into(),
					Expr::value(tenant).into(),
					Expr::value(size).into(),
					Expr::value(upload).into(),
					Expr::value(assembling).into(),
					deadline(),
					Expr::value("tus").into(),
				])
				.map_err(Error::Invalid)?
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		Ok(Reservation {
			bound: None,
			committed: false,
			runtime: self.clone(),
			pool: tx.pool().clone(),
			tenant: tenant.into(),
			id,
			upload,
			size,
			assembling,
		})
	}

	/// Check the local volume without holding an upload or quota row.
	pub(crate) async fn check_part_volume(&self, bytes: i64) -> Result<()> {
		self.prepare_storage().await?;
		self.check_object_volume(bytes)
	}

	/// Staging files have no durable name. The DB reservation replaces the
	/// local intent for tus and is recoverable even after losing the replica.
	pub(crate) async fn upload_spool(&self) -> Result<tokio::fs::File> {
		self.prepare_storage().await?;
		let path = self.0.storage.clone();
		let file = tokio::task::spawn_blocking(move || tempfile::tempfile_in(path))
			.await
			.map_err(|error| Error::Internal(error.to_string()))??;
		Ok(tokio::fs::File::from_std(file))
	}

	/// Release one page of expired transfers and staging reservations. Returns
	/// where the next page starts while there is one.
	///
	/// All rows of the page are released first, so a slow object store never
	/// holds back a reservation or its quota. Their objects are deleted after
	/// that, a few at a time, and none starts later than `deletes` after the
	/// page did. What is left stays behind its durable marker for
	/// `deletion::reconcile`, which runs in another loop.
	///
	/// Advance even on a busy lock or failed delete. Otherwise the same
	/// inaccessible first page could prevent recovery for every other Tenant.
	pub(crate) async fn reap_transfers(
		&self,
		pool: &Pool,
		after: Option<Uuid>,
		deletes: Duration,
	) -> Result<Option<Uuid>> {
		const BATCH: u64 = 32;
		const DELETES: usize = 4;
		let mut query = Query::select();
		query
			.columns(["tenant", "id"])
			.from(TABLE)
			.and_where(expired());
		if let Some(id) = after {
			query.and_where(Expr::col("id").gt(Expr::value(id)));
		}
		let candidates: Vec<(String, Uuid)> = native::query_as(
			&query
				.order_by("id", Order::Asc)
				.limit(BATCH)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["tenant", "id"])
		.fetch_all(pool.in_scope(&MAINTENANCE))
		.await?;
		let next = candidates
			.last()
			.filter(|_| candidates.len() == BATCH as usize)
			.map(|(_, id)| *id);
		let started = tokio::time::Instant::now();
		let mut pending = candidates;
		loop {
			let (mut marked, mut held) = (Vec::new(), Vec::new());
			for (tenant, id) in pending {
				match self.release_row(pool, &tenant, id, Release::Expired).await {
					Ok(Some(released)) => {
						marked.extend(released.marked);
						if let Err(error) = self.remove_upload_files(id).await {
							tracing::warn!(%error, %id, "expired blob transfer files remain");
						}
					}
					Ok(None) => held.push((tenant, id)),
					Err(error) => {
						tracing::warn!(%error, %id, "expired blob transfer cleanup pending");
					}
				}
			}
			if marked.is_empty() {
				break;
			}
			let blobs = self.blob_store().await?;
			futures_util::stream::iter(marked)
				.for_each_concurrent(DELETES, |marked| {
					let (pool, blobs) = (pool.clone(), blobs.clone());
					async move {
						if started.elapsed() < deletes {
							delete_released(pool, blobs, marked).await;
						}
					}
				})
				.await;
			// Another row of a digest marked above waited for that marker.
			// Each round releases at least one row, so this ends.
			if held.is_empty() || started.elapsed() >= deletes {
				break;
			}
			pending = held;
		}
		Ok(next)
	}

	pub(crate) async fn check_assembly_quota(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		additional: i64,
	) -> Result<()> {
		self.check_upload_quota(tx, tenant, additional, true, 0)
			.await
	}
}

impl Reservation {
	/// Only the owner of the transaction can acknowledge a successful commit.
	pub(crate) fn committed(mut self) {
		self.committed = true;
	}

	fn owns(&self) -> SimpleExpr {
		Expr::col("id")
			.eq(Expr::value(self.id))
			.and(Expr::col("tenant").eq(self.tenant.as_str()))
			.and(Expr::col("tus_id").eq(Expr::value(self.upload)))
			.and(Expr::col("size").eq(self.size))
			.and(Expr::col("assembling").eq(self.assembling))
			.and(active())
	}

	pub(crate) async fn require_live(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	) -> Result<()> {
		let live: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column("id")
				.from(TABLE)
				.and_where(self.owns())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?;
		live.map(|_| ()).ok_or_else(changed)
	}

	/// Keep the lease alive during long copies. No task outlives the copy.
	pub(crate) async fn during<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
		tokio::pin!(operation);
		loop {
			match tokio::time::timeout(Duration::from_secs(30), &mut operation).await {
				Ok(result) => return result,
				Err(_) => {
					let pool = self.pool.clone();
					let tenant = self.tenant.clone();
					let id = self.id;
					let upload = self.upload;
					let size = self.size;
					let assembling = self.assembling;
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move {
							let scope = TenancyScope::tenant(&tenant)?;
							pool.scoped_with(outside, &scope, async |tx| {
								// A stalled stream must stop renewing once purge is due.
								crate::apps::identity::models::AuthorizationBundle::lock_snapshot(
									tx.as_mut(),
									&tenant,
									false,
								)
								.await?;
								let owns = Expr::col("id")
									.eq(Expr::value(id))
									.and(Expr::col("tenant").eq(tenant.as_str()))
									.and(Expr::col("tus_id").eq(Expr::value(upload)))
									.and(Expr::col("size").eq(size))
									.and(Expr::col("assembling").eq(assembling))
									.and(active());
								let renewed = native::query(
									&Query::update()
										.table(TABLE)
										.value_expr("lease_until", deadline())
										.and_where(owns)
										.to_string(PostgresQueryBuilder),
								)
								.execute(&mut **tx)
								.await?
								.rows_affected();
								if renewed != 1 {
									return Err(changed());
								}
								Ok(())
							})
							.await
						})
					})
					.await
					.map_err(|error| Error::Internal(error.to_string()))?
					.value?;
				}
			}
		}
	}

	/// The digest must be computed from the bytes, never from unverified
	/// upload metadata. The caller commits this change before any put.
	pub(crate) async fn bind(&mut self, tx: &mut Transaction, hash: &str) -> Result<()> {
		let prior = try_blob(tx, &self.tenant, hash).await?;
		let target = Target::choose(tx, &self.tenant, hash, self.size, prior).await?;
		let changed_rows = native::query(
			&Query::update()
				.table(TABLE)
				.value("digest", hash.to_owned())
				.value_expr(
					"storage_generation",
					Expr::value(target.generation.get()).into(),
				)
				.value_expr("lease_until", deadline())
				.and_where(self.owns())
				.and_where(Expr::col("digest").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if changed_rows != 1 {
			return Err(changed());
		}
		if !self.assembling {
			self.runtime
				.check_upload_quota(tx, &self.tenant, 0, true, 0)
				.await?;
		}
		self.bound = Some(Bound {
			hash: hash.to_owned(),
			target,
		});
		Ok(())
	}

	pub(crate) async fn put(
		&self,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<Stored> {
		let bound = self.bound.as_ref().ok_or_else(changed)?;
		let digest = bound
			.hash
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let placed = self
			.runtime
			.store_verified(
				Transfer {
					pool: &self.pool,
					tenant: &self.tenant,
					reservation: self.id,
					digest,
					size: self.size as u64,
					target: bound.target,
				},
				input,
			)
			.await?;
		Ok(Stored {
			id: self.id,
			hash: bound.hash.clone(),
			placed,
		})
	}

	/// A mismatch discards the source upload. It can only be reported
	/// by an assembly that has not yet obtained a destination digest.
	pub(crate) async fn reject_mismatch(&self, tx: &mut Transaction) -> Result<()> {
		if !self.assembling || self.bound.is_some() {
			return Err(changed());
		}
		self.consume(tx, None).await
	}

	/// Consume the exact live generation. If the transfer expired, the GC
	/// sweep may have removed its bytes even if this writer saw a successful put.
	async fn consume(&self, tx: &mut Transaction, hash: Option<&str>) -> Result<()> {
		let mut delete = Query::delete();
		delete.from_table(TABLE).and_where(self.owns());
		if let Some(hash) = hash {
			delete.and_where(Expr::col("digest").eq(hash));
		} else {
			delete.and_where(Expr::col("digest").is_null());
		}
		if native::query(&delete.to_string(PostgresQueryBuilder))
			.execute(&mut **tx)
			.await?
			.rows_affected()
			!= 1
		{
			return Err(changed());
		}
		Ok(())
	}

	/// Give the live reservation up to the expiry sweep, which removes exactly
	/// its generation's object.
	async fn supersede(&self, tx: &mut Transaction, hash: &str) -> Result<()> {
		let expired = native::query(
			&Query::update()
				.table(TABLE)
				.value_expr("lease_until", now())
				.and_where(self.owns())
				.and_where(Expr::col("digest").eq(hash))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if expired != 1 {
			return Err(changed());
		}
		Ok(())
	}

	/// Caller must record the new owner in this same transaction. A whole
	/// replaces its parts and is admitted against its net cost under quota.
	pub(crate) async fn publish(
		&self,
		tx: &mut Transaction,
		stored: Stored,
		freed: i64,
	) -> Result<String> {
		if stored.id != self.id {
			return Err(changed());
		}
		let hash = stored.hash.as_str();
		let prior = try_blob(tx, &self.tenant, hash).await?;
		if let Some((size, generation)) = prior {
			if size != self.size {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			if stored
				.placed
				.settle(tx, &self.tenant, hash, generation)
				.await?
			{
				self.consume(tx, Some(hash)).await?;
			} else {
				// Another writer catalogued the digest at its own generation
				// first, so this transfer's object is redundant.
				self.supersede(tx, hash).await?;
			}
			return Ok(stored.hash);
		}
		self.consume(tx, Some(hash)).await?;
		if self.assembling {
			self.runtime
				.check_assembly_quota(tx, &self.tenant, (self.size - freed).max(0))
				.await?;
		}
		self.runtime
			.adjust_quota_tx(
				tx,
				&self.tenant,
				self.size,
				"used_bytes",
				self.assembling,
				0,
			)
			.await?;
		insert_blob(tx, &self.tenant, hash, self.size, stored.placed.generation).await?;
		Ok(stored.hash)
	}
}
