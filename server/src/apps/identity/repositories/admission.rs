//! Admission rows retain their native query trees and the caller's exact transaction.
use crate::{
	Result as NativeResult,
	apps::identity::{
		repositories::execution::GrantScope,
		services::{access::Access, catalog},
	},
	federation::Federation,
};
use aidash_application::{
	Result,
	ports::authorization::{ExecutionGrantSession, admission::ExecutionAdmissionSession},
};
use aidash_domain::{
	Task,
	federation::Delegation,
	identity::execution::{ExecutionGrant, ExecutionPrincipal, TaskOrigin},
	policy::{PolicyBundle, Resource},
	registry::{AgentConfig, EntityRef, Entry},
};
use async_trait::async_trait;
use reinhardt::query::ColumnRef::Asterisk;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub(crate) struct Admission<'a> {
	pub f: &'a Federation,
	pub access: &'a mut Access,
	pub(crate) pending_claim: Option<(Task, Option<crate::store::ClaimFinalization>)>,
}
#[async_trait]
impl ExecutionGrantSession for Admission<'_> {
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
		// An execution admission appends the Agent a task is delegated to. Its refusals are that
		// Agent's, not the Run's own.
		let appended = subjects.len() == self.access.subjects.len() + 1
			&& subjects.starts_with(&self.access.subjects);
		self.access.delegated_subject = if appended {
			subjects.last().cloned()
		} else {
			None
		};
		self.access.subjects = subjects;
	}
	fn select_worker(&mut self, run: Uuid, durable: Option<bool>) {
		GrantScope {
			access: self.access,
		}
		.select_worker(run, durable);
	}
	async fn refresh(&mut self, run: Uuid) -> Result<()> {
		GrantScope {
			access: self.access,
		}
		.refresh(run)
		.await
	}
	async fn required_grant(&mut self, run: Uuid) -> Result<ExecutionGrant> {
		GrantScope {
			access: self.access,
		}
		.required_grant(run)
		.await
	}
	async fn optional_grant(&mut self, run: Uuid) -> Result<Option<ExecutionGrant>> {
		GrantScope {
			access: self.access,
		}
		.optional_grant(run)
		.await
	}
	async fn local_origin(&mut self, task: Uuid) -> Result<Option<TaskOrigin>> {
		GrantScope {
			access: self.access,
		}
		.local_origin(task)
		.await
	}
	async fn remote_origin(&mut self, task: Uuid) -> Result<Option<TaskOrigin>> {
		GrantScope {
			access: self.access,
		}
		.remote_origin(task)
		.await
	}
	async fn federated_origin(&mut self, task: Uuid) -> Result<bool> {
		GrantScope {
			access: self.access,
		}
		.federated_origin(task)
		.await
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
#[async_trait]
impl ExecutionAdmissionSession for Admission<'_> {
	async fn subnode_admission(&mut self, task: &Task, agent: &EntityRef) -> Result<()> {
		super::subnodes::require_admission(self.access, task, agent)
			.await
			.map_err(Into::into)
	}
	async fn require_before_claim(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require_before_claim(resource, action)
			.await
			.map_err(Into::into)
	}
	fn node_id(&self) -> &str {
		self.f.config.deployment.as_str()
	}
	async fn thread_node(&mut self, thread: Uuid) -> Result<aidash_domain::nodes::NodeAddress> {
		let node = self.access.thread_node(thread).await?;
		self.access.set_node(node.clone());
		Ok(self.f.config.deployment.node(node))
	}
	fn bundle(&self) -> &PolicyBundle {
		&self.access.snapshot.bundle
	}
	async fn task(&mut self, id: Uuid) -> Result<Option<Task>> {
		crate::apps::execution::repositories::node_cancellations::require_task_open(
			&mut **self.access.tx,
			id,
		)
		.await?;
		let result: NativeResult<Option<Task>> = async {
			let task_id = id;
			let access = &mut *self.access;
			let task: Option<Task> = {
				let query_bind_1 = task_id;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("tasks"))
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
				.fetch_optional(&mut **access.tx)
				.await?
			};
			Ok(task)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn claimed_run(&mut self, task: Uuid) -> Result<Uuid> {
		let result: NativeResult<Uuid> = async {
			let access = &mut *self.access;
			let f = self.f;
			let run_id: Uuid = {
				let query_bind_1 = f.config.deployment.as_str();
				let query_bind_2 = task;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("task_executions"))
						.cond_where(
							Condition::all()
								.add(crate::database::scope::local_home(
									"task_executions",
									query_bind_1,
								))
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"task_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **access.tx)
				.await?
			};
			Ok(run_id)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn persist_grant(&mut self, grant: &ExecutionGrant) -> Result<()> {
		persist_grant_in(&mut *self.access.tx, grant)
			.await
			.map_err(aidash_application::Error::from)?;
		Ok(())
	}
	async fn admit_plan_connections(
		&mut self,
		grant: &ExecutionGrant,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
		federated: bool,
	) -> Result<()> {
		super::plan_connections::admit(
			&mut **self.access.tx,
			&self.f.store,
			grant,
			snapshot,
			federated,
		)
		.await
		.map_err(Into::into)
	}
	async fn dashboard_origin(&mut self, credential: Uuid) -> Result<Option<(Uuid, Uuid)>> {
		let result: NativeResult<Option<(Uuid, Uuid)>> = async {
			let access = &mut *self.access;
			let origin: Option<(Uuid, Uuid)> = {
				let query_bind_1 = credential;
				crate::database::native::query_as(
					&Query::select()
						.columns([Alias::new("identity_id"), Alias::new("id")])
						.from(Alias::new("dashboard_mappings"))
						.and_where(
							reinhardt::query::Condition::any()
								.add(Expr::col("credential_id").eq(Expr::value(query_bind_1)))
								.add(
									Expr::col("id").in_subquery(
										Query::select()
											.column(Alias::new("mapping_id"))
											.from(Alias::new("authorization_credentials"))
											.and_where(
												Expr::col("id").eq(Expr::value(query_bind_1)),
											)
											.to_owned(),
									),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["identity_id", "id"])
				.fetch_optional(&mut **access.tx)
				.await?
			};
			Ok(origin)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn persist_dashboard_origin(
		&mut self,
		run: Uuid,
		identity: Uuid,
		mapping: Uuid,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			let run_id = run;
			let identity_id = identity;
			let mapping_id = mapping;
			let policy = access.tx.pool().dashboard_policy();
			let binding = if policy.is_some_and(|p| p.authority.is_some()) {
				use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
				let keys = vec![LockKey::Uuid(mapping_id)];
				let resource = LockResource::DashboardMappings;
				let behavior = lock_order::late_in(&mut **access.tx, resource, &keys).await?;
				// orm-query-exception: keep the checked mapping revision locked through admission.
				let query = Query::select()
					.column(Alias::new("revision"))
					.from(Alias::new("dashboard_mappings"))
					.and_where(Expr::col("id").eq(Expr::value(mapping_id)))
					.and_where(Expr::col("identity_id").eq(Expr::value(identity_id)))
					.and_where(Expr::col("tenant").eq(Expr::value(access.identity.tenant.clone())))
					.and_where(Expr::col("enabled").eq(true))
					.to_owned();
				let (revision,): (i64,) = lock_order::queries::query_optional_columns(
					&mut **access.tx,
					resource,
					keys,
					LockMode::Share,
					behavior,
					query,
					&["revision"],
				)
				.await?
				.ok_or(crate::Error::Unauthorized)?;
				Some(
					access
						.tx
						.origins
						.as_ref()
						.ok_or(crate::Error::IdentityStatusUnavailable)?
						.source(identity_id, mapping_id, revision)?,
				)
			} else {
				None
			};
			let account_id = binding.as_ref().and_then(|binding| binding.account_id);
			let source_epoch = binding
				.as_ref()
				.and_then(|binding| binding.source_disable_epoch)
				.map(i64::try_from)
				.transpose()
				.map_err(|_| crate::Error::IdentityStatusUnavailable)?;
			let epoch = binding
				.and_then(|binding| binding.suspension_epoch)
				.map(i64::try_from)
				.transpose()
				.map_err(|_| crate::Error::IdentityStatusUnavailable)?;
			{
				let query_bind_1 = run_id;
				let query_bind_2 = identity_id;
				let query_bind_3 = mapping_id;
				crate::database::native::query(
					&Query::insert()
						.into_table(Alias::new("dashboard_execution_origins"))
						.columns([
							Alias::new("run_id"),
							Alias::new("identity_id"),
							Alias::new("mapping_id"),
							Alias::new("tenant"),
							Alias::new("account_id"),
							Alias::new("suspension_epoch"),
							Alias::new("source_disable_epoch"),
						])
						.from_subquery(
							reinhardt::query::Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()],
								))
								.expr(crate::database::scope::tenant())
								.expr(Expr::value(account_id))
								.expr(Expr::value(epoch))
								.expr(Expr::value(source_epoch))
								.to_owned(),
						)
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
	async fn local_delegation(&mut self, task: Uuid, agent: &EntityRef) -> Result<Delegation> {
		let result: NativeResult<Delegation> = async {
			let access = &mut *self.access;
			let f = self.f;
			let delegation: Delegation = {
				let query_bind_1 = task;
				let query_bind_2 = f.config.deployment.as_str();
				let query_bind_3 = &agent.id;
				let query_bind_4 = &agent.version;
				crate::database::query_as(
					&Query::insert()
						.into_table(Alias::new("delegations"))
						.columns([
							Alias::new("task_id"),
							Alias::new("node_id"),
							Alias::new("agent_id"),
							Alias::new("agent_version"),
							Alias::new("tenant"),
						])
						.from_subquery(
							Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								))
								// The delegated Task runs on its Thread's Node.
								.expr(SimpleExpr::CustomWithExpr(
									"(? || '/' || (SELECT node FROM threads WHERE id = (SELECT thread_id FROM tasks WHERE id = ?)))".to_owned(),
									vec![
										Expr::value(query_bind_2.to_owned()).into(),
										Expr::value(query_bind_1.to_owned()).into(),
									],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_4.to_owned()).into()],
								))
								.expr(crate::database::scope::tenant())
								.to_owned(),
						)
						.returning([
							Alias::new("task_id"),
							Alias::new("node_id"),
							Alias::new("agent_id"),
							Alias::new("agent_version"),
						])
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(&mut **access.tx)
				.await?
			};
			Ok(delegation)
		}
		.await;
		result.map_err(Into::into)
	}

	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	async fn require_live_agent(&mut self, task: Uuid, agent: &EntityRef) -> Result<()> {
		crate::generation::provision::require_live(
			self.access,
			self.f.config.deployment.as_str(),
			task,
			agent,
		)
		.await
		.map_err(Into::into)
	}
	async fn latest_executor(&mut self, agent: &EntityRef) -> Result<EntityRef> {
		let entry =
			crate::authorization::catalog::resolve(self.access, agent, "agent", "agent.execute")
				.await?;
		Ok(EntityRef::from(&entry))
	}
	async fn executable_entry(&mut self, agent: &EntityRef) -> Result<Entry> {
		catalog::entry(self.access, agent, "agent.execute")
			.await
			.map_err(Into::into)
	}
	async fn active_installation(&mut self, entry: &Entry) -> Result<bool> {
		crate::marketplace::active(self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn check_pinned_installation(&mut self, entry: &Entry) -> Result<()> {
		crate::apps::registry::repositories::marketplace_recalls::check(
			&mut **self.access.tx,
			entry,
		)
		.await
		.map_err(aidash_application::Error::from)?;
		crate::marketplace::check_pinned(self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn bindings(
		&mut self,
		task_model: Option<&aidash_domain::TaskModel>,
		entry: &Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let mut selected = task_model.cloned();
		if entry.config["model"].is_null()
			&& let Some(model) = &mut selected
		{
			crate::authorization::catalog::pin_task_model(self.access, model).await?;
		}
		let task_model = selected.as_ref();
		let caller = if entry.id == aidash_domain::tool::conductor::ID {
			self.access.subjects.clone()
		} else {
			self.access.subjects[..self.access.subjects.len().saturating_sub(1)].to_vec()
		};
		crate::apps::registry::repositories::bindings::check_task_model(
			&self.f.store,
			false,
			self.access,
			entry,
			task_model,
			&caller,
		)
		.await?;
		crate::apps::registry::repositories::bindings::authorized(
			task_model,
			self.access,
			entry,
			false,
			self.f.store.provider_credentials.is_some(),
		)
		.await
		.map_err(Into::into)
	}

	async fn prepare_thread(
		&mut self,
		task: &Task,
		config: &AgentConfig,
		agent: &str,
	) -> Result<Option<Uuid>> {
		let thread = crate::capabilities::sessions::prepare_admission(
			&self.f.store,
			self.access,
			task,
			config,
			agent,
		)
		.await?;
		// The Conductor leads a Thread only while it takes new Tasks.
		if agent == aidash_domain::tool::conductor::ID
			&& !crate::apps::workspaces::models::Thread::lock_for_task(
				&mut **self.access.tx,
				task.thread_id,
			)
			.await?
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ThreadNotConducted,
			));
		}
		Ok(thread)
	}
	async fn prepare_external_thread(
		&mut self,
		task: &Task,
		_entry: &Entry,
	) -> Result<Option<Uuid>> {
		crate::capabilities::sessions::prepare_external_admission(&self.f.store, self.access, task)
			.await
			.map_err(Into::into)
	}
	async fn claim(
		&mut self,
		task: &Task,
		revision: i64,
		subject: &str,
		entry: &Entry,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	) -> Result<Task> {
		let (claimed, finalization) = self
			.f
			.store
			.claim_in(
				&mut self.access.tx,
				task,
				revision,
				subject,
				entry,
				Some(snapshot),
			)
			.await
			.map_err(aidash_application::Error::from)?;
		crate::semantic::repositories::bindings::claimed(
			&self.f.store,
			&mut crate::semantic::service::Lease::Inherited(self.access),
			task.id,
			entry,
		)
		.await?;
		// Defer admit_thread (2740), run_inboxes (3500), and task.claimed (3510)
		// until admit_thread finishes CoreExecutionScopes (2110).
		self.pending_claim = Some((claimed.clone(), finalization));
		Ok(claimed)
	}
	async fn claim_external(
		&mut self,
		task: &Task,
		revision: i64,
		owner: &str,
		entry: &Entry,
		seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
	) -> Result<Task> {
		self.f
			.store
			.claim_external_in(&mut self.access.tx, task, revision, owner, entry, seat)
			.await
			.map_err(Into::into)
	}
	async fn admit_thread(
		&mut self,
		task: &Task,
		run: Uuid,
		thread: Option<Uuid>,
		config: &AgentConfig,
		agent: &str,
	) -> Result<()> {
		crate::capabilities::sessions::admit(
			&self.f.store,
			self.access,
			task,
			run,
			thread,
			config,
			agent,
		)
		.await?;
		if let Some((claimed, finalization)) = self.pending_claim.take() {
			self.f
				.store
				.finish_claim_in(&mut self.access.tx, &claimed, finalization)
				.await
				.map_err(aidash_application::Error::from)?;
		}
		Ok(())
	}
	async fn admit_external_thread(
		&mut self,
		task: &Task,
		run: Uuid,
		thread: Option<Uuid>,
		entry: &Entry,
	) -> Result<()> {
		crate::capabilities::sessions::admit_external(
			&self.f.store,
			self.access,
			task,
			run,
			thread,
			&entry.id,
		)
		.await
		.map_err(Into::into)
	}
	async fn delegation_event(&mut self, thread: Uuid, delegation: &Delegation) -> Result<()> {
		self.f
			.store
			.event(
				&mut self.access.tx,
				Some(thread),
				"task.delegated",
				json!(delegation),
			)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
}

/// The native admission owner validates live Home bindings once at creation.
/// Afterwards the scalar evidence belongs to the executing Run, not Home lifetime.
pub(crate) async fn persist_grant_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	grant: &ExecutionGrant,
) -> NativeResult<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::db::orm::execution::convert_values;
	// Acquire in strict ADR 0256 order: AuthorizationThreads (1570) -> Tasks (1690) -> TaskExecutions (1720).
	// A handover by a Run holds that Run and its Subnode already, so it takes these late.
	// The Thread is shared as an authority check shares it: the transaction can
	// check a recipient on it later, and a held lock is never raised.
	for (resource, key, id, mode) in [
		(
			LockResource::AuthorizationThreads,
			"thread_id",
			grant.thread_id,
			LockMode::Share,
		),
		(LockResource::Tasks, "id", grant.task_id, LockMode::KeyShare),
		(
			LockResource::TaskExecutions,
			"id",
			grant.run_id,
			LockMode::KeyShare,
		),
	] {
		let mut query = Query::select();
		query
			.column(Alias::new(key))
			.from(Alias::new(resource.name()))
			.and_where(Expr::col(key).eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(Expr::value(&grant.tenant)));
		if matches!(resource, LockResource::TaskExecutions | LockResource::Tasks) {
			query.and_where(Expr::col("thread_id").eq(Expr::value(grant.thread_id)));
		}
		if matches!(resource, LockResource::TaskExecutions) {
			query.and_where(Expr::col("task_id").eq(Expr::value(grant.task_id)));
		}
		if lock_order::late::query_optional(tx, resource, vec![LockKey::Uuid(id)], mode, query)
			.await?
			.is_none()
		{
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
	}
	let (sql, values) = Query::insert()
		.into_table(Alias::new("authorization_execution"))
		.columns(
			[
				"run_id",
				"task_id",
				"thread_id",
				"tenant",
				"credential_id",
				"root_subject",
				"subject_chain",
			]
			.map(Alias::new),
		)
		.from_subquery(
			Query::select()
				.expr(Expr::value(grant.run_id))
				.expr(Expr::value(grant.task_id))
				.expr(Expr::value(grant.thread_id))
				.expr(Expr::value(&grant.tenant))
				.expr(Expr::value(grant.credential_id))
				.expr(Expr::value(&grant.root_subject))
				.expr(crate::database::text_array(grant.subject_chain.clone()))
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}
