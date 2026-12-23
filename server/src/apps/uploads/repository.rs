//! Tenant-scoped upload rows. Every read names the Tenant and the person who
//! started the upload, so one person never sees another's upload.
use crate::{
	Result,
	apps::execution::repositories::capability_objects::transfer,
	database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{QueryRow, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SelectStatement, SimpleExpr, Value,
};
use serde::{Deserialize, de::DeserializeOwned};
use uuid::Uuid;

pub(super) const UPLOADS: &str = "core_tus_uploads";
pub(super) const PARTS: &str = "core_tus_upload_parts";

pub(super) fn col(name: &str) -> Expr {
	Expr::col(Alias::new(name))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct Row {
	pub id: Uuid,
	pub owner: String,
	pub length: i64,
	pub received: i64,
	pub filename: String,
	pub media_type: String,
	pub sha256: String,
	pub digest: Option<String>,
	pub claim: Option<String>,
	pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct Part {
	pub offset: i64,
	pub size: i64,
	pub digest: String,
}

pub(super) async fn rows<T: DeserializeOwned>(
	tx: &mut dyn TransactionExecutor,
	query: &SelectStatement,
) -> Result<Vec<T>> {
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| serde_json::from_value(QueryRow::from_backend_row(row).data).map_err(Into::into))
		.collect()
}

pub(super) async fn insert<const N: usize>(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	columns: [&str; N],
	values: [Value; N],
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new(table))
		.columns(columns.map(Alias::new))
		.values_panic(values)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// The person's upload, locked against a concurrent request for it. `None`
/// also when another transaction holds it: nobody waits behind an assembly.
pub(super) async fn locked(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	owner: &str,
	id: Uuid,
) -> Result<Option<Row>> {
	let query = Query::select()
		.expr(Expr::cust("*"))
		.from(Alias::new(UPLOADS))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("owner").eq(Expr::value(owner)))
		.and_where(col("id").eq(Expr::value(id)))
		.to_owned();
	lock_order::queries::query_optional_model(
		tx,
		LockResource::CoreTusUploads,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		query,
	)
	.await
}

/// An upload locked for assembly admission or publication. `None` when it is gone or another transaction holds it.
pub(super) async fn assembling(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<Row>> {
	let query = Query::select()
		.expr(Expr::cust("*"))
		.from(Alias::new(UPLOADS))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("id").eq(Expr::value(id)))
		.to_owned();
	lock_order::queries::query_optional_model(
		tx,
		LockResource::CoreTusUploads,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		query,
	)
	.await
}

/// An upload as it is now, without a lock; with `owner`, only that person's.
pub(super) async fn peek(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	owner: Option<&str>,
	id: Uuid,
) -> Result<Option<Row>> {
	let mut query = Query::select();
	query
		.expr(Expr::cust("*"))
		.from(Alias::new(UPLOADS))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("id").eq(Expr::value(id)));
	if let Some(owner) = owner {
		query.and_where(col("owner").eq(Expr::value(owner)));
	}
	Ok(rows::<Row>(tx, &query).await?.pop())
}

/// The upload row serializes admission. Check after taking that row so
/// another replica's committed reservation cannot be missed.
pub(super) async fn transferring(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<bool> {
	let query = Query::select()
		.column("id")
		.from("core_blob_uploads")
		.and_where(col("tenant").eq(tenant))
		.and_where(col("tus_id").eq(Expr::value(id)))
		.and_where(transfer::active())
		.limit(1)
		.to_owned();
	Ok(!rows::<serde_json::Value>(tx, &query).await?.is_empty())
}

pub(super) fn idle() -> SimpleExpr {
	Expr::not_exists(
		Query::select()
			.expr(Expr::value(1))
			.from("core_blob_uploads")
			.and_where(col("tus_id").equals((UPLOADS, "id")))
			.and_where(Expr::col(("core_blob_uploads", "tenant")).equals((UPLOADS, "tenant")))
			.and_where(transfer::active())
			.to_owned(),
	)
	.into()
}

/// Takes the Tenant's assembly turn until the transaction ends, without
/// waiting: `false` while another assembly of the Tenant holds it.
pub(super) async fn assembly_turn(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<bool> {
	let key = format!("core-upload-assembly:{tenant}");
	if !lock_order::try_advisory_xact(
		tx,
		LockResource::AdvisoryUpload,
		LockKey::Text(tenant.to_owned()),
		vec![SimpleExpr::CustomWithExpr(
			"hashtextextended(?, 0)".into(),
			vec![Expr::value(key).into()],
		)],
	)
	.await?
	{
		return Ok(false);
	}
	// A committed lease retains the turn after the admission lock drops.
	let active = Query::select()
		.column("id")
		.from("core_blob_uploads")
		.and_where(col("tenant").eq(tenant))
		.and_where(col("assembling").eq(true))
		.and_where(transfer::active())
		.limit(1)
		.to_owned();
	Ok(rows::<serde_json::Value>(tx, &active).await?.is_empty())
}

pub(super) async fn parts(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	upload: Uuid,
) -> Result<Vec<Part>> {
	let query = Query::select()
		.columns([
			Alias::new("offset"),
			Alias::new("size"),
			Alias::new("digest"),
		])
		.from(Alias::new(PARTS))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("upload_id").eq(Expr::value(upload)))
		.order_by(Alias::new("offset"), Order::Asc)
		.to_owned();
	rows(tx, &query).await
}

pub(super) async fn update(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	values: impl IntoIterator<Item = (&'static str, SimpleExpr)>,
) -> Result<()> {
	let mut query = Query::update();
	query
		.table(Alias::new(UPLOADS))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("id").eq(Expr::value(id)));
	for (key, value) in values {
		query.value_expr(Alias::new(key), value);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Err(transfer::busy());
	}
	Ok(())
}

pub(super) async fn delete(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	tenant: &str,
	condition: SimpleExpr,
) -> Result<()> {
	let (sql, values) = Query::delete()
		.from_table(Alias::new(table))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(condition)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Of this upload's part digests, those that nothing but this upload's own
/// parts names: the blobs collection frees once the parts go.
pub(super) async fn freed_by_parts(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	upload: Uuid,
) -> Result<Vec<Part>> {
	let part = |column: &str| Expr::col((Alias::new(PARTS), Alias::new(column)));
	let mut query = Query::select();
	query
		.columns([
			(Alias::new(PARTS), Alias::new("offset")),
			(Alias::new(PARTS), Alias::new("size")),
			(Alias::new(PARTS), Alias::new("digest")),
		])
		.from(Alias::new(PARTS))
		.and_where(part("tenant").eq(Expr::value(tenant)))
		.and_where(part("upload_id").eq(Expr::value(upload)));
	for (table, digest) in crate::apps::execution::repositories::reclamation::BLOB_OWNERS {
		let mut owner = Query::select();
		owner
			.expr(Expr::value(1))
			.from_as(Alias::new(table), Alias::new("owner"))
			.and_where(
				Expr::col((Alias::new("owner"), Alias::new("tenant")))
					.equals((Alias::new(PARTS), Alias::new("tenant"))),
			)
			.and_where(
				Expr::col((Alias::new("owner"), Alias::new(digest)))
					.equals((Alias::new(PARTS), Alias::new("digest"))),
			);
		if table == PARTS {
			owner.and_where(
				Expr::col((Alias::new("owner"), Alias::new("upload_id"))).ne(Expr::value(upload)),
			);
		}
		query.and_where(Expr::not_exists(owner));
	}
	rows(tx, &query).await
}

/// Whether the Tenant already stores a blob with this digest.
pub(super) async fn blob_exists(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
) -> Result<bool> {
	let query = Query::select()
		.column(Alias::new("digest"))
		.from(Alias::new("core_blobs"))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("digest").eq(Expr::value(digest)))
		.to_owned();
	Ok(!rows::<serde_json::Value>(tx, &query).await?.is_empty())
}

/// Independent collectors cannot see the other Cell's objects. Retain one
/// shared reference per digest in each catalog, regardless of upload count.
pub(super) async fn retain_shared(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table("core_blob_references")
		.columns(["id", "tenant", "digest", "holder_kind", "holder_id"])
		.values_panic([
			Value::from(Uuid::new_v4()),
			tenant.to_owned().into(),
			digest.to_owned().into(),
			"cell_attachment".into(),
			"shared".into(),
		])
		.on_conflict(
			reinhardt::query::OnConflict::columns(["tenant", "digest", "holder_kind", "holder_id"])
				.do_nothing(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}
