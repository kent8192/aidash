//! One short transaction per claim. No database connection crosses a Runner call.
use super::*;
use crate::apps::execution::models::task_pods::StagingClaim as Record;
use aidash_application::{
	scratch::space_base::{StagingAction, StagingClaim},
	tenancy::TenancyScope,
};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use sha2::{Digest as _, Sha256};

pub(super) async fn apply(
	store: &Store,
	claim: &StagingClaim,
	action: StagingAction,
) -> Result<bool> {
	let key = serde_json::to_vec(&(
		&claim.tenant,
		claim.space,
		&claim.endpoint,
		claim.digest.to_string(),
	))?;
	let id = format!("{:x}", Sha256::digest(key));
	let table = Alias::new(Record::table_name());
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(&claim.tenant)?)
		.await?;
	let (sql, values) = match action {
		StagingAction::Take => {
			// orm-query-exception: atomically replace only a lapsed claim with ON CONFLICT.
			let source = Query::select()
				.expr(Expr::value(id))
				.expr(Expr::value(claim.tenant.clone()))
				.expr(Expr::value(claim.space))
				.expr(Expr::value(claim.owner))
				.expr(crate::database::lease_deadline(60))
				.to_owned();
			Query::insert()
				.into_table(table.clone())
				.columns(["id", "tenant", "scratch_space_id", "owner", "until"].map(Alias::new))
				.from_subquery(source)
				.on_conflict(
					OnConflict::column(Alias::new("id"))
						.update_columns(["owner", "until"].map(Alias::new))
						.action_and_where(
							Expr::col((table, Alias::new("until"))).lte(Expr::current_timestamp()),
						)
						.to_owned(),
				)
				.build(PostgresQueryBuilder)
		}
		// orm-query-exception: use the database clock for both the fence and deadline.
		StagingAction::Renew => Query::update()
			.table(table)
			.value_expr(Alias::new("until"), crate::database::lease_deadline(60))
			.and_where(Expr::col("id").eq(id))
			.and_where(Expr::col("owner").eq(Expr::value(claim.owner)))
			.and_where(Expr::col("until").gt(Expr::current_timestamp()))
			.build(PostgresQueryBuilder),
		// orm-query-exception: conditional delete fenced by owner with affected row count.
		StagingAction::Release => Query::delete()
			.from_table(table)
			.and_where(Expr::col("id").eq(id))
			.and_where(Expr::col("owner").eq(Expr::value(claim.owner)))
			.build(PostgresQueryBuilder),
	};
	let changed = tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1;
	tx.commit().await?;
	Ok(changed)
}
