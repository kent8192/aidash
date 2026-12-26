//! Conducted admission and reference disclosure share the caller's transaction.
use super::mutations::NativeMutations;
use crate::apps::execution::repositories::settlement::terminal as terminal_port;
use crate::apps::workspaces::models::Publisher;
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::{
	Message, Task, Thread,
	settlement::AttemptEvidence,
	threads::{
		kanban::Ending,
		references::{Reference, numbers},
	},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) async fn latest_root(access: &mut Access, id: Uuid) -> Result<Option<Task>> {
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("tasks"))
		.and_where(Expr::col("thread_id").eq(Expr::value(id)))
		.and_where(Expr::col("parent_id").is_null())
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(1)
		.to_string(PostgresQueryBuilder);
	crate::database::query_as(&sql)
		.fetch_optional(&mut **access.tx)
		.await
}

/// [`latest_root`] of each of `threads`.
pub(super) async fn latest_roots(
	access: &mut Access,
	threads: &[Uuid],
) -> Result<BTreeMap<Uuid, Task>> {
	if threads.is_empty() {
		return Ok(BTreeMap::new());
	}
	let sql = Query::select()
		.distinct_on([Alias::new("thread_id")])
		.column(ColumnRef::Asterisk)
		.from(Alias::new("tasks"))
		.and_where(Expr::col("thread_id").is_in(threads.iter().copied().map(Expr::value)))
		.and_where(Expr::col("parent_id").is_null())
		.order_by(Alias::new("thread_id"), Order::Asc)
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.to_string(PostgresQueryBuilder);
	let roots: Vec<Task> = crate::database::query_as(&sql)
		.fetch_all(&mut **access.tx)
		.await?;
	Ok(roots
		.into_iter()
		.map(|root| (root.thread_id, root))
		.collect())
}

async fn reference(access: &mut Access, thread: &Thread, number: i64) -> Result<Reference> {
	let absent = || Error::NotFound("referenced Thread".into());
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("threads"))
		.and_where(Expr::col("node").eq(Expr::value(thread.node.as_str())))
		.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
		.and_where(Expr::col("card_number").eq(Expr::value(number)))
		.and_where(Expr::col("card_thread_id").is_null())
		.and_where(Expr::col("deleted_at").is_null())
		.and_where(Expr::col("id").ne(Expr::value(thread.id)))
		.and_where(
			Expr::col("id").not_in_subquery(
				Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.to_owned(),
			),
		)
		.to_string(PostgresQueryBuilder);
	let target: Thread = crate::database::query_as(&sql)
		.fetch_optional(&mut **access.tx)
		.await?
		.ok_or_else(absent)?;
	if !access.allowed(target.id, "thread.read").await? {
		return Err(absent());
	}
	let task = latest_root(access, target.id).await?;
	if let Some(task) = &task
		&& !access.task_visible(task).await?
	{
		return Err(absent());
	}
	let answer = if let Some(task) = &task
		&& Ending::from_root(task.status).is_some()
	{
		let sql = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").eq(Expr::value(target.id)))
			.and_where(Expr::cust("completion ->> 'task_id'").eq(Expr::value(task.id.to_string())))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder);
		let message: Option<Message> = crate::database::query_as(&sql)
			.fetch_optional(&mut **access.tx)
			.await?;
		if let Some(message) = message {
			if !access.message_visible(&message).await? {
				return Err(absent());
			}
			Some(message.content)
		} else {
			None
		}
	} else {
		None
	};
	Ok(Reference::snapshot(
		target.id,
		number,
		&target.title,
		task.as_ref().map(|t| t.description.as_str()),
		answer.as_deref(),
	))
}

#[async_trait::async_trait]
impl aidash_application::threads::mutations::ConductedAdmission for NativeMutations<'_> {
	async fn seal_root(
		&mut self,
		thread: &Thread,
		request: &str,
	) -> aidash_application::Result<()> {
		let mut snapshots = vec![];
		for number in numbers(request)
			.map_err(|_| aidash_application::Error::NotFound("referenced Thread".into()))?
		{
			snapshots.push(reference(self.access, thread, number).await?);
		}
		let readable: bool = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("threads_node_readable"))
				.from(Alias::new("nodes"))
				.and_where(Expr::col("tenant").eq(Expr::value(&self.access.identity.tenant)))
				.and_where(Expr::col("name").eq(Expr::value(thread.node.as_str())))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **self.access.tx)
		.await?;
		crate::database::lock_order::execute_update_for_mode(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(thread.id)],
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("conducted"), true)
					.value(Alias::new("node_readable"), readable)
					.value(
						Alias::new("reference_snapshots"),
						serde_json::json!(snapshots),
					)
					.and_where(Expr::col("id").eq(Expr::value(thread.id)));
			},
		)
		.await?;
		self.access.tx.forget_thread_owner(thread.id);
		Ok(())
	}
}

/// Whether the stored Thread refuses every write. A nested Thread is
/// read-only when a Topology update dropped it, and follows its Card: once the
/// Card is closed, archived or deleted, nothing inside may be written either.
pub(crate) async fn read_only(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<bool> {
	type Time = Option<chrono::DateTime<chrono::Utc>>;
	let sql = Query::select()
		.columns(["closed_at", "archived_at", "deleted_at", "card_thread_id"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.to_string(PostgresQueryBuilder);
	let Some(row) = crate::database::native::query(&sql)
		.fetch_optional(&mut **tx)
		.await?
	else {
		return Ok(false);
	};
	if row.try_get::<Time>("archived_at")?.is_some() || row.try_get::<Time>("deleted_at")?.is_some()
	{
		return Ok(true);
	}
	let Some(parent) = row.try_get::<Option<Uuid>>("card_thread_id")? else {
		return Ok(false);
	};
	if row.try_get::<Time>("closed_at")?.is_some() {
		return Ok(true);
	}
	let sql = Query::select()
		.columns(["closed_at", "archived_at", "deleted_at"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(parent)))
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query(&sql)
		.fetch_optional(&mut **tx)
		.await?
		.is_none_or(|parent| {
			["closed_at", "archived_at", "deleted_at"]
				.into_iter()
				.any(|column| {
					parent
						.try_get::<Time>(column)
						.map(|at| at.is_some())
						.unwrap_or(true)
				})
		}))
}

/// State returned by [`check`] so callers can avoid re-querying a plain Thread
/// after acquiring higher-ranked locks in the same transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadState {
	Plain,
	Open,
	Closed,
}

/// The condition on a `threads` row for a conducted Thread or one inside a Card.
pub(crate) fn is_conducted() -> reinhardt::query::SimpleExpr {
	Expr::col("conducted")
		.eq(true)
		.or(Expr::col("card_thread_id").is_not_null())
}

fn conducted_query(thread: Uuid) -> reinhardt::query::SelectStatement {
	// orm-query-exception: `lock_order` adds the row lock to this query
	Query::select()
		.columns(["closed_at", "archived_at", "deleted_at", "card_thread_id"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.and_where(is_conducted())
		.to_owned()
}

/// The locked row of a conducted Thread, or none for a plain one. A caller
/// that already checked the Thread's owner is refused instead of waiting,
/// because the ownership row ranks after the Thread (ADR 0256).
async fn locked_row(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<Option<crate::database::native::Row>> {
	use crate::database::lock_order::{
		LockKey, LockMode, LockResource, is_held, late_in, query_optional,
	};
	let key = LockKey::Uuid(thread);
	// A caller that shares a plain Thread has nothing to lock here, and asking
	// for the stronger lock would be refused.
	if is_held(tx, LockResource::Threads, &key, LockMode::Share)
		&& !is_held(tx, LockResource::Threads, &key, LockMode::NoKeyUpdate)
	{
		let sql = conducted_query(thread).to_string(PostgresQueryBuilder);
		let row = crate::database::native::query(&sql)
			.fetch_optional(&mut **tx)
			.await?;
		if row.is_none() {
			return Ok(None);
		}
	}
	let keys = vec![key];
	let behavior = late_in(&mut **tx, LockResource::Threads, &keys).await?;
	query_optional(
		&mut **tx,
		LockResource::Threads,
		keys,
		LockMode::NoKeyUpdate,
		behavior,
		conducted_query(thread),
		None,
	)
	.await
}

/// Waits for the Thread of a write before its owner is checked (ADR 0256). It
/// says nothing about the Thread, so it may run before the caller is
/// authorized. The write locks a plain Thread too, but only after that check,
/// so this takes both kinds. Work that already holds a later lock, such as a
/// Run's, takes only what [`check`] needs.
pub(crate) async fn hold(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<()> {
	use crate::database::lock_order::{LockKey, LockMode, LockResource, is_held, late};
	let key = LockKey::Uuid(thread);
	if is_held(tx, LockResource::Threads, &key, LockMode::KeyShare)
		|| late(tx, LockResource::Threads, &[key]).is_some()
	{
		return locked_row(tx, thread).await.map(|_| ());
	}
	crate::apps::workspaces::models::Thread::lock_for_authorization(&mut **tx, thread).await
}

/// Waits for the Thread that a row of `table` belongs to, if it is conducted.
async fn hold_thread_of(
	tx: &mut crate::database::native::Transaction,
	table: &str,
	id: Uuid,
) -> Result<()> {
	let thread: Option<Uuid> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new(table))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	match thread {
		Some(thread) => locked_row(tx, thread).await.map(|_| ()),
		None => Ok(()),
	}
}

pub(crate) async fn hold_of_task(
	tx: &mut crate::database::native::Transaction,
	task: Uuid,
) -> Result<()> {
	hold_thread_of(tx, "tasks", task).await
}

pub(crate) async fn hold_of_run(
	tx: &mut crate::database::native::Transaction,
	run: Uuid,
) -> Result<()> {
	hold_thread_of(tx, "task_executions", run).await
}

/// Lock only conducted Threads here. Existing direct writers retain their
/// original lock modes. Archive and reopening serialize on this same row.
pub(crate) async fn check(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<ThreadState> {
	let row = locked_row(tx, thread).await?;
	state(tx, thread, row).await
}

/// [`check`] for what a page shows. No write follows, so nothing is locked.
pub(crate) async fn shown(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<ThreadState> {
	let sql = conducted_query(thread).to_string(PostgresQueryBuilder);
	let row = crate::database::native::query(&sql)
		.fetch_optional(&mut **tx)
		.await?;
	state(tx, thread, row).await
}

async fn state(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
	row: Option<crate::database::native::Row>,
) -> Result<ThreadState> {
	let Some(row) = row else {
		return Ok(ThreadState::Plain);
	};
	type Time = Option<chrono::DateTime<chrono::Utc>>;
	if row.try_get::<Time>("deleted_at")?.is_some() {
		return Err(Error::NotFound("thread".into()));
	}
	if row.try_get::<Time>("archived_at")?.is_some() {
		return Err(Error::Conflict("thread is archived".into()));
	}
	let closed = row.try_get::<Time>("closed_at")?.is_some();
	if row.try_get::<Option<Uuid>>("card_thread_id")?.is_some() && read_only(tx, thread).await? {
		return Err(Error::Conflict("This nested Thread is read-only.".into()));
	}
	Ok(if closed {
		ThreadState::Closed
	} else {
		ThreadState::Open
	})
}

pub(crate) async fn closed(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<bool> {
	Ok(matches!(check(tx, thread).await?, ThreadState::Closed))
}

/// Some metadata writes share the message.create permission. Only the message
/// itself may be recorded after the Root Task closes.
pub(crate) async fn require_open(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<()> {
	if closed(tx, thread).await? {
		return Err(Error::Conflict("thread is closed".into()));
	}
	Ok(())
}

pub(crate) async fn request_reopen(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
	sender: &str,
	content: &str,
	key: &str,
) -> Result<Message> {
	// A request cannot continue without the files it worked on. Refuse before
	// any Conductor call instead of asking it to decide (#724 decision 6).
	super::scratch::require_thread_space(&mut **tx, thread).await?;
	let audience = crate::store::Store::resolve_thread_audience(&mut **tx, thread).await?;
	let (message, inserted) = crate::apps::workspaces::models::Message::publish_message_keyed(
		&mut **tx,
		crate::apps::workspaces::models::NewMessage {
			thread,
			sender,
			content,
			key: Some(key),
			publisher: Publisher::Person,
			cause: None,
		},
		audience,
	)
	.await?;
	if !inserted {
		return Ok(message);
	}
	let sql = Query::update()
		.table(Alias::new("messages"))
		.value(Alias::new("reopen_status"), "pending")
		.and_where(Expr::col("id").eq(Expr::value(message.id)))
		.and_where(Expr::col("reopen_status").is_null())
		.to_string(PostgresQueryBuilder);
	if crate::database::native::query(&sql)
		.execute(&mut **tx)
		.await?
		.rows_affected()
		== 1
	{
		store
			.event(
				tx,
				Some(thread),
				"thread.reopen_requested",
				serde_json::json!({"message_id":message.id}),
			)
			.await?;
	}
	Ok(message)
}

/// Called by the Conductor in its admission transaction. A decision names the
/// exact pending message, so an earlier decision cannot reopen a later closure.
pub(crate) async fn decide_reopen(
	store: &crate::store::Store,
	access: &mut Access,
	thread: Uuid,
	message: Uuid,
	decline: Option<&str>,
) -> Result<()> {
	access.require_thread(thread, "thread.read").await?;
	if !access.allowed(thread, "thread.update").await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	settle_pending(store, access, thread, message, decline).await
}

pub(crate) async fn settle_pending(
	store: &crate::store::Store,
	access: &mut Access,
	thread: Uuid,
	message: Uuid,
	decline: Option<&str>,
) -> Result<()> {
	if !closed(&mut access.tx, thread).await? {
		return Err(Error::Conflict("thread is open".into()));
	}
	if let Some(reason) = decline {
		aidash_domain::nonempty(reason, "reason")?;
	}
	let sql = Query::update()
		.table(Alias::new("messages"))
		.value(
			Alias::new("reopen_status"),
			if decline.is_some() {
				"declined"
			} else {
				"accepted"
			},
		)
		.and_where(Expr::col("id").eq(Expr::value(message)))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("reopen_status").eq("pending"))
		.to_string(PostgresQueryBuilder);
	if crate::database::native::query(&sql)
		.execute(&mut **access.tx)
		.await?
		.rows_affected()
		!= 1
	{
		return Err(Error::Conflict("no pending request to reopen".into()));
	}
	let kind = if decline.is_some() {
		"thread.reopen_declined"
	} else {
		let task = latest_root(access, thread)
			.await?
			.ok_or_else(|| Error::Conflict("missing Root Task".into()))?;
		if Ending::from_root(task.status).is_none() {
			return Err(Error::Conflict("Root Task has not ended".into()));
		}
		crate::database::lock_order::execute_update_for_mode(
			&mut **access.tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(thread)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(Alias::new("closed_at"), Expr::cust("NULL"))
					.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
					.and_where(Expr::col("id").eq(Expr::value(thread)));
			},
		)
		.await?;
		let affected = crate::database::lock_order::execute_update_for_mode(
			&mut **access.tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task.id)],
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("status"), "OPEN")
					.value_expr(Alias::new("owner"), Expr::cust("NULL"))
					.value_expr(Alias::new("completion_key"), Expr::cust("NULL"))
					.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
					.and_where(Expr::col("id").eq(Expr::value(task.id)))
					.and_where(Expr::col("revision").eq(task.revision));
			},
		)
		.await?;
		if affected != 1 {
			return Err(Error::Conflict("Root Task changed".into()));
		}
		let sql = Query::update()
			.table(Alias::new("messages"))
			.value(Alias::new("reopen_status"), "superseded")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("reopen_status").eq("pending"))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&sql)
			.execute(&mut **access.tx)
			.await?;
		"thread.reopened"
	};
	store
		.event(
			&mut access.tx,
			Some(thread),
			kind,
			serde_json::json!({"message_id":message,"reason":decline}),
		)
		.await?;
	Ok(())
}

pub(crate) struct RequestContext {
	pub references: Vec<Reference>,
	pub playbooks: Option<serde_json::Value>,
	/// The Playbooks' whole documents in the reference envelope, for the
	/// Conductor's first input (contract section 3). Filled by the worker, not
	/// by this repository read.
	pub playbook_envelopes: Option<serde_json::Value>,
}

/// Supply the requester's captured context and team choice to the Conductor.
pub(crate) async fn request_context(access: &mut Access, thread: Uuid) -> Result<RequestContext> {
	access.require_thread(thread, "thread.read").await?;
	let sql = Query::select()
		.columns(["reference_snapshots", "playbooks"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("created_by").eq(access.identity.subject.as_str()))
		.and_where(Expr::col("conducted").eq(true))
		.and_where(Expr::col("deleted_at").is_null())
		.to_string(PostgresQueryBuilder);
	let row = crate::database::native::query(&sql)
		.fetch_optional(&mut **access.tx)
		.await?
		.ok_or_else(|| Error::NotFound("conducted Thread".into()))?;
	Ok(RequestContext {
		references: serde_json::from_value(row.try_get("reference_snapshots")?)?,
		playbooks: row.try_get("playbooks")?,
		playbook_envelopes: None,
	})
}

/// The Run keeps its Home ids for grant callbacks. Its Card and Root Task have private,
/// receiver-generated ids and are created once under the admission's activation lock.
pub(crate) async fn receive(
	access: &mut Access,
	f: &crate::federation::Federation,
	receiver: &aidash_domain::nodes::NodeName,
	admission: Uuid,
	description: &aidash_domain::federation::execution::Description,
) -> Result<()> {
	use aidash_application::threads::mutations;
	use aidash_domain::NewTask;
	let Some(handoff) = description
		.node_handoff
		.as_ref()
		.filter(|handoff| handoff.agent.is_none())
	else {
		return Ok(());
	};
	if received_root(access, admission).await?.is_some() {
		return Ok(());
	}
	let mut writes = crate::bootstrap::thread_mutations(access, &f.store);
	writes.scratch_policy = Some(&f.config.scratch_policy);
	let thread = mutations::create(
		&mut writes,
		Uuid::new_v4(),
		&description.task.title,
		Some(receiver),
	)
	.await?;
	let root = mutations::create_task(
		&mut writes,
		thread.id,
		&NewTask {
			task_model: description.inspection.task_model.clone(),
			title: description.task.title.clone(),
			description: description.task.description.clone(),
			goal: Some(handoff.goal.clone()),
			requirements: serde_json::json!({}),
			dependencies: vec![],
			parent_id: None,
		},
		None,
	)
	.await?;
	// Only the requester and recipients admitted under the receiving Node's own policy can read this Card.
	// An incoming request cannot resolve local Card references or inherit the Home's Scratch Space.
	crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("incoming_admission"), admission)
				.value(Alias::new("conducted"), true)
				.value(Alias::new("node_readable"), false)
				.and_where(Expr::col("id").eq(Expr::value(thread.id)));
		},
	)
	.await?;
	access.tx.forget_thread_owner(thread.id);
	let agent = &description.inspection.binding_snapshot.agent;
	let owner = aidash_domain::qualified_agent(
		&f.config.deployment.node(receiver.clone()),
		&agent.id,
		&agent.version,
	);
	// The grant already creates its one execution. claim_in would start a second Run.
	crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(root.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("owner"), owner)
				.value(Alias::new("status"), "RUNNING")
				.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(root.id)));
		},
	)
	.await?;
	f.store
		.event(
			&mut access.tx,
			Some(thread.id),
			"thread.node_handoff_received",
			serde_json::json!({"source_node":description.source_node,"task_id":root.id}),
		)
		.await?;
	Ok(())
}

pub(crate) async fn received_root(access: &mut Access, admission: Uuid) -> Result<Option<Task>> {
	match receiving_thread(&mut **access.tx, admission).await? {
		Some(id) => latest_root(access, id).await,
		None => Ok(None),
	}
}

pub(crate) async fn receiving_thread(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	admission: Uuid,
) -> Result<Option<Uuid>> {
	crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("incoming_admission").eq(Expr::value(admission)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// The receiver's Run holds Home Task ids. Close its private Root Task in the same
/// transaction that fails or cancels the Run, including a cancellation before its next step.
pub(crate) async fn stop_received(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	store: &crate::store::Store,
	run: &aidash_domain::RunMetadata,
	phase: aidash_domain::RunPhase,
) -> Result<()> {
	if run.agent_id != aidash_domain::tool::conductor::ID || run.is_local(store.deployment.as_str())
	{
		return Ok(());
	}
	let status = match phase {
		aidash_domain::RunPhase::Failed => aidash_domain::TaskStatus::Failed,
		aidash_domain::RunPhase::Cancelled => aidash_domain::TaskStatus::Cancelled,
		_ => return Ok(()),
	};
	let card = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("incoming_admission").eq(Expr::value(run.id)))
		.to_owned();
	// The Run refers to its remote Home. Only the receiving Thread's
	// private root participates in this local terminal transition.
	let Some(root) = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("tasks")
			.and_where(Expr::col("thread_id").in_subquery(card.clone()))
			.and_where(Expr::col("parent_id").is_null())
			.and_where(Expr::col("owner").eq(run.executor_subject(store.deployment.as_str())))
			.and_where(Expr::col("status").is_in(["CLAIMED", "RUNNING", "BLOCKED"]))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	else {
		return Ok(());
	};
	let locked = crate::apps::execution::repositories::store::finalization::task(tx, root).await?;
	crate::apps::execution::repositories::store::finalization::terminal(tx, &locked).await?;
	let mut update = Query::update();
	update
		.and_where(Expr::col("id").eq(Expr::value(root)))
		.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
		.and_where(Expr::col("thread_id").in_subquery(card))
		.and_where(Expr::col("parent_id").is_null())
		.and_where(Expr::col("owner").eq(run.executor_subject(store.deployment.as_str())))
		.and_where(Expr::col("status").is_in(["CLAIMED", "RUNNING", "BLOCKED"]));
	// The Run works on the Home's Task, so this Root Task ends on an attempt of
	// its own, for the reason the Run ended. The verdict that ended it names the
	// Home's attempt and is only quoted here.
	let attempt = terminal_port::attempt_in(&mut *tx, &locked, None).await?;
	let ending = terminal_port::Ending {
		evidence: AttemptEvidence {
			causes: Some(&run.causes),
			unidentified_verdict: true,
			..AttemptEvidence::default()
		},
		..terminal_port::Ending::default()
	};
	let task = terminal_port::end_task_in(&mut *tx, &locked, attempt, status, &ending, &mut update)
		.await?;
	if let Some(task) = task {
		crate::apps::execution::repositories::task_pods::stint::park_pending(tx, &task).await?;
		store
			.event_in_executor(
				tx,
				Some(task.thread_id),
				"task.updated",
				serde_json::json!(task),
			)
			.await?;
	}
	Ok(())
}
