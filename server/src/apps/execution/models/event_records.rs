//! Shared event writers. A caller can refer to its event by UUID immediately.
//! Only a committed row has a sequence usable as a public cursor.
use crate::Result;
use crate::database::scope::{event_tenant, tenant_of, thread_node};
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind, Error as FrameworkError};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Expr, ExprTrait as _, IntoValue, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

pub(crate) mod publication;
mod reads;
pub(crate) use reads::{CompletionOrder, completion_order, readable};

#[cfg(test)]
use publication::try_sequence;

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
	record_id(tx, Uuid::new_v4(), thread, kind, data, completion_task).await
}

// Standalone emit owns a receipt even when COMMIT loses its reply.
pub(crate) async fn record_id(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	thread: Option<Uuid>,
	kind: &str,
	data: Value,
	completion_task: Option<Uuid>,
) -> Result<Uuid> {
	insert(
		tx,
		id,
		Owner {
			thread,
			tenant: event_tenant(thread),
			node: thread.map_or_else(|| Expr::cust("NULL::text").into(), thread_node),
		},
		kind,
		data,
		completion_task,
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
		Uuid::new_v4(),
		Owner {
			thread: None,
			tenant: Expr::value(tenant.to_owned()).into(),
			node: Expr::cust("NULL::text").into(),
		},
		kind,
		data,
		None,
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
		Uuid::new_v4(),
		Owner {
			thread: None,
			tenant: tenant_of("task_executions", "id", run),
			node: SimpleExpr::SubQuery(None, Box::new(node)),
		},
		kind,
		data,
		None,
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
	#[cfg(test)]
	tests::legacy_claim(tx).await?;
	let (thread, node) = local.unzip();
	insert(
		tx,
		Uuid::new_v4(),
		Owner {
			thread,
			tenant: tenant_of("task_executions", "id", run),
			node: Expr::value(node).into(),
		},
		kind,
		data,
		None,
	)
	.await?;
	Ok(())
}

struct Owner {
	thread: Option<Uuid>,
	tenant: SimpleExpr,
	node: SimpleExpr,
}

#[derive(Debug, thiserror::Error)]
#[error("event publication lock busy")]
struct PublicationBusy;

pub(crate) fn yielded(error: &crate::Error) -> bool {
	matches!(error, crate::Error::Framework(error)
        if error.database_error().and_then(std::error::Error::source)
            .is_some_and(|source| source.is::<PublicationBusy>()))
}

fn busy() -> FrameworkError {
	crate::database::contention::refused_by_aidash("event_publication");
	DatabaseError::new(
		DatabaseErrorKind::Transaction,
		"event publication lock busy",
	)
	.with_code("55P03")
	.with_source(PublicationBusy)
	.into()
}

async fn insert(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	owner: Owner,
	kind: &str,
	data: Value,
	completion_task: Option<Uuid>,
) -> Result<Uuid> {
	let mut fields = vec![
		IntoValue::into_value(id).into(),
		owner.node,
		IntoValue::into_value(owner.thread).into(),
		IntoValue::into_value(kind).into(),
		IntoValue::into_value(data).into(),
		owner.tenant,
	];
	if !publication::open(tx).await? {
		#[cfg(test)]
		if tests::legacy_owner(tx).await? {
			tests::immediate(tx, fields, completion_task).await?;
			return Ok(id);
		}
		return Err(FrameworkError::from(DatabaseError::new(
			DatabaseErrorKind::Transaction,
			"event writer has no publication owner",
		))
		.into());
	}
	fields.push(IntoValue::into_value(completion_task).into());
	let mut statement = Query::insert();
	statement
		.into_table(("pg_temp", publication::BUFFER))
		.columns([
			"id",
			"node",
			"thread_id",
			"kind",
			"data",
			"tenant",
			"completion_task",
		])
		.values_expr(fields)
		.expect("one value per column");
	let (sql, values) = statement.build(PostgresQueryBuilder);
	// Classify lock refusals from staging, including parent key checks.
	// Never classify an unrelated transaction lock or an unknown commit this way.
	let staged = tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(|error| {
			let error = crate::Error::from(error);
			if error.has_database_code("55P03") {
				crate::Error::from(busy())
			} else {
				error
			}
		})?;
	if staged.rows_affected != 1 {
		return Err(FrameworkError::from(DatabaseError::new(
			DatabaseErrorKind::Transaction,
			"event writer did not record exactly one row",
		))
		.into());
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
