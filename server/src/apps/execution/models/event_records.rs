//! Shared event writers. A caller can refer to its event by UUID immediately.
//! Only a committed row has a sequence usable as a public cursor.
use crate::Result;
use crate::database::scope::{event_tenant, tenant_of, thread_node};
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind, Error as FrameworkError};
use reinhardt::db::backends::{TransactionExecutor, error::Result as DriverResult};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoIden, IntoValue, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

pub(crate) mod publication;
mod reads;
pub(crate) use reads::{completion_order, readable};

const SEQUENCE_LOCK: i64 = 71003201;

pub(crate) async fn append(
	tx: &mut dyn TransactionExecutor,
	thread: Option<Uuid>,
	kind: &str,
	data: Value,
) -> Result<()> {
	record(tx, thread, kind, data, None).await?;
	Ok(())
}

pub(crate) async fn record(
	tx: &mut dyn TransactionExecutor,
	thread: Option<Uuid>,
	kind: &str,
	data: Value,
	completion_task: Option<Uuid>,
) -> Result<Uuid> {
	insert(
		tx,
		Owner {
			thread,
			tenant: event_tenant(thread),
			node: thread.map_or_else(|| Expr::cust("NULL::text").into(), thread_node),
		},
		kind,
		data,
		completion_task,
		Legacy::Ordered,
	)
	.await
}

/// A copy owed to a named Tenant by a Deployment-scoped writer.
pub(crate) async fn append_for_tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	kind: &str,
	data: Value,
) -> Result<()> {
	insert(
		tx,
		Owner {
			thread: None,
			tenant: Expr::value(tenant.to_owned()).into(),
			node: Expr::cust("NULL::text").into(),
		},
		kind,
		data,
		None,
		Legacy::Ordered,
	)
	.await?;
	Ok(())
}

/// An event without a local Thread belongs to the Run's executing Node.
pub(crate) async fn append_for_run(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	kind: &str,
	data: Value,
) -> Result<()> {
	let node = Query::select()
		.column("node")
		.from("task_executions")
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.to_owned();
	insert(
		tx,
		Owner {
			thread: None,
			tenant: tenant_of("task_executions", "id", run),
			node: SimpleExpr::SubQuery(None, Box::new(node)),
		},
		kind,
		data,
		None,
		Legacy::Ordered,
	)
	.await?;
	Ok(())
}

pub(crate) async fn append_run(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	thread: Option<Uuid>,
	kind: &str,
	data: Value,
) -> Result<()> {
	match thread {
		Some(_) => append(tx, thread, kind, data).await,
		None => append_for_run(tx, run, kind, data).await,
	}
}

/// Claim evidence for a remote Home has neither a local Thread nor a Node.
/// This differs from append_for_run. Preserve its existing visibility.
pub(crate) async fn activation(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	local: Option<(Uuid, String)>,
	kind: &str,
	data: Value,
) -> Result<()> {
	let (thread, node) = local.unzip();
	insert(
		tx,
		Owner {
			thread,
			tenant: tenant_of("task_executions", "id", run),
			node: Expr::value(node).into(),
		},
		kind,
		data,
		None,
		Legacy::Claim,
	)
	.await?;
	Ok(())
}

struct Owner {
	thread: Option<Uuid>,
	tenant: SimpleExpr,
	node: SimpleExpr,
}

enum Legacy {
	Ordered,
	// Claim writers already own a Run. Closing the old ordering gap must
	// never add a blocking Run -> sequence edge.
	Claim,
}

fn sequence_request() -> (String, Vec<reinhardt::db::backends::QueryValue>) {
	let (sql, values) = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock".into_iden(),
				vec![Expr::value(SEQUENCE_LOCK).into()],
			),
			Alias::new("locked"),
		)
		.build(PostgresQueryBuilder);
	(sql, convert_values(values))
}

async fn try_sequence(tx: &mut dyn TransactionExecutor) -> DriverResult<bool> {
	let (sql, values) = sequence_request();
	Ok(tx.fetch_one(&sql, values).await?.get("locked")?)
}

fn busy() -> FrameworkError {
	DatabaseError::new(
		DatabaseErrorKind::Transaction,
		"shared event sequence lock busy",
	)
	.with_code("55P03")
	.into()
}

async fn insert(
	tx: &mut dyn TransactionExecutor,
	owner: Owner,
	kind: &str,
	data: Value,
	completion_task: Option<Uuid>,
	legacy: Legacy,
) -> Result<Uuid> {
	let id = Uuid::new_v4();
	let staged = publication::open(tx).await?;
	let mut statement = Query::insert();
	let mut columns = vec!["id", "node", "thread_id", "kind", "data", "tenant"];
	let mut fields = vec![
		IntoValue::into_value(id).into(),
		owner.node,
		IntoValue::into_value(owner.thread).into(),
		IntoValue::into_value(kind).into(),
		IntoValue::into_value(data).into(),
		owner.tenant,
	];
	if staged {
		statement.into_table(("pg_temp", publication::BUFFER));
		columns.push("completion_task");
		fields.push(IntoValue::into_value(completion_task).into());
	} else {
		match legacy {
			Legacy::Ordered => {
				let (sql, values) = Query::select()
					.expr(SimpleExpr::FunctionCall(
						"pg_advisory_xact_lock".into_iden(),
						vec![Expr::value(SEQUENCE_LOCK).into()],
					))
					.build(PostgresQueryBuilder);
				tx.execute(&sql, convert_values(values)).await?;
			}
			Legacy::Claim if !try_sequence(tx).await? => return Err(busy().into()),
			Legacy::Claim => {}
		}
		statement.into_table("events");
	}
	statement
		.columns(columns)
		.values_expr(fields)
		.expect("one value per column");
	if !staged && let Some(task) = completion_task {
		let (sql, values) = statement
			.returning_col("sequence")
			.build(PostgresQueryBuilder);
		let sequence: i64 = tx
			.fetch_one(&sql, convert_values(values))
			.await?
			.get("sequence")
			.map_err(FrameworkError::from)?;
		let (sql, values) = Query::update()
			.table("execution_task_layers")
			.value("completion_sequence", sequence)
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
            // The outbox can finish the child's Fold after this commit.
            // Bind its order now, just as the staging trigger does.
            .and_where(reinhardt::query::Condition::any()
                .add(Expr::col("result_version_id").is_not_null())
                .add(Expr::col("fold_pending").eq(true)))
            .build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	} else {
		let (sql, values) = statement.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(FrameworkError::from(DatabaseError::new(
				DatabaseErrorKind::Transaction,
				"event writer did not record exactly one row",
			))
			.into());
		}
	}
	Ok(id)
}

#[cfg(test)]
pub(crate) async fn hold_sequence(tx: &mut dyn TransactionExecutor) {
	assert!(
		try_sequence(tx).await.unwrap(),
		"isolated fixture must own the event key"
	);
}

#[cfg(test)]
mod tests;
