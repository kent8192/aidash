//! Keyset candidate queries and their live authorization transaction.
use crate::{apps::identity::services::access::Access, federation::Federation};
use aidash_application::{
	Error, Result,
	authorization::bounded_reads::{HumanState, PAGE_SIZE},
	ports::authorization::bounded_reads::Scope,
};
use aidash_domain::{HumanRequest, RunInspection, RunMetadata, policy::Resource};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Condition, Expr, ExprTrait as _, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder as _, SimpleExpr,
};
use uuid::Uuid;

pub(crate) struct Reads<'a> {
	pub federation: &'a Federation,
	pub access: &'a mut Access,
	pub task_thread: Option<Uuid>,
	pub selected_run: Option<RunInspection>,
	pub node: Option<&'a str>,
}

impl Reads<'_> {
	/// One Run's disclosure, with the authority as it is: a row of a list leaves
	/// a silent Node alone for a while, a named Run does not.
	async fn run_row(&mut self, id: Uuid) -> Result<RunInspection> {
		let run = crate::apps::identity::repositories::execution::details::visible_within(
			self.federation,
			self.access,
			id,
		)
		.await?;
		if !run.is_local(self.federation.config.deployment.as_str())
			&& !self
				.access
				.allowed(run.thread_id, "thread.read")
				.await
				.map_err(Error::from)?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		self.selected_run = Some(run.clone());
		Ok(run)
	}

	async fn cursor(
		&mut self,
		table: &str,
		id: Uuid,
		owner: Option<(&str, Uuid)>,
		threads: &[Uuid],
	) -> Result<DateTime<Utc>> {
		let mut query = Query::select();
		query
			.column(Alias::new("created_at"))
			.from(Alias::new(table))
			.and_where(
				Expr::col(Alias::new("tenant"))
					.eq(Expr::value(self.access.identity.tenant.clone())),
			)
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
		if let Some((column, owner)) = owner {
			query.and_where(Expr::col(Alias::new(column)).eq(Expr::value(owner)));
		}
		if !threads.is_empty() {
			query.and_where(thread_filter(threads));
		}
		if let Some(node) = self.node {
			query.and_where(node_filter(&self.access.identity.tenant, node));
		}
		query.expr_as(
			super::state::conducted_candidate(table),
			Alias::new("conducted_id"),
		);
		let row = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **self.access.tx)
			.await
			.map_err(Error::from)?
			.ok_or_else(|| Error::Invalid("invalid cursor".into()))?;
		if let Some(id) = row
			.try_get::<Option<Uuid>>("conducted_id")
			.map_err(Error::from)?
			&& !self.access.allowed(id, "thread.read").await?
		{
			return Err(Error::Invalid("invalid cursor".into()));
		}
		row.try_get("created_at").map_err(Into::into)
	}
}

impl aidash_application::ports::authorization::visibility::RowOutcome for Reads<'_> {
	fn begin_row(&mut self) {
		self.access.begin_row();
	}
	fn row_silence(&self) -> Option<String> {
		self.access.row_silence()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.access.take_row_silence()
	}
}

#[async_trait]
impl Scope for Reads<'_> {
	async fn require_thread(&mut self, id: Uuid) -> Result<()> {
		self.access
			.require_thread(id, "thread.read")
			.await
			.map_err(Into::into)
	}
	async fn thread_runs(
		&mut self,
		thread: Uuid,
		live: bool,
		cursor: Option<Uuid>,
	) -> Result<Vec<RunMetadata>> {
		// orm-query-exception: keyset page projected into RunMetadata on the authorization transaction.
		let mut q = Query::select();
		q.columns(crate::database::RUN_METADATA_COLUMNS.iter().copied())
			.from(Alias::new("task_executions"))
			.and_where(
				Expr::col(Alias::new("tenant"))
					.eq(Expr::value(self.access.identity.tenant.clone())),
			)
			.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
			.order_by(Alias::new("updated_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(PAGE_SIZE as u64);
		if live {
			q.and_where(Expr::col(Alias::new("phase")).is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
			]));
		}
		if let Some(id) = cursor {
			let mut position = Query::select();
			position
				.column(Alias::new("updated_at"))
				.from(Alias::new("task_executions"))
				.and_where(
					Expr::col(Alias::new("tenant"))
						.eq(Expr::value(self.access.identity.tenant.clone())),
				)
				.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
			let at: DateTime<Utc> =
				crate::database::native::query_scalar(&position.to_string(PostgresQueryBuilder))
					.scalar_optional(&mut **self.access.tx)
					.await
					.map_err(Error::from)?
					.ok_or_else(|| Error::Invalid("invalid cursor".into()))?;
			q.cond_where(
				Condition::any()
					.add(Expr::col(Alias::new("updated_at")).lt(Expr::value(at)))
					.add(
						Condition::all()
							.add(Expr::col(Alias::new("updated_at")).eq(Expr::value(at)))
							.add(Expr::col(Alias::new("id")).lt(Expr::value(id))),
					),
			);
		}
		aidash_server::database::query_as(&q.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **self.access.tx)
			.await
			.map_err(Into::into)
	}
	async fn require_task(&mut self, id: Uuid) -> Result<()> {
		// The parent Task is a read of one thing, even inside a list: it always
		// asks the Node, and a Node that does not answer stays `503` (#770).
		let lists = std::mem::replace(&mut self.access.lists, false);
		let task = self.access.task_read(id).await;
		self.access.lists = lists;
		let task = task.map_err(Error::from)?;
		self.access
			.require_thread(task.thread_id, "thread.read")
			.await
			.map_err(Error::from)?;
		self.task_thread = Some(task.thread_id);
		Ok(())
	}
	async fn require_run(&mut self, id: Uuid) -> Result<RunInspection> {
		// The Run a request names is a read of one thing too (#770).
		let lists = std::mem::replace(&mut self.access.lists, false);
		let run = self.run_row(id).await;
		self.access.lists = lists;
		run
	}
	async fn visible_run(&mut self, id: Uuid) -> Result<Option<RunInspection>> {
		match self.run_row(id).await {
			Ok(run) => Ok(Some(run)),
			Err(Error::ForbiddenBecause(_)) => Ok(None),
			Err(error) => Err(error),
		}
	}
	async fn runs(&mut self, task: Uuid, cursor: Option<Uuid>) -> Result<Vec<RunMetadata>> {
		let threads = [self.task_thread.ok_or_else(|| {
			Error::Internal("runs were listed before their task was read".into())
		})?];
		let position = match cursor {
			Some(id) => Some((
				self.cursor("task_executions", id, Some(("task_id", task)), &threads)
					.await?,
				id,
			)),
			None => None,
		};
		// orm-query-exception: keyset page projected into RunMetadata on the authorization transaction.
		let mut query = Query::select();
		query
			.columns(crate::database::RUN_METADATA_COLUMNS.iter().copied())
			.from(Alias::new("task_executions"))
			.and_where(
				Expr::col(Alias::new("tenant"))
					.eq(Expr::value(self.access.identity.tenant.clone())),
			)
			.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(task)))
			.and_where(thread_filter(&threads))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(PAGE_SIZE as u64);
		if let Some((at, id)) = position {
			query.cond_where(before(at, id));
		}
		aidash_server::database::query_as(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **self.access.tx)
			.await
			.map_err(Into::into)
	}
	async fn humans(
		&mut self,
		run: Option<Uuid>,
		state: HumanState,
		cursor: Option<Uuid>,
	) -> Result<Vec<HumanRequest>> {
		let threads = if run.is_some() {
			vec![
				self.selected_run
					.as_ref()
					.ok_or_else(|| {
						Error::Internal(
							"a run's human requests were listed before the run was read".into(),
						)
					})?
					.thread_id,
			]
		} else {
			vec![]
		};
		let position = match cursor {
			Some(id) => Some((
				self.cursor(
					"human_requests",
					id,
					run.map(|run| ("run_id", run)),
					&threads,
				)
				.await?,
				id,
			)),
			None => None,
		};
		let mut query = Query::select();
		query
			.column(Asterisk)
			.from(Alias::new("human_requests"))
			.and_where(
				Expr::col(Alias::new("tenant"))
					.eq(Expr::value(self.access.identity.tenant.clone())),
			)
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(PAGE_SIZE as u64);
		if !threads.is_empty() {
			query.and_where(thread_filter(&threads));
		}
		if let Some(node) = self.node {
			query.and_where(node_filter(&self.access.identity.tenant, node));
		}
		if let Some(id) = run {
			query.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(id)));
		}
		match state {
			HumanState::Pending => {
				query.and_where(Expr::col(Alias::new("response")).is_null());
			}
			HumanState::Answered => {
				query.and_where(Expr::col(Alias::new("response")).is_not_null());
			}
			HumanState::All => {}
		}
		if let Some((at, id)) = position {
			query.cond_where(before(at, id));
		}
		super::state::readable_window(self.access, query, "human_requests", "created_at")
			.await
			.map_err(Into::into)
	}
	async fn addressed_to_reader(&mut self, id: Uuid) -> Result<bool> {
		let recipient =
			crate::apps::execution::models::HumanRequest::recipient(self.access.tx.as_mut(), id)
				.await?;
		Ok(recipient.as_deref() == Some(self.access.identity.subject.as_str()))
	}
	async fn thread_allowed(&mut self, id: Uuid) -> Result<bool> {
		self.access
			.allowed(id, "thread.read")
			.await
			.map_err(Into::into)
	}
	async fn human_resource(&mut self, request: &HumanRequest) -> Result<Resource> {
		self.access
			.human_resource(request)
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

fn thread_filter(threads: &[Uuid]) -> SimpleExpr {
	Expr::col(Alias::new("thread_id")).is_in(threads.iter().copied().map(Expr::value))
}

fn before(at: DateTime<Utc>, id: Uuid) -> Condition {
	Condition::any()
		.add(Expr::col(Alias::new("created_at")).lt(Expr::value(at)))
		.add(
			Condition::all()
				.add(Expr::col(Alias::new("created_at")).eq(Expr::value(at)))
				.add(Expr::col(Alias::new("id")).lt(Expr::value(id))),
		)
}

fn node_filter(tenant: &str, node: &str) -> SimpleExpr {
	Expr::col(Alias::new("thread_id"))
		.in_subquery(
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.to_owned())))
				.and_where(Expr::col(Alias::new("node")).eq(Expr::value(node.to_owned())))
				.to_owned(),
		)
		.into()
}
