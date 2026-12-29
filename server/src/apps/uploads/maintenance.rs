//! Removes uploads that expired (tus expiration, ADR 0168). Their parts go
//! with them, and their blobs are collected once nothing else names them, so
//! an abandoned upload stops counting against Tenant storage. It also resumes
//! the assembly of every fully received upload no assembly finished, such as
//! one whose replica stopped while it copied.
//!
//! Expired blob reservations are released by a loop of their own ([`release`]),
//! because that one deletes objects and the sweeps here must not wait for the
//! object store.
use super::repository::{UPLOADS, col, idle};
use crate::{Result, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::uploads::{Action, Assembly};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor as _;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::time::Duration;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
/// Uploads removed per statement, so one sweep never holds a long lock.
const BATCH: u64 = 256;
/// Both loops run at this interval. Expired uploads are swept once their
/// transfers end.
const SWEEP: Duration = Duration::from_secs(60);
/// How long after its start one page of expired reservations may still start to
/// delete an object. The next page is released after that.
const DELETES: Duration = Duration::from_secs(60);

/// Releases expired blob reservations, every page of them in one pass: a
/// writer that gives up expires a whole chunk at once, far more than one page.
pub(crate) async fn release(
	outside: &mut aidash_application::OutsideTx,
	store: Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> crate::Result<()> {
	let mut after = None;
	while !*stopping.borrow() {
		loop {
			match store
				.capabilities
				.reap_transfers(outside, &store.pool, after, DELETES)
				.await
			{
				Ok(next) => after = next,
				Err(error) => {
					tracing::warn!(%error, "expired blob transfer sweep failed");
					break;
				}
			}
			if after.is_none() || *stopping.borrow() {
				break;
			}
		}
		outside
			.require_disposed("the next pass")
			.map_err(aidash_application::Error::from)?;
		tokio::select! {
			_ = stopping.changed() => {},
			_ = tokio::time::sleep(SWEEP) => {},
		}
	}
	Ok(())
}

pub(crate) async fn run(
	outside: &mut aidash_application::OutsideTx,
	store: Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> crate::Result<()> {
	while !*stopping.borrow() {
		if let Err(error) = sweep(outside, &store).await {
			tracing::warn!(%error, "expired upload sweep failed");
		}
		if let Err(error) = resume_assemblies(outside, &store).await {
			tracing::warn!(%error, "unassembled upload sweep failed");
		}
		outside
			.require_disposed("the next pass")
			.map_err(aidash_application::Error::from)?;
		let _ = tokio::time::timeout(SWEEP, stopping.changed()).await;
	}
	Ok(())
}

/// Removes every expired upload, a batch at a time. Returns how many went.
pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<u64> {
	let mut removed = 0;
	loop {
		let now = Utc::now();
		// An upload a request or an assembly holds is left for the next
		// sweep rather than waited for.
		let expired = Query::select()
			.columns(["id", "expires_at"].map(Alias::new))
			.from(Alias::new(UPLOADS))
			.and_where(col("expires_at").lte(Expr::value(now)))
			.and_where(idle())
			.limit(BATCH)
			.to_owned();
		// Recheck after locking, in a fresh statement snapshot. A transfer
		// admitted just before the lock may now protect the parts.
		let count = store
			.pool
			.atomic_with(outside, &MAINTENANCE, async |tx| {
				let rows = crate::database::lock_order::query_all(
					tx,
					crate::database::lock_order::LockResource::CoreTusUploads,
					vec![crate::database::lock_order::LockKey::All],
					crate::database::lock_order::LockMode::Update,
					Some(crate::database::lock_order::NonBlocking::SkipLocked),
					expired,
					None,
					Some("id"),
				)
				.await?;
				let mut candidates = Vec::with_capacity(rows.len());
				for row in rows {
					let id: uuid::Uuid = row.try_get("id")?;
					let expires_at: chrono::DateTime<Utc> = row.try_get("expires_at")?;
					// The indexed idle predicate supplies the transfer observation. Recheck it in DELETE.
					if Assembly::cleanup_idle(expires_at, now) == Action::Remove {
						candidates.push(id);
					}
				}
				if candidates.is_empty() {
					return Ok(0);
				}
				let (sql, values) = Query::delete()
					.from_table(Alias::new(UPLOADS))
					.and_where(col("id").is_in(candidates.into_iter().map(Expr::value)))
					.and_where(col("expires_at").lte(Expr::value(now)))
					.and_where(idle())
					.build(PostgresQueryBuilder);
				Ok(tx
					.execute(&sql, convert_values(values))
					.await?
					.rows_affected)
			})
			.await?;
		removed += count;
		if count < BATCH {
			return Ok(removed);
		}
	}
}

/// Uploads looked at per sweep for an assembly to resume.
const RESUMED: u64 = 64;

/// Starts the assembly of every fully received, unassembled upload that no
/// assembly on this replica runs. One running on another replica holds the
/// upload, so the assembly started here waits its turn and finds it done.
pub(crate) async fn resume_assemblies(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<usize> {
	#[derive(serde::Deserialize)]
	struct Received {
		id: uuid::Uuid,
		tenant: String,
	}
	let query = Query::select()
		.columns([Alias::new("id"), Alias::new("tenant")])
		.from(Alias::new(UPLOADS))
		.and_where(col("received").equals(Alias::new("length")))
		.and_where(col("digest").is_null())
		.and_where(col("claim").is_null())
		.and_where(col("expires_at").gt(Expr::value(Utc::now())))
		.and_where(idle())
		.order_by(Alias::new("expires_at"), reinhardt::query::Order::Asc)
		.limit(RESUMED)
		.to_owned();
	let received = store
		.pool
		.atomic_with(outside, &MAINTENANCE, async |tx| {
			super::repository::rows::<Received>(tx, &query).await
		})
		.await?;
	let count = received.len();
	for upload in received {
		super::service::resume(store, upload.tenant, upload.id);
	}
	Ok(count)
}
