//! Read adapters preserve the original query trees and the caller's live authority.
use crate::apps::execution::capabilities::services::sessions;
use crate::apps::execution::generation::repositories::contracts::RequestAccess;
use crate::{
	Result as NativeResult,
	apps::identity::services::access::{Access, NativeAccess},
};
use aidash_application::{
	Result,
	ports::authorization::visibility::{
		EventVisibilityScope, LocalRunVisibilityScope, RunVisibilityScope,
	},
};
use aidash_domain::{
	Conversation, Event, HumanRequest, RunMetadata, Task, generation::requests::Request,
	policy::Resource,
};
use async_trait::async_trait;
use reinhardt::query::ColumnRef::Asterisk;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

pub(crate) struct Reads<'a> {
	pub pins: crate::apps::identity::services::catalog::PinnedDefinitions,
	pub access: &'a mut Access,
	pub tool_thread: Option<Uuid>,
}
struct AttachmentMetadataRow {
	message_id: Uuid,
	id: Uuid,
	filename: String,
	media_type: String,
	size_bytes: i64,
	width: Option<i32>,
	height: Option<i32>,
	duration_ms: Option<i64>,
	description: Option<String>,
}
crate::native_record!(AttachmentMetadataRow {
	message_id,
	id,
	filename,
	media_type,
	size_bytes,
	width,
	height,
	duration_ms,
	description
});

async fn attachment_metadata(
	access: &mut Access,
	thread: Uuid,
	messages: &[Uuid],
) -> Result<Vec<aidash_domain::media::MessageAttachment>> {
	if messages.is_empty() {
		return Ok(Vec::new());
	}
	let query = Query::select()
		.columns(
			[
				"message_id",
				"id",
				"filename",
				"media_type",
				"size_bytes",
				"width",
				"height",
				"duration_ms",
				"description",
			]
			.map(Alias::new),
		)
		.from(Alias::new("channel_attachments"))
		.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
		.and_where(
			Expr::col(Alias::new("message_id")).is_in(messages.iter().copied().map(Expr::value)),
		)
		.order_by(Alias::new("position"), reinhardt::query::Order::Asc)
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let rows: Vec<AttachmentMetadataRow> = crate::database::native::query_as(&query)
		.columns(&[
			"message_id",
			"id",
			"filename",
			"media_type",
			"size_bytes",
			"width",
			"height",
			"duration_ms",
			"description",
		])
		.fetch_all(&mut **access.tx)
		.await?;
	Ok(rows
		.into_iter()
		.map(|row| aidash_domain::media::MessageAttachment {
			message_id: row.message_id,
			attachment: aidash_domain::media::ThreadAttachment {
				id: row.id,
				filename: row.filename,
				media_type: row.media_type,
				size_bytes: row.size_bytes,
				width: row.width,
				height: row.height,
				duration_ms: row.duration_ms,
				description: row.description,
			},
		})
		.collect())
}

pub(crate) struct NativeReads<'a> {
	pub pins: crate::apps::identity::services::catalog::PinnedDefinitions,
	pub access: &'a mut NativeAccess,
}
#[async_trait]
impl LocalRunVisibilityScope for Reads<'_> {
	fn cached(&self, run: &RunMetadata) -> Option<bool> {
		self.access
			.dependency_frontier
			.is_none()
			.then(|| {
				self.access
					.cached_runs
					.get(&(run.thread_id, run.id))
					.copied()
			})
			.flatten()
	}
	fn remember(&mut self, run: &RunMetadata, allowed: bool) {
		// A refusal reached while a Node did not answer is not a verdict (#770).
		if !allowed && self.access.has_silent_peers() {
			return;
		}
		if self.access.dependency_frontier.is_none() {
			self.access
				.cached_runs
				.insert((run.thread_id, run.id), allowed);
		}
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn memory_resource(&mut self, run: &RunMetadata, _: &Resource) -> Result<Resource> {
		self.access.memory_resource(run).await.map_err(Into::into)
	}
	async fn task_visible(&mut self, task: &Task) -> Result<bool> {
		self.access.task_visible(task).await.map_err(Into::into)
	}
	async fn person_visible_task(&mut self, task: &Task) -> Result<bool> {
		self.access
			.person_visible_task(task)
			.await
			.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn human_reads(&mut self, thread: Uuid, run: Uuid) -> Result<bool> {
		self.access
			.human_reads(thread, run)
			.await
			.map_err(Into::into)
	}
	async fn core_area_visible(&mut self, run: Uuid) -> Result<bool> {
		sessions::run_area_readable(self.access, run)
			.await
			.map_err(Into::into)
	}
	async fn run_reads(&mut self, run: Uuid) -> Result<bool> {
		self.access.run_reads_visible(run).await.map_err(Into::into)
	}
	async fn task(&mut self, run: &RunMetadata) -> Result<Option<Task>> {
		if let Some(task) = self.access.state_task(run.task_id, run.thread_id) {
			return Ok(Some(task));
		}
		let result: NativeResult<Option<Task>> = async {
			let this = &mut *self.access;
			let task: Option<Task> = {
				let query_bind_1 = run.task_id;
				let query_bind_2 = run.thread_id;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("tasks"))
						.cond_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(task)
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl RunVisibilityScope for Reads<'_> {
	fn node_id(&self) -> &str {
		&self.access.node_id
	}
	async fn foreign_base_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		self.access
			.foreign_run_base_visible(run)
			.await
			.map_err(Into::into)
	}
	async fn scoped_admission(&mut self, id: Uuid) -> Result<bool> {
		let result: NativeResult<bool> = async {
			let this = &mut *self.access;
			let admission: Option<Uuid> = {
				let query_bind_1 = id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("authorization_remote_admissions"))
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
				.scalar_optional(&mut **this.tx)
				.await?
			};
			Ok(admission.is_some())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn legacy_execution(&mut self, run: &RunMetadata) -> Result<bool> {
		let result: NativeResult<bool> = async {
			let this = &mut *self.access;
			let local: Option<Uuid> = {
				let query_bind_1 = run.id;
				let query_bind_2 = run.task_id;
				let query_bind_3 = run.thread_id;
				let query_bind_4 = &this.identity.tenant;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("run_id"))
						.from(Alias::new("authorization_execution"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(run_id=? AND task_id=? AND thread_id=? AND tenant=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
								Expr::value(query_bind_4.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **this.tx)
				.await?
			};
			Ok(local.is_some())
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl LocalRunVisibilityScope for NativeReads<'_> {
	fn cached(&self, run: &RunMetadata) -> Option<bool> {
		self.access.cached_run(run)
	}
	fn remember(&mut self, run: &RunMetadata, allowed: bool) {
		self.access.remember_run(run, allowed);
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn memory_resource(&mut self, run: &RunMetadata, _: &Resource) -> Result<Resource> {
		self.access.memory_resource(run).await.map_err(Into::into)
	}

	async fn task(&mut self, run: &RunMetadata) -> Result<Option<Task>> {
		crate::apps::workspaces::models::Task::read_in(
			self.access.tx.as_mut(),
			run.task_id,
			run.thread_id,
		)
		.await
		.map_err(Into::into)
	}
	async fn task_visible(&mut self, task: &Task) -> Result<bool> {
		self.access.task_visible(task).await.map_err(Into::into)
	}
	async fn person_visible_task(&mut self, task: &Task) -> Result<bool> {
		self.access
			.person_visible_task(task)
			.await
			.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn human_reads(&mut self, thread: Uuid, run: Uuid) -> Result<bool> {
		self.access
			.human_reads(thread, run)
			.await
			.map_err(Into::into)
	}
	async fn core_area_visible(&mut self, run: Uuid) -> Result<bool> {
		sessions::run_area_readable(self.access, run)
			.await
			.map_err(Into::into)
	}
	async fn run_reads(&mut self, run: Uuid) -> Result<bool> {
		self.access.run_reads_visible(run).await.map_err(Into::into)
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
	fn set_row_silence(&mut self, node: Option<String>) {
		self.access.set_row_silence(node);
	}
}
impl aidash_application::ports::authorization::visibility::RowOutcome for NativeReads<'_> {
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
impl EventVisibilityScope for Reads<'_> {
	async fn marketplace_visible(&mut self, event: &Event) -> Result<bool> {
		let node = self.access.node_id.clone();
		crate::marketplace::events::visible(self.access, event, &node)
			.await
			.map_err(Into::into)
	}
	async fn resource_visible(&mut self, event: &Event) -> Result<Option<bool>> {
		let kind = if event.kind.starts_with("provider_credential.") {
			Some("provider_credential")
		} else if event.kind.starts_with("provider_credential_binding.") {
			Some("provider_credential_binding")
		} else {
			None
		};
		if let Some(kind) = kind {
			if event.thread_id.is_some()
				|| event.data["tenant"].as_str() != Some(self.access.identity.tenant.as_str())
			{
				return Ok(Some(false));
			}
			let (Some(id), Some(provider)) =
				(event.data["id"].as_str(), event.data["provider"].as_str())
			else {
				return Ok(Some(false));
			};
			if aidash_domain::provider_credentials::Provider::credential(provider).is_err()
				|| (kind == "provider_credential" && Uuid::parse_str(id).is_err())
				|| (kind == "provider_credential_binding" && id != provider)
			{
				return Ok(Some(false));
			}
			let resource = self
				.access
				.resource(kind, id, serde_json::json!({"provider":provider}));
			return self
				.access
				.decide(&resource, &format!("{kind}.read"))
				.await
				.map(Some)
				.map_err(Into::into);
		}
		self.access
			.resource_event_visible(event)
			.await
			.map_err(Into::into)
	}
	async fn generation_visible(&mut self, job: &Request) -> Result<bool> {
		job.visible(self.access).await.map_err(Into::into)
	}
	async fn conversation_resource(&mut self, conversation: &Conversation) -> Result<Resource> {
		self.access
			.conversation_resource(conversation)
			.await
			.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn human_visible(&mut self, request: &HumanRequest) -> Result<bool> {
		self.access.human_visible(request).await.map_err(Into::into)
	}
	async fn run_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		self.access.run_visible(run).await.map_err(Into::into)
	}
	async fn generation(&mut self, id: Uuid, thread: Option<Uuid>) -> Result<Option<Request>> {
		let result: NativeResult<Option<Request>> = async {
			let this = &mut *self.access;
			let job: Option<crate::generation::Request> = {
				let query_bind_1 = id;
				let query_bind_2 = &this.identity.tenant;
				let query_bind_3 = thread;
				crate::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("generation_requests"))
						.cond_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"tenant",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_3.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(job)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn conversation(
		&mut self,
		id: Uuid,
		thread: Option<Uuid>,
	) -> Result<Option<Conversation>> {
		if let Some(row) =
			thread.and_then(|thread| self.access.state_source_conversation(id, thread))
		{
			return Ok(row);
		}
		let result: NativeResult<Option<Conversation>> = async {
			let this = &mut *self.access;
			let conversation: Option<Conversation> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("conversations"))
						.and_where(
							crate::apps::workspaces::models::Conversation::current_target(
								Expr::col("target_kind"),
							),
						)
						.cond_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(conversation)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn human(&mut self, id: Uuid, thread: Option<Uuid>) -> Result<Option<HumanRequest>> {
		let result: NativeResult<Option<HumanRequest>> = async {
			let this = &mut *self.access;
			let request: Option<HumanRequest> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("human_requests"))
						.cond_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(request)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn run(&mut self, id: Uuid, thread: Option<Uuid>) -> Result<Option<RunMetadata>> {
		if let Some(run) = thread.and_then(|thread| self.access.state_run(id, thread)) {
			return Ok(Some(run));
		}
		let result: NativeResult<Option<RunMetadata>> = async {
			let this = &mut *self.access;
			let run: Option<crate::domain::RunMetadata> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("task_executions"))
						.cond_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(run)
		}
		.await;
		result.map_err(Into::into)
	}
}

pub(crate) mod resources;

pub(crate) mod provenance;

pub(crate) mod generation;

pub(crate) mod outputs;

pub(crate) mod semantic;

pub(crate) mod registry_reads;

pub(crate) mod threads;

pub mod projection;

pub mod journals;

pub mod stream;

pub mod records;

pub(crate) mod bounded_reads;
pub mod state;
