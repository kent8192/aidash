//! Hourly retention sweep for versioned collections (#1655).
//!
//! Purges, per Tenant:
//! 1. Soft-deleted collections past `purge_after` (30 days), deleting child rows
//!    in FK order (`collection_unique_values`, `collection_record_versions`,
//!    `collection_records`, `collection_rules`, then `collections`).
//! 2. Soft-deleted records past `purge_after` (90 days), deleting child rows
//!    in FK order (`collection_unique_values`, `collection_record_versions`,
//!    then `collection_records`).
//! 3. Superseded record versions older than `collection.retention_days`,
//!    always preserving the current/latest version of every live record.
use super::models::{CollectionRow, RecordRow};
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource},
	native,
};
use crate::store::Store;
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SelectStatement, TableRef,
};
use std::collections::BTreeSet;
use uuid::Uuid;

const BATCH_LIMIT: u64 = 256;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// Runs the collection retention sweep at the current UTC timestamp.
pub async fn sweep(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	sweep_at(outside, store, Utc::now()).await
}

/// Runs the collection retention sweep as of `now` (deterministic for tests).
pub async fn sweep_at(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	now: DateTime<Utc>,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let tenants: Vec<String> = store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			let mut set = BTreeSet::new();
			let cols: Vec<String> = native::query_scalar(
				&Query::select()
					.distinct()
					.column(Alias::new("tenant"))
					.from(Alias::new("collections"))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut *tx)
			.await?;
			set.extend(cols);
			Ok(set.into_iter().collect())
		})
		.await?;

	for tenant in tenants {
		let result = sweep_tenant(outside, store, &tenant, now).await;
		if let Err(error) = result
			&& !matches!(error, Error::TenantDeleted)
		{
			tracing::warn!(%tenant, %error, "Collection retention sweep failed for Tenant");
		}
	}
	Ok(())
}

async fn sweep_tenant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			purge_expired_collections(&mut *tx, tenant, now).await?;
			purge_expired_records(&mut *tx, tenant, now).await?;
			prune_superseded_versions(&mut *tx, tenant, now).await?;
			Ok(())
		})
		.await
}

async fn delete_where_collection(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
) -> Result<()> {
	let (sql, values) = Query::delete()
		.from_table(Alias::new(table))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("collection_id").eq(Expr::value(collection_id)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

/// The next batch of expired rows of `table`, oldest first.
fn expired(table: &str, tenant: &str, now: DateTime<Utc>) -> SelectStatement {
	Query::select()
		.column("id")
		.from(Alias::new(table))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("purge_after").lte(Expr::value(now)))
		.order_by("purge_after", Order::Asc)
		.order_by("id", Order::Asc)
		.limit(BATCH_LIMIT)
		.to_owned()
}

/// The rows of an [`expired`] query, locked until they are gone.
async fn lock_expired(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	query: SelectStatement,
) -> Result<Vec<Uuid>> {
	lock_order::locked_ids(
		tx,
		resource,
		vec![LockKey::All],
		LockMode::Update,
		None,
		query,
		"id",
	)
	.await
}

async fn purge_expired_collections(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	// Exclude only collections still targeted by a live (unexpired) sibling
	// collection's reference rule, so:
	// 1. Live references cannot be broken.
	// 2. Expired collections with cyclic references can both be purged once
	//    neither has live incoming references.
	// 3. Up to 256 blocked collections never starve newer purgeable ones.
	let query = expired("collections", tenant, now)
		.and_where(Expr::not(Expr::exists(
			Query::select()
				.expr(Expr::value(1_i32))
				.from_as(Alias::new("collection_rules"), Alias::new("cr"))
				.inner_join(
					TableRef::table_alias(Alias::new("collections"), Alias::new("src")),
					Expr::col((Alias::new("src"), Alias::new("tenant")))
						.equals((Alias::new("cr"), Alias::new("tenant")))
						.and(
							Expr::col((Alias::new("src"), Alias::new("node")))
								.equals((Alias::new("cr"), Alias::new("node"))),
						)
						.and(
							Expr::col((Alias::new("src"), Alias::new("id")))
								.equals((Alias::new("cr"), Alias::new("collection_id"))),
						),
				)
				.and_where(
					Expr::col((Alias::new("cr"), Alias::new("tenant")))
						.equals((Alias::new("collections"), Alias::new("tenant"))),
				)
				.and_where(
					Expr::col((Alias::new("cr"), Alias::new("node")))
						.equals((Alias::new("collections"), Alias::new("node"))),
				)
				.and_where(
					Expr::col((Alias::new("cr"), Alias::new("target_collection_id")))
						.equals((Alias::new("collections"), Alias::new("id"))),
				)
				.and_where(
					Expr::col((Alias::new("cr"), Alias::new("collection_id")))
						.ne(Expr::col((Alias::new("collections"), Alias::new("id")))),
				)
				.and_where(
					Expr::col((Alias::new("src"), Alias::new("purge_after")))
						.is_null()
						.or(Expr::col((Alias::new("src"), Alias::new("purge_after")))
							.gt(Expr::value(now))),
				)
				.to_owned(),
		)))
		.to_owned();
	let ids = lock_expired(&mut *tx, LockResource::Collections, query).await?;
	if ids.is_empty() {
		return Ok(());
	}
	let expired: Vec<(Uuid, String)> = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_id().is_in(ids))
		.order_by(&["purge_after", "id"])
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|row| (row.id, row.node))
		.collect();
	// Remove unique-value rows before rules (collection_unique_values.rule_id
	// references collection_rules with NO ACTION FK), and remove outgoing rules
	// on all selected expired collections before deleting collections so cyclic
	// references among expired collections do not violate FK constraints.
	for (col_id, node) in &expired {
		delete_where_collection(&mut *tx, "collection_unique_values", tenant, node, *col_id)
			.await?;
	}
	for (col_id, node) in &expired {
		delete_where_collection(&mut *tx, "collection_rules", tenant, node, *col_id).await?;
	}
	for (col_id, node) in expired {
		// Also clear any incoming unique values and rules from other
		// already-expired collections not in this batch (all live incoming
		// rules were excluded above).
		// orm-query-exception: the ORM deletes by filter only on an `OrmExecutor`
		let (del_in_sql, del_in_vals) = Query::delete()
			.from_table(Alias::new("collection_rules"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(node.clone()))
			.and_where(Expr::col("target_collection_id").eq(Expr::value(col_id)))
			.build(PostgresQueryBuilder);
		tx.execute(&del_in_sql, convert_values(del_in_vals))
			.await
			.map_err(framework)?;
		delete_where_collection(
			&mut *tx,
			"collection_record_versions",
			tenant,
			&node,
			col_id,
		)
		.await?;
		delete_where_collection(&mut *tx, "collection_records", tenant, &node, col_id).await?;
		// orm-query-exception: the ORM deletes by filter only on an `OrmExecutor`
		let (sql, values) = Query::delete()
			.from_table(Alias::new("collections"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(node))
			.and_where(Expr::col("id").eq(Expr::value(col_id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values))
			.await
			.map_err(framework)?;
	}
	Ok(())
}

async fn purge_expired_records(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let query = expired("collection_records", tenant, now);
	let ids = lock_expired(&mut *tx, LockResource::CollectionRecords, query).await?;
	if ids.is_empty() {
		return Ok(());
	}
	let expired = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_id().is_in(ids))
		.order_by(&["purge_after", "id"])
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	for record in expired {
		let (del_uv_sql, del_uv_vals) = Query::delete()
			.from_table(Alias::new("collection_unique_values"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(record.node.clone()))
			.and_where(Expr::col("record_id").eq(Expr::value(record.id)))
			.build(PostgresQueryBuilder);
		tx.execute(&del_uv_sql, convert_values(del_uv_vals))
			.await
			.map_err(framework)?;
		let (del_ver_sql, del_ver_vals) = Query::delete()
			.from_table(Alias::new("collection_record_versions"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(record.node.clone()))
			.and_where(Expr::col("record_id").eq(Expr::value(record.id)))
			.build(PostgresQueryBuilder);
		tx.execute(&del_ver_sql, convert_values(del_ver_vals))
			.await
			.map_err(framework)?;
		let (del_rec_sql, del_rec_vals) = Query::delete()
			.from_table(Alias::new("collection_records"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(record.node))
			.and_where(Expr::col("id").eq(Expr::value(record.id)))
			.build(PostgresQueryBuilder);
		tx.execute(&del_rec_sql, convert_values(del_rec_vals))
			.await
			.map_err(framework)?;
	}
	Ok(())
}

async fn prune_superseded_versions(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let cols = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_deleted_at().is_null())
		.filter(CollectionRow::field_retention_days().is_not_null())
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	for col in cols {
		let Some(days) = col.retention_days else {
			continue;
		};
		if days < 1 {
			continue;
		}
		let Some(cutoff) =
			Duration::try_days(i64::from(days)).and_then(|d| now.checked_sub_signed(d))
		else {
			continue;
		};
		// Delete only superseded versions (strictly older than the owning
		// record's current version), preserving the latest snapshot of every
		// live record.
		let current_match = Query::select()
			.expr(Expr::value(1_i32))
			.from_as(Alias::new("collection_records"), Alias::new("r"))
			.and_where(Expr::col((Alias::new("r"), Alias::new("tenant"))).equals((
				Alias::new("collection_record_versions"),
				Alias::new("tenant"),
			)))
			.and_where(
				Expr::col((Alias::new("r"), Alias::new("node")))
					.equals((Alias::new("collection_record_versions"), Alias::new("node"))),
			)
			.and_where(Expr::col((Alias::new("r"), Alias::new("id"))).equals((
				Alias::new("collection_record_versions"),
				Alias::new("record_id"),
			)))
			.and_where(
				Expr::col((
					Alias::new("collection_record_versions"),
					Alias::new("version"),
				))
				.lt(Expr::col((Alias::new("r"), Alias::new("version")))),
			)
			.to_owned();
		let (sql, values) = Query::delete()
			.from_table(Alias::new("collection_record_versions"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(col.node))
			.and_where(Expr::col("collection_id").eq(Expr::value(col.id)))
			.and_where(Expr::col("changed_at").lt(Expr::value(cutoff)))
			.and_where(Expr::exists(current_match))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values))
			.await
			.map_err(framework)?;
	}
	Ok(())
}
