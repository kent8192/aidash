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
use crate::database::native;
use crate::store::Store;
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeSet;
use uuid::Uuid;

const BATCH_LIMIT: u64 = 256;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// Runs the collection retention sweep at the current UTC timestamp.
pub async fn sweep(store: &Store) -> Result<()> {
	sweep_at(store, Utc::now()).await
}

/// Runs the collection retention sweep as of `now` (deterministic for tests).
pub async fn sweep_at(store: &Store, now: DateTime<Utc>) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let tenants: Vec<String> = store
		.pool
		.atomic(&scope, async |tx| {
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
		let result = sweep_tenant(store, &tenant, now).await;
		if let Err(error) = result
			&& !matches!(error, Error::TenantDeleted)
		{
			tracing::warn!(%tenant, %error, "Collection retention sweep failed for Tenant");
		}
	}
	Ok(())
}

async fn sweep_tenant(store: &Store, tenant: &str, now: DateTime<Utc>) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.atomic(&scope, async |tx| {
			purge_expired_collections(&mut *tx, tenant, now).await?;
			purge_expired_records(&mut *tx, tenant, now).await?;
			prune_expired_measurement_records(&mut *tx, tenant, now).await?;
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

async fn purge_expired_collections(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let expired = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_purge_after().lte(Some(now)))
		.order_by(&["purge_after", "id"])
		.limit(BATCH_LIMIT as usize)
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	for col in expired {
		// Skip purging if another collection still holds a reference rule
		// pointing at this collection so we do not roll back the whole Tenant
		// sweep or silently drop another collection's rule.
		let (ref_sql, ref_vals) = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("collection_rules"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(col.node.clone()))
			.and_where(Expr::col("target_collection_id").eq(Expr::value(col.id)))
			.and_where(Expr::col("collection_id").ne(Expr::value(col.id)))
			.limit(1)
			.build(PostgresQueryBuilder);
		if tx
			.fetch_optional(&ref_sql, convert_values(ref_vals))
			.await
			.map_err(framework)?
			.is_some()
		{
			tracing::warn!(
				%tenant,
				node = %col.node,
				collection_id = %col.id,
				"deferring purge of deleted collection still targeted by another collection's reference rule",
			);
			continue;
		}
		delete_where_collection(
			&mut *tx,
			"collection_unique_values",
			tenant,
			&col.node,
			col.id,
		)
		.await?;
		delete_where_collection(
			&mut *tx,
			"collection_record_versions",
			tenant,
			&col.node,
			col.id,
		)
		.await?;
		delete_where_collection(&mut *tx, "collection_records", tenant, &col.node, col.id).await?;
		delete_where_collection(&mut *tx, "collection_rules", tenant, &col.node, col.id).await?;
		let (sql, values) = Query::delete()
			.from_table(Alias::new("collections"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(col.node))
			.and_where(Expr::col("id").eq(Expr::value(col.id)))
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
	let expired = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_purge_after().lte(Some(now)))
		.order_by(&["purge_after", "id"])
		.limit(BATCH_LIMIT as usize)
		.select_for_update()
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

async fn prune_expired_measurement_records(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	// Reports `measurement` collections prune live Records past `retention_days` (#1868 d14).
	let cols = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_name().eq("measurement".to_owned()))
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
		let cutoff = now - Duration::days(i64::from(days));
		let expired = RecordRow::objects()
			.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
			.filter(RecordRow::field_node().eq(col.node.clone()))
			.filter(RecordRow::field_collection_id().eq(col.id))
			.filter(RecordRow::field_deleted_at().is_null())
			.filter(RecordRow::field_updated_at().lt(cutoff))
			.order_by(&["updated_at", "id"])
			.limit(BATCH_LIMIT as usize)
			.select_for_update()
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
		let cutoff = now - Duration::days(i64::from(days));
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
