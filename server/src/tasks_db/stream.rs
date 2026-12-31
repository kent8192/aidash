//! Stage rows under their business locks. Only number those rows at publication (ADR 0220).
use super::*;
use crate::database::lock_order::{LockKey, LockResource, try_advisory_xact};
use reinhardt::{
	core::exception::{DatabaseError, DatabaseErrorKind},
	db::{backends::TransactionExecutor, orm::execution::convert_values},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};

// This key is shared by every version and every Workspace in the database.
const KEY: i64 = 71_003_204;

pub(super) async fn try_lock(tx: &mut Tx) -> Result<()> {
	if !try_advisory_xact(
		tx,
		LockResource::AdvisoryStream,
		LockKey::Int(KEY),
		vec![Expr::value(KEY).into()],
	)
	.await?
	{
		return Err(Error::Framework(
			DatabaseError::new(
				DatabaseErrorKind::Transaction,
				"Another transaction is publishing stream events",
			)
			.with_code("55P03")
			.into(),
		));
	}
	Ok(())
}

enum Event {
	Message(Uuid),
	Activity(Uuid),
	Transition { id: Uuid, task: Uuid },
}

impl Event {
	async fn number(self, tx: &mut Tx, workspace: Uuid) -> Result<()> {
		let (table, id) = match self {
			Self::Message(id) => ("messages", id),
			Self::Activity(id) => ("run_activities", id),
			Self::Transition { id, .. } => ("task_state_events", id),
		};
		// orm-query-exception: nextval and RETURNING on a row inserted by this transaction.
		let (sql, args) = Query::update()
			.table(Alias::new(table))
			.value_expr(
				Alias::new("stream_seq"),
				Expr::cust("nextval('public.aidash_stream_seq')"),
			)
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(workspace)))
			.and_where(Expr::col(Alias::new("stream_seq")).eq(0_i64))
			.returning([Alias::new("stream_seq")])
			.build(PostgresQueryBuilder);
		let row = TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?;
		if let Self::Transition { task, .. } = self {
			Tasks::objects()
				.filter(Tasks::field_workspace_id().eq(workspace))
				.filter(Tasks::field_id().eq(task))
				.update_fields_with_conn(
					tx,
					[Tasks::field_stream_seq().assign(row.get::<i64>("stream_seq")?)],
				)
				.await?;
		}
		Ok(())
	}
}

pub(crate) async fn publish(
	tx: &mut Tx,
	before: &WorkspaceState,
	after: &WorkspaceState,
	now: Time,
) -> Result<()> {
	let workspace = after.workspace.id.get();
	let mut events = Vec::new();
	for (id, task) in &after.tasks {
		let old = before.tasks.get(id);
		events.extend(
			task.messages
				.iter()
				.skip(old.map_or(0, |t| t.messages.len()))
				.map(|m| Event::Message(m.id.get())),
		);
		events.extend(task.activities.iter().map(|a| Event::Activity(a.id.get())));
		if old.is_none_or(|old| old.task != task.task) {
			let row = TaskStateEvents {
				id: Uuid::now_v7(),
				workspace_id: workspace,
				task_id: id.get(),
				stream_seq: 0,
				status: task.task.status.to_string(),
				current_goal_revision: task.task.current_goal_revision.get(),
				recorded_at: now,
			};
			row.add(tx).await?;
			events.push(Event::Transition {
				id: row.id,
				task: row.task_id,
			});
		}
	}
	if events.is_empty() {
		return Ok(());
	}
	try_lock(tx).await?;
	for event in events {
		event.number(tx, workspace).await?;
	}
	Ok(())
}
