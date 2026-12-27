//! Drive background jobs share the worker lifetime and resume from persisted rows.
use super::{index, jobs, repository as db, tools::MAINTENANCE};
use crate::{Error, Result, store::Store};
use aidash_application::{drive::Change, tenancy::TenancyScope};
use chrono::Utc;
use reinhardt::query::{Alias, Expr, ExprTrait, Query};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

pub(crate) async fn run(
	outside: &mut aidash_application::OutsideTx,
	store: Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	let mut sweep_at = tokio::time::Instant::now();
	while !*stopping.borrow() {
		if let Err(error) = jobs::tick(&store).await {
			tracing::warn!(%error, "Drive publication sweep failed");
		}
		if let Err(error) = index::tick(outside, &store).await {
			tracing::warn!(%error, "Drive indexing sweep failed");
		}
		if tokio::time::Instant::now() >= sweep_at {
			if let Err(error) = retention(outside, &store).await {
				tracing::warn!(%error, "Drive retention sweep failed");
			}
			sweep_at = tokio::time::Instant::now() + Duration::from_secs(60);
		}
		outside
			.require_disposed("the next pass")
			.map_err(aidash_application::Error::from)?;
		let _ = tokio::time::timeout(Duration::from_secs(2), stopping.changed()).await;
	}
	Ok(())
}

#[derive(Deserialize)]
struct Tenant {
	tenant: String,
}

async fn retention(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	let query = Query::select()
		.column(Alias::new("tenant"))
		.distinct()
		.from(Alias::new("drives"))
		.to_owned();
	let tenants = store
		.pool
		.atomic_with(outside, &MAINTENANCE, async |tx| {
			db::rows::<Tenant>(tx, &query).await
		})
		.await?;
	for Tenant { tenant } in tenants {
		let result = retain_tenant(outside, store, &tenant).await;
		if let Err(error) = result
			&& !matches!(error, Error::TenantDeleted)
		{
			tracing::warn!(%tenant, %error, "Drive retention failed for Tenant");
		}
	}
	Ok(())
}

/// Each Drive is retained in its own transaction, so a Tenant's sweep holds one Drive's row lock
/// at a time instead of every Drive's until the whole Tenant is done.
async fn retain_tenant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let drives = store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			db::rows::<db::Drive>(tx, &db::select("drives", tenant)).await
		})
		.await?;
	for drive in drives {
		store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				retain_drive(tx, tenant, drive.id).await
			})
			.await?;
	}
	store
		.pool
		.atomic_with(outside, &scope, async |tx| retain_cache(tx, tenant).await)
		.await
}

async fn retain_drive(
	native: &mut crate::database::native::Transaction,
	tenant: &str,
	drive: Uuid,
) -> Result<()> {
	use crate::apps::identity::models::AuthorizationBundle;
	use aidash_domain::{
		drive::{BaseVersion, PublishBase},
		policy::SubjectKind,
	};
	let tx = &mut **native;
	let snapshot = AuthorizationBundle::lock_snapshot(tx, tenant, false).await?;
	let now = Utc::now();
	#[derive(Deserialize)]
	struct Expired {
		id: Uuid,
		entry_id: Uuid,
		drive_id: Uuid,
	}
	{
		let query = db::select("drives", tenant)
			.and_where(db::col("id").eq(Expr::value(drive)))
			.to_owned();
		let Some(drive) = crate::database::lock_order::queries::query_optional_model::<db::Drive>(
			tx,
			crate::database::lock_order::LockResource::Drives,
			vec![crate::database::lock_order::LockKey::Uuid(drive)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
		else {
			return Ok(());
		};
		let mut query = db::snapshot(&drive, tenant, drive.head)?;
		query.and_where(db::col("path").like("private/%"));
		let mut paths = BTreeMap::new();
		let mut changes = Vec::new();
		for entry in db::rows::<db::Entry>(tx, &query).await? {
			let path = entry.file.path;
			let owner = aidash_domain::drive::private_owner(&path).unwrap_or_default();
			if !snapshot
				.bundle
				.subjects
				.get(owner)
				.is_some_and(|subject| subject.enabled && subject.kind == SubjectKind::User)
			{
				paths.insert(path.clone(), BaseVersion::Version(drive.head));
				changes.push(Change::Trash { path });
			}
		}
		if !changes.is_empty() {
			let system = db::Grant {
				tenant: tenant.into(),
				person: "drive-retention".into(),
				administrator: true,
				may_request_work: true,
			};
			db::publish(
				native,
				&drive,
				&system,
				&PublishBase::Paths(paths),
				changes,
				db::Provenance {
					author: &system.person,
					requester: &system.person,
					task_id: None,
					run_id: None,
					operation_id: None,
					sources: None,
				},
			)
			.await?;
		}
		let tx = &mut **native;
		let historical = db::select("drive_entries", tenant)
			.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
			.and_where(db::col("path").like("private/%"))
			.and_where(db::col("removed_in_version").is_not_null())
			.and_where(db::col("owner_departed_at").is_null())
			.to_owned();
		for entry in db::rows::<db::Entry>(tx, &historical).await? {
			let owner = aidash_domain::drive::private_owner(&entry.file.path).unwrap_or_default();
			if snapshot
				.bundle
				.subjects
				.get(owner)
				.is_some_and(|subject| subject.enabled && subject.kind == SubjectKind::User)
			{
				continue;
			}
			#[derive(Deserialize)]
			struct TrashId {
				id: Uuid,
			}
			let expires = now + chrono::Duration::days(aidash_domain::drive::TRASH_DAYS);
			let query = db::select("drive_trash", tenant)
				.and_where(db::col("entry_id").eq(Expr::value(entry.id)))
				.to_owned();
			if let Some(trash) = db::rows::<TrashId>(tx, &query).await?.pop() {
				db::update(
					tx,
					"drive_trash",
					tenant,
					trash.id,
					[("expires_at", Expr::value(expires).into())],
				)
				.await?;
			} else if let Some(removed) = entry.removed_in_version {
				db::insert(
					tx,
					"drive_trash",
					[
						"id",
						"tenant",
						"drive_id",
						"path",
						"entry_id",
						"removed_in_version",
						"expires_at",
					],
					[
						Uuid::new_v4().into(),
						tenant.into(),
						drive.id.into(),
						entry.file.path.into(),
						entry.id.into(),
						removed.into(),
						expires.into(),
					],
				)
				.await?;
			}
			db::update(
				tx,
				"drive_entries",
				tenant,
				entry.id,
				[("owner_departed_at", Expr::value(now).into())],
			)
			.await?;
		}
		let query = db::select("drive_trash", tenant)
			.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
			.and_where(db::col("expires_at").lte(Expr::value(now)))
			.limit(256)
			.to_owned();
		for expired in db::rows::<Expired>(tx, &query).await? {
			let query = db::select("drive_entries", tenant)
				.and_where(db::col("id").eq(Expr::value(expired.entry_id)))
				.to_owned();
			let Some(entry) = db::rows::<db::Entry>(tx, &query).await?.pop() else {
				continue;
			};
			let end = entry.removed_in_version.unwrap_or(i64::MAX);
			let pinned = db::select("drive_versions", tenant)
				.and_where(db::col("drive_id").eq(Expr::value(expired.drive_id)))
				.and_where(db::col("task_id").is_not_null())
				.and_where(db::col("version").gte(Expr::value(entry.file.added_in_version)))
				.and_where(db::col("version").lt(Expr::value(end)))
				.limit(1)
				.to_owned();
			// Completion Messages and Correction Requests retain the versions
			// published by their Tasks. Keep any entry in those snapshots.
			let pinned = !db::rows::<serde_json::Value>(tx, &pinned).await?.is_empty();
			// A Run pin is released when the Run ends. Keep the trash row so
			// the ordinary sweep can reclaim it after that point.
			let active = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(db::col("tenant").eq(Expr::value(tenant)))
				.and_where(db::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.to_owned();
			let pins = db::select("drive_snapshot_pins", tenant)
				.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
				.and_where(db::col("version").gte(Expr::value(entry.file.added_in_version)))
				.and_where(db::col("version").lt(Expr::value(end)))
				.and_where(db::col("run_id").in_subquery(active))
				.limit(1)
				.to_owned();
			if !pinned && !db::rows::<serde_json::Value>(tx, &pins).await?.is_empty() {
				db::update(
					tx,
					"drive_trash",
					tenant,
					expired.id,
					[(
						"expires_at",
						Expr::value(now + chrono::Duration::hours(1)).into(),
					)],
				)
				.await?;
				continue;
			}
			db::delete(
				tx,
				"drive_trash",
				tenant,
				db::col("id").eq(Expr::value(expired.id)),
			)
			.await?;
			if !pinned {
				db::delete(
					tx,
					"drive_entries",
					tenant,
					db::col("id").eq(Expr::value(expired.entry_id)),
				)
				.await?;
			}
		}
	}
	Ok(())
}

async fn retain_cache(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
) -> Result<()> {
	index::retain(tx, tenant).await?;
	crate::apps::knowledge::repositories::paid::retain_vectors(tx, tenant).await?;
	// Passages belong to the Tenant's digest cache, so Node purge can
	// remove one Drive without deleting embeddings another Drive still uses.
	let referenced = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("drive_entries"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("digest").eq(Expr::col((
			Alias::new("drive_passages"),
			Alias::new("digest"),
		))))
		.to_owned();
	db::delete(
		tx,
		"drive_passages",
		tenant,
		Expr::not_exists(referenced).into(),
	)
	.await?;
	// Index states follow the same digest cache.
	let referenced = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("drive_entries"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("digest").eq(Expr::col((
			Alias::new("drive_index_files"),
			Alias::new("digest"),
		))))
		.to_owned();
	db::delete(
		tx,
		"drive_index_files",
		tenant,
		Expr::not_exists(referenced).into(),
	)
	.await?;
	Ok(())
}
