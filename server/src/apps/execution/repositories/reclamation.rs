//! Native maintenance transactions retain every object and quota ownership predicate.
use super::capability_records::{domain, native};
use crate::apps::execution::capabilities::services::{
	records::{self, Record as NativeRecord},
	sessions,
};
use crate::{
	Result as NativeResult,
	database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
	store::Store,
};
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
	Alias, Condition, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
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
	orphan_cursor: tokio::sync::Mutex<Option<Uuid>>,
	/// Unlocked keyset cursor over `(tenant, digest)` so stuck/busy blobs never starve later rows.
	blob_cursor: tokio::sync::Mutex<Option<(String, String)>>,
}
impl<'a> Repository<'a> {
	pub(crate) fn new(store: &'a Store) -> Self {
		Self {
			store,
			orphan_cursor: tokio::sync::Mutex::new(None),
			blob_cursor: tokio::sync::Mutex::new(None),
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
	) -> Result<()> {
		self.store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				let mut scope = Scope {
					store: self.store,
					tx,
				};
				finish_reference_release_in(&mut scope, id, pending)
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
	async fn retained(
		&self,
		outside: &mut aidash_application::OutsideTx,
		after: Uuid,
	) -> Result<Vec<Uuid>> {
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
            .limit(8).to_string(PostgresQueryBuilder)).scalar_all(self.store.pool.in_scope_with(outside, &MAINTENANCE)).await?
		};
        Ok(ids)
    }.await;
		result.map_err(Into::into)
	}
	async fn working(
		&self,
		outside: &mut aidash_application::OutsideTx,
		after: Uuid,
	) -> Result<Vec<Uuid>> {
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
				.scalar_all(self.store.pool.in_scope_with(outside, &MAINTENANCE))
				.await?
			};
			Ok(ids)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn expire_previews(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		let result: NativeResult<()> = async {
			for table in ["core_preview_tickets", "core_preview_sessions"] {
				crate::database::native::query(
					&Query::delete()
						.from_table(Alias::new(table))
						.and_where(Expr::cust("expires_at <= CURRENT_TIMESTAMP"))
						.to_string(PostgresQueryBuilder),
				)
				.execute(self.store.pool.in_scope_with(outside, &MAINTENANCE))
				.await?;
			}
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn journal(&self, outside: &mut OutsideTx, cursor: &mut Uuid) -> Result<()> {
		super::journal_query::reap(self.store, outside, cursor).await
	}
	async fn orphans(&self, outside: &mut OutsideTx) -> Result<()> {
		let mut cursor = self.orphan_cursor.lock().await;
		let reconciliation = self
			.store
			.capabilities
			.reap_transfers(
				outside,
				&self.store.pool,
				*cursor,
				std::time::Duration::from_secs(10),
			)
			.await;
		if let Ok(next) = reconciliation {
			*cursor = next;
		}
		drop(cursor);
		let mut blob_cursor = self.blob_cursor.lock().await;
		let reclamation = reclaim_unreferenced_blobs(outside, self.store, &mut blob_cursor).await;
		drop(blob_cursor);
		reconciliation.map_err(aidash_application::Error::from)?;
		reclamation.map_err(Into::into)
	}
}

/// Every table and column whose rows keep a Tenant blob by its digest. A blob
/// none of them names is collected.
pub(crate) const BLOB_OWNERS: [(&str, &str); 14] = [
	("execution_layer_captures", "digest"),
	("execution_layer_checkpoints", "digest"),
	("execution_space_base_versions", "digest"),
	("execution_space_base_blobs", "digest"),
	("core_objects", "digest"),
	("core_blob_references", "digest"),
	("core_blob_uploads", "digest"),
	("drive_entries", "digest"),
	("drive_job_blobs", "digest"),
	("drive_job_staging", "digest"),
	("core_tus_uploads", "digest"),
	("core_tus_upload_parts", "digest"),
	("run_context_journals", "archive_digest"),
	("script_tool_dependencies", "digest"),
];

/// Blobs nothing names any more: no object, reference or upload.
pub(crate) fn unreferenced_blobs_query() -> reinhardt::query::SelectStatement {
	let mut query = Query::select();
	query.from(Alias::new("core_blobs"));
	for (table, digest) in BLOB_OWNERS {
		query.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::value(1))
				.from(Alias::new(table))
				.and_where(
					Expr::col((Alias::new(table), Alias::new("tenant")))
						.equals((Alias::new("core_blobs"), Alias::new("tenant"))),
				)
				.and_where(
					Expr::col((Alias::new(table), Alias::new(digest)))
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

const BLOB_RECLAIM_BATCH: u64 = 16;

/// Unlocked, keyset-paginated discovery query for unreferenced blobs so busy
/// rows at the front never starve later blobs.
fn unreferenced_blobs_page_query(
	after: Option<(&str, &str)>,
	limit: u64,
) -> reinhardt::query::SelectStatement {
	let mut query = unreferenced_blobs_query();
	query
		.columns(["tenant", "digest"].map(Alias::new))
		.order_by(Alias::new("tenant"), reinhardt::query::Order::Asc)
		.order_by(Alias::new("digest"), reinhardt::query::Order::Asc)
		.limit(limit);
	if let Some((tenant, digest)) = after {
		query.cond_where(
			Condition::any()
				.add(Expr::col(Alias::new("tenant")).gt(Expr::value(tenant.to_owned())))
				.add(
					Condition::all()
						.add(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.to_owned())))
						.add(Expr::col(Alias::new("digest")).gt(Expr::value(digest.to_owned()))),
				),
		);
	}
	query
}

/// Reap only blobs whose object and reference removals already committed.
/// Each blob's bytes are deleted outside any transaction behind a deleting
/// marker (ADR 0255 §1a); markers a stopped collector left are finished here.
async fn reclaim_unreferenced_blobs(
	outside: &mut OutsideTx,
	store: &Store,
	cursor: &mut Option<(String, String)>,
) -> NativeResult<()> {
	use super::blob_fencing::deletion;
	let after = cursor
		.as_ref()
		.map(|(tenant, digest)| (tenant.as_str(), digest.as_str()));
	let candidates: Vec<(String, String)> = crate::database::native::query_as(
		&unreferenced_blobs_page_query(after, BLOB_RECLAIM_BATCH).to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "digest"])
	.fetch_all(store.pool.in_scope_with(outside, &MAINTENANCE))
	.await?;
	*cursor = (candidates.len() == BLOB_RECLAIM_BATCH as usize)
		.then(|| candidates.last().cloned())
		.flatten();
	let blobs = store.capabilities.blob_store().await?;
	for (tenant, digest) in candidates {
		let collection = store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				deletion::mark_unreferenced(tx, &tenant, &digest).await
			})
			.await?;
		if let deletion::Collection::Marked(marked) = collection
			&& let Err(error) = deletion::finish_isolated(&store.pool, blobs.clone(), marked).await
		{
			tracing::warn!(%error, %tenant, %digest, "blob deletion pending reconciliation");
		}
	}
	deletion::reconcile(outside, &store.pool, blobs, deletion::RECONCILE_AFTER, 16).await?;
	Ok(())
}

#[async_trait]
impl ReclamationScope for Scope<'_, '_> {
	async fn load(&mut self, id: Uuid) -> Result<Record> {
		let result: NativeResult<NativeRecord> = async {
			let record: NativeRecord = {
				let query_bind_1 = id;
				lock_order::queries::query_one_as(
					&mut *self.tx,
					LockResource::CoreRecords,
					vec![LockKey::Uuid(query_bind_1)],
					LockMode::Update,
					None,
					sessions::select("core_records")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_owned(),
				)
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
			// orm-query-exception: `lock_order` adds the row lock to this query
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("core_objects"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.to_owned()
		};
		let locked: Option<Uuid> = lock_order::scalar_optional(
			&mut **self.tx,
			LockResource::CoreObjects,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			Some(NonBlocking::SkipLocked),
			object(),
		)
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
				lock_order::scalar_optional(
					&mut *self.tx,
					LockResource::CoreObjects,
					vec![LockKey::Uuid(query_bind_1)],
					LockMode::Update,
					None,
					Query::select()
						.column(Alias::new("tenant"))
						.from(Alias::new("core_objects"))
						.and_where(
							Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())),
						)
						.cond_where(reclaimable_working())
						// A hold written between the selection and this lock refuses the
						// erase instead of dropping the bytes a reference still names.
						.and_where(no_revision_references())
						.to_owned(),
				)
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
#[cfg(test)]
#[path = "reclamation/tests.rs"]
mod tests;
