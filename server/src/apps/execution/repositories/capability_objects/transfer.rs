//! A transfer can outlive its admitting transaction. Its random reservation
//! ID is a fencing token. Only the owner of a live token can exchange it for
//! a reference, in the same transaction as the charge and the reference.
use super::{
	Late, MAINTENANCE, Placed, Release, Runtime, SETTLE_POLICY, Target, Transfer, delete_released,
	insert_blob,
};
use crate::{
	Error, Result,
	apps::execution::repositories::blob_fencing,
	database::{
		leased_settlement::{self, SettlementError},
		native::{self, Pool, Transaction},
	},
};
use aidash_application::{OutsideTx, ports::blob_store::BlobReader, tenancy::TenancyScope};
use futures_util::StreamExt as _;
use reinhardt::query::{
	Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use std::{
	pin::Pin,
	sync::Mutex,
	task::{Context, Poll},
	time::Duration,
};
use tokio::{
	io::{AsyncRead, AsyncSeek, AsyncSeekExt as _, AsyncWriteExt as _, ReadBuf},
	time::Instant,
};
use uuid::Uuid;

/// How [`Runtime::upload_spool`] handles a temporarily full [`aidash_application::worker_budget::WorkerSpool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpoolWait {
	/// Outside any DB transaction: wait fairly up to [`SPOOL_WAIT_TIMEOUT`].
	Wait,
	/// Inside a DB transaction or lock scope: refuse immediately rather than waiting.
	NoWait,
}

const SPOOL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Owns a staging file and its [`aidash_application::worker_budget::SpoolFile`]
/// reservation (when running on a remote blob backend with
/// `AIDASH_WORKER_SPOOL_DIR` configured).
///
/// Rust drops struct fields in declaration order: `file` is declared before
/// `_guard` so the file descriptor closes before `SpoolFile::drop` unlinks
/// the path and returns its reserved bytes to the budget.
pub(crate) struct UploadSpool {
	file: tokio::fs::File,
	_guard: Option<aidash_application::worker_budget::SpoolFile>,
	reserved: Option<u64>,
	written: u64,
}

impl UploadSpool {
	/// Adopt an already-reserved, already-written [`SpoolFile`] and its opened
	/// handle without taking a second reservation or copying its bytes.
	pub(crate) fn from_existing(
		guard: aidash_application::worker_budget::SpoolFile,
		file: tokio::fs::File,
		written: u64,
	) -> Self {
		let reserved = Some(guard.reserved_bytes());
		Self {
			_guard: Some(guard),
			file,
			reserved,
			written,
		}
	}

	pub(crate) fn map_io_error(&self, error: std::io::Error) -> Error {
		match &self._guard {
			Some(guard) => Error::from(guard.map_io_error(error)),
			None => Error::from(error),
		}
	}

	/// Non-blocking growth of the spool reservation before writing `next_total`
	/// bytes on a streaming upload whose final size was unknown at open time.
	pub(crate) async fn grow_for(&mut self, next_total: u64) -> Result<()> {
		if let Some(guard) = &mut self._guard {
			let current = guard.reserved_bytes();
			if next_total > current {
				guard
					.try_reserve_more(next_total - current)
					.map_err(|refusal| Error::from(aidash_application::Error::from(refusal)))?;
				self.reserved = Some(guard.reserved_bytes());
			}
		}
		Ok(())
	}

	/// Write `bytes` without ever exceeding the reserved byte count.
	pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
		let next = self
			.written
			.checked_add(bytes.len() as u64)
			.ok_or_else(|| Error::Internal("the written byte count overflowed".into()))?;
		if let Some(limit) = self.reserved
			&& next > limit
		{
			return Err(Error::Invalid(format!(
				"upload spool write exceeded reserved {limit} bytes"
			)));
		}
		self.file
			.write_all(bytes)
			.await
			.map_err(|error| self.map_io_error(error))?;
		self.written = next;
		Ok(())
	}

	pub(crate) async fn flush(&mut self) -> Result<()> {
		self.file
			.flush()
			.await
			.map_err(|error| self.map_io_error(error))
	}

	pub(crate) async fn sync_all(&mut self) -> Result<()> {
		self.file
			.sync_all()
			.await
			.map_err(|error| self.map_io_error(error))
	}

	pub(crate) async fn rewind(&mut self) -> Result<()> {
		self.file
			.rewind()
			.await
			.map_err(|error| self.map_io_error(error))?;
		Ok(())
	}

	#[cfg(test)]
	pub(crate) fn reserved_bytes(&self) -> Option<u64> {
		self.reserved
	}
}

impl AsyncRead for UploadSpool {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<std::io::Result<()>> {
		Pin::new(&mut self.file).poll_read(cx, buf)
	}
}

impl AsyncSeek for UploadSpool {
	fn start_seek(mut self: Pin<&mut Self>, position: std::io::SeekFrom) -> std::io::Result<()> {
		Pin::new(&mut self.file).start_seek(position)
	}

	fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
		Pin::new(&mut self.file).poll_complete(cx)
	}
}

const TABLE: &str = "core_blob_uploads";

const LEASE_MINUTES: i32 = 2;
const LEASE: Duration = Duration::from_secs(LEASE_MINUTES as u64 * 60);
const BEAT: Duration = Duration::from_secs(30);
/// How soon a beat that met contention is repeated.
const BEAT_RETRY: Duration = Duration::from_secs(5);
/// Stop this long before the last confirmed lease ends, so that the last renewal
/// and the end of the transfer fit before another owner may collect its bytes.
const LEASE_MARGIN: Duration = Duration::from_secs(10);

fn now() -> SimpleExpr {
	SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![])
}

fn deadline_expr() -> SimpleExpr {
	// Use the writer's clock on all replicas. The heartbeat runs every [`BEAT`].
	now().add(SimpleExpr::FunctionCall(
		"make_interval".into_iden(),
		vec![
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(0).into(),
			Expr::value(LEASE_MINUTES).into(),
		],
	))
}

pub(crate) fn active() -> SimpleExpr {
	Expr::col("lease_until").gt(now())
}

pub(super) fn expired() -> SimpleExpr {
	Expr::col("lease_until")
		.is_null()
		.or(Expr::col("lease_until").lte(now()))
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
	if !blob_fencing::try_lock_digest(tx, tenant, hash).await? {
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
	/// When the last lease known to be committed began, by this process's clock
	/// and never later than by the writer's.
	confirmed: Mutex<Instant>,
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
		let confirmed = Mutex::new(Instant::now());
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
					deadline_expr(),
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
			confirmed,
		})
	}

	/// Refuse a remote-backend upload larger than the enabled [`WorkerSpool`]
	/// ceiling before accepting parts or creating DB reservations.
	pub(crate) fn check_spool_ceiling(&self, bytes: u64) -> Result<()> {
		use crate::apps::execution::capabilities::serializers::core::BlobStorage;
		let spool = self.worker_spool();
		if !matches!(self.0.blob_storage, BlobStorage::Local)
			&& spool.directory().is_some()
			&& bytes > spool.ceiling_bytes()
		{
			return Err(Error::Invalid(
				aidash_application::worker_budget::BudgetRefusal::ExceedsCeiling {
					resource: "worker_spool",
					requested: bytes,
					ceiling: spool.ceiling_bytes(),
				}
				.to_string(),
			));
		}
		Ok(())
	}

	/// Check the local volume (or remote spool ceiling) without holding an upload
	/// or quota row.
	pub(crate) async fn check_part_volume(&self, bytes: i64) -> Result<()> {
		if let Ok(unsigned) = u64::try_from(bytes) {
			self.check_spool_ceiling(unsigned)?;
		}
		let _ = self.spool_directory().await?;
		self.check_object_volume(bytes)
	}

	/// Staging files have no durable name. The DB reservation replaces local
	/// intent files and is recoverable even after losing the replica (ADR 0276).
	///
	/// On `Local` backends, files live in the object storage directory with no
	/// `WorkerSpool` reservation. On remote backends (`S3`/`Gcs`) with
	/// `AIDASH_WORKER_SPOOL_DIR` configured, `expected_bytes` are reserved from
	/// the process-wide `WorkerSpool` before opening the file and released only
	/// when the returned [`UploadSpool`] drops. When `AIDASH_WORKER_SPOOL_DIR`
	/// is unset (local development), falls back to an unnamed temp file with the
	/// same write bound.
	pub(crate) async fn upload_spool(
		&self,
		tenant: &str,
		expected_bytes: u64,
		purpose: &'static str,
		wait: SpoolWait,
	) -> Result<UploadSpool> {
		use crate::apps::execution::capabilities::serializers::core::BlobStorage;
		if matches!(self.0.blob_storage, BlobStorage::Local) {
			let path = self.spool_directory().await?;
			let file = tokio::task::spawn_blocking(move || tempfile::tempfile_in(path))
				.await
				.map_err(|error| Error::Internal(error.to_string()))??;
			return Ok(UploadSpool {
				_guard: None,
				file: tokio::fs::File::from_std(file),
				reserved: Some(expected_bytes),
				written: 0,
			});
		}
		let spool = self.worker_spool();
		if spool.directory().is_some() {
			let guard = match wait {
				SpoolWait::NoWait => spool
					.try_create(tenant, expected_bytes, purpose)
					.map_err(|refusal| Error::from(aidash_application::Error::from(refusal)))?,
				SpoolWait::Wait => {
					match tokio::time::timeout(
						SPOOL_WAIT_TIMEOUT,
						spool.create(tenant, expected_bytes, purpose),
					)
					.await
					{
						Ok(Ok(file)) => file,
						Ok(Err(refusal)) => {
							return Err(Error::from(aidash_application::Error::from(refusal)));
						}
						Err(_) => {
							return Err(Error::Unavailable(format!(
								"{purpose}: worker spool busy for {expected_bytes} bytes"
							)));
						}
					}
				}
			};
			let path = guard.path().to_owned();
			let file = tokio::fs::OpenOptions::new()
				.read(true)
				.write(true)
				.create_new(true)
				.open(&path)
				.await
				.map_err(|error| Error::from(guard.map_io_error(error)))?;
			Ok(UploadSpool {
				_guard: Some(guard),
				file,
				reserved: Some(expected_bytes),
				written: 0,
			})
		} else {
			let file = tokio::task::spawn_blocking(tempfile::tempfile)
				.await
				.map_err(|error| {
					Error::Internal(format!("{purpose} spool task failed: {error}"))
				})??;
			Ok(UploadSpool {
				_guard: None,
				file: tokio::fs::File::from_std(file),
				reserved: Some(expected_bytes),
				written: 0,
			})
		}
	}

	/// Open a staging file for a streaming download whose final length is not
	/// known up front. Call [`UploadSpool::grow_for`] before each write so the
	/// remote `WorkerSpool` reservation grows non-blockingly and never deadlocks.
	pub(crate) async fn open_growing_upload_spool(
		&self,
		tenant: &str,
		purpose: &'static str,
	) -> Result<UploadSpool> {
		use crate::apps::execution::capabilities::serializers::core::BlobStorage;
		if matches!(self.0.blob_storage, BlobStorage::Local) {
			let path = self.spool_directory().await?;
			let file = tokio::task::spawn_blocking(move || tempfile::tempfile_in(path))
				.await
				.map_err(|error| Error::Internal(error.to_string()))??;
			return Ok(UploadSpool {
				_guard: None,
				file: tokio::fs::File::from_std(file),
				reserved: None,
				written: 0,
			});
		}
		let spool = self.worker_spool();
		if spool.directory().is_some() {
			let guard = spool
				.try_create(tenant, 0, purpose)
				.map_err(|refusal| Error::from(aidash_application::Error::from(refusal)))?;
			let path = guard.path().to_owned();
			let file = tokio::fs::OpenOptions::new()
				.read(true)
				.write(true)
				.create_new(true)
				.open(&path)
				.await
				.map_err(|error| Error::from(guard.map_io_error(error)))?;
			Ok(UploadSpool {
				_guard: Some(guard),
				file,
				reserved: Some(0),
				written: 0,
			})
		} else {
			let file = tokio::task::spawn_blocking(tempfile::tempfile)
				.await
				.map_err(|error| {
					Error::Internal(format!("{purpose} spool task failed: {error}"))
				})??;
			Ok(UploadSpool {
				_guard: None,
				file: tokio::fs::File::from_std(file),
				reserved: None,
				written: 0,
			})
		}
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
		outside: &mut aidash_application::OutsideTx,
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
		.fetch_all(pool.in_scope_with(outside, &MAINTENANCE))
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
					}
					Ok(None) => held.push((tenant, id)),
					Err(error) => {
						let error = error.into_error();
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

/// Run `operation` while `renew` extends its lease, and stop it before the last
/// confirmed lease ends. `renew` tells whether it is known to have succeeded.
///
/// The end is checked against the clock before each poll of `operation`, not only
/// by a timer: a task that was not scheduled for a while must not write once more
/// before it notices that its lease is over.
pub(super) async fn keep_alive<T, Renewed>(
	confirmed: &Mutex<Instant>,
	mut renew: impl FnMut() -> Renewed,
	operation: impl Future<Output = Result<T>>,
) -> Result<T>
where
	Renewed: Future<Output = Result<bool>>,
{
	let last = || {
		*confirmed
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	};
	let end = || last() + (LEASE - LEASE_MARGIN);
	let over = || {
		tracing::warn!("transfer stopped: its lease could not be renewed");
		changed()
	};
	tokio::pin!(operation);
	let mut beat = last() + BEAT;
	loop {
		let step = std::future::poll_fn(|context| {
			if Instant::now() >= end() {
				return Poll::Ready(Err(over()));
			}
			operation.as_mut().poll(context)
		});
		tokio::select! {
			biased;
			result = step => return result,
			_ = tokio::time::sleep_until(beat.min(end())) => {},
		}
		let started = Instant::now();
		if started >= end() {
			return Err(over());
		}
		let Ok(renewed) = tokio::time::timeout_at(end(), renew()).await else {
			return Err(over());
		};
		beat = if renewed? {
			*confirmed
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner) = started;
			started + BEAT
		} else {
			Instant::now() + BEAT_RETRY
		};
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

	/// Keep the lease alive during long copies. No task outlives the copy, and no
	/// copy outlives the last lease that was confirmed: after that the sweep may
	/// collect the bytes this owner is still writing.
	pub(crate) async fn during<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
		keep_alive(&self.confirmed, || self.renew(), operation).await
	}

	/// Whether the lease is known to have been extended. The renewal has a root of
	/// its own, because the copy it runs beside may hold the caller's.
	async fn renew(&self) -> Result<bool> {
		let renewed =
			leased_settlement::retry_settlement("capability_transfer_renew", SETTLE_POLICY, |_| {
				let pool = self.pool.clone();
				let tenant = self.tenant.clone();
				let extend = Query::update()
					.table(TABLE)
					.value_expr("lease_until", deadline_expr())
					.and_where(self.owns())
					.to_string(PostgresQueryBuilder);
				async move {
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
								let renewed = native::query(&extend)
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
					.value
				}
			})
			.await;
		match renewed {
			Ok(()) => Ok(true),
			// A busy row or a lost reply costs one beat. The lease outlives several,
			// and repeating a renewal that did take effect only extends it.
			Err(
				SettlementError::RetryExhausted { error, .. }
				| SettlementError::AmbiguousCommit { error, .. },
			) => {
				tracing::debug!(id = %self.id, %error, "transfer lease renewal deferred");
				Ok(false)
			}
			Err(error) => Err(error.into_error()),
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
				.value_expr("storage_generation", Expr::value(target.generation.get()))
				.value_expr("lease_until", deadline_expr())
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

	pub(crate) async fn put(&self, outside: &mut OutsideTx, input: BlobReader) -> Result<Stored> {
		let (hash, transfer) = self.transfer()?;
		let placed = self
			.runtime
			.store_verified(outside, transfer, input)
			.await?;
		Ok(Stored {
			id: self.id,
			hash,
			placed,
		})
	}

	/// [`Self::put`] while the caller keeps its issuer's authority open.
	pub(crate) async fn put_held(&self, input: BlobReader) -> Result<Stored> {
		let (hash, transfer) = self.transfer()?;
		let placed = self.runtime.store_verified_held(transfer, input).await?;
		Ok(Stored {
			id: self.id,
			hash,
			placed,
		})
	}

	fn transfer(&self) -> Result<(String, Transfer<'_>)> {
		let bound = self.bound.as_ref().ok_or_else(changed)?;
		let digest = bound
			.hash
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		Ok((
			bound.hash.clone(),
			Transfer {
				pool: &self.pool,
				tenant: &self.tenant,
				reservation: self.id,
				digest,
				size: self.size as u64,
				target: bound.target,
			},
		))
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
