//! Native maintenance transactions retain every object and quota ownership predicate.
use super::capability_records::{domain, native};
use crate::apps::execution::capabilities::services::{
	records::{self, Record as NativeRecord},
	sessions,
};
use crate::{Result as NativeResult, store::Store};
use aidash_application::{
	OutsideTx, Result,
	capabilities::reclamation::{finish_reference_release_in, reclaim_or_prepare_in},
	ports::capabilities::reclamation::{
		PendingReferenceRelease, ReclamationRepository, ReclamationScope,
	},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::capabilities::records::Record;
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, LockBehavior, LockType, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use uuid::Uuid;

/// The capability worker reaches every Tenant's operations and work areas.
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
pub(crate) fn no_revision_references() -> reinhardt::query::SimpleExpr {
	Expr::not_exists(
		Query::select()
			.expr(Expr::value(1))
			.from(Alias::new("core_blob_references"))
			.and_where(
				Expr::col((Alias::new("core_blob_references"), Alias::new("object_id")))
					.equals((Alias::new("core_objects"), Alias::new("id"))),
			)
			.and_where(
				Expr::col((Alias::new("core_blob_references"), Alias::new("tenant")))
					.equals((Alias::new("core_objects"), Alias::new("tenant"))),
			)
			.to_owned(),
	)
	.into()
}
/// A superseded working object, a receipt or transfer snapshot, or a Thread
/// Attachment object (or its WAV rendition) whose attachment row of the same
/// Tenant was deleted. Callers still require no hold and no revision reference.
fn reclaimable_working() -> Condition {
	let kind = |value: &str| {
		SimpleExpr::from(Expr::col((Alias::new("core_objects"), Alias::new("kind"))))
			.eq(Expr::value(value.to_owned()))
	};
	let unreferenced = |column: &str| {
		Expr::not_exists(
			Query::select()
				.expr(Expr::value(1_i32))
				.from_as(Alias::new("channel_attachments"), Alias::new("a"))
				.and_where(
					SimpleExpr::from(Expr::col((Alias::new("a"), Alias::new("tenant")))).eq(
						Expr::col((Alias::new("core_objects"), Alias::new("tenant"))),
					),
				)
				.and_where(
					SimpleExpr::from(Expr::col((Alias::new("a"), Alias::new(column))))
						.eq(Expr::col((Alias::new("core_objects"), Alias::new("id")))),
				)
				.to_owned(),
		)
	};
	Condition::any()
		.add(kind("superseded_working"))
		.add(
			Condition::all()
				.add(kind("thread_attachment"))
				.add(unreferenced("object_id")),
		)
		.add(
			Condition::all()
				.add(kind("thread_attachment_wav"))
				.add(unreferenced("wav_object_id")),
		)
		.add(kind("received"))
		.add(kind("transfer_snapshot"))
		// A Reference Document's original, once no extraction row names it:
		// its Agent version was purged (#1168).
		.add(
			Condition::all()
				.add(kind("reference_document"))
				.add(crate::apps::registry::models::extraction_records::unnamed_reference_document()),
		)
}
pub(crate) struct Repository<'a> {
	store: &'a Store,
	orphan_cursor: tokio::sync::Mutex<Option<tokio::fs::ReadDir>>,
}
impl<'a> Repository<'a> {
	pub(crate) fn new(store: &'a Store) -> Self {
		Self {
			store,
			orphan_cursor: tokio::sync::Mutex::new(None),
		}
	}
}
struct Scope<'a, 't> {
	store: &'a Store,
	tx: &'t mut crate::database::native::Transaction,
}
#[async_trait]
impl ReclamationRepository for Repository<'_> {
	async fn reclaim_or_prepare(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
	) -> Result<Option<PendingReferenceRelease>> {
		self.store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				let mut scope = Scope {
					store: self.store,
					tx,
				};
				let (_changed, release) = reclaim_or_prepare_in(&mut scope, id)
					.await
					.map_err(crate::Error::from)?;
				Ok(release)
			})
			.await
			.map_err(Into::into)
	}
	async fn finish_reference_release(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		pending: &PendingReferenceRelease,
		undispatched_absent: bool,
	) -> Result<()> {
		self.store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				let mut scope = Scope {
					store: self.store,
					tx,
				};
				finish_reference_release_in(&mut scope, id, pending, undispatched_absent)
					.await
					.map_err(crate::Error::from)?;
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
	async fn reclaim_working(&self, outside: &mut OutsideTx, id: Uuid) -> Result<()> {
		self.store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				let mut scope = Scope {
					store: self.store,
					tx,
				};
				if let Some(tenant) = scope.working_tenant(id).await.map_err(crate::Error::from)? {
					scope.erase(&tenant, id).await.map_err(crate::Error::from)?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
	async fn retained(&self, after: Uuid) -> Result<Vec<Uuid>> {
		let result:NativeResult<Vec<Uuid>>=async {
let ids: Vec<Uuid> = {
			let query_bind_1 = after;
			crate::database::native::query_scalar(&Query::select().column(Alias::new("id")).from(Alias::new("core_records"))
            .and_where(Expr::col(Alias::new("kind")).is_in(["transfer_in", "transfer_out", "reference", "page_images"]))
            .and_where(Expr::cust("COALESCE(data->>'objects_released','false') <> 'true'"))
            .and_where(Expr::col(Alias::new("data")).binary(reinhardt::query::BinOper::PgOperator(reinhardt::query::types::PgBinOper::Contains), Expr::value(serde_json::json!({"receipt_retained": true}))).not())
            .and_where(Condition::any()
                .add(Expr::cust("kind = 'transfer_out' AND (state IN ('delivered','blocked') OR expires_at <= CURRENT_TIMESTAMP)"))
                .add(Expr::cust("kind = 'transfer_in' AND (state = 'committed' OR expires_at <= CURRENT_TIMESTAMP)"))
                .add(Expr::cust("kind = 'reference' AND (state = 'revoked' OR expires_at <= CURRENT_TIMESTAMP OR (state IN ('ready','extracting') AND jsonb_array_length(data->'chunks') > 0))"))
                // A cached page image is removed once it has gone unused for the Deployment's recovery window.
                .add(Expr::cust("kind = 'page_images' AND state = 'ready' AND expires_at <= CURRENT_TIMESTAMP")))
            .and_where(Expr::col(Alias::new("id")).gt(Expr::value(query_bind_1.to_owned())))
            .order_by(Alias::new("id"), reinhardt::query::Order::Asc)
            .limit(8).to_string(PostgresQueryBuilder)).scalar_all(self.store.pool.in_scope(&MAINTENANCE)).await?
		};
        Ok(ids)
    }.await;
		result.map_err(Into::into)
	}
	async fn working(&self, after: Uuid) -> Result<Vec<Uuid>> {
		let result: NativeResult<Vec<Uuid>> = async {
			let ids: Vec<Uuid> = {
				let query_bind_1 = after;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("core_objects"))
						.cond_where(reclaimable_working())
						.and_where(
							Expr::col(Alias::new("id")).gt(Expr::value(query_bind_1.to_owned())),
						)
						.and_where(no_revision_references())
						.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
						.limit(16)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(ids)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn expire_previews(&self) -> Result<()> {
		let result: NativeResult<()> = async {
			for table in ["core_preview_tickets", "core_preview_sessions"] {
				crate::database::native::query(
					&Query::delete()
						.from_table(Alias::new(table))
						.and_where(Expr::cust("expires_at <= CURRENT_TIMESTAMP"))
						.to_string(PostgresQueryBuilder),
				)
				.execute(self.store.pool.in_scope(&MAINTENANCE))
				.await?;
			}
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn journal(&self, cursor: &mut Uuid) -> Result<()> {
		super::journal_query::reap(self.store, cursor).await
	}
	async fn orphans(&self, outside: &mut OutsideTx) -> Result<()> {
		let mut cursor = self.orphan_cursor.lock().await;
		let reconciliation = self
			.store
			.capabilities
			.reconcile_orphan_batch(outside, &self.store.pool, &mut cursor)
			.await;
		drop(cursor);
		let reclamation = reclaim_unreferenced_blobs(outside, self.store).await;
		reconciliation?;
		reclamation.map_err(Into::into)
	}
}

/// Every table whose rows keep a Tenant blob by its `digest`. A blob none of
/// them names is collected.
pub(crate) const BLOB_OWNERS: [&str; 12] = [
	"execution_layer_captures",
	"execution_layer_checkpoints",
	"execution_space_base_versions",
	"execution_space_base_blobs",
	"core_objects",
	"core_blob_references",
	"core_blob_uploads",
	"drive_entries",
	"drive_job_blobs",
	"drive_job_staging",
	"core_tus_uploads",
	"core_tus_upload_parts",
];

/// Blobs nothing names any more: no object, reference or upload.
fn unreferenced_blobs_query() -> reinhardt::query::SelectStatement {
	let mut query = Query::select();
	query.from(Alias::new("core_blobs"));
	for table in BLOB_OWNERS {
		query.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::value(1))
				.from(Alias::new(table))
				.and_where(
					Expr::col((Alias::new(table), Alias::new("tenant")))
						.equals((Alias::new("core_blobs"), Alias::new("tenant"))),
				)
				.and_where(
					Expr::col((Alias::new(table), Alias::new("digest")))
						.equals((Alias::new("core_blobs"), Alias::new("digest"))),
				)
				.to_owned(),
		));
	}
	query
}
/// One Tenant's unreferenced digests, for a purge that just released its objects.
pub(crate) async fn unreferenced_blobs(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	limit: u64,
) -> crate::Result<Vec<String>> {
	let (sql, values) = unreferenced_blobs_query()
		.column(Alias::new("digest"))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
		.limit(limit)
		.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?
		.into_iter()
		.map(|row| {
			row.get("digest")
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(Into::into)
		})
		.collect()
}

/// Reap only blobs whose object and reference removals already committed, or
/// whose previous durable reclamation claim was interrupted before completion.
async fn reclaim_unreferenced_blobs(outside: &mut OutsideTx, store: &Store) -> NativeResult<()> {
	let candidates: Vec<(String, String)> = crate::database::native::query_as(
		&unreferenced_blobs_query()
			.columns(["tenant", "digest"].map(Alias::new))
			.limit(16)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "digest"])
	.fetch_all(store.pool.in_scope(&MAINTENANCE))
	.await?;
	let interrupted: Vec<(String, String)> = crate::database::native::query_as(
		&Query::select()
			.columns(["tenant", "digest"].map(Alias::new))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("reclaiming_token")).is_not_null())
			.limit(16)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "digest"])
	.fetch_all(store.pool.in_scope(&MAINTENANCE))
	.await?;
	let mut seen = std::collections::BTreeSet::new();
	for (tenant, digest) in interrupted.into_iter().chain(candidates) {
		if !seen.insert((tenant.clone(), digest.clone())) {
			continue;
		}
		reclaim_blob(outside, store, &tenant, &digest).await?;
	}
	Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlobReclamation {
	Reclaimed,
	Retained,
	Busy,
}

enum BlobClaim {
	Claimed { token: Uuid, size: i64 },
	Retained,
	Busy,
}

/// Claim an unreferenced committed blob in TX 1, delete its bytes outside any
/// database transaction, and remove the catalog row and quota charge in TX 2
/// (ADR 0234).
pub(crate) async fn reclaim_blob(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	digest: &str,
) -> NativeResult<BlobReclamation> {
	let claim = store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			claim_blob_for_reclamation(tx, tenant, digest).await
		})
		.await?;
	let BlobClaim::Claimed { token, size } = claim else {
		return Ok(match claim {
			BlobClaim::Retained => BlobReclamation::Retained,
			BlobClaim::Busy => BlobReclamation::Busy,
			BlobClaim::Claimed { .. } => unreachable!(),
		});
	};
	let parsed = digest
		.parse()
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	store
		.capabilities
		.blob_store()
		.await?
		.delete(tenant, parsed)
		.await?;
	store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			finish_blob_reclamation(tx, tenant, digest, token, size).await
		})
		.await?;
	Ok(BlobReclamation::Reclaimed)
}

pub(crate) async fn claim_blob_for_reclamation(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	digest: &str,
) -> NativeResult<BlobClaim> {
	let lock = format!("core-blob:{tenant}:{digest}");
	let acquired: bool = crate::database::native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"(pg_try_advisory_xact_lock(hashtextextended(?, 0)))".into(),
				vec![Expr::value(lock).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	if !acquired {
		return Ok(BlobClaim::Busy);
	}
	// A new logical reference takes a foreign-key key-share lock on this row.
	// Lock it before checking references and persisting the durable claim token
	// so publication cannot attach a reference after deletion starts.
	let locked: Option<(i64, Option<Uuid>)> = crate::database::native::query_as(
		&Query::select()
			.columns(["size", "reclaiming_token"].map(Alias::new))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["size", "reclaiming_token"])
	.fetch_optional(&mut **tx)
	.await?;
	let Some((size, existing_token)) = locked else {
		// SKIP LOCKED also returns no row when another transaction owns it.
		let exists: Option<i64> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("size"))
				.from(Alias::new("core_blobs"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		return Ok(if exists.is_some() {
			BlobClaim::Busy
		} else {
			BlobClaim::Retained
		});
	};
	if let Some(token) = existing_token {
		return Ok(BlobClaim::Claimed { token, size });
	}
	// Use one snapshot for every owner. A handoff (for example from a
	// reservation to a part, or an upload to an object) can commit between
	// two independent reads, leaving both reads apparently empty.
	let unowned: Option<String> = crate::database::native::query_scalar(
		&unreferenced_blobs_query()
			.column("digest")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("digest").eq(digest))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if unowned.is_none() {
		return Ok(BlobClaim::Retained);
	}
	let token = Uuid::now_v7();
	crate::database::native::query(
		&Query::update()
			.table(Alias::new("core_blobs"))
			.value(Alias::new("reclaiming_token"), token)
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.and_where(Expr::col(Alias::new("reclaiming_token")).is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(BlobClaim::Claimed { token, size })
}

pub(crate) async fn finish_blob_reclamation(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	digest: &str,
	token: Uuid,
	size: i64,
) -> NativeResult<()> {
	let deleted = crate::database::native::query(
		&Query::delete()
			.from_table(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.and_where(Expr::col(Alias::new("reclaiming_token")).eq(Expr::value(token)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?
	.rows_affected();
	if deleted == 1 {
		super::capability_objects::lock_tenant_quota(tx, tenant).await?;
		crate::database::native::query(
			&Query::update()
				.table(Alias::new("core_quotas"))
				.value_expr(
					Alias::new("used_bytes"),
					Expr::col(Alias::new("used_bytes")).sub(Expr::value(size)),
				)
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}

#[async_trait]
impl ReclamationScope for Scope<'_, '_> {
	async fn load(&mut self, id: Uuid) -> Result<Record> {
		let result: NativeResult<NativeRecord> = async {
			let record: NativeRecord = {
				let query_bind_1 = id;
				crate::database::native::query_as(
					&sessions::select("core_records")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.lock(LockType::Update)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(&mut **self.tx)
				.await?
			};
			Ok(record)
		}
		.await;
		result.map(domain).map_err(Into::into)
	}
	async fn release_quota(&mut self, tenant: &str, reserved: i64) -> Result<()> {
		let result: NativeResult<()> = async {
			{
				let query_bind_1 = tenant;
				let query_bind_2 = reserved;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("core_quotas"))
						.value_expr(
							Alias::new("reserved_bytes"),
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
								"reserved_bytes",
							)))
							.sub(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							)),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
								"reserved_bytes",
							)))
							.gte(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							)),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **self.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn release_transfer_refs(&mut self, tenant: &str, id: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			crate::database::native::query(
				&Query::delete()
					.from_table(Alias::new("core_blob_references"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
					.and_where(Expr::col(Alias::new("record_id")).eq(Expr::value(id)))
					.and_where(Expr::col(Alias::new("holder_kind")).eq(Expr::value("receipt")))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **self.tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn object_kind(&mut self, id: Uuid, tenant: &str) -> Result<Option<String>> {
		let result: NativeResult<Option<String>> = async {
			let kind: Option<String> = {
				let query_bind_1 = id;
				let query_bind_2 = tenant;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("kind"))
						.from(Alias::new("core_objects"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								),
							),
						)
						.and_where(Expr::col(Alias::new("area_id")).is_null())
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **self.tx)
				.await?
			};
			Ok(kind)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn object_named(&mut self, tenant: &str, id: Uuid) -> Result<bool> {
		// The object row fences new FK references until the caller's erase.
		// Do not wait behind a publisher that may itself need this record.
		let object = || {
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("core_objects"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.to_owned()
		};
		let locked: Option<Uuid> = crate::database::native::query_scalar(
			&object()
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::SkipLocked)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.tx)
		.await?;
		if locked.is_none() {
			let existing: Option<Uuid> =
				crate::database::native::query_scalar(&object().to_string(PostgresQueryBuilder))
					.scalar_optional(&mut **self.tx)
					.await?;
			return Ok(existing.is_some());
		}
		let found: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column("object_id")
				.from("core_blob_references")
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("object_id").eq(Expr::value(id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.tx)
		.await?;
		Ok(found.is_some())
	}
	async fn working_tenant(&mut self, id: Uuid) -> Result<Option<String>> {
		let result: NativeResult<Option<String>> = async {
			let tenant: Option<String> = {
				let query_bind_1 = id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("tenant"))
						.from(Alias::new("core_objects"))
						.and_where(
							Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())),
						)
						.cond_where(reclaimable_working())
						// A hold written between the selection and this lock refuses the
						// erase instead of dropping the bytes a reference still names.
						.and_where(no_revision_references())
						.lock(LockType::Update)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **self.tx)
				.await?
			};
			Ok(tenant)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn erase(&mut self, tenant: &str, id: Uuid) -> Result<()> {
		self.store
			.capabilities
			.erase_committed(self.tx, tenant, id, false)
			.await
			.map_err(Into::into)
	}
	async fn update(&mut self, record: &mut Record) -> Result<()> {
		let mut current = native(record);
		records::update_committed(self.tx, &mut current).await?;
		record.revision = current.revision;
		Ok(())
	}
}
