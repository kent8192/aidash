//! Queries preserve ordering, bounds, typed decoding and the caller's transaction.
use super::Reads;
use crate::Result as NativeResult;
use aidash_application::{
	Result,
	authorization::projection::{EVENT_PROJECTION_PAGE, EVENT_SCAN_LIMIT, EventRead},
	ports::authorization::{projection::ThreadProjection, visibility::RunVerdicts},
};
use aidash_domain::{
	Event, Message, Task, Thread, ThreadSnapshot, policy::Resource,
	provider::progress::MARKER_PREFIX,
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, BinOper, ColumnRef, Condition, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr, types::PgBinOper,
};
use serde_json::json;
use uuid::Uuid;
pub(crate) fn event_scope(include_marketplace: bool, tenant: &str, threads: &[Uuid]) -> Condition {
	let scope = Condition::any()
		.add(Expr::col(Alias::new("thread_id")).is_in(threads.iter().copied().map(Expr::value)));
	if include_marketplace {
		scope
			.add(
				Condition::all()
					.add(Expr::col(Alias::new("thread_id")).is_null())
					.add(Expr::col(Alias::new("kind")).is_in([
						"provider_credential.created",
						"provider_credential.rotated",
						"provider_credential.revoked",
						"provider_credential.deleted",
						"provider_credential.cleanup_completed",
						"provider_credential_binding.updated",
					]))
					.add(Expr::cust("data->>'tenant'").eq(Expr::value(tenant))),
			)
			.add(
				Condition::all()
					.add(Expr::col(Alias::new("thread_id")).is_null())
					.add(Expr::col(Alias::new("kind")).like("marketplace.%"))
					.add(
						Expr::col(Alias::new("kind"))
							.ne(reinhardt::query::Expr::value("marketplace.audit")),
					)
					.add(
						Condition::any()
							.add(
								Expr::cust("data->>'tenant'")
									.eq(reinhardt::query::Expr::value(tenant)),
							)
							.add(
								Expr::cust("data->>'key'").in_subquery(
									Query::select()
										.column(Alias::new("key"))
										.from_as(
											Alias::new("marketplace_audiences"),
											Alias::new("audience"),
										)
										.and_where(
											Expr::cust("audience.document->'tenants'").binary(
												BinOper::PgOperator(PgBinOper::Contains),
												Expr::val(json!([tenant])),
											),
										)
										.to_owned(),
								),
							),
					),
			)
	} else {
		scope
	}
}
#[async_trait]
impl ThreadProjection for Reads<'_> {
	async fn ledger(&mut self) -> Result<Option<aidash_domain::provenance::Ledger>> {
		let Some(run) = self.access.read_run else {
			return Ok(None);
		};
		crate::apps::identity::services::run_inputs::ledger(&mut **self.access.tx, run)
			.await
			.map(Some)
			.map_err(Into::into)
	}
	async fn person_visible_task(&mut self, row: &Task) -> Result<bool> {
		Box::pin(self.access.person_visible_task(row))
			.await
			.map_err(Into::into)
	}
	async fn message_attachments(
		&mut self,
		thread: Uuid,
		messages: &[Uuid],
	) -> Result<Vec<aidash_domain::media::MessageAttachment>> {
		super::attachment_metadata(self.access, thread, messages).await
	}
	async fn person_visible_message(&mut self, row: &Message) -> Result<bool> {
		Box::pin(self.access.person_visible_message(row))
			.await
			.map_err(Into::into)
	}
	async fn event_visible(&mut self, row: &Event, runs: &mut RunVerdicts) -> Result<bool> {
		Box::pin(self.access.event_visible_in(row, runs))
			.await
			.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn track(&mut self, snapshot: &ThreadSnapshot) -> Result<()> {
		self.access
			.track_snapshot(snapshot)
			.await
			.map_err(Into::into)
	}
	async fn task_rows(&mut self, threads: &[Uuid], cursor: u64) -> Result<Vec<Task>> {
		let result: NativeResult<Vec<Task>> = async {
			let rows: Vec<Task> = aidash_server::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("tasks"))
					.and_where(
						Expr::col(Alias::new("thread_id"))
							.is_in(threads.iter().copied().map(Expr::value)),
					)
					.order_by(Alias::new("created_at"), Order::Desc)
					.order_by(Alias::new("id"), Order::Desc)
					.limit(500)
					.offset(cursor)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **self.access.tx)
			.await?;
			Ok(rows)
		}
		.await;
		let rows: Vec<Task> = result.map_err(aidash_application::Error::from)?;
		self.prepare_task_rows(&rows).await?;
		Ok(rows)
	}
	/// Inference markers are display-only; skipping them here also spares each
	/// a full Run visibility evaluation per projection.
	async fn event_rows(
		&mut self,
		threads: &[Uuid],
		include_marketplace: bool,
		cursor: i64,
		page_size: usize,
	) -> Result<Vec<Event>> {
		let result: NativeResult<Vec<Event>> = async {
			let rows: Vec<Event> = aidash_server::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("events"))
					.and_where(event_scope(
						include_marketplace,
						&self.access.identity.tenant,
						threads,
					))
					.and_where(
						Expr::col(Alias::new("kind"))
							.not_like(Expr::value(format!("{MARKER_PREFIX}%"))),
					)
					.and_where(Expr::col(Alias::new("sequence")).lt(Expr::value(cursor)))
					.order_by(Alias::new("sequence"), Order::Desc)
					.limit(page_size as u64)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **self.access.tx)
			.await?;
			Ok(rows)
		}
		.await;
		let rows: Vec<Event> = result.map_err(aidash_application::Error::from)?;
		if self.access.read_lookups.preload_rows {
			self.access.ensure_state_preload().await?;
			self.prepare_event_rows(&rows).await?;
		}
		Ok(rows)
	}
	async fn message_rows(&mut self, thread: Uuid, offset: u64) -> Result<Vec<Message>> {
		let result: NativeResult<Vec<Message>> = async {
			let rows: Vec<Message> = aidash_server::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("messages"))
					.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
					.order_by(Alias::new("created_at"), Order::Desc)
					.order_by(Alias::new("id"), Order::Desc)
					.limit(100)
					.offset(offset)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **self.access.tx)
			.await?;
			Ok(rows)
		}
		.await;
		let rows: Vec<Message> = result.map_err(aidash_application::Error::from)?;
		if self.access.read_lookups.preload_rows {
			self.access.prepare_state_messages(&rows).await?;
		}
		Ok(rows)
	}
	async fn thread_row(&mut self, id: Uuid) -> Result<Thread> {
		let result: NativeResult<Thread> = async {
			Ok({
				let query_bind_1 = id;
				aidash_server::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("threads"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(&mut **self.access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn thread_tasks(&mut self, id: Uuid) -> Result<Vec<Task>> {
		let result: NativeResult<Vec<Task>> = async {
			Ok({
				let query_bind_1 = id;
				aidash_server::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("tasks"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("thread_id")))
								.eq(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								)),
						)
						.order_by(Alias::new("created_at"), Order::Asc)
						.order_by(Alias::new("id"), Order::Asc)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **self.access.tx)
				.await?
			})
		}
		.await;
		let rows: Vec<Task> = result.map_err(aidash_application::Error::from)?;
		self.prepare_task_rows(&rows).await?;
		Ok(rows)
	}
}

impl Reads<'_> {
	/// The Thread detail read loads its Tasks' producers once for all of them.
	async fn prepare_task_rows(&mut self, rows: &[Task]) -> Result<()> {
		if !self.access.read_lookups.preload_rows {
			return Ok(());
		}
		self.access.ensure_state_preload().await?;
		self.access
			.prepare_state_tasks(rows)
			.await
			.map_err(aidash_application::Error::from)
	}
	/// Load the raw rows the events in `rows` will ask about: their Threads, the
	/// Runs they name and the Tasks of `task.*` events. Disclosure is unchanged;
	/// this only replaces one read per row with one read per table.
	pub(crate) async fn prepare_event_rows(&mut self, rows: &[Event]) -> Result<()> {
		self.access
			.prepare_state_threads(
				&rows
					.iter()
					.filter_map(|row| row.thread_id)
					.collect::<Vec<_>>(),
			)
			.await
			.map_err(aidash_application::Error::from)?;
		let ids: Vec<Uuid> = rows
			.iter()
			.filter_map(|event| {
				event
					.data
					.get("run_id")
					.or_else(|| {
						(event.kind == "execution.created")
							.then(|| event.data.get("id"))
							.flatten()
					})
					.and_then(serde_json::Value::as_str)
					.and_then(|id| Uuid::parse_str(id).ok())
			})
			.collect();
		if !ids.is_empty() {
			let query = Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder);
			let candidates: Vec<aidash_domain::RunMetadata> =
				aidash_server::database::query_as(&query)
					.fetch_all(&mut **self.access.tx)
					.await
					.map_err(aidash_application::Error::from)?;
			self.access
				.prepare_state_runs(&candidates)
				.await
				.map_err(aidash_application::Error::from)?;
		}
		let task_ids: Vec<Uuid> = rows
			.iter()
			.filter(|event| event.kind.starts_with("task."))
			.filter_map(|event| {
				let id = |value: &serde_json::Value| value.as_str().and_then(|id| id.parse().ok());
				id(&event.data["task"]["id"])
					.or_else(|| id(&event.data["task_id"]))
					.or_else(|| id(&event.data["id"]))
			})
			.collect();
		if !task_ids.is_empty() {
			let tasks = crate::apps::workspaces::models::Task::read_many_in(
				&mut **self.access.tx,
				&task_ids,
			)
			.await
			.map_err(aidash_application::Error::from)?;
			self.access
				.prepare_state_tasks(&tasks)
				.await
				.map_err(aidash_application::Error::from)?;
		}
		// Disclosure still checks every row. Legacy events without an ID
		// keep the full sender/content lookup and check all matches.
		let sources: Vec<_> = rows
			.iter()
			.filter_map(|event| {
				let (kind, field) = match event.kind.as_str() {
					"message.created" | "message.thread_opened" => ("message", "id"),
					kind if kind.starts_with("task.") => ("message", "message_id"),
					kind if kind.starts_with("conversation.") => ("conversation", "id"),
					_ => return None,
				};
				Some((
					event.thread_id?,
					kind.to_owned(),
					event.data[field].as_str()?.parse().ok()?,
				))
			})
			.collect();
		if !sources.is_empty() {
			self.access
				.prepare_state_sources(&sources)
				.await
				.map_err(aidash_application::Error::from)?;
		}
		Ok(())
	}
}

/// Scan state events without first listing every authorized Thread, and
/// count the events left out because a Node did not answer (#770).
pub(crate) async fn state_events(
	reads: &mut Reads<'_>,
	node: Option<&str>,
	before: i64,
) -> Result<EventRead> {
	use aidash_application::ports::authorization::visibility::RowOutcome as _;
	use aidash_domain::unconfirmed::{Kind, Tally};
	use std::collections::HashMap;
	let tenant = reads.access.identity.tenant.clone();
	let mut thread_query = Query::select();
	thread_query
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.clone())));
	if let Some(node) = node {
		thread_query.and_where(Expr::col(Alias::new("node")).eq(Expr::value(node.to_owned())));
	}
	let tenant_threads = Expr::col(Alias::new("thread_id")).in_subquery(thread_query.to_owned());
	let mut result = Vec::new();
	let mut unconfirmed = Tally::new();
	let mut checked = HashMap::new();
	let mut runs = RunVerdicts::default();
	let mut cursor = before;
	let mut partial = false;
	let mut scanned = 0;
	while scanned < EVENT_SCAN_LIMIT {
		let size = (EVENT_SCAN_LIMIT - scanned).min(EVENT_PROJECTION_PAGE);
		let mut query = Query::select();
		query
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.cond_where(event_scope(true, &tenant, &[]).add(tenant_threads.clone()))
			.and_where(
				Expr::col(Alias::new("kind")).not_like(Expr::value(format!("{MARKER_PREFIX}%"))),
			)
			.order_by(Alias::new("sequence"), Order::Desc);
		if let Some(node) = node {
			query.cond_where(
				Condition::any()
					.add(Expr::col(Alias::new("node")).is_null())
					.add(Expr::col(Alias::new("node")).eq(Expr::value(node.to_owned()))),
			);
		}
		// One extra row answers the cursor lookahead without another round trip.
		// Only the scanned page enters the disclosure checks and advances the cursor.
		let page = query
			.and_where(Expr::col(Alias::new("sequence")).lt(Expr::value(cursor)))
			.limit((size + 1) as u64)
			.to_string(PostgresQueryBuilder);
		let mut rows: Vec<Event> = aidash_server::database::query_as(&page)
			.fetch_all(&mut **reads.access.tx)
			.await
			.map_err(aidash_application::Error::from)?;
		let has_more = rows.len() > size;
		rows.truncate(size);
		scanned += rows.len();
		reads.prepare_event_rows(&rows).await?;
		let mut rows = rows.into_iter().peekable();
		while let Some(row) = rows.next() {
			cursor = row.sequence;
			if let Some(id) = row.thread_id {
				let allowed = if let Some(value) = checked.get(&id) {
					*value
				} else {
					let value = reads
						.access
						.allowed(id, "thread.read")
						.await
						.map_err(aidash_application::Error::from)?
						&& reads
							.access
							.allowed(id, "thread.events")
							.await
							.map_err(aidash_application::Error::from)?;
					checked.insert(id, value);
					value
				};
				if !allowed {
					continue;
				}
			}
			// Counted only after the reader's own `thread.read` and
			// `thread.events` passed above.
			reads.begin_row();
			let visible = ThreadProjection::event_visible(reads, &row, &mut runs).await?;
			let silence = reads.take_row_silence();
			if unconfirmed.settle_in(silence, Kind::Event, row.thread_id, visible) {
				result.push(row);
			}
			if result.len() == EVENT_PROJECTION_PAGE {
				partial = rows.peek().is_some();
				break;
			}
		}
		if result.len() == EVENT_PROJECTION_PAGE || scanned == EVENT_SCAN_LIMIT {
			partial |= has_more;
			break;
		}
		if !has_more {
			break;
		}
	}
	result.reverse();
	Ok(EventRead {
		events: result,
		cursor,
		partial,
		unconfirmed,
	})
}
