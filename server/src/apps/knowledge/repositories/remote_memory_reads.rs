//! Remote semantic entry receipt invalidation and document-based grant visibility checks.
use crate::{Error, Result, authorization::access::Access, database::native};
use aidash_domain::semantic::{Failure, remote::Binding};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use uuid::Uuid;

/// Entry-only retrievals have no native Unit membership. The exact read pair
/// proves which journal cache derived its quotation from this source Entry.
pub(crate) async fn erase_entry_receipts_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	entry: Uuid,
) -> Result<()> {
	let pairs = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("semantic_remote_reads"))
		.and_where(
			Expr::col((Alias::new("semantic_remote_reads"), Alias::new("tenant")))
				.eq(Expr::value(tenant)),
		)
		.and_where(
			Expr::col((Alias::new("semantic_remote_reads"), Alias::new("entry_id")))
				.eq(Expr::value(entry)),
		)
		.and_where(
			Expr::col((Alias::new("semantic_remote_reads"), Alias::new("grant_id"))).eq(Expr::col(
				(
					Alias::new("semantic_remote_operations"),
					Alias::new("grant_id"),
				),
			)),
		)
		.and_where(
			Expr::col((
				Alias::new("semantic_remote_reads"),
				Alias::new("admission_id"),
			))
			.eq(Expr::col((
				Alias::new("semantic_remote_operations"),
				Alias::new("admission_id"),
			))),
		)
		.to_owned();
	invalidate_receipts_in(tx, tenant, Expr::exists(pairs).into()).await
}

/// One source-invalidation transition. Locks serialize reply persistence, and
/// exact operation/admission/digest membership erases only derived local copies.
async fn invalidate_receipts_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	affected: SimpleExpr,
) -> Result<()> {
	let scope = Expr::col("tenant")
		.eq(Expr::value(tenant))
		.and(affected.clone());
	let (sql, values) = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("semantic_remote_operations"))
		.and_where(scope.clone())
		.order_by(Alias::new("id"), Order::Asc)
		.lock(LockType::Update)
		.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values)).await?;
	let c = |t: &str, f: &str| Expr::col((Alias::new(t), Alias::new(f)));
	let journals = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("semantic_remote_operations"))
		.and_where(scope.clone())
		.and_where(
			c("semantic_remote_operations", "id").eq(c("semantic_remote_receipts", "operation_id")),
		)
		.and_where(
			c("semantic_remote_operations", "admission_id")
				.eq(c("semantic_remote_receipts", "run_id")),
		)
		.and_where(
			c("semantic_remote_operations", "digest").eq(c("semantic_remote_receipts", "digest")),
		)
		.to_owned();
	let (sql, values) = Query::delete()
		.from_table(Alias::new("semantic_remote_receipts"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::exists(journals))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	let (sql, values) = Query::update()
		.table(Alias::new("semantic_remote_operations"))
		.value(Alias::new("receipt"), None::<serde_json::Value>)
		.value(Alias::new("state"), "INVALIDATED")
		.value(Alias::new("error"), "invalidated")
		.value_expr(Alias::new("fence"), Expr::col("fence").add(1_i64))
		.value(Alias::new("attempt_id"), None::<Uuid>)
		.value(
			Alias::new("lease_until"),
			None::<chrono::DateTime<chrono::Utc>>,
		)
		.value(
			Alias::new("next_attempt"),
			None::<chrono::DateTime<chrono::Utc>>,
		)
		.and_where(scope)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(crate) async fn visible(access: &mut Access, grant: Uuid) -> Result<()> {
	let Some(_visit) = access.authority_read_visit("native-memory-grant", grant) else {
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	};
	let semantic: Option<serde_json::Value> = native::query_scalar(
		&crate::database::gateway_locks::select(
			&mut access.tx,
			Query::select()
				.column(Alias::new("semantic"))
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col("id").eq(Expr::value(grant)))
				.to_owned(),
			LockType::Share,
			"public.aidash_lock_remote_grant(?)",
			vec![Expr::value(grant).into()],
		)
		.await?
		.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let semantic: Binding = serde_json::from_value(semantic.ok_or(Error::Forbidden)?)?;
	if !crate::apps::knowledge::services::memory_lookup::visible(
		access,
		super::memory_lookup::Reader::Grant(grant),
		semantic.native().map(|b| b.write_bank()),
	)
	.await?
	{
		return Err(Error::RemoteSemantic(Failure::Authority));
	}
	let home = access.node_id.clone();
	let mut lease = super::access::Lease::Inherited(access);
	let Some(binding) = semantic.native() else {
		return Ok(());
	};
	if crate::apps::knowledge::services::remote_memory::bind(
		&home,
		&mut lease,
		binding.participant.bank.thread,
		&binding.selection,
		binding.generation.as_ref(),
	)
	.await? != *binding
	{
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	}
	Ok(())
}
