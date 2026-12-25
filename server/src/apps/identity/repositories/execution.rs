//! Native grant reads retain the existing SHARE locks and policy transaction.
use crate::{
	Result as NativeResult,
	apps::identity::services::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Result,
	ports::authorization::{ExecutionGrantRepository, ExecutionGrantSession},
};
use aidash_domain::{
	identity::execution::{ExecutionGrant, ExecutionPrincipal, TaskOrigin},
	policy::Resource,
};
use async_trait::async_trait;
use reinhardt::query::ColumnRef::Asterisk;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

/// Whether a Task created by the Run `source` has a Federated origin: the
/// Run's own Task came from another Node or was created in a chain that did,
/// or the Run's grant or Task is gone so the chain cannot be proven Local.
/// Recorded once in the Task's origin when it is created, so admission reads
/// one row however long the chain grows (#1012, ADR 0143).
const FEDERATED_SOURCE: &str = "(NOT EXISTS (SELECT 1 FROM authorization_execution e WHERE e.run_id = ? AND e.tenant = ?) OR EXISTS (SELECT 1 FROM authorization_execution e WHERE e.run_id = ? AND e.tenant = ? AND (NOT EXISTS (SELECT 1 FROM tasks t WHERE t.id = e.task_id AND t.tenant = e.tenant) OR EXISTS (SELECT 1 FROM authorization_remote_outputs r WHERE r.resource_kind = 'task' AND r.resource_id = e.task_id) OR EXISTS (SELECT 1 FROM authorization_task_origins o WHERE o.task_id = e.task_id AND o.federated))))";

pub(crate) fn federated_source(source: Uuid, tenant: &str) -> SimpleExpr {
	SimpleExpr::CustomWithExpr(
		FEDERATED_SOURCE.to_owned(),
		vec![
			Expr::value(source).into(),
			Expr::value(tenant.to_owned()).into(),
			Expr::value(source).into(),
			Expr::value(tenant.to_owned()).into(),
		],
	)
}

#[derive(Clone)]
pub(crate) struct Grant {
	pub(crate) run_id: Uuid,
	pub(crate) task_id: Uuid,
	pub(crate) thread_id: Uuid,
	pub(crate) tenant: String,
	pub(crate) credential_id: Uuid,
	pub(crate) root_subject: String,
	pub(crate) subject_chain: Vec<String>,
}
crate::native_record!(Grant {
	run_id,
	task_id,
	thread_id,
	tenant,
	credential_id,
	root_subject,
	subject_chain
});

impl Grant {
	fn select(run: Uuid) -> reinhardt::query::SelectStatement {
		Query::select()
			.column(Asterisk)
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_owned()
	}

	/// Discover the principal without taking the grant lock ahead of its credential.
	pub(crate) async fn lookup(
		db: impl crate::database::native::Executor,
		run: Uuid,
	) -> NativeResult<Option<Self>> {
		crate::database::native::query_as(&Self::select(run).to_string(PostgresQueryBuilder))
			.fetch_optional(db)
			.await
	}

	pub(crate) fn identity(&self) -> SubjectIdentity {
		SubjectIdentity {
			http_session: None,
			credential_id: self.credential_id,
			tenant: self.tenant.clone(),
			subject: self.root_subject.clone(),
		}
	}
}

impl From<Grant> for ExecutionGrant {
	fn from(value: Grant) -> Self {
		Self {
			run_id: value.run_id,
			task_id: value.task_id,
			thread_id: value.thread_id,
			tenant: value.tenant,
			credential_id: value.credential_id,
			root_subject: value.root_subject,
			subject_chain: value.subject_chain,
		}
	}
}
impl From<ExecutionGrant> for Grant {
	fn from(value: ExecutionGrant) -> Self {
		Self {
			run_id: value.run_id,
			task_id: value.task_id,
			thread_id: value.thread_id,
			tenant: value.tenant,
			credential_id: value.credential_id,
			root_subject: value.root_subject,
			subject_chain: value.subject_chain,
		}
	}
}
pub(crate) struct Grants<'a> {
	pub store: &'a Store,
}
pub(crate) type GrantScope<'a> = GrantSession<'a, false>;
pub(crate) type QueueGrantScope<'a> = GrantSession<'a, true>;

pub(crate) struct GrantSession<'a, const NOWAIT: bool> {
	pub access: &'a mut Access,
}

impl<const NOWAIT: bool> GrantSession<'_, NOWAIT> {
	/// How to ask for the grant of `run`. A Card Writer's pass holds its Card's
	/// Thread by now, which ranks after the grant, so it must not wait (ADR 0256).
	fn behavior(&mut self, run: Uuid) -> Option<crate::database::lock_order::NonBlocking> {
		if NOWAIT {
			return Some(crate::database::lock_order::NonBlocking::Nowait);
		}
		crate::database::lock_order::late(
			self.access.tx.native_mut(),
			crate::database::lock_order::LockResource::AuthorizationExecution,
			&[crate::database::lock_order::LockKey::Uuid(run)],
		)
	}
}

#[async_trait]
impl ExecutionGrantRepository for Grants<'_> {
	fn node_id(&self) -> &str {
		self.store.deployment.as_str()
	}
	async fn grant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<Option<ExecutionGrant>> {
		// A worker learns a Run's Tenant from its grant (#265).
		Grant::lookup(
			self.store.pool.in_scope_with(
				outside,
				&TenancyScope::Deployment(DeploymentScopeReason::RunTenant),
			),
			run,
		)
		.await
		.map(|grant| grant.map(Into::into))
		.map_err(Into::into)
	}
	async fn is_external_agent_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<bool> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::RunTenant);
		let mut tx = self.store.pool.begin_with(outside, &scope).await?;
		let is_ext =
			crate::apps::execution::models::Run::is_external_agent_seat_in(&mut **tx, run).await?;
		tx.commit().await?;
		Ok(is_ext)
	}
}

#[async_trait]
impl<const NOWAIT: bool> ExecutionGrantSession for GrantSession<'_, NOWAIT> {
	fn identity(&self) -> ExecutionPrincipal {
		ExecutionPrincipal {
			tenant: self.access.identity.tenant.clone(),
			subject: self.access.identity.subject.clone(),
			credential_id: self.access.identity.credential_id,
		}
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn set_subjects(&mut self, subjects: Vec<String>) {
		self.access.delegated_subject = None;
		self.access.subjects = subjects;
	}
	fn select_worker(&mut self, run: Uuid, durable_audit: Option<bool>) {
		if let Some(durable) = durable_audit {
			self.access.durable_audit = durable;
		}
		self.access.read_run = Some(run);
		self.access.worker();
	}
	async fn refresh(&mut self, run: Uuid) -> Result<()> {
		self.access.refresh_execution(run).await?;
		crate::apps::execution::repositories::node_cancellations::require_run_open(
			&mut **self.access.tx,
			run,
		)
		.await
		.map_err(Into::into)
	}
	async fn required_grant(&mut self, run: Uuid) -> Result<ExecutionGrant> {
		let result: NativeResult<Grant> = async {
			let policy = self.access.tx.pool().dashboard_policy();
			crate::apps::identity::models::DashboardExecutionOrigin::require_current(
				&mut **self.access.tx,
				run,
				policy.as_ref(),
				aidash_application::ports::accounts::Recheck::Online,
			)
			.await?;
			let select = Grant::select(run);
			let behavior = self.behavior(run);
			crate::database::lock_order::queries::query_one_as(
				&mut **self.access.tx,
				crate::database::lock_order::LockResource::AuthorizationExecution,
				vec![crate::database::lock_order::LockKey::Uuid(run)],
				crate::database::lock_order::LockMode::Share,
				behavior,
				select,
			)
			.await
		}
		.await;
		result.map(Into::into).map_err(Into::into)
	}
	async fn optional_grant(&mut self, run: Uuid) -> Result<Option<ExecutionGrant>> {
		let select = Grant::select(run);
		let behavior = self.behavior(run);
		crate::database::lock_order::queries::query_optional_as::<Grant>(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AuthorizationExecution,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::Share,
			behavior,
			select,
		)
		.await
		.map(|grant| grant.map(Into::into))
		.map_err(Into::into)
	}
	async fn is_external_agent_seat(&mut self, run: Uuid) -> Result<bool> {
		crate::apps::execution::models::Run::is_external_agent_seat_in(&mut **self.access.tx, run)
			.await
			.map_err(Into::into)
	}
	async fn local_origin(&mut self, task: Uuid) -> Result<Option<TaskOrigin>> {
		let result: NativeResult<Option<(String, String, Vec<String>)>> = async {
			let origin: Option<(String, String, Vec<String>)> = {
				let query_bind_1 = task;
				crate::database::native::query_as(
					&Query::select()
						.column(Alias::new("tenant"))
						.column(Alias::new("root_subject"))
						.column(Alias::new("subject_chain"))
						.from(Alias::new("authorization_task_origins"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("task_id")))
								.eq(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								)),
						)
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["tenant", "root_subject", "subject_chain"])
				.fetch_optional(&mut **self.access.tx)
				.await?
			};
			Ok(origin)
		}
		.await;
		result
			.map(|origin| origin.map(Into::into))
			.map_err(Into::into)
	}
	async fn remote_origin(&mut self, task: Uuid) -> Result<Option<TaskOrigin>> {
		let result: NativeResult<Option<(String, String, Vec<String>)>> = async {
			let origin = {
				let query_bind_1 = task;
				crate::database::native::query_as(
					&Query::select()
						.columns([
							(Alias::new("g"), Alias::new("tenant")),
							(Alias::new("g"), Alias::new("root_subject")),
							(Alias::new("g"), Alias::new("subject_chain")),
						])
						.from_as(Alias::new("authorization_remote_outputs"), Alias::new("o"))
						.join(
							reinhardt::query::JoinType::InnerJoin,
							reinhardt::query::TableRef::table_alias(
								Alias::new("authorization_remote_grants"),
								Alias::new("g"),
							),
							Expr::cust("g.id=o.grant_id"),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(o.resource_kind='task' AND o.resource_id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["tenant", "root_subject", "subject_chain"])
				.fetch_optional(&mut **self.access.tx)
				.await?
			};
			Ok(origin)
		}
		.await;
		result
			.map(|origin| origin.map(Into::into))
			.map_err(Into::into)
	}
	async fn federated_origin(&mut self, task: Uuid) -> Result<bool> {
		// A Task without an origin was created by a person: Local. Otherwise
		// the origin recorded whether its creating chain was Federated, and a
		// Task another Node's Run created is Federated itself.
		let sql = Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"COALESCE((SELECT o.federated OR EXISTS (SELECT 1 FROM authorization_remote_outputs r WHERE r.resource_kind = 'task' AND r.resource_id = o.task_id) FROM authorization_task_origins o WHERE o.task_id = ?), false)".to_owned(),
				vec![Expr::value(task).into()],
			))
			.to_string(PostgresQueryBuilder);
		let federated: NativeResult<bool> = crate::database::native::query_scalar(&sql)
			.scalar_one(&mut **self.access.tx)
			.await;
		federated.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	fn set_context(&mut self, context: Value) {
		self.access.context = context;
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
}

pub(crate) mod guard;

pub(crate) mod control;

pub(crate) mod details;

pub(crate) mod semantic;

pub(crate) mod boundaries;

pub(crate) mod resume;

pub(crate) mod admission;

pub(crate) mod entry;

#[cfg(test)]
mod provenance_tests;
