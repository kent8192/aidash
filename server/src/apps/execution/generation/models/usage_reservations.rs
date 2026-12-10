//! Record reported tokens and admit embedding calls within their call allowance.
use super::{GenerationBudget, GenerationEmbeddingUsage, GenerationUsage};
use crate::apps::registry::models::Definition;
use crate::registry::EntityRef;
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

impl GenerationBudget {
	pub(crate) async fn record_tokens(
		tx: &mut dyn TransactionExecutor,
		request: Uuid,
		tokens: i64,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(
				Alias::new("used_tokens"),
				Expr::col("used_tokens").add(Expr::value(tokens)),
			)
			.and_where(Expr::col("request_id").eq(Expr::value(request)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	pub(crate) async fn charge_embedding(
		tx: &mut dyn TransactionExecutor,
		request: Uuid,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(
				Alias::new("embedding_calls"),
				Expr::col("embedding_calls").add(Expr::value(1_i64)),
			)
			.and_where(Expr::col("request_id").eq(Expr::value(request)))
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col("embedding_calls"))
					.lt(Expr::col("embedding_call_limit")),
			)
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Invalid(
				"generated embedding call budget exhausted".into(),
			));
		}
		Ok(())
	}
}

impl GenerationUsage {
	pub(crate) async fn record(
		tx: &mut dyn TransactionExecutor,
		request: Uuid,
		attempt: Uuid,
		run: Uuid,
		reported: Option<i64>,
	) -> Result<()> {
		let tenant =
			crate::database::scope::parent_tenant(tx, "task_executions", "id", run).await?;
		let record = Self::build()
			.tenant(tenant)
			.request_id(request)
			.attempt_id(attempt)
			.run(run)
			.reported_tokens(reported)
			.finish();
		Self::objects()
			.insert_with_executor(tx, &record)
			.await
			.map_err(FrameworkError::from)?;
		if let Some(tokens) = reported {
			GenerationBudget::record_tokens(tx, request, tokens).await?;
		}
		Ok(())
	}
}

pub(crate) struct EmbeddingAttempt<'a> {
	pub id: uuid::Uuid,
	pub thread: uuid::Uuid,
	pub run: Option<uuid::Uuid>,
	pub entry: Option<uuid::Uuid>,
	pub purpose: &'a str,
	pub provider: &'a EntityRef,
	pub request_bytes: i64,
}

impl GenerationEmbeddingUsage {
	pub(crate) async fn reserve(
		tx: &mut dyn TransactionExecutor,
		request: Uuid,
		attempt: &EmbeddingAttempt<'_>,
	) -> Result<()> {
		Definition::read_in(tx, &attempt.provider.id, &attempt.provider.version).await?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(
				[
					"request_id",
					"attempt_id",
					"thread_id",
					"run_id",
					"entry_id",
					"purpose",
					"provider_id",
					"provider_version",
					"request_bytes",
					"tenant",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				IntoValue::into_value(request).into(),
				IntoValue::into_value(attempt.id).into(),
				IntoValue::into_value(attempt.thread).into(),
				IntoValue::into_value(attempt.run).into(),
				IntoValue::into_value(attempt.entry).into(),
				IntoValue::into_value(attempt.purpose).into(),
				IntoValue::into_value(&attempt.provider.id).into(),
				IntoValue::into_value(&attempt.provider.version).into(),
				IntoValue::into_value(attempt.request_bytes).into(),
				crate::database::scope::tenant_of("generation_requests", "id", request),
			])
			.expect("one value per column")
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	pub(crate) async fn report(
		tx: &mut dyn TransactionExecutor,
		request: Uuid,
		attempt: Uuid,
		reported: Option<i64>,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("reported_tokens"), Expr::value(reported))
			.and_where(Expr::col("request_id").eq(Expr::value(request)))
			.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}

use reinhardt::query::IntoValue;
