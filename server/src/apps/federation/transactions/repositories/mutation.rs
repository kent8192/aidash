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
use aidash_domain::transactions::{Mutation, share::Share};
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
	async fn hold_targets(&mut self, share: &Share) -> Result<()> {
		hold_targets(
			self.0,
			&self.2,
			&targets(&share.part.mutations),
			TargetHold::Apply,
		)
		.await
	}
	async fn replace_thread(
		&mut self,
		id: Uuid,
		revision: i64,
		title: String,
	) -> Result<ThreadContract> {
		require_subnode_writable(self.0, "thread", id).await?;
		Thread::replace_title(self.0, id, revision, title)
			.await
			.map_err(Into::into)
	}
	async fn lock_task(&mut self, id: Uuid) -> Result<Task> {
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

/// The kind and ID of the row each action names.
pub(super) fn targets(mutations: &[Mutation]) -> Vec<(&'static str, Uuid)> {
	mutations
		.iter()
		.map(|mutation| match mutation {
			Mutation::ThreadTitle { thread_id, .. } => ("thread", *thread_id),
			Mutation::CompleteTask { task_id, .. } => ("task", *task_id),
			Mutation::FinishRun { run_id, .. } => ("run", *run_id),
		})
		.collect()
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
	// An earlier action of the same transaction may have locked later rows.
	let keys = vec![LockKey::Uuid(subnode)];
	let behavior = lock_order::late_in(&mut *tx, LockResource::Subnodes, &keys).await?;
	if let Some(row) = lock_order::query_optional(
		tx,
		LockResource::Subnodes,
		keys,
		LockMode::Share,
		behavior,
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

/// What an Atomic Transaction does next with the rows its actions name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TargetHold {
	/// Only checks them: a status read or a reservation.
	Read,
	/// Checks the caller's authority to write them. A submission keeps these
	/// locks while it waits for another Node, whose own submission may wait for
	/// this one, so Threads are shared. Only the check of a conducted Thread
	/// needs a stronger lock.
	Authorize,
	/// Applies the actions.
	Apply,
}

/// A participant may mutate only records stored on its exact Node. Holds every
/// target until the transaction ends, so that its owner cannot change beneath a
/// check. The actions of a manifest come in any order and each needs its Thread
/// too, so all of them are locked here at once: the Threads, then the Tasks,
/// then the Runs, each as strongly as the rest of the transaction needs it
/// (ADR 0256).
pub(super) async fn hold_targets(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	targets: &[(&str, Uuid)],
	hold: TargetHold,
) -> Result<()> {
	use crate::database::lock_order::{LockMode, LockResource};
	use std::collections::{BTreeMap, BTreeSet};
	let node = aidash_domain::nodes::NodeAddress::parse(node)?;
	let ids = |kind: &str| -> Vec<Uuid> {
		let ids = targets.iter().filter(|(of, _)| *of == kind);
		ids.map(|(_, id)| *id)
			.collect::<BTreeSet<_>>()
			.into_iter()
			.collect()
	};
	let (threads, tasks, runs) = (ids("thread"), ids("task"), ids("run"));
	if targets
		.iter()
		.any(|(kind, _)| !matches!(*kind, "thread" | "task" | "run"))
	{
		return Err(aidash_application::Error::Invalid(
			"unsupported transaction target".into(),
		));
	}
	let wrong_scope =
		|| aidash_application::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);

	// A Task and a Run keep their Thread, so finding it needs no lock.
	let task_threads = threads_of(tx, "tasks", &tasks).await?;
	let run_threads = threads_of(tx, "task_executions", &runs).await?;
	let owners: BTreeSet<Uuid> = threads
		.iter()
		.copied()
		.chain(task_threads.values().copied())
		.collect();
	let mut wanted = owners.clone();
	if hold != TargetHold::Read {
		// The Thread of a Run another Home started is not stored here.
		wanted.extend(run_threads.values().copied());
	}
	let (thread, row) = match hold {
		TargetHold::Read | TargetHold::Authorize => (LockMode::Share, LockMode::Share),
		TargetHold::Apply => (LockMode::NoKeyUpdate, LockMode::Update),
	};
	let wanted: Vec<Uuid> = wanted.into_iter().collect();
	let mut held: BTreeMap<Uuid, Option<String>> = BTreeMap::new();
	if hold == TargetHold::Authorize {
		let conducted = conducted_of(tx, &wanted).await?;
		// One by one, so that both modes follow the order of the IDs.
		for id in wanted {
			let mode = if conducted.contains(&id) {
				LockMode::NoKeyUpdate
			} else {
				thread
			};
			held.extend(hold_rows(tx, LockResource::Threads, vec![id], mode).await?);
		}
	} else {
		held.extend(hold_rows(tx, LockResource::Threads, wanted, thread).await?);
	}
	let here = |stored: Option<&Option<String>>| {
		stored.is_some_and(|stored| stored.as_deref() == Some(node.node.as_str()))
	};
	if task_threads.len() != tasks.len() || !owners.iter().all(|id| here(held.get(id))) {
		return Err(wrong_scope());
	}
	let held = hold_rows(tx, LockResource::Tasks, tasks.clone(), row).await?;
	if held.len() != tasks.len() {
		return Err(wrong_scope());
	}
	let held = hold_rows(tx, LockResource::TaskExecutions, runs.clone(), row).await?;
	if !runs.iter().all(|id| here(held.get(id))) {
		return Err(wrong_scope());
	}
	Ok(())
}

/// Which of these Threads are conducted. A Thread is so from its creation on, so
/// finding it needs no lock.
async fn conducted_of(
	tx: &mut dyn TransactionExecutor,
	ids: &[Uuid],
) -> Result<std::collections::BTreeSet<Uuid>> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	if ids.is_empty() {
		return Ok(Default::default());
	}
	// orm-query-exception: the caller has only the erased executor of its transaction
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().map(|id| Expr::value(*id))))
		.and_where(crate::apps::workspaces::repositories::conducted::is_conducted())
		.to_string(PostgresQueryBuilder);
	let rows = crate::database::native::query(&sql)
		.fetch_all(&mut *tx)
		.await?;
	rows.iter()
		.map(|row| row.try_get("id"))
		.collect::<crate::Result<_>>()
		.map_err(Into::into)
}

/// The Thread of each of these rows of `table` that exists.
async fn threads_of(
	tx: &mut dyn TransactionExecutor,
	table: &'static str,
	ids: &[Uuid],
) -> Result<std::collections::BTreeMap<Uuid, Uuid>> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	if ids.is_empty() {
		return Ok(Default::default());
	}
	// orm-query-exception: one query serves two tables
	let sql = Query::select()
		.columns([Alias::new("id"), Alias::new("thread_id")])
		.from(Alias::new(table))
		.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().map(|id| Expr::value(*id))))
		.to_string(PostgresQueryBuilder);
	let rows = crate::database::native::query(&sql)
		.fetch_all(&mut *tx)
		.await?;
	rows.iter()
		.map(|row| Ok((row.try_get("id")?, row.try_get("thread_id")?)))
		.collect::<crate::Result<_>>()
		.map_err(Into::into)
}

/// Lock these rows and return the Node each is stored on. A Task has none of
/// its own.
async fn hold_rows(
	tx: &mut dyn TransactionExecutor,
	resource: crate::database::lock_order::LockResource,
	ids: Vec<Uuid>,
	mode: crate::database::lock_order::LockMode,
) -> Result<std::collections::BTreeMap<Uuid, Option<String>>> {
	use crate::database::lock_order::{LockKey, LockResource, late_in, query_all};
	use reinhardt::query::{Alias, Expr, ExprTrait, Order, Query};
	if ids.is_empty() {
		return Ok(Default::default());
	}
	let keys: Vec<_> = ids.iter().copied().map(LockKey::Uuid).collect();
	let node = match resource {
		LockResource::Tasks => Expr::cust("NULL::TEXT"),
		_ => Expr::col(Alias::new("node")),
	};
	// orm-query-exception: `lock_order` adds the row lock to this query
	let query = Query::select()
		.column(Alias::new("id"))
		.expr_as(node, Alias::new("node"))
		.from(Alias::new(resource.name()))
		.and_where(Expr::col(Alias::new("id")).is_in(ids.into_iter().map(Expr::value)))
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	let rows = query_all(tx, resource, keys, mode, behavior, query, None, None).await?;
	rows.iter()
		.map(|row| Ok((row.try_get("id")?, row.try_get("node")?)))
		.collect::<crate::Result<_>>()
		.map_err(Into::into)
}
