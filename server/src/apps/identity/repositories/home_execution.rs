//! Native Home ports retain original SQL, lock order, cancellation fences and audited transactions.
use super::remote_grants::{Grant as GrantRow, HomeBinding as BindingRow};
use crate::{
	Error as NativeError, Result as NativeResult,
	authorization::{access::Access, identity::Actor},
	database::native::{Open, ended},
	federation::Federation,
};
use aidash_application::{
	Result,
	ports::authorization::home::{HomeRepository, HomeScope},
};
use aidash_domain::{
	NewTask, Task, TaskStatus,
	federation::execution::{
		Description, PrepareInput, Prepared,
		admission::Admission,
		home::{Grant, HomeBinding},
	},
	identity::execution::ExecutionPrincipal,
	policy::Resource,
	semantic::{
		Failure,
		remote::{
			Binding,
			status::{Provenance, Status},
		},
	},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, ColumnRef, ColumnRef::Asterisk, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;
pub(crate) struct Repository {
	pub(crate) runtime: Federation,
	/// The local actor, or `None` for a request that a peer Node authenticated,
	/// which has no local actor.
	pub(crate) actor: Option<Actor>,
	/// A worker revalidates its complete execution chain at every source boundary.
	pub(crate) worker: Option<aidash_domain::RunMetadata>,
	/// The delegation chain of a Remote Grant whose Run hands a Task on (#654):
	/// the actor is the chain's root person, and every check and the grant this
	/// Home prepares see the whole chain, never the person alone.
	pub(crate) chain: Option<Vec<String>>,
}
impl Repository {
	/// The Node a Thread of the acting subject's Tenant belongs to.
	async fn thread_node(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> NativeResult<aidash_domain::nodes::NodeName> {
		let Some(Actor::Subject(identity)) = &self.actor else {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let name: String = self
			.runtime
			.store
			.pool
			.scoped_with(outside, &identity.tenancy()?, async |tx| {
				crate::database::native::query_scalar::<String>(
					&Query::select()
						.column(Alias::new("node"))
						.from(Alias::new("threads"))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(thread)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **tx)
				.await
			})
			.await?;
		Ok(aidash_domain::nodes::NodeName::parse(&name)?)
	}
}
/// Authority a scope can end: its own, or with the loan of the token that opened it.
#[async_trait]
pub(crate) trait EndAccess: std::ops::DerefMut<Target = Access> + Send {
	async fn end_access(self, result: crate::Result<()>) -> crate::Result<()>;
	/// Roll back what only looked, without recording its decisions.
	async fn release_access(self) -> crate::Result<()>;
}
#[async_trait]
impl EndAccess for Box<Access> {
	async fn end_access(self, result: crate::Result<()>) -> crate::Result<()> {
		(*self).finish(result).await
	}
	async fn release_access(self) -> crate::Result<()> {
		(*self).into_native()?.rollback().await
	}
}
#[async_trait]
impl EndAccess for Open<'_, Access> {
	async fn end_access(self, result: crate::Result<()>) -> crate::Result<()> {
		self.finish(result).await
	}
	async fn release_access(self) -> crate::Result<()> {
		self.end(async |access| ended(async { access.into_native()?.rollback().await }.await))
			.await
			.0
	}
}
pub(crate) struct Scope<A = Box<Access>> {
	pub(crate) runtime: Federation,
	pub(crate) access: A,
	/// The Remote Grant chain this scope acts under, if any (#654).
	pub(crate) chain: Option<Vec<String>>,
}
pub(crate) async fn binding(access: &mut Access, grant: Uuid) -> NativeResult<Option<BindingRow>> {
	binding_as(access, grant, crate::database::lock_order::LockMode::Share).await
}

/// [`binding`] for a caller that goes on to write the row. Two callers that
/// each share it first could not both change it afterwards.
pub(crate) async fn binding_for_update(
	access: &mut Access,
	grant: Uuid,
) -> NativeResult<Option<BindingRow>> {
	binding_as(access, grant, crate::database::lock_order::LockMode::Update).await
}

async fn binding_as(
	access: &mut Access,
	grant: Uuid,
	mode: crate::database::lock_order::LockMode,
) -> NativeResult<Option<BindingRow>> {
	let keys = vec![crate::database::lock_order::LockKey::Uuid(grant)];
	let behavior = crate::database::lock_order::late_in(
		&mut **access.tx,
		crate::database::lock_order::LockResource::AuthorizationRemoteExecution,
		&keys,
	)
	.await?;
	let query = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("authorization_remote_execution"))
		.and_where(Expr::col(Alias::new("grant_id")).eq(Expr::value(grant)))
		.to_owned();
	crate::database::lock_order::queries::query_optional_as(
		&mut **access.tx,
		crate::database::lock_order::LockResource::AuthorizationRemoteExecution,
		keys,
		mode,
		behavior,
		query,
	)
	.await
}
#[async_trait]
impl<A: std::ops::DerefMut<Target = Access> + Send> HomeScope for Scope<A> {
	fn identity(&self) -> ExecutionPrincipal {
		let id = &self.access.identity;
		ExecutionPrincipal {
			tenant: id.tenant.clone(),
			subject: id.subject.clone(),
			credential_id: id.credential_id,
		}
	}
	fn is_human(&self) -> bool {
		self.chain.is_none()
			&& self.access.subjects.as_slice() == [self.access.identity.subject.as_str()]
			&& self
				.access
				.snapshot
				.bundle
				.subjects
				.get(&self.access.identity.subject)
				.is_some_and(|s| s.kind == aidash_domain::policy::SubjectKind::User)
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn hold_task(&mut self, id: Uuid) -> Result<()> {
		crate::apps::workspaces::repositories::conducted::hold_of_task(&mut self.access.tx, id)
			.await
			.map_err(Into::into)
	}
	async fn task_read(&mut self, id: Uuid) -> Result<Task> {
		self.access.task_read(id).await.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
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
	async fn binding(&mut self, grant: Uuid) -> Result<Option<HomeBinding>> {
		binding(&mut self.access, grant)
			.await
			.map(|r| r.map(Into::into))
			.map_err(Into::into)
	}
	async fn binding_for_update(&mut self, grant: Uuid) -> Result<Option<HomeBinding>> {
		binding_for_update(&mut self.access, grant)
			.await
			.map(|r| r.map(Into::into))
			.map_err(Into::into)
	}
	async fn control_task(&mut self, id: Uuid, lock: bool) -> Result<Option<Task>> {
		let select = Query::select()
			.column(Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned();
		if lock {
			return crate::database::lock_order::queries::query_optional_record(
				&mut **self.access.tx,
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Update,
				None,
				select,
			)
			.await
			.map_err(Into::into);
		}
		crate::database::query_as(&select.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **self.access.tx)
			.await
			.map_err(Into::into)
	}
	async fn human_requests(
		&mut self,
		grant: Uuid,
		admission: Uuid,
	) -> Result<Vec<aidash_domain::HumanRequest>> {
		let binding = binding(&mut self.access, grant).await?.ok_or(
			aidash_application::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
		)?;
		if binding.admission_id != admission {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let task = self.access.task_read(binding.task_id).await?;
		let routed = super::remote_commands::humans::asking_run(&mut **self.access.tx, task.id)
			.await?
			.is_some();
		let requester = !routed || self.requester_grant(task.id, grant).await?.is_some();
		let resource = self.access.task_resource(&task).await?;
		let mut visible = vec![];
		for request in
			super::remote_commands::humans::read(&mut **self.access.tx, grant, false).await?
		{
			if request.run_id != admission || request.thread_id != task.thread_id {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			if routed && (request.kind != "APPROVAL_REQUIRED" || !requester) {
				continue;
			}
			let human = self.access.resource(
				"human_request",
				format!(
					"{}/human_requests/{}",
					self.access.node_reference(),
					request.id
				),
				resource.attributes.clone(),
			);
			if self.access.decide(&human, "human.read").await? {
				visible.push(request);
			}
		}
		Ok(visible)
	}
	async fn close_human_requests(&mut self, grant: Uuid, admission: Uuid) -> Result<()> {
		super::remote_commands::humans::close_for_run(&mut **self.access.tx, grant, admission)
			.await
			.map_err(Into::into)
	}
	async fn answer_human(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		id: Uuid,
		response: Value,
	) -> Result<aidash_domain::HumanRequest> {
		let requests = self.human_requests(grant, admission).await?;
		let request = requests.into_iter().find(|r| r.id == id).ok_or(
			aidash_application::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
		)?;
		let bound = binding(&mut self.access, grant).await?.ok_or(
			aidash_application::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
		)?;
		let task = self.access.task_read(bound.task_id).await?;
		let resource = self.access.task_resource(&task).await?;
		let human = self.access.resource(
			"human_request",
			format!(
				"{}/human_requests/{}",
				self.access.node_reference(),
				request.id
			),
			resource.attributes,
		);
		self.access.require(&human, "human.answer").await?;
		let access = &mut *self.access;
		let answered = super::remote_commands::humans::answer(
			&mut **access.tx,
			grant,
			admission,
			id,
			response,
			&access.identity.subject,
		)
		.await?;
		if request.response.is_none() && self.is_human() {
			crate::apps::knowledge::services::memory_edit::confirmed(
				&self.runtime.store,
				&mut self.access,
				&answered,
				Some(grant),
			)
			.await?;
		}
		Ok(answered)
	}
	async fn requester_grant(&mut self, task: Uuid, id: Uuid) -> Result<Option<Grant>> {
		let result: NativeResult<Option<GrantRow>> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = id;
				let query_bind_2 = task;
				let query_bind_3 = &identity.tenant;
				let query_bind_4 = &identity.subject;
				crate::database::native::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_grants"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("task_id")))
								.eq(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								)),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()],
								),
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
								"root_subject",
							)))
							.eq(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_4.to_owned()).into()],
							)),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map(|r| r.map(Into::into)).map_err(Into::into)
	}
	async fn task_grant(&mut self, task: Uuid, id: Uuid) -> Result<Option<Grant>> {
		let result: NativeResult<Option<GrantRow>> = async {
			let tenant = self.access.identity.tenant.clone();
			let access = &mut *self.access;
			crate::database::native::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("authorization_remote_grants"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=? AND task_id=? AND tenant=?)".to_owned(),
						vec![
							Expr::value(id).into(),
							Expr::value(task).into(),
							Expr::value(tenant).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await
		}
		.await;
		result.map(|r| r.map(Into::into)).map_err(Into::into)
	}
	async fn may(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn call_declined(&mut self, thread: Uuid, event: Value) -> Result<()> {
		let result: NativeResult<()> = async {
			crate::apps::execution::models::event_records::append(
				&mut **self.access.tx,
				Some(thread),
				"remote.call_declined",
				event,
			)
			.await
		}
		.await;
		result.map_err(Into::into)
	}
	async fn grants(&mut self, task: Uuid) -> Result<Vec<Grant>> {
		let result: NativeResult<Vec<GrantRow>> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = task;
				let query_bind_2 = &identity.tenant;
				let query_bind_3 = &identity.subject;
				crate::database::native::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_grants"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(task_id=? AND tenant=? AND root_subject=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.order_by(Alias::new("expires_at"), reinhardt::query::Order::Desc)
						.limit(100)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?
			})
		}
		.await;
		result
			.map(|r| r.into_iter().map(Into::into).collect())
			.map_err(Into::into)
	}
	async fn holder_grants(&mut self, task: Uuid) -> Result<Vec<Grant>> {
		let result: NativeResult<Vec<GrantRow>> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = task;
				let query_bind_2 = &identity.tenant;
				let query_bind_3 = &identity.subject;
				crate::database::native::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_grants"))
						.and_where(Expr::col("task_id").eq(Expr::value(query_bind_1)))
						.and_where(Expr::col("tenant").eq(Expr::value(query_bind_2.to_owned())))
						.and_where(
							Expr::col("root_subject").ne(Expr::value(query_bind_3.to_owned())),
						)
						.and_where(super::remote_grants::live_condition(
							"authorization_remote_grants",
						))
						.order_by(Alias::new("expires_at"), reinhardt::query::Order::Desc)
						.limit(100)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?
			})
		}
		.await;
		result
			.map(|r| r.into_iter().map(Into::into).collect())
			.map_err(Into::into)
	}
	async fn delegation_grants(&mut self, task: &Task, node: &str) -> Result<Vec<Grant>> {
		// A worker's, or an onward hop's (#654), prepared grant is reused only
		// for exactly its own chain followed by the receiver's executor.
		let worker_subjects = self
			.access
			.read_run
			.map(|_| self.access.subjects.clone())
			.or_else(|| self.chain.clone());
		let result: NativeResult<Vec<GrantRow>> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = task.id;
				let query_bind_2 = node;
				let query_bind_3 = &identity.tenant;
				let query_bind_4 = &identity.subject;
				crate::database::native::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_grants"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(task_id=? AND node_id=? AND tenant=? AND root_subject=? AND ?)"
								.to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
								Expr::value(query_bind_4.to_owned()).into(),
								super::remote_grants::live_condition("authorization_remote_grants"),
							],
						))
						.order_by(Alias::new("expires_at"), reinhardt::query::Order::Desc)
						.limit(100)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?
			})
		}
		.await;
		result
			.map(|r| {
				r.into_iter()
					.map(Into::into)
					.filter(|grant: &Grant| {
						let Some(subjects) = &worker_subjects else {
							return true;
						};
						let Some(id) = grant.inspection["agent"]["id"].as_str() else {
							return false;
						};
						let Some(version) = grant.inspection["agent"]["version"].as_str() else {
							return false;
						};
						let mut expected = subjects.clone();
						expected.push(aidash_domain::agent_subject(node, id, version));
						grant.subject_chain == expected
					})
					.collect()
			})
			.map_err(Into::into)
	}
	async fn insert_binding(
		&mut self,
		id: Uuid,
		task: Uuid,
		admission: &Admission,
		description: &Description,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			{
				let query_bind_1 = id;
				let query_bind_2 = admission.id;
				let query_bind_3 = task;
				let query_bind_4 = description.task.revision;
				let query_bind_5 = json!(description.task);
				crate::database::native::query(&format!(
					"{} ON CONFLICT DO NOTHING",
					Query::insert()
						.into_table(Alias::new("authorization_remote_execution"))
						.columns(
							[
								"grant_id",
								"admission_id",
								"task_id",
								"task_revision",
								"initial_task",
								"tenant",
							]
							.map(Alias::new),
						)
						.from_subquery(
							reinhardt::query::Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_4.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_5.to_owned()).into()]
								))
								.expr(crate::database::scope::tenant())
								.to_owned()
						)
						.to_owned()
						.to_string(PostgresQueryBuilder)
				))
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn revoke(&mut self, id: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			{
				let query_bind_1 = id;
				let query_bind_2 = &identity.tenant;
				let query_bind_3 = &identity.subject;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("authorization_remote_grants"))
						.value(Alias::new("revoked"), true)
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND tenant=? AND root_subject=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn delivered_inputs(&mut self, task: Uuid, admission: Uuid) -> Result<Vec<String>> {
		let result: NativeResult<Vec<String>> = async {
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = task;
				let query_bind_2 = admission;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("idempotency_key"))
						.from(Alias::new("remote_run_message_fences"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(task_id=? AND run_id=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn binding_revision(&mut self, id: Uuid, revision: i64) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			{
				let query_bind_1 = id;
				let query_bind_2 = revision;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("authorization_remote_execution"))
						.value_expr(
							Alias::new("task_revision"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(grant_id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn mark_activated(&mut self, id: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			{
				let query_bind_1 = id;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("authorization_remote_execution"))
						.value_expr(
							Alias::new("activated_at"),
							Expr::cust("COALESCE(activated_at, CURRENT_TIMESTAMP)"),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(grant_id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn receipt(&mut self, id: Uuid) -> Result<Option<Value>> {
		let result: NativeResult<Option<Value>> = async {
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("receipt"))
						.from(Alias::new("semantic_remote_operations"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(grant_id=? AND receipt IS NOT NULL)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
						.order_by(Alias::new("id"), reinhardt::query::Order::Desc)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn cancel_task(
		&mut self,
		task: Uuid,
		revision: i64,
		owner: &str,
		admission: Uuid,
		keys: &[String],
	) -> Result<Task> {
		self.runtime
			.store
			.transition_remote_terminal_in(
				&mut self.access.tx,
				task,
				revision,
				owner,
				TaskStatus::Cancelled,
				admission,
				crate::store::TerminalRunMessageInputs::Keys(keys),
				&crate::apps::execution::repositories::settlement::terminal::Ending::cancelled(
					aidash_domain::settlement::CancelReason::RequesterCancelled,
				),
			)
			.await
			.map_err(Into::into)
	}
	async fn resume_semantic(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		thread: Uuid,
		subject: &str,
	) -> Result<()> {
		crate::semantic::remote::journal::resume_in(
			&self.runtime.store,
			&mut self.access.tx,
			grant,
			admission,
			thread,
			subject,
		)
		.await
		.map_err(Into::into)
	}
	async fn remote_semantic_sources(&mut self, grant: Uuid) -> Result<()> {
		self.access
			.remote_semantic_sources(grant)
			.await
			.map_err(Into::into)
	}
	async fn grant_output_visible(&mut self, grant: Uuid) -> Result<bool> {
		self.access
			.grant_output_visible(grant)
			.await
			.map_err(Into::into)
	}
	async fn provenance(&mut self, value: Option<Value>) -> Result<Option<Provenance>> {
		crate::semantic::remote::status::provenance(
			&mut self.access,
			self.runtime.config.deployment.as_str(),
			value,
		)
		.await
		.map_err(Into::into)
	}
	async fn create_task(
		&mut self,
		thread: Uuid,
		input: &NewTask,
		subject: &str,
		key: &str,
	) -> Result<Task> {
		self.runtime
			.store
			.create_task_in(&mut self.access.tx, thread, input, subject, Some(key))
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl HomeRepository for Repository {
	async fn node_address(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<String> {
		Ok(self
			.runtime
			.config
			.deployment
			.node(self.thread_node(outside, thread).await?)
			.to_string())
	}
	fn identity(&self) -> Option<ExecutionPrincipal> {
		match &self.actor {
			Some(Actor::Subject(id)) => Some(ExecutionPrincipal {
				tenant: id.tenant.clone(),
				subject: id.subject.clone(),
				credential_id: id.credential_id,
			}),
			Some(Actor::DeploymentAdministrator) | None => None,
		}
	}
	fn with_scope<'o>(
		&'o self,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn HomeScope,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'static,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			let Some(Actor::Subject(identity)) = self.actor.clone() else {
				return Err(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				)
				.into());
			};
			let runtime = self.runtime.clone();
			let worker = self.worker.clone();
			let chain = self.chain.clone();
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					if let Some(run) = worker {
						let runtime_for_work = runtime.clone();
						let chain_for_work = chain.clone();
						let outcome =
							crate::apps::identity::services::execution::with_run_access_boxed(
								outside,
								&runtime.store,
								&run,
								move |access, _within| {
									Box::pin(async move {
										let mut scope = Scope {
											runtime: runtime_for_work,
											access,
											chain: chain_for_work,
										};
										work(&mut scope).await.map_err(NativeError::from)
									})
								},
							)
							.await?;
						outcome.ok_or(NativeError::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))
					} else {
						let store = runtime.store.clone();
						let runtime_for_work = runtime.clone();
						let chain_for_work = chain.clone();
						let root = identity.subject.clone();
						Access::scoped_boxed_exclusive(
							outside,
							&store,
							&identity,
							false,
							move |access, _within| {
								Box::pin(async move {
									if let Some(chain) = &chain_for_work {
										if chain.len() < 2 || chain.first() != Some(&root) {
											return Err(NativeError::ForbiddenBecause(
												aidash_domain::ForbiddenReason::WrongScope,
											));
										}
										access.subjects = chain.clone();
									}
									let mut scope = Scope {
										runtime: runtime_for_work,
										access,
										chain: chain_for_work,
									};
									work(&mut scope).await.map_err(NativeError::from)
								})
							},
						)
						.await
					}
				})
			})
			.await
			.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?;
			output.apply_refusal_note();
			output.value.map_err(Into::into)
		})
	}
	fn with_description<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		node: String,
		grant: Uuid,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn HomeScope,
					Description,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			let (mut access, description) =
				crate::database::native::Open::lending(outside, async |outside| {
					crate::authorization::remote::description_lease(
						outside,
						&self.runtime,
						&node,
						grant,
					)
					.await
				})
				.await?
				.split();
			let result = {
				let mut scope = Scope {
					runtime: self.runtime.clone(),
					access: &mut *access,
					chain: None,
				};
				work(&mut scope, description)
					.await
					.map_err(NativeError::from)
			};
			access.finish(result).await.map_err(Into::into)
		})
	}
	async fn request<T: DeserializeOwned + Send>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		node: &str,
		path: &str,
		input: &Value,
	) -> Result<T> {
		// Home calls as the Node the Thread belongs to, for the Tenant of the
		// subject that acts.
		let Some(Actor::Subject(identity)) = &self.actor else {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)
			.into());
		};
		crate::authorization::peer::authority_request_keeping_not_found(
			&self.runtime,
			&aidash_domain::federation::route::Sender {
				node: Some(self.thread_node(outside, thread).await?),
				..crate::authorization::peer::node_sender(&identity.tenant)?
			},
			node,
			path,
			input,
		)
		.await
		.map_err(Into::into)
	}
	async fn prepare(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		if self.worker.is_some() {
			return aidash_application::authorization::source::grants::prepare(
				outside, self, task, input,
			)
			.await;
		}
		let Some(actor) = self.actor.clone() else {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)
			.into());
		};
		crate::authorization::remote::RemoteGrants {
			runtime: self.runtime.clone(),
		}
		.prepare(outside, actor, task, input)
		.await
		.map_err(Into::into)
	}
	async fn prepare_inherited(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		if self.worker.is_some() {
			return aidash_application::authorization::source::grants::prepare_inherited(
				outside, self, task, input,
			)
			.await;
		}
		let Some(actor) = self.actor.clone() else {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)
			.into());
		};
		crate::authorization::remote::RemoteGrants {
			runtime: self.runtime.clone(),
		}
		.prepare_inherited(outside, actor, task, input)
		.await
		.map_err(Into::into)
	}
	async fn semantic_status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		grant: Uuid,
		binding: &Binding,
		reason: Option<Failure>,
	) -> Result<Status> {
		crate::semantic::remote::status::load(outside, &self.runtime.store, grant, binding, reason)
			.await
			.map_err(Into::into)
	}
}

impl Scope {
	pub(crate) fn into_access(self) -> Access {
		*self.access
	}
}

/// The durable Node cancellation queue invokes the same Home ledger terminal
/// owner as explicit remote cancellation, without manufacturing Subject access.
/// Revocation has already committed before this transport step; failures retry.
pub(crate) async fn cancel_deleted_node_grant(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	node: &str,
	id: Uuid,
) -> NativeResult<bool> {
	cancel_grant(outside, f, tenant, Some(node), id, false).await
}

/// A planned replacement waits for the receiver's terminal proof.
pub(crate) async fn stop_planned_grant(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
) -> NativeResult<bool> {
	cancel_grant(outside, f, tenant, None, id, false).await
}

/// A flow's stop (#1012, ADR 0143) cancels work the flow handed to another
/// Deployment as the system, like the Node cancellation queue: the person who
/// stops a flow need not be the grant's root person. The grant is revoked
/// first, so it renews no more even when the receiver is unreachable; once the
/// receiver acknowledges the cancel, the Home closes its side as a person's
/// cancel does (`aidash_application::authorization::home::control`), without
/// waiting for the receiver's Run to end. A grant nothing was admitted for
/// is only revoked.
pub(crate) async fn cancel_flow_grant(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
) -> NativeResult<()> {
	cancel_grant(outside, f, tenant, None, id, true)
		.await
		.map(|_| ())
}

/// A flow's stop revokes the grant of a Task that already ended, so no grant
/// of the flow is left unrevoked (#1012). The work is over, so the receiver
/// is not asked to cancel anything.
pub(crate) async fn revoke_flow_grant(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
) -> NativeResult<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			crate::authorization::Authorization::load_with_mode(tx, tenant, true).await?;
			crate::transactions::gate::read_in(tx).await?;
			crate::apps::identity::repositories::remote_grants::persistence::revoke_for_node_in(
				&f.store,
				tx.as_mut(),
				tenant,
				id,
			)
			.await
		})
		.await
}

/// Revokes grant `id` (of `node`, when one is named), asks the receiver to
/// cancel the admission bound to it, then closes the Home Task. The Home side
/// closes once the receiver's Run has ended, or, with `on_acknowledge`, as
/// soon as the receiver accepted the cancel.
async fn cancel_grant(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	node: Option<&str>,
	id: Uuid,
	on_acknowledge: bool,
) -> NativeResult<bool> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let (grant, bound) = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			crate::authorization::Authorization::load_with_mode(tx, tenant, true).await?;
			crate::transactions::gate::read_in(tx).await?;
			let mut select = Query::select();
			select
				.column(Asterisk)
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())));
			if let Some(node) = node {
				select.and_where(
					Expr::col("node")
						.eq(Expr::value(node))
						.or(Expr::col("node_id")
							.eq(Expr::value(format!("{}/{}", f.config.deployment, node)))),
				);
			}
			let grant: GrantRow = crate::database::lock_order::queries::query_one_as(
				&mut **tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Update,
				None,
				select,
			)
			.await?;
			if !grant.revoked {
				crate::apps::identity::repositories::remote_grants::persistence::revoke_for_node_in(
					&f.store,
					tx.as_mut(),
					tenant,
					id,
				)
				.await?;
			}
			let bound: Option<BindingRow> =
				crate::database::lock_order::queries::query_optional_as(
					&mut *tx,
					crate::database::lock_order::LockResource::AuthorizationRemoteExecution,
					vec![crate::database::lock_order::LockKey::Uuid(id)],
					crate::database::lock_order::LockMode::Update,
					None,
					Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_execution"))
						.and_where(Expr::col("grant_id").eq(Expr::value(id)))
						.to_owned(),
				)
				.await?;
			Ok((grant, bound))
		})
		.await?;
	let Some(bound) = bound else { return Ok(true) };
	if bound.task_id != grant.task_id {
		return Err(NativeError::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let response: aidash_domain::federation::execution::admission::Activation =
		crate::authorization::peer::authority_request(
			f,
			&aidash_domain::federation::route::Sender {
				tenant: aidash_domain::tenancy::TenantName::new(tenant)?,
				node: Some(aidash_domain::nodes::NodeName::parse(&grant.node)?),
				subject: None,
			},
			&grant.node_id,
			&format!(
				"/scoped/execution/admissions/{}/control",
				bound.admission_id
			),
			&json!({"grant_id":id,"action":"cancel"}),
		)
		.await?;
	if response.grant_id != grant.id
		|| response.admission_id != bound.admission_id
		|| response.run_id != bound.admission_id
	{
		return Err(NativeError::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	use aidash_domain::federation::execution::admission::{
		RemoteExecutionControlState, RemoteExecutionPhase,
	};
	// The receiver's answer settles the remote work when it has ended, or when
	// an admitted execution was cancelled before it ever started.
	let ended = matches!(
		response.phase,
		RemoteExecutionPhase::Completed
			| RemoteExecutionPhase::Failed
			| RemoteExecutionPhase::Cancelled
	) || (matches!(response.phase, RemoteExecutionPhase::Admitted)
		&& matches!(response.control, RemoteExecutionControlState::Cancelled));
	if !(on_acknowledge || ended) {
		return Ok(false);
	}
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			crate::authorization::Authorization::load_with_mode(tx, tenant, true).await?;
			crate::transactions::gate::read_in(tx).await?;
			let task: Task = crate::database::lock_order::queries::query_one_record(
				&mut *tx,
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(grant.task_id)],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(Asterisk)
					.from(Alias::new("tasks"))
					.and_where(Expr::col("id").eq(Expr::value(grant.task_id)))
					.to_owned(),
			)
			.await?;
			// The matching remote Run is terminal even if the Task was reassigned.
			super::remote_commands::humans::close_for_run(tx.as_mut(), id, bound.admission_id)
				.await?;
			// A historical grant must not cancel an independent later assignment.
			if task.revision != bound.task_revision {
				return Ok(true);
			}
			if !matches!(
				task.status,
				TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Abandoned
			) {
				let keys: Vec<String> = crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("idempotency_key"))
						.from(Alias::new("remote_run_message_fences"))
						.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
						.and_where(Expr::col("run_id").eq(Expr::value(bound.admission_id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(&mut **tx)
				.await?;
				let domain: Grant = grant.into();
				let prepared = domain.prepared()?;
				let owner = aidash_domain::agent_subject(
					&domain.node_id,
					&prepared.agent.id,
					&prepared.agent.version,
				);
				let stopped = f
					.store
					.transition_remote_terminal_in(
						tx,
						task.id,
						task.revision,
						&owner,
						TaskStatus::Cancelled,
						bound.admission_id,
						crate::store::TerminalRunMessageInputs::Keys(&keys),
				// The grant this Run worked under was revoked.
				&crate::apps::execution::repositories::settlement::terminal::Ending::cancelled(
					aidash_domain::settlement::CancelReason::AuthorityRevoked,
				),
					)
					.await?;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("authorization_remote_execution"))
						.value(Alias::new("task_revision"), stopped.revision)
						.and_where(Expr::col("grant_id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
			}
			Ok(true)
		})
		.await
}
