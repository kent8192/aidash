//! Short-lived provider request capture for the last accepted inference.
use crate::{Result, database::native, store::RunStore};
use aidash_domain::{memory::closing::WireRequest, provider::progress::InferenceAttemptId};
use chrono::{Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

const TABLE: &str = "memory_closing_prefixes";

async fn opted_in(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(("task_executions", "id"))
			.from(Alias::new("task_executions"))
			.inner_join(
				Alias::new("authorization_execution"),
				Expr::col(("authorization_execution", "run_id")).equals(("task_executions", "id")),
			)
			.inner_join(
				Alias::new("memory_learning_enrollments"),
				Condition::all()
					.add(
						Expr::col(("memory_learning_enrollments", "tenant"))
							.equals(("task_executions", "tenant")),
					)
					.add(
						Expr::col(("memory_learning_enrollments", "node"))
							.equals(("task_executions", "node")),
					)
					.add(
						Expr::col(("memory_learning_enrollments", "requester"))
							.equals(("authorization_execution", "root_subject")),
					),
			)
			.inner_join(
				Alias::new("duties"),
				Expr::col(("duties", "id")).equals(("memory_learning_enrollments", "duty_id")),
			)
			.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
			.and_where(Expr::col(("memory_learning_enrollments", "selection")).is_not_null())
			.and_where(Expr::col(("memory_learning_enrollments", "payer")).is_not_null())
			.and_where(Expr::col(("duties", "halt")).is_null())
			.limit(1)
			.lock(reinhardt::query::LockType::Share)
			.lock_tables([Alias::new("memory_learning_enrollments")])
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.is_some())
}

pub(crate) async fn enabled(store: &RunStore, run: Uuid) -> Result<bool> {
	let mut tx = store.store.pool.begin(&store.scope).await?;
	let enabled = opted_in(&mut *tx, run).await?;
	tx.commit().await?;
	Ok(enabled)
}

pub(crate) async fn retain(
	store: &RunStore,
	run: Uuid,
	attempt: InferenceAttemptId,
	request: WireRequest,
) -> Result<()> {
	let mut tx = store.store.pool.begin(&store.scope).await?;
	if !opted_in(&mut *tx, run).await? {
		return Ok(());
	}
	let Some(latest) = native::query(
		&Query::select()
			.columns(["id", "tenant", "first_seq"].map(Alias::new))
			.from(Alias::new("inference_attempts"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("outcome").eq("accepted"))
			.order_by(Alias::new("first_seq"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	else {
		return Ok(());
	};
	if latest.try_get::<Uuid>("id")? != attempt.0 {
		return Ok(());
	}
	let sequence: i64 = latest.try_get("first_seq")?;
	let tenant: String = latest.try_get("tenant")?;
	let request = serde_json::to_value(request)?;
	let expires = Utc::now() + Duration::minutes(15);
	native::query(
		&Query::insert()
			.into_table(Alias::new(TABLE))
			.columns(
				[
					"run_id",
					"tenant",
					"attempt_id",
					"attempt_sequence",
					"request",
					"expires_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				run.into(),
				tenant.into(),
				attempt.0.into(),
				sequence.into(),
				request.clone().into(),
				expires.into(),
			])
			.on_conflict(
				OnConflict::column(Alias::new("run_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	native::query(
		&Query::update()
			.table(Alias::new(TABLE))
			.value(Alias::new("attempt_id"), attempt.0)
			.value(Alias::new("attempt_sequence"), sequence)
			.value(Alias::new("request"), request)
			.value(Alias::new("expires_at"), expires)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("attempt_sequence").lt(sequence))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	tx.commit().await
}

pub(crate) async fn load(
	lease: &mut super::access::Lease<'_>,
	run: Uuid,
) -> Result<Option<WireRequest>> {
	let latest = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("inference_attempts"))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("outcome").eq("accepted"))
		.order_by(Alias::new("first_seq"), Order::Desc)
		.limit(1)
		.to_owned();
	native::query_scalar(
		&Query::select()
			.column(Alias::new("request"))
			.from(Alias::new(TABLE))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("attempt_id").in_subquery(latest))
			.and_where(Expr::col("expires_at").gt(Expr::value(Utc::now())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await
}

pub(crate) async fn discard(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
	native::query(
		&Query::delete()
			.from_table(Alias::new(TABLE))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

pub(crate) async fn discard_enrollment(
	access: &mut crate::authorization::access::Access,
	node: &aidash_domain::nodes::NodeName,
) -> Result<()> {
	let runs = Query::select()
		.column(("task_executions", "id"))
		.from(Alias::new("task_executions"))
		.inner_join(
			Alias::new("authorization_execution"),
			Expr::col(("authorization_execution", "run_id")).equals(("task_executions", "id")),
		)
		.and_where(Expr::col(("task_executions", "node")).eq(node.as_str()))
		.and_where(Expr::col(("task_executions", "tenant")).eq(access.identity.tenant.as_str()))
		.and_where(
			Expr::col(("authorization_execution", "root_subject"))
				.eq(access.identity.subject.as_str()),
		)
		.to_owned();
	native::query(
		&Query::delete()
			.from_table(Alias::new(TABLE))
			.and_where(Expr::col("run_id").in_subquery(runs))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *access.tx)
	.await?;
	Ok(())
}

pub(crate) async fn prune(store: &crate::store::Store) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
	let expired = Query::select()
		.column(Alias::new("run_id"))
		.from(Alias::new(TABLE))
		.and_where(Expr::col("expires_at").lte(Expr::value(Utc::now())))
		.order_by(Alias::new("expires_at"), Order::Asc)
		.limit(128)
		.to_owned();
	native::query(
		&Query::delete()
			.from_table(Alias::new(TABLE))
			.and_where(Expr::col("run_id").in_subquery(expired))
			.and_where(Expr::col("expires_at").lte(Expr::value(Utc::now())))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.in_scope(&scope))
	.await?;
	Ok(())
}
