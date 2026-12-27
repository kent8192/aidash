//! One short transaction per claim. No database connection crosses a Runner call.
use super::*;
use aidash_application::{
	scratch::space_base::{StagingAction, StagingClaim},
	tenancy::TenancyScope,
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use sha2::{Digest as _, Sha256};
use std::time::{Duration, Instant};

const CLAIM_TTL_SECS: i32 = 60;
const CLAIM_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn claim_id(claim: &StagingClaim) -> Result<String> {
	let key = serde_json::to_vec(&(
		&claim.tenant,
		claim.space,
		&claim.endpoint,
		claim.digest.to_string(),
	))?;
	Ok(format!("{:x}", Sha256::digest(key)))
}

fn clock_deadline(seconds: i32) -> SimpleExpr {
	SimpleExpr::CustomWithExpr(
		"clock_timestamp() + make_interval(secs => ?)".into(),
		vec![Expr::value(seconds).into()],
	)
}

fn clock_now() -> SimpleExpr {
	Expr::cust("clock_timestamp()").into()
}

async fn lock_claim_row(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: &str,
) -> Result<bool> {
	// orm-query-exception: explicit FOR UPDATE lock before evaluating post-lock clock_timestamp().
	let lock_query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("execution_staging_claims"))
		.and_where(Expr::col("id").eq(id))
		.to_owned();
	Ok(crate::database::lock_order::scalar_optional::<String>(
		tx,
		crate::database::lock_order::LockResource::ExecutionStagingClaims,
		vec![crate::database::lock_order::LockKey::Text(id.to_owned())],
		crate::database::lock_order::LockMode::Update,
		None,
		lock_query,
	)
	.await?
	.is_some())
}

pub(super) async fn apply(
	store: &Store,
	claim: &StagingClaim,
	action: StagingAction,
) -> Result<Option<Duration>> {
	apply_with(store, claim, action, CLAIM_TTL_SECS, CLAIM_LOCK_TIMEOUT).await
}

pub(super) async fn apply_with(
	store: &Store,
	claim: &StagingClaim,
	action: StagingAction,
	ttl_secs: i32,
	lock_timeout: Duration,
) -> Result<Option<Duration>> {
	let id = claim_id(claim)?;
	let scope = TenancyScope::tenant(&claim.tenant)?;
	let store = store.clone();
	let claim = claim.clone();
	let outcome = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					crate::database::authority_change::limit_locks(&mut **tx, lock_timeout).await?;
					let until_row = match action {
						StagingAction::Take => {
							let source = Query::select()
								.expr(Expr::value(id.clone()))
								.expr(Expr::value(claim.tenant.clone()))
								.expr(Expr::value(claim.space))
								.expr(Expr::value(claim.owner))
								.expr(clock_deadline(ttl_secs))
								.to_owned();
							// orm-query-exception: atomic insert-if-absent with post-lock clock_timestamp() and RETURNING.
							let (insert_sql, insert_values) = Query::insert()
								.into_table(Alias::new("execution_staging_claims"))
								.columns(
									["id", "tenant", "scratch_space_id", "owner", "until"]
										.map(Alias::new),
								)
								.from_subquery(source)
								.on_conflict(
									OnConflict::column(Alias::new("id")).do_nothing().to_owned(),
								)
								.returning([Alias::new("until")])
								.build(PostgresQueryBuilder);
							if let Some(row) = crate::database::native::Executor::optional(
								&mut **tx,
								&insert_sql,
								convert_values(insert_values),
							)
							.await?
							{
								Some(row)
							} else if lock_claim_row(&mut **tx, &id).await? {
								// Lock acquired explicitly first so PostgreSQL evaluates
								// `clock_timestamp()` strictly after waiting for any concurrent
								// `FOR UPDATE` holder (even one that commits without updating).
								// orm-query-exception: takeover evaluates clock_timestamp() after acquiring the row lock and returns the new expiry.
								let (take_sql, take_values) = Query::update()
									.table(Alias::new("execution_staging_claims"))
									.value(Alias::new("owner"), claim.owner)
									.value_expr(Alias::new("until"), clock_deadline(ttl_secs))
									.and_where(Expr::col("id").eq(id.clone()))
									.and_where(Expr::col("until").lte(clock_now()))
									.returning([Alias::new("until")])
									.build(PostgresQueryBuilder);
								crate::database::native::Executor::optional(
									&mut **tx,
									&take_sql,
									convert_values(take_values),
								)
								.await?
							} else {
								// The conflicting row was released between ON CONFLICT and locking.
								let retry_source = Query::select()
									.expr(Expr::value(id.clone()))
									.expr(Expr::value(claim.tenant.clone()))
									.expr(Expr::value(claim.space))
									.expr(Expr::value(claim.owner))
									.expr(clock_deadline(ttl_secs))
									.to_owned();
								// orm-query-exception: atomic insert-if-absent retry after concurrent release.
								let (retry_sql, retry_values) = Query::insert()
									.into_table(Alias::new("execution_staging_claims"))
									.columns(
										["id", "tenant", "scratch_space_id", "owner", "until"]
											.map(Alias::new),
									)
									.from_subquery(retry_source)
									.on_conflict(
										OnConflict::column(Alias::new("id"))
											.do_nothing()
											.to_owned(),
									)
									.returning([Alias::new("until")])
									.build(PostgresQueryBuilder);
								crate::database::native::Executor::optional(
									&mut **tx,
									&retry_sql,
									convert_values(retry_values),
								)
								.await?
							}
						}
						StagingAction::Renew => {
							if !lock_claim_row(&mut **tx, &id).await? {
								return Ok(None);
							}
							// Lock acquired explicitly first so PostgreSQL evaluates both
							// the expiry fence and new deadline strictly after lock wait.
							// orm-query-exception: renew evaluates post-lock wall-clock clock_timestamp() for both fence and deadline and returns expiry.
							let (sql, values) = Query::update()
								.table(Alias::new("execution_staging_claims"))
								.value_expr(Alias::new("until"), clock_deadline(ttl_secs))
								.and_where(Expr::col("id").eq(id.clone()))
								.and_where(Expr::col("owner").eq(Expr::value(claim.owner)))
								.and_where(Expr::col("until").gt(clock_now()))
								.returning([Alias::new("until")])
								.build(PostgresQueryBuilder);
							crate::database::native::Executor::optional(
								&mut **tx,
								&sql,
								convert_values(values),
							)
							.await?
						}
						StagingAction::Release => {
							// orm-query-exception: conditional delete fenced by owner with affected row count.
							let (sql, values) = Query::delete()
								.from_table(Alias::new("execution_staging_claims"))
								.and_where(Expr::col("id").eq(id.clone()))
								.and_where(Expr::col("owner").eq(Expr::value(claim.owner)))
								.build(PostgresQueryBuilder);
							let removed = tx
								.execute(&sql, convert_values(values))
								.await?
								.rows_affected == 1;
							return Ok(removed.then(|| (Duration::ZERO, Instant::now())));
						}
					};
					let Some(row) = until_row else {
						return Ok(None);
					};
					let until: DateTime<Utc> = row.try_get("until")?;
					// Capture monotonic time BEFORE querying PostgreSQL's wall clock so
					// both clock-query round-trip latency and commit latency are
					// subtracted from the returned conservative lower bound.
					let measured_at = Instant::now();
					let clock_sql = Query::select()
						.expr(clock_now())
						.to_string(PostgresQueryBuilder);
					let db_now: DateTime<Utc> = crate::database::native::query_scalar(&clock_sql)
						.scalar_one(&mut **tx)
						.await?;
					let remaining = (until - db_now).to_std().unwrap_or(Duration::ZERO);
					Ok(Some((remaining, measured_at)))
				})
				.await
		})
	})
	.await
	.map_err(|_| Error::Conflict("node is draining".into()))?
	.value;
	match outcome {
		Ok(Some((remaining, measured_at))) => {
			if matches!(action, StagingAction::Release) {
				Ok(Some(Duration::ZERO))
			} else {
				Ok(remaining
					.checked_sub(measured_at.elapsed())
					.filter(|left| !left.is_zero()))
			}
		}
		Ok(None) => Ok(None),
		Err(error) if error.has_database_code("55P03") => Ok(None),
		Err(error) => Err(error),
	}
}
