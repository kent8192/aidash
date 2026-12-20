//! Run and human-input projections on the caller's authorization transaction.
use super::{HumanRequest, Run};
use crate::{Result, domain};
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

impl Run {
	pub(crate) async fn read_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		thread: Option<Uuid>,
	) -> Result<Option<domain::Run>> {
		let mut query = Self::objects().filter(Self::field_id().eq(id));
		if let Some(thread) = thread {
			query = query.filter(Self::field_thread_id().eq(thread));
		}
		query
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.map(TryInto::try_into)
			.transpose()
	}

	/// The Binding snapshot in a Run's stored context. Unlike [`Self::read_in`], a context that
	/// does not decode is not an error: such a Run has no snapshot, as its inspection shows it.
	pub(crate) async fn binding_snapshot_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<Option<aidash_domain::registry::bindings::BindingSnapshot>> {
		Ok(Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.and_then(|row| {
				serde_json::from_value::<aidash_domain::context::Context>(row.context.0).ok()
			})
			.and_then(|context| context.binding_snapshot)
			.map(|snapshot| *snapshot))
	}

	/// The pinned direct External Agent seat snapshot in a Run's context, if any (ADR 0238).
	pub(crate) async fn external_agent_seat_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<Option<aidash_domain::external_agent::ExternalAgentSnapshot>> {
		let (sql, values) = Query::select()
			.expr_as(
				Expr::cust("context->'external_agent_seat'"),
				Alias::new("seat"),
			)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let Some(row) =
			crate::database::native::Executor::optional(&mut *tx, &sql, convert_values(values))
				.await?
		else {
			return Ok(None);
		};
		let Some(value) = row
			.try_get::<Option<serde_json::Value>>("seat")?
			.filter(|v| !v.is_null())
		else {
			return Ok(None);
		};
		Ok(serde_json::from_value(value).ok())
	}

	/// True only when a Run's stored context pins a direct External Agent seat (ADR 0238).
	pub(crate) async fn is_external_agent_seat_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<bool> {
		let (sql, values) = Query::select()
			.expr_as(
				Expr::cust(
					"COALESCE(jsonb_typeof(context->'external_agent_seat') = 'object', FALSE)",
				),
				Alias::new("is_ext"),
			)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let Some(row) =
			crate::database::native::Executor::optional(&mut *tx, &sql, convert_values(values))
				.await?
		else {
			return Ok(false);
		};
		Ok(row.try_get::<bool>("is_ext").unwrap_or(false))
	}

	/// Look up an admitted Run's immutable `context -> 'binding_snapshot'` in
	/// the cross-request cache after PostgreSQL verifies that the Run still
	/// exists and belongs to the expected Tenant, Node, and Thread (ADR 0116).
	pub(crate) async fn cached_binding_snapshot_in(
		tx: &mut dyn TransactionExecutor,
		cache: &crate::cache::JournalCache,
		deployment: &str,
		id: Uuid,
		expected_tenant: &str,
		expected_node: Option<&str>,
		expected_thread: Option<Uuid>,
	) -> Result<Option<serde_json::Value>> {
		let mut verify = Query::select();
		verify
			.column((Alias::new("te"), Alias::new("tenant")))
			.column((Alias::new("te"), Alias::new("node")))
			.column((Alias::new("te"), Alias::new("thread_id")))
			.expr_as(
				Expr::cust("COALESCE(nn.cell, 'default')"),
				Alias::new("cell"),
			)
			.expr_as(
				Expr::cust("COALESCE(nn.cell_generation, 0)"),
				Alias::new("placement_generation"),
			)
			.expr_as(
				crate::database::native::committed_row(Some("te")),
				Alias::new("committed"),
			)
			.from_as(Alias::new(Self::table_name()), Alias::new("te"))
			.join(
				reinhardt::query::JoinType::LeftJoin,
				reinhardt::query::TableRef::table_alias(Alias::new("node_names"), Alias::new("nn")),
				Expr::col(("nn", "tenant"))
					.equals(("te", "tenant"))
					.and(Expr::col(("nn", "name")).equals(("te", "node"))),
			)
			.and_where(Expr::col(("te", "id")).eq(Expr::value(id)));
		let (sql, values) = verify.build(PostgresQueryBuilder);
		let Some(row) =
			crate::database::native::Executor::optional(&mut *tx, &sql, convert_values(values))
				.await?
		else {
			return Ok(None);
		};
		let tenant: String = row.try_get("tenant")?;
		let node: String = row.try_get("node")?;
		let thread_id: Uuid = row.try_get("thread_id")?;
		if tenant != expected_tenant
			|| expected_node.is_some_and(|expected| node != expected)
			|| expected_thread.is_some_and(|expected| thread_id != expected)
		{
			return Ok(None);
		}
		let cell: String = row.try_get("cell")?;
		let placement_generation: i64 = row.try_get("placement_generation")?;
		let committed: bool = row.try_get("committed")?;
		let identity = crate::cache::BindingIdentity {
			deployment: deployment.to_owned(),
			cell,
			placement_generation,
			tenant,
			node,
			thread_id,
			run_id: id,
		};
		if committed && let Some(snapshot) = cache.get_binding_snapshot(&identity).await {
			return Ok(Some(snapshot));
		}
		let snapshot: Option<serde_json::Value> = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("context -> 'binding_snapshot'"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?;
		let Some(snapshot) = snapshot.filter(|value| !value.is_null()) else {
			return Ok(None);
		};
		if committed {
			cache
				.publish_binding_snapshot(&identity, snapshot.clone())
				.await;
		}
		Ok(Some(snapshot))
	}

	pub(crate) async fn agent_page(
		tx: &mut dyn TransactionExecutor,
		agent: &str,
		version: &str,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<domain::RunMetadata>> {
		let mut query = Query::select();
		query
			.column(ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("agent_id").eq(Expr::value(agent)))
			.and_where(Expr::col("agent_version").eq(Expr::value(version)))
			.order_by(Alias::new("updated_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(501);
		if let Some((time, id)) = cursor {
			query.cond_where(
				Condition::any()
					.add(Expr::col("updated_at").lt(Expr::value(time)))
					.add(
						Condition::all()
							.add(Expr::col("updated_at").eq(Expr::value(time)))
							.add(Expr::col("id").lt(Expr::value(id))),
					),
			);
		}
		let (sql, values) = query.build(PostgresQueryBuilder);
		Ok(tx
			.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| serde_json::from_value(QueryRow::from_backend_row(row).data))
			.collect::<std::result::Result<_, _>>()?)
	}
}

impl HumanRequest {
	pub(crate) async fn for_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		thread: Uuid,
	) -> Result<Vec<domain::HumanRequest>> {
		let (sql, values) = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.order_by(Alias::new("id"), Order::Asc)
			.build(PostgresQueryBuilder);
		Ok(tx
			.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| serde_json::from_value(QueryRow::from_backend_row(row).data))
			.collect::<std::result::Result<_, _>>()?)
	}
}
