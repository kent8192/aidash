//! A transfer can outlive its admitting transaction. Its random reservation
//! ID is a fencing token. Only the owner of a live token can exchange it for
//! a reference, in the same transaction as the charge and the reference.
use super::{MAINTENANCE, Release, Runtime, insert_blob};
use crate::database::leased_settlement::{
	self, AttemptFence, AttemptState, CommitOutcome, OutcomeInquirySupport, ReconciliationOutcome,
	ReleaseApplyOutcome, RevocationDecision, SettlementDeadline, SettlementError, SettlementPolicy,
};
use crate::{
	Error, Result,
	database::native::{self, Pool, Transaction},
};
use aidash_application::tenancy::TenancyScope;
use reinhardt::query::{
	Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use std::time::Duration;
use uuid::Uuid;

pub(super) const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;

const TABLE: &str = "core_blob_uploads";

/// Generation-fenced identity for one capability transfer reservation.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn transfer_fence(
	tenant: &str,
	id: Uuid,
	upload: Uuid,
	digest_bound: bool,
) -> AttemptFence {
	AttemptFence::new(
		tenant,
		id,
		format!("capability-transfer:{upload}:{id}"),
		if digest_bound { 2 } else { 1 },
	)
}

/// Map durable transfer state into [`AttemptState`] (ADR 0233 §1).
/// Once a digest is bound (`put_if_absent` may have run), the reservation can
/// never be released as unexecuted; it must be reconciled under `AdvisoryBlob`
/// and catalogue ownership checks.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn classify_transfer_state(digest_bound: bool, blob_committed: bool) -> AttemptState {
	if blob_committed {
		AttemptState::ReceiptCommitted
	} else if digest_bound {
		AttemptState::DispatchedOutcomeUnknown
	} else {
		AttemptState::ReservedNeverDispatched
	}
}

/// Reconcile an unpaid capability transfer release under ADR 0233 §1.
/// Bound (possibly dispatched) transfers escalate without invoking
/// `atomic_revoke` or `apply_release`; unbound reservations require an atomic
/// pre-dispatch revocation proof before release.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn reconcile_transfer_release<RevokeFn, RevokeFut, ReleaseFn, ReleaseFut>(
	fence: AttemptFence,
	revocation_key: String,
	state: AttemptState,
	policy: SettlementPolicy,
	mut atomic_revoke: RevokeFn,
	apply_release: ReleaseFn,
) -> Result<ReconciliationOutcome>
where
	RevokeFn: FnMut(SettlementDeadline) -> RevokeFut,
	RevokeFut: std::future::Future<Output = Result<RevocationDecision>>,
	ReleaseFn: FnMut(leased_settlement::PreDispatchProof, SettlementDeadline) -> ReleaseFut,
	ReleaseFut: std::future::Future<Output = Result<ReleaseApplyOutcome>>,
{
	let revoke_retry_exhausted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let exhausted_flag = revoke_retry_exhausted.clone();
	let result = leased_settlement::reconcile_unpaid_release(
		"capability_object_release",
		fence.clone(),
		revocation_key.clone(),
		state,
		OutcomeInquirySupport::Unsupported,
		policy,
		|_fence| async move {
			match leased_settlement::retry_settlement(
				"capability_object_revoke",
				policy,
				|deadline| atomic_revoke(deadline),
			)
			.await
			{
				Ok(decision) => Ok(decision),
				Err(SettlementError::RetryExhausted { error, .. }) => {
					exhausted_flag.store(true, std::sync::atomic::Ordering::Release);
					Err(error)
				}
				Err(other) => Err(other.into_error()),
			}
		},
		apply_release,
	)
	.await;
	match result {
		Ok(outcome) => Ok(outcome),
		Err(error) if revoke_retry_exhausted.load(std::sync::atomic::Ordering::Acquire) => {
			tracing::debug!(
				stage = "capability_object_revoke",
				subject = %fence.subject_id(),
				generation = fence.generation(),
				%revocation_key,
				%error,
				"deferring fenced capability transfer revocation to next sweep"
			);
			Ok(ReconciliationOutcome::DeferredForNextSweep {
				fence,
				revocation_key,
			})
		}
		Err(error) => Err(error),
	}
}

fn now() -> SimpleExpr {
	SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![])
}

fn deadline_expr() -> SimpleExpr {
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
async fn try_blob(tx: &mut Transaction, tenant: &str, hash: &str) -> Result<Option<i64>> {
	let key = format!("core-blob:{tenant}:{hash}");
	let acquired = crate::database::lock_order::try_advisory_xact(
		tx.as_mut(),
		crate::database::lock_order::LockResource::AdvisoryBlob,
		crate::database::lock_order::LockKey::Text(key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(key).into(), Expr::value(0_i64).into()],
		)],
	)
	.await?;
	if !acquired {
		return Err(busy());
	}
	native::query_scalar(
		&Query::select()
			.column("size")
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("digest").eq(hash))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await
}

/// The store acknowledged a conditional write or a verified reuse.
pub(crate) struct Stored {
	id: Uuid,
	hash: String,
}

struct Bound {
	hash: String,
	prior: Option<i64>,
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
				self.bound.take().map(|bound| bound.hash),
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
				])
				.values_expr(vec![
					Expr::value(id).into(),
					Expr::value(tenant).into(),
					Expr::value(size).into(),
					Expr::value(upload).into(),
					Expr::value(assembling).into(),
					deadline_expr(),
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

	/// Advance even on a busy lock or failed delete. Otherwise the same
	/// inaccessible first page could prevent recovery for every other Tenant.
	pub(crate) async fn reap_transfers(
		&self,
		pool: &Pool,
		after: Option<Uuid>,
	) -> Result<Option<Uuid>> {
		const BATCH: u64 = 32;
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
		for (tenant, id) in candidates {
			if let Err(error) = self
				.release_upload(pool, &tenant, id, Release::Expired)
				.await
			{
				let outcome = leased_settlement::classify_commit_outcome(&error);
				if matches!(
					outcome,
					CommitOutcome::UnknownLostReply | CommitOutcome::RollbackUnconfirmed
				) {
					tracing::warn!(
						commit_outcome = ?outcome,
						%error,
						%id,
						"expired blob transfer cleanup hit ambiguous commit outcome"
					);
				} else {
					tracing::warn!(%error, %id, "expired blob transfer cleanup pending");
				}
			}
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
			tokio::select! {
				result = &mut operation => return result,
				_ = tokio::time::sleep(Duration::from_secs(30)) => {
					leased_settlement::retry_settlement(
						"capability_transfer_renew",
						SETTLE_POLICY,
						|deadline| async move {
							if deadline.remaining_lock_timeout().is_none() {
								return Err(Error::SweepBusy("capability_transfer_renew"));
							}
							let scope = TenancyScope::tenant(&self.tenant)?;
							let mut tx = self.pool.begin(&scope).await?;
							// A stalled stream must stop renewing once purge is due.
							let guard = deadline
								.begin_lock("capability_transfer_renew", tx.as_mut())
								.await?;
							let held = crate::apps::identity::models::AuthorizationBundle::lock_snapshot(
								tx.as_mut(),
								&self.tenant,
								false,
							)
							.await;
							guard.settle(tx.as_mut(), held).await?;
							let renewed = native::query(
								&Query::update()
									.table(TABLE)
									.value_expr("lease_until", deadline_expr())
									.and_where(self.owns())
									.to_string(PostgresQueryBuilder),
							)
							.execute(&mut *tx)
							.await?
							.rows_affected();
							if renewed != 1 {
								return Err(changed());
							}
							tx.commit().await
						},
					)
					.await
					.map_err(SettlementError::into_error)?;
				}
			}
		}
	}

	/// The digest must be computed from the bytes, never from unverified
	/// upload metadata. The caller commits this change before any put.
	pub(crate) async fn bind(&mut self, tx: &mut Transaction, hash: &str) -> Result<()> {
		let prior = try_blob(tx, &self.tenant, hash).await?;
		let changed_rows = native::query(
			&Query::update()
				.table(TABLE)
				.value("digest", hash.to_owned())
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
			prior,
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
		self.runtime
			.store_verified(&self.tenant, digest, self.size as u64, bound.prior, input)
			.await?;
		Ok(Stored {
			id: self.id,
			hash: bound.hash.clone(),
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
		self.consume(tx, Some(hash)).await?;
		if let Some(size) = prior {
			if size != self.size {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			return Ok(stored.hash);
		}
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
		insert_blob(tx, &self.tenant, hash, self.size).await?;
		Ok(stored.hash)
	}
}
