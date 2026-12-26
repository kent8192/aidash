//! Output membership and native ordering stay in the caller's exact transaction.
use super::{NativeReads, Reads};
use crate::Result as NativeResult;
use crate::apps::identity::models::{AuthorizationPublication, DecisionOwner};
use aidash_application::{
	Result,
	ports::authorization::visibility::provenance::{LocalOutputScope, OutputScope},
};
use async_trait::async_trait;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

async fn relay_producers(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	thread: Uuid,
	kind: &str,
	id: Uuid,
) -> NativeResult<Vec<Uuid>> {
	// orm-query-exception: read-only single-column lookup of relay_runs on combined publications.
	let (sql, values) = Query::select()
		.column(Alias::new("relay_runs"))
		.from(Alias::new(AuthorizationPublication::table_name()))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("resource_kind").eq(Expr::value(kind)))
		.and_where(Expr::col("resource_id").eq(Expr::value(id)))
		.and_where(Expr::col("relay_runs").is_not_null())
		.build(PostgresQueryBuilder);
	let mut runs = Vec::new();
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		let relays: Option<Value> = row.get("relay_runs").map_err(FrameworkError::from)?;
		if let Some(relays) = relays {
			let parsed: Vec<Uuid> = serde_json::from_value(relays)?;
			runs.extend(parsed);
		}
	}
	Ok(runs)
}
#[async_trait]
impl LocalOutputScope for Reads<'_> {
	fn reading_run(&self) -> Option<Uuid> {
		self.access.read_run
	}
	async fn producer_reads_visible(&mut self, run: Uuid) -> Result<bool> {
		Box::pin(self.access.run_reads_visible(run))
			.await
			.map_err(Into::into)
	}
	async fn producers(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>> {
		if let Some(producers) = self
			.access
			.state_producers(thread, kind, id)
			.or_else(|| self.access.read_lookups.producers(thread, kind, id))
		{
			return Ok(producers);
		}
		let result: NativeResult<Vec<Uuid>> = async {
			let this = &mut *self.access;
			let mut producers: Vec<Uuid> = {
				let query_bind_1 = thread;
				let query_bind_2 = kind;
				let query_bind_3 = id;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("run_id")),
						))
						.from(reinhardt::query::Alias::new("authorization_run_outputs"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(thread_id = ? AND resource_kind = ? AND resource_id = ?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.order_by_expr(
							reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
								reinhardt::query::Alias::new("run_id"),
							)),
							reinhardt::query::Order::Asc,
						)
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_all(&mut **this.tx)
				.await?
			};
			let relays = relay_producers(this.tx.as_mut(), thread, kind, id).await?;
			if !relays.is_empty() {
				producers.extend(relays);
				producers.sort_unstable();
				producers.dedup();
			}
			Ok(producers)
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl OutputScope for Reads<'_> {
	async fn grant_visible(&mut self, grant: Uuid) -> Result<bool> {
		let outermost = self.access.reads_idle();
		let Some(_visit) = self.access.output_visit(grant) else {
			return Ok(true);
		};
		let _recheck = aidash_harness::execution::timings::read_recheck();
		let walk = self
			.access
			.begin_read_walk(DecisionOwner::RemoteGrant(grant), outermost);
		let result = Box::pin(self.access.grant_output_visible(grant)).await;
		self.access
			.end_read_walk(walk, result)
			.await
			.map_err(Into::into)
	}
	async fn remote_grants(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>> {
		if let Some(grants) = self
			.access
			.state_remote_outputs(thread, kind, id)
			.or_else(|| self.access.read_lookups.remote_grants(thread, kind, id))
		{
			return Ok(grants);
		}
		let result: NativeResult<Vec<Uuid>> = async {
			let this = &mut *self.access;
			let grants: Vec<Uuid> = {
				let query_bind_1 = thread;
				let query_bind_2 = kind;
				let query_bind_3 = id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("grant_id"))
						.from(Alias::new("authorization_remote_outputs"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(thread_id=? AND resource_kind=? AND resource_id=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.order_by(Alias::new("grant_id"), Order::Asc)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(&mut **this.tx)
				.await?
			};
			Ok(grants)
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl LocalOutputScope for NativeReads<'_> {
	fn reading_run(&self) -> Option<Uuid> {
		self.access.read_run
	}
	async fn producers(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>> {
		let producers = match self.access.read_lookups.producers(thread, kind, id) {
			Some(producers) => producers,
			None => {
				let mut producers =
					crate::apps::identity::models::AuthorizationRunOutput::producers(
						self.access.tx.as_mut(),
						thread,
						kind,
						id,
					)
					.await?;
				let relays = relay_producers(self.access.tx.as_mut(), thread, kind, id).await?;
				if !relays.is_empty() {
					producers.extend(relays);
					producers.sort_unstable();
					producers.dedup();
				}
				producers
			}
		};
		Ok(producers)
	}
	async fn producer_reads_visible(&mut self, run: Uuid) -> Result<bool> {
		Box::pin(self.access.run_reads_visible(run))
			.await
			.map_err(Into::into)
	}
}
