//! Bounded dashboard candidate queries in the caller's authorization transaction.
use super::Reads;
use aidash_application::{
	Error, Result,
	ports::authorization::state::{ThreadListingScope, ThreadStateScope},
};
use aidash_domain::{
	Conversation, HumanRequest, RunInspection, RunMetadata, Task, Thread,
	policy::Resource,
	registry::{Entry, Search},
	run_state::RawRun,
	threads::TaskPage,
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Condition, Expr, ExprTrait as _, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder as _, SelectStatement,
};
use uuid::Uuid;

#[async_trait]
impl ThreadListingScope for Reads<'_> {
	async fn visible(&mut self, action: &str) -> Result<Vec<Uuid>> {
		aidash_application::authorization::threads::visible(self, action).await
	}
	async fn task_page(&mut self, ids: &[Uuid], offset: u64) -> Result<TaskPage> {
		aidash_application::authorization::projection::task_page(self, ids, offset).await
	}
}

pub(crate) struct StateReads<'a> {
	pub access: &'a mut crate::apps::identity::services::access::Access,
	pub federation: &'a crate::federation::Federation,
}
/// Identify only local conducted Threads. A direct Thread or a Run admitted
/// from a remote owner keeps the existing candidate and cursor semantics.
pub(super) fn conducted_candidate(table: &str) -> reinhardt::query::SimpleExpr {
	let id = if table == "threads" {
		"id"
	} else {
		"thread_id"
	};
	Expr::subquery(
		Query::select()
			.column((Alias::new("card_thread"), Alias::new("id")))
			.from_as(Alias::new("threads"), Alias::new("card_thread"))
			.and_where(
				Expr::col((Alias::new("card_thread"), Alias::new("id")))
					.equals((Alias::new(table), Alias::new(id))),
			)
			.and_where(
				Expr::col((Alias::new("card_thread"), Alias::new("conducted")))
					.eq(true)
					.or(
						Expr::col((Alias::new("card_thread"), Alias::new("card_thread_id")))
							.is_not_null(),
					),
			)
			.to_owned(),
	)
	.into()
}

/// State cursors contain candidate ids. Resolve conducted visibility before
/// selecting even the last candidate; keep each database read bounded.
pub(super) async fn readable_window<T: crate::database::Record>(
	access: &mut crate::authorization::access::Access,
	mut query: SelectStatement,
	table: &str,
	order: &str,
) -> crate::Result<Vec<T>> {
	use aidash_application::authorization::bounded_reads::PAGE_SIZE;
	query.expr_as(conducted_candidate(table), Alias::new("conducted_id"));
	query.limit(PAGE_SIZE as u64);
	let mut visible = Vec::new();
	let mut after = None;
	loop {
		let mut window = query.clone();
		if let Some((at, id)) = after {
			window.and_where(
				Expr::col(Alias::new(order))
					.lt(Expr::value(at))
					.or(Expr::col(Alias::new(order))
						.eq(Expr::value(at))
						.and(Expr::col("id").lt(Expr::value(id)))),
			);
		}
		let rows = crate::database::native::query(&window.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **access.tx)
			.await?;
		let more = rows.len() == PAGE_SIZE;
		for row in rows {
			after = Some((
				row.try_get::<chrono::DateTime<chrono::Utc>>(order)?,
				row.try_get::<Uuid>("id")?,
			));
			if let Some(thread) = row.try_get::<Option<Uuid>>("conducted_id")?
				&& !access.allowed(thread, "thread.read").await?
			{
				continue;
			}
			visible.push(T::decode(&row)?);
			if visible.len() == PAGE_SIZE {
				return Ok(visible);
			}
		}
		if !more {
			break;
		}
	}
	Ok(visible)
}
impl StateReads<'_> {
	fn candidates(&self, table: &str, node: Option<&str>, order: &str) -> SelectStatement {
		let mut q = Query::select();
		q.column(Asterisk)
			.from(Alias::new(table))
			.and_where(
				Expr::col(Alias::new("tenant"))
					.eq(Expr::value(self.access.identity.tenant.clone())),
			)
			.order_by(Alias::new(order), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(50);
		// A peer's Run may have no local Thread. Only local, creator-only
		// conducted Threads should disappear before the disclosure window.
		if table == "threads" {
			q.and_where(Expr::col("deleted_at").is_null()).and_where(
				Expr::col("conducted")
					.eq(false)
					.and(Expr::col("card_thread_id").is_null())
					.or(Expr::col("node_readable").eq(true))
					.or(Expr::col("created_by").eq(self.access.identity.subject.as_str())),
			);
		} else {
			let private = Query::select()
				.expr(Expr::value(1))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").equals((Alias::new(table), Alias::new("thread_id"))))
				.and_where(
					Expr::col("conducted")
						.eq(true)
						.or(Expr::col("card_thread_id").is_not_null()),
				)
				.and_where(Expr::col("node_readable").eq(false))
				.and_where(Expr::col("created_by").ne(self.access.identity.subject.as_str()))
				.to_owned();
			q.and_where(Expr::exists(private).not());
		}
		if let Some(node) = node {
			if table == "threads" {
				q.and_where(Expr::col("node").eq(node));
			} else {
				let ids = Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(self.access.identity.tenant.as_str()))
					.and_where(Expr::col("node").eq(node))
					.to_owned();
				q.and_where(Expr::col("thread_id").in_subquery(ids));
			}
		}
		q
	}
}
impl aidash_application::ports::authorization::visibility::RowOutcome for StateReads<'_> {
	fn begin_row(&mut self) {
		self.access.begin_row();
	}
	fn row_silence(&self) -> Option<String> {
		self.access.row_silence()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.access.take_row_silence()
	}
	fn set_row_silence(&mut self, node: Option<String>) {
		self.access.set_row_silence(node);
	}
}
#[async_trait]
impl ThreadStateScope for StateReads<'_> {
	async fn allowed(&mut self, id: Uuid, action: &str) -> Result<bool> {
		self.access.allowed(id, action).await.map_err(Into::into)
	}
	async fn prepare_threads(&mut self, threads: &[Uuid]) -> Result<()> {
		self.access
			.prepare_state_threads(threads)
			.await
			.map_err(Into::into)
	}
	async fn registry(&mut self) -> Result<Vec<Entry>> {
		aidash_application::authorization::catalog::list(
			&mut crate::bootstrap::catalog_scope(self.access),
			&Search::default(),
		)
		.await
	}
	async fn latest_visible_events(
		&mut self,
		node: Option<&str>,
		before: i64,
	) -> Result<aidash_application::authorization::projection::EventRead> {
		super::projection::state_events(
			&mut crate::bootstrap::run_visibility_scope(self.access),
			node,
			before,
		)
		.await
	}
	async fn thread_candidates(
		&mut self,
		node: Option<&str>,
		cursor: Option<Uuid>,
	) -> Result<Vec<Uuid>> {
		let mut q = self.candidates("threads", node, "created_at");
		if let Some(id) = cursor {
			let mut position = self.candidates("threads", node, "created_at");
			position.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
			let row = readable_window::<Thread>(self.access, position, "threads", "created_at")
				.await?
				.pop();
			let at = row
				.ok_or_else(|| Error::Invalid("invalid cursor".into()))?
				.created_at;
			q.cond_where(
				Condition::any()
					.add(Expr::col(Alias::new("created_at")).lt(Expr::value(at)))
					.add(
						Condition::all()
							.add(Expr::col(Alias::new("created_at")).eq(Expr::value(at)))
							.add(Expr::col(Alias::new("id")).lt(Expr::value(id))),
					),
			);
		}
		let rows: Vec<Thread> = readable_window(self.access, q, "threads", "created_at").await?;
		Ok(rows.into_iter().map(|row| row.id).collect())
	}
	async fn thread_rows(&mut self, ids: &[Uuid]) -> Result<Vec<Thread>> {
		let q = Query::select()
			.column(Asterisk)
			.from(Alias::new("threads"))
			.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.to_string(PostgresQueryBuilder);
		aidash_server::database::query_as(&q)
			.fetch_all(&mut **self.access.tx)
			.await
			.map_err(Into::into)
	}
	async fn task_candidates(&mut self, node: Option<&str>) -> Result<Vec<Task>> {
		let q = self.candidates("tasks", node, "created_at");
		readable_window(self.access, q, "tasks", "created_at")
			.await
			.map_err(Into::into)
	}
	async fn run_candidates(&mut self, node: Option<&str>) -> Result<Vec<RawRun>> {
		let q = self
			.candidates("task_executions", node, "updated_at")
			.to_owned();
		readable_window(self.access, q, "task_executions", "updated_at")
			.await
			.map_err(Into::into)
	}
	async fn pending_human_candidates(&mut self, node: Option<&str>) -> Result<Vec<HumanRequest>> {
		let q = self
			.candidates("human_requests", node, "created_at")
			.and_where(Expr::col(Alias::new("response")).is_null())
			.to_owned();
		readable_window(self.access, q, "human_requests", "created_at")
			.await
			.map_err(Into::into)
	}
	async fn conversation_candidates(&mut self, node: Option<&str>) -> Result<Vec<Conversation>> {
		let q = self
			.candidates("conversations", node, "created_at")
			.and_where(
				crate::apps::workspaces::models::Conversation::current_target(Expr::col(
					"target_kind",
				)),
			)
			.to_owned();
		readable_window(self.access, q, "conversations", "created_at")
			.await
			.map_err(Into::into)
	}
	async fn prepare_tasks(&mut self, tasks: &[Task]) -> Result<()> {
		self.access
			.prepare_state_tasks(tasks)
			.await
			.map_err(Into::into)
	}
	async fn person_visible_task(&mut self, row: &Task) -> Result<bool> {
		self.access
			.person_visible_task(row)
			.await
			.map_err(Into::into)
	}
	async fn prepare_runs(&mut self, runs: &[RunMetadata]) -> Result<()> {
		self.access
			.prepare_state_runs(runs)
			.await
			.map_err(Into::into)
	}
	async fn person_visible_run(&mut self, row: &RunMetadata) -> Result<bool> {
		self.access
			.person_visible_run(row.clone())
			.await
			.map_err(Into::into)
	}
	async fn visible_run(&mut self, id: Uuid) -> Result<Option<RunInspection>> {
		match crate::apps::identity::repositories::execution::details::visible_within_state(
			self.federation,
			self.access,
			id,
		)
		.await
		{
			Ok(run) => Ok(Some(run)),
			Err(Error::Forbidden) => Ok(None),
			Err(error) => Err(error),
		}
	}
	async fn visible_runs(
		&mut self,
		ids: &[Uuid],
	) -> Result<aidash_application::ports::authorization::state::VisibleRuns> {
		crate::apps::identity::repositories::execution::details::visible_many_within_state(
			self.federation,
			self.access,
			ids,
		)
		.await
	}
	async fn human_resource(&mut self, row: &HumanRequest) -> Result<Resource> {
		self.access.human_resource(row).await.map_err(Into::into)
	}
	async fn conversation_resource(&mut self, row: &Conversation) -> Result<Resource> {
		self.access
			.conversation_resource(row)
			.await
			.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
}
