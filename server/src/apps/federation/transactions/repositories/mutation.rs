//! Native mutation primitives borrow the participant's original transaction.
use crate::apps::{
	execution::{
		models::{Run, event_records},
		repositories::inference,
	},
	federation::remote::models::Delegation,
	identity::models::AuthorizationExecution,
	workspaces::models::{Task as TaskRecord, Thread},
};
use aidash_application::{Result, ports::transactions::mutation::MutationScope};
use aidash_domain::{
	Message, Task, Thread as ThreadContract, provider::progress::ProgressOutcome, run_state::RawRun,
};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use serde_json::Value;
use uuid::Uuid;

/// Borrows the participant transaction. Interruptions written here are recorded
/// by the owner only after that transaction commits.
pub(crate) struct Scope<'a>(
	pub(crate) &'a mut dyn TransactionExecutor,
	pub(crate) Vec<ProgressOutcome>,
	pub(crate) String,
);

#[async_trait]
impl MutationScope for Scope<'_> {
	async fn replace_thread(
		&mut self,
		id: Uuid,
		revision: i64,
		title: String,
	) -> Result<ThreadContract> {
		require_target_node(self.0, &self.2, "thread", id).await?;
		require_subnode_writable(self.0, "thread", id).await?;
		Thread::replace_title(self.0, id, revision, title)
			.await
			.map_err(Into::into)
	}
	async fn lock_task(&mut self, id: Uuid) -> Result<Task> {
		require_target_node(self.0, &self.2, "task", id).await?;
		require_subnode_writable(self.0, "task", id).await?;
		TaskRecord::lock(self.0, id)
			.await
			.map(Into::into)
			.map_err(Into::into)
	}
	async fn unfinished_children(&mut self, id: Uuid) -> Result<bool> {
		TaskRecord::unfinished_children(self.0, id)
			.await
			.map_err(Into::into)
	}
	async fn delegated_node(&mut self, task: Uuid) -> Result<Option<String>> {
		Delegation::node_for_task(self.0, task)
			.await
			.map_err(Into::into)
	}
	async fn complete_task(
		&mut self,
		task: &Task,
		text: &str,
		key: &str,
	) -> Result<(Task, Message)> {
		TaskRecord::complete(self.0, task, text, key)
			.await
			.map_err(Into::into)
	}
	async fn source_run(&mut self, task: Uuid) -> Result<Option<Uuid>> {
		AuthorizationExecution::source_run_for_task(self.0, task)
			.await
			.map_err(Into::into)
	}
	async fn record_output(&mut self, run: Uuid, thread: Uuid, kind: &str, id: Uuid) -> Result<()> {
		let audience = crate::store::Store::resolve_run_audience(self.0, Some(run), thread).await?;
		crate::apps::identity::services::run_inputs::publish_output(
			self.0, run, thread, kind, id, audience,
		)
		.await?;
		Ok(())
	}
	async fn lock_run(&mut self, id: Uuid) -> Result<(RawRun, bool)> {
		require_target_node(self.0, &self.2, "run", id).await?;
		require_subnode_writable(self.0, "run", id).await?;
		let (record, leased) = Run::lock_with_lease(self.0, id).await?;
		// RawRun preserves JSON context and pending without decoding execution state.
		Ok((
			serde_json::from_value(serde_json::to_value(record)?)?,
			leased,
		))
	}
	async fn lock_subnode_end(&mut self, run: Uuid) -> Result<()> {
		crate::apps::execution::repositories::subnodes::lock_for_end(self.0, run)
			.await
			.map_err(Into::into)
	}
	async fn complete_run(&mut self, id: Uuid) -> Result<()> {
		// The creator's completion leaves its Subnodes in place (#1012).
		// Run::complete recovers unrecorded calls and emits Task Settlement atomically.
		Run::complete(self.0, id).await?;
		// Completion is validated as Home-local, so the Home node records markers.
		let run = inference::target(&mut *self.0, id).await?;
		let closed = inference::close_pending(
			self.0,
			aidash_domain::nodes::deployment_of(&run.home_node),
			id,
			None,
		)
		.await?;
		self.1.extend(closed);
		Ok(())
	}
	async fn append_event(&mut self, thread: Option<Uuid>, kind: &str, data: Value) -> Result<()> {
		// An event with no Thread is a Run's end on a Node that is not its Home,
		// and belongs to the Run's Tenant.
		match (
			thread,
			data.get("run_id").and_then(Value::as_str).map(str::parse),
		) {
			(None, Some(Ok(run))) => event_records::append_for_run(self.0, run, kind, data).await,
			_ => event_records::append(self.0, thread, kind, data).await,
		}
		.map_err(Into::into)
	}
}

/// A distributed mutation must not race dissolution after its preflight.
/// RLS restricts both the target and the Subnode to the current Tenant.
async fn require_subnode_writable(
	tx: &mut dyn TransactionExecutor,
	kind: &str,
	id: Uuid,
) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::db::orm::QueryRow;
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let mut subnode = Query::select();
	subnode
		.column(Alias::new("id"))
		.from(Alias::new("subnodes"));
	if kind == "thread" {
		subnode.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(id)));
	} else {
		let table = match kind {
			"task" => "tasks",
			"run" => "task_executions",
			_ => {
				return Err(aidash_application::Error::Internal(
					"an Atomic Transaction action names an unknown Subnode record kind".into(),
				));
			}
		};
		let target = Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new(table))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_owned();
		subnode.and_where(Expr::col(Alias::new("thread_id")).in_subquery(target));
	}
	// A Subnode keeps its Thread, so finding it needs no lock.
	let Some(subnode): Option<Uuid> =
		crate::database::native::query_scalar(&subnode.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut *tx)
			.await?
	else {
		return Ok(());
	};
	// orm-query-exception: `lock_order` adds the row lock to this query
	let mut query = Query::select();
	query
		.column(Alias::new("state"))
		.from(Alias::new("subnodes"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(subnode)));
	if let Some(row) = lock_order::query_optional(
		tx,
		LockResource::Subnodes,
		vec![LockKey::Uuid(subnode)],
		LockMode::Share,
		None,
		query,
		None,
	)
	.await?
	{
		let row = QueryRow::from_backend_row(row.into_inner());
		let state: String = row.get("state").ok_or(crate::Error::Internal(
			"a stored record has no state".into(),
		))?;
		if state != "active" {
			return Err(aidash_application::Error::Conflict(
				"Subnode is dissolved".into(),
			));
		}
	}
	Ok(())
}

/// A participant may mutate only records stored on its exact Node. Hold SHARE
/// locks through preflight/validation so ownership cannot change beneath it.
pub(super) async fn require_target_node(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	kind: &str,
	id: Uuid,
) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{Alias, Expr, ExprTrait, JoinType, Query, TableRef};
	let node = aidash_domain::nodes::NodeAddress::parse(node)?;
	let (table, resource) = match kind {
		"thread" => ("threads", LockResource::Threads),
		"task" => ("tasks", LockResource::Tasks),
		"run" => ("task_executions", LockResource::TaskExecutions),
		_ => {
			return Err(aidash_application::Error::Invalid(
				"unsupported transaction target".into(),
			));
		}
	};
	let mut query = Query::select();
	query
		.expr(Expr::value(true))
		.from_as(Alias::new(table), Alias::new("target"))
		.and_where(Expr::col((Alias::new("target"), Alias::new("id"))).eq(Expr::value(id)));
	let mut entries = Vec::new();
	let owner = if kind == "task" {
		query.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("threads"), Alias::new("owner")),
			Expr::col((Alias::new("owner"), Alias::new("id")))
				.eq(Expr::col((Alias::new("target"), Alias::new("thread_id")))),
		);
		entries.push((LockResource::Threads, LockKey::All, LockMode::Share));
		"owner"
	} else {
		"target"
	};
	entries.push((resource, LockKey::Uuid(id), LockMode::Share));
	query.and_where(
		Expr::col((Alias::new(owner), Alias::new("node"))).eq(Expr::value(node.node.as_str())),
	);
	let rows = lock_order::queries::query_all_multi(tx, entries, None, query, None).await?;
	if rows.is_empty() {
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(())
}
