//! End-to-end leases for document memory. The replica marker belongs to
//! the document itself so losing the side table never makes a copy canonical.
use crate::{Error, Result, database::native};
use aidash_domain::memory::replication::{Fence, Freshness, MaxRevocationStaleness, Watermark};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, LockType, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SelectStatement,
};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

mod sync;
pub(crate) use sync::{pull, refresh_sources, source_cells};

#[cfg(test)]
mod tests;

pub(super) type Tx = dyn TransactionExecutor;

pub(super) fn stale() -> Error {
	Error::Unavailable("memory freshness unavailable".into())
}

pub(super) fn window() -> Result<MaxRevocationStaleness> {
	match std::env::var("AIDASH_MEMORY_MAX_REVOCATION_STALENESS_SECONDS") {
		Err(std::env::VarError::NotPresent) => Ok(MaxRevocationStaleness::default()),
		Ok(value) => value
			.parse()
			.ok()
			.and_then(MaxRevocationStaleness::seconds)
			.ok_or_else(stale),
		Err(_) => Err(stale()),
	}
}

pub(super) fn select(table: &'static str, tenant: &str) -> SelectStatement {
	let mut q = Query::select();
	q.from(Alias::new(table))
		.and_where(Expr::col("tenant").eq(tenant));
	q
}

pub(super) struct Clock {
	pub now: DateTime<Utc>,
	pub generation: i64,
}

/// Physical restore/restart changes the postmaster incarnation. Logical
/// restores also invalidate under the maintenance fence before reopening.
pub(super) async fn clock(tx: &mut Tx) -> Result<Clock> {
	let r = native::query(
		&Query::select()
			.expr_as(Expr::cust("clock_timestamp()"), Alias::new("now"))
			.expr_as(
				Expr::cust("pg_postmaster_start_time()"),
				Alias::new("started"),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(tx)
	.await?;
	Ok(Clock {
		now: r.try_get("now")?,
		generation: r.try_get::<DateTime<Utc>>("started")?.timestamp_micros(),
	})
}

pub(super) async fn max_fence_epoch(tx: &mut Tx, tenant: &str, source_id: Uuid) -> Result<i64> {
	let mut q = select("memory_revocation_fences", tenant);
	q.expr_as(
		Func::coalesce(vec![
			Func::max(Expr::col("fence_epoch").into()),
			Expr::value(0_i64).into(),
		]),
		Alias::new("max_epoch"),
	)
	.and_where(Expr::col("source_id").eq(Expr::value(source_id)));
	native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_one(tx)
		.await
}

pub(super) async fn watermark(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	generation: i64,
) -> Result<Option<Watermark>> {
	let row = native::query(
		&select("memory_cell_watermarks", tenant)
			.columns(
				[
					"source_cell",
					"lease_generation",
					"fence_epoch",
					"verified_at",
				]
				.map(Alias::new),
			)
			.and_where(Expr::col("source_id").eq(Expr::value(id)))
			.and_where(Expr::col("local_generation").eq(generation))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	row.map(|r| {
		Ok(Watermark {
			applied: Fence {
				source_id: id,
				cell: r.try_get("source_cell")?,
				generation: r.try_get("lease_generation")?,
				epoch: r.try_get("fence_epoch")?,
			},
			verified_at: r.try_get("verified_at")?,
		})
	})
	.transpose()
}

/// Apply only after importing the corresponding fences in this transaction.
/// A restore never resets the high-water fence.
pub(super) async fn advance(tx: &mut Tx, tenant: &str, local: i64, mark: &Watermark) -> Result<()> {
	let f = &mark.applied;
	let old = native::query(
		&select("memory_cell_watermarks", tenant)
			.columns(
				[
					"source_cell",
					"lease_generation",
					"fence_epoch",
					"verified_at",
				]
				.map(Alias::new),
			)
			.and_where(Expr::col("source_id").eq(Expr::value(f.source_id)))
			.lock_exclusive()
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	if let Some(r) = old {
		let previous = Watermark {
			applied: Fence {
				source_id: f.source_id,
				cell: r.try_get("source_cell")?,
				generation: r.try_get("lease_generation")?,
				epoch: r.try_get("fence_epoch")?,
			},
			verified_at: r.try_get("verified_at")?,
		};
		if !mark.advances(&previous) {
			return Err(stale());
		}
	}
	upsert_watermark(tx, tenant, local, mark).await
}

/// Like [`advance`], except when a replicated source fence is unchanged and a
/// projected timestamp dips slightly from cross-Cell rounding: retain the
/// existing timestamp so it keeps aging out instead of rejuvenating or failing.
pub(super) async fn advance_projected(
	tx: &mut Tx,
	tenant: &str,
	local: i64,
	mark: &Watermark,
) -> Result<()> {
	let f = &mark.applied;
	let old = native::query(
		&select("memory_cell_watermarks", tenant)
			.columns(
				[
					"source_cell",
					"lease_generation",
					"fence_epoch",
					"verified_at",
					"local_generation",
				]
				.map(Alias::new),
			)
			.and_where(Expr::col("source_id").eq(Expr::value(f.source_id)))
			.lock_exclusive()
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	if let Some(r) = old {
		let previous = Watermark {
			applied: Fence {
				source_id: f.source_id,
				cell: r.try_get("source_cell")?,
				generation: r.try_get("lease_generation")?,
				epoch: r.try_get("fence_epoch")?,
			},
			verified_at: r.try_get("verified_at")?,
		};
		let prev_local: i64 = r.try_get("local_generation")?;
		if f.cell != previous.applied.cell
			|| f.source_id != previous.applied.source_id
			|| f.generation < previous.applied.generation
			|| f.epoch < previous.applied.epoch
		{
			return Err(stale());
		}
		if mark.verified_at < previous.verified_at {
			if f == &previous.applied && prev_local == local {
				return Ok(());
			}
			return Err(stale());
		}
	}
	upsert_watermark(tx, tenant, local, mark).await
}

async fn upsert_watermark(tx: &mut Tx, tenant: &str, local: i64, mark: &Watermark) -> Result<()> {
	let f = &mark.applied;
	let columns = [
		"tenant",
		"source_id",
		"source_cell",
		"lease_generation",
		"fence_epoch",
		"verified_at",
		"local_generation",
	];
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_cell_watermarks"))
			.columns(columns.map(Alias::new))
			.values_panic([
				Expr::value(tenant),
				Expr::value(f.source_id),
				Expr::value(f.cell.clone()),
				Expr::value(f.generation),
				Expr::value(f.epoch),
				Expr::value(mark.verified_at),
				Expr::value(local),
			])
			.on_conflict(
				OnConflict::columns(columns[..2].iter().copied().map(Alias::new))
					.update_columns(columns[2..].iter().copied().map(Alias::new))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Called in the same transaction as retirement or activation of a Node
/// receipt, or before reopening a restored Cell. A Cell shares each document
/// copy across its member Nodes.
pub(crate) async fn invalidate(tx: &mut Tx, tenant: &str) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("memory_replica_states"))
			.value_expr("invalidated_at", Expr::cust("clock_timestamp()"))
			.value_expr(
				"replica_generation",
				Expr::col("replica_generation").add(1_i64),
			)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("invalidated_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	native::query(
		&Query::update()
			.table(Alias::new("memory_cell_watermarks"))
			.value("verified_at", DateTime::<Utc>::UNIX_EPOCH)
			.and_where(Expr::col("tenant").eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

pub(crate) async fn verify_replica_freshness(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	revision: i64,
) -> Result<()> {
	let doc = native::query(
		&select("memory_documents", tenant)
			.columns(["replica_generation", "revision"].map(Alias::new))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revoked").eq(false))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.ok_or_else(stale)?;
	let replica = doc.try_get::<Option<i64>>("replica_generation")?;
	let current = doc.try_get::<i64>("revision")?;
	let mut expected = Vec::<Fence>::new();
	let mut home = None;
	if let Some(generation) = replica {
		let row = native::query(
			&select("memory_replica_states", tenant)
				.columns(["verified_at", "required"].map(Alias::new))
				.and_where(Expr::col("document_id").eq(Expr::value(id)))
				.and_where(Expr::col("synced_revision").eq(current))
				.and_where(Expr::col("replica_generation").eq(generation))
				.and_where(Expr::col("invalidated_at").is_null())
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.ok_or_else(stale)?;
		home = Some(row.try_get("verified_at")?);
		expected = serde_json::from_value(row.try_get::<Value>("required")?)?;
	}
	let refs = super::memory_lookup::provenance(tx, tenant, id, revision).await?;
	let local = clock(tx).await?;
	let mut seen_sources = BTreeSet::new();
	let mut marks = Vec::new();
	for source in refs {
		if !seen_sources.insert(source.source_id) {
			continue;
		}
		let row = native::query(
			&select("memory_sources", tenant)
				.columns(["source_cell", "fence_epoch"].map(Alias::new))
				.and_where(Expr::col("id").eq(Expr::value(source.source_id)))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.ok_or_else(stale)?;
		let source_epoch: i64 = row.try_get("fence_epoch")?;
		let fence_high = max_fence_epoch(tx, tenant, source.source_id).await?;
		if source_epoch < fence_high {
			return Err(stale());
		}
		let cell = row.try_get::<Option<String>>("source_cell")?;
		if replica.is_none() && cell.is_none() {
			continue;
		}
		let mark = watermark(tx, tenant, source.source_id, local.generation)
			.await?
			.ok_or_else(stale)?;
		if cell.as_ref().is_some_and(|c| c != &mark.applied.cell)
			|| source_epoch != mark.applied.epoch
			|| mark.applied.epoch < fence_high
		{
			return Err(stale());
		}
		if replica.is_none() {
			expected.push(mark.applied.clone());
		} else if !expected.contains(&mark.applied) {
			return Err(stale());
		}
		marks.push(mark);
	}
	if replica.is_none() && expected.is_empty() {
		return Ok(());
	}
	let proof = Freshness::MultiCell {
		generation: replica.unwrap_or(local.generation),
		current_generation: local.generation,
		home_verified_at: home.unwrap_or(local.now),
		required: &expected,
		applied: &marks,
	};
	if !proof.proven(clock(tx).await?.now, window()?) {
		return Err(stale());
	}
	Ok(())
}

/// Fail closed for cached reads if any document recorded for `run` is a stale
/// replica or depends on a stale/missing source Cell watermark.
pub(crate) async fn verify_run_documents_freshness(
	tx: &mut Tx,
	tenant: &str,
	run: Uuid,
) -> Result<()> {
	let rows = native::query(
		&select("memory_document_reads", tenant)
			.columns(["document_id", "revision"].map(Alias::new))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	for row in rows {
		let id: Uuid = row.try_get("document_id")?;
		let revision: i64 = row.try_get("revision")?;
		verify_replica_freshness(tx, tenant, id, revision).await?;
	}
	Ok(())
}
