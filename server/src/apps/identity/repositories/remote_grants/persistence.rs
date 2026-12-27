//! Original Source statements preserve advisory locks, row leases, database TTL and audit writes.
use super::Grant as GrantRow;
use crate::apps::identity::repositories::home_execution::{EndAccess, Repository, Scope};
use crate::{
	Result as NativeResult,
	authorization::{access::Access, identity::SubjectIdentity},
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Result,
	ports::authorization::{
		home::{HomeRepository, HomeScope},
		source::{
			SourceAuthorityScope,
			grants::{GrantRepository, GrantScope},
		},
	},
};
use aidash_domain::{
	Task,
	federation::{
		execution::{Inspection, PrepareInput, home::Grant, node_handoff::NodeHandoff},
		tool_lists::{FederationToolRequest, ToolList},
	},
	identity::execution::ExecutionPrincipal,
	nodes::NodeAddress,
	policy::{PolicyBundle, Resource},
	semantic::remote::{Binding, Request},
};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;
/// The grant `id` that this Deployment gave to `node`.
pub(crate) async fn source_grant_in(
	db: impl crate::database::native::Executor,
	id: Uuid,
	node: &str,
) -> NativeResult<Option<Grant>> {
	let query = Query::select()
		.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
		.from(Alias::new("authorization_remote_grants"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("node_id").eq(Expr::value(node)))
		.to_string(PostgresQueryBuilder);
	let row: Option<GrantRow> = crate::database::native::query_as(&query)
		.fetch_optional(db)
		.await?;
	Ok(row.map(Into::into))
}
pub(crate) async fn live(access: &mut Access, id: Uuid) -> NativeResult<bool> {
	Ok({
		let query_bind_1 = id;
		crate::database::native::query_scalar(
			&Query::select()
				.expr(super::live_condition("authorization_remote_grants"))
				.from(Alias::new("authorization_remote_grants"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **access.tx)
		.await?
	})
}
/// Saves the answer of an onward `delegate` (#654) as the replay of the
/// asking grant's command, so a repeat under the same key answers it after the
/// target has claimed the child. `execute` saves a local delegation's answer
/// inside the command's lease and moves the binding to the Task's revision;
/// this runs after the lease, when the hand-on has changed nothing of the
/// grant's own Task, so it leaves the binding alone. A repeat that raced this
/// one saved the same answer, so an existing row is kept.
pub(crate) async fn save_onward_replay(
	access: &mut Access,
	grant: Uuid,
	(key, digest): (&str, &str),
	result: &Value,
) -> NativeResult<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new("authorization_remote_commands"))
		.columns(["grant_id", "request_key", "digest", "result", "tenant"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			grant.into(),
			key.to_owned().into(),
			digest.to_owned().into(),
			result.clone().into(),
			access.identity.tenant.clone().into(),
		])
		.on_conflict(
			OnConflict::columns(["grant_id", "request_key"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	access
		.tx
		.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	Ok(())
}
/// The delegation chain a Remote Grant pins, read under the caller's lease:
/// its root person, every Agent so far, and the receiver's executor.
pub(crate) async fn subject_chain(access: &mut Access, id: Uuid) -> NativeResult<Vec<String>> {
	crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("subject_chain"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
}
#[async_trait]
impl<A: std::ops::DerefMut<Target = Access> + Send> SourceAuthorityScope for Scope<A> {
	fn source_subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn source_replace_subjects(&mut self, subjects: Vec<String>) {
		self.access.subjects = subjects;
	}
	fn source_bundle(&self) -> &PolicyBundle {
		&self.access.snapshot.bundle
	}
	fn source_context(&mut self, attributes: Value) {
		self.access.context = attributes;
	}
	fn source_resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn generation_home(
		&mut self,
		task: &Task,
		node: &str,
		generation: Option<&Value>,
	) -> Result<()> {
		crate::generation::foreign::check_home(&mut self.access, task, node, generation)
			.await
			.map_err(Into::into)
	}
	async fn source_thread(&mut self, id: Uuid) -> Result<Resource> {
		HomeScope::thread(self, id).await
	}
	async fn source_task_resource(&mut self, task: &Task) -> Result<Resource> {
		HomeScope::task_resource(self, task).await
	}
	async fn source_require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		HomeScope::require(self, resource, action).await
	}
}
/// The onward route of `task`, if a topology handoff created it.
async fn handoff(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<Option<NodeHandoff>> {
	let value: Option<Option<Value>> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("node_handoff"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(value.flatten().map(serde_json::from_value).transpose()?)
}
#[async_trait]
impl<A: EndAccess> GrantScope for Scope<A> {
	async fn node_handoff(&mut self, task: Uuid) -> Result<Option<NodeHandoff>> {
		handoff(self.access.tx.as_mut(), task).await
	}
	async fn require_discoverable_agent(
		&mut self,
		receiver: &NodeAddress,
		agent: &aidash_domain::registry::EntityRef,
	) -> Result<()> {
		let sender = self.access.catalog_node().await?;
		let search = aidash_domain::registry::Search {
			query: Some(agent.id.clone()),
			..Default::default()
		};
		let visible = crate::authorization::peer::discovery::discover_from(
			&self.runtime,
			&mut self.access,
			Some(sender),
			&search,
			Some(receiver),
		)
		.await?;
		if visible
			.agents
			.iter()
			.any(|card| card.entity.id == agent.id && card.entity.version == agent.version)
		{
			Ok(())
		} else {
			Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))
		}
	}
	fn home_address(&self) -> String {
		self.access.node_reference().to_owned()
	}
	async fn registered_tool_request(
		&mut self,
		receiver: &str,
	) -> Result<Option<FederationToolRequest>> {
		let (Ok(receiver), Ok(home)) = (
			NodeAddress::parse(receiver),
			NodeAddress::parse(self.access.node_reference()),
		) else {
			return Ok(None);
		};
		let access = &mut *self.access;
		crate::apps::identity::repositories::node_registrations::get(
			access.tx.as_mut(),
			&access.identity.tenant,
			home.node.as_str(),
			&receiver,
		)
		.await
		.map(|registration| registration.map(|registration| registration.tool_request))
		.map_err(Into::into)
	}
	async fn run_only_tool_request(&mut self, grant: Uuid) -> Result<ToolList> {
		let stored: Option<Value> = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COALESCE(tool_request_additions, '[]'::jsonb)"))
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(grant)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.access.tx)
		.await?;
		Ok(match stored {
			Some(value) => serde_json::from_value(value)?,
			None => ToolList::default(),
		})
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) {
		self.access.subjects = subjects;
	}
	fn append_subject(&mut self, subject: String) {
		self.access.subjects.push(subject);
	}
	async fn record_refusal(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		reason: &str,
	) -> Result<()> {
		let records = self
			.access
			.subjects
			.iter()
			.map(|subject| {
				let input = self
					.access
					.evaluation(subject, resource, "federation.execute");
				let mut decision = self.access.snapshot.bundle.evaluate(&input);
				decision.allowed = false;
				decision.reason = reason.into();
				decision.revision = self.access.snapshot.revision;
				(input, decision)
			})
			.collect::<Vec<_>>();
		self.access.record(&records).await.map_err(Into::into)
	}
	async fn inherit_task_origin(&mut self, id: Uuid) -> Result<()> {
		crate::apps::execution::repositories::node_cancellations::require_task_open(
			self.access.tx.as_mut(),
			id,
		)
		.await?;
		crate::authorization::execution::inherit_task_origin(&mut self.access, id)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn is_subnode_thread(&mut self, thread: Uuid) -> Result<bool> {
		use crate::apps::execution::models::subnodes::SubnodeRecord;
		use reinhardt::db::orm::Model;
		let records = SubnodeRecord::objects()
			.filter(SubnodeRecord::field_tenant().eq(self.access.identity.tenant.clone()))
			.filter(SubnodeRecord::field_thread_id().eq(thread))
			.all_with_executor(self.access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		Ok(!records.is_empty())
	}
	async fn live(&mut self, id: Uuid) -> Result<bool> {
		crate::apps::execution::repositories::node_cancellations::require_grant_open(
			self.access.tx.as_mut(),
			id,
		)
		.await?;
		live(&mut self.access, id).await.map_err(Into::into)
	}
	fn set_dependency_checks(
		&mut self,
		checks: Option<aidash_application::authorization::source::grants::DependencyChecks>,
	) {
		self.access.grant_dependency_checks = checks;
	}
	async fn release_probe(self) -> Result<()> {
		self.access.release_access().await.map_err(Into::into)
	}
	async fn grant_reads_visible(&mut self, id: Uuid) -> Result<bool> {
		self.access
			.grant_reads_visible(id)
			.await
			.map_err(Into::into)
	}
	async fn semantic_binding(
		&mut self,
		task: &Task,
		node: &str,
		inspection: &Inspection,
		request: &Request,
	) -> Result<Binding> {
		crate::authorization::remote::semantic::binding(
			&self.runtime,
			&mut self.access,
			task,
			node,
			inspection,
			request,
		)
		.await
		.map_err(Into::into)
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		self.runtime
			.store
			.event(&mut self.access.tx, Some(thread), kind, data)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn command_lock(&mut self, id: Uuid) -> Result<()> {
		use reinhardt::query::IntoIden;
		crate::database::lock_order::advisory_xact(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AdvisoryRemoteGrantCommand,
			crate::database::lock_order::LockKey::Uuid(id),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![
					Expr::value(id.to_string()).into(),
					Expr::value(71_003_801_i64).into(),
				],
			)],
		)
		.await
		.map_err(Into::into)
	}
	async fn current_grant(&mut self, id: Uuid) -> Result<Grant> {
		// A repeated preparation finds the grant after its Task (ADR 0256).
		let keys = vec![crate::database::lock_order::LockKey::Uuid(id)];
		let behavior = crate::database::lock_order::late_in(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
			&keys,
		)
		.await?;
		let row: GrantRow = crate::database::lock_order::queries::query_one_as(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
			keys,
			crate::database::lock_order::LockMode::Share,
			behavior,
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await?;
		Ok(row.into())
	}
	async fn locked_task(&mut self, id: Uuid, exclusive: bool) -> Result<Task> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		// Authorizing a Task produced by another grant can already have locked
		// that producer's execution binding and disclosed entries (ADR 0256).
		let keys = vec![LockKey::Uuid(id)];
		let behavior = lock_order::late(&mut self.access.tx, LockResource::Tasks, &keys);
		lock_order::queries::query_one_record(
			&mut **self.access.tx,
			LockResource::Tasks,
			keys,
			if exclusive {
				LockMode::Update
			} else {
				LockMode::Share
			},
			behavior,
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await
		.map_err(Into::into)
	}

	async fn insert_grant(
		&mut self,
		input: &PrepareInput,
		task: &Task,
		metadata: &Value,
	) -> Result<u64> {
		let handoff = self.node_handoff(task.id).await?;
		let result: NativeResult<u64> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			let selection = input.task_model.clone().map(
				aidash_application::ports::authorization::commands::effects::TaskModelSelection::Explicit,
			);
			crate::authorization::execution::set_task_model(access, task.id, selection.as_ref())
				.await?;
			let inserted = {
				let query_bind_1 = input.id;
				let query_bind_2 = task.id;
				let query_bind_3 = task.revision;
				let query_bind_4 = task.thread_id;
				let query_bind_5 = &input.node_id;
				let query_bind_6 = &identity.tenant;
				let query_bind_7 = identity.credential_id;
				let query_bind_8 = &identity.subject;
				let query_bind_9 = &access.subjects;
				let query_bind_10 = metadata;
				let query_bind_11 = input.ttl_seconds as f64;
				crate::database::lock_order::execute_fresh_row(
					&mut **access.tx,
					crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
					crate::database::lock_order::LockKey::Uuid(input.id),
					None,
					|insert| {
						insert
							.columns([
								reinhardt::query::Alias::new("id"),
								reinhardt::query::Alias::new("task_id"),
								reinhardt::query::Alias::new("task_revision"),
								reinhardt::query::Alias::new("thread_id"),
								reinhardt::query::Alias::new("node_id"),
								reinhardt::query::Alias::new("tenant"),
								reinhardt::query::Alias::new("credential_id"),
								reinhardt::query::Alias::new("root_subject"),
								reinhardt::query::Alias::new("subject_chain"),
								reinhardt::query::Alias::new("inspection"),
								reinhardt::query::Alias::new("expires_at"),
								reinhardt::query::Alias::new("node"),
							])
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
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_6.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_7.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_8.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![crate::database::text_array(query_bind_9.to_owned())]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_10.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(CLOCK_TIMESTAMP() + MAKE_INTERVAL(secs => ?))".to_owned(),
									vec![Expr::value(query_bind_11.to_owned()).into()]
								))
								// The Home Node issuing the grant is its Thread's.
								.expr(crate::database::scope::thread_node(query_bind_4))
								.to_owned(),
							)
							.on_conflict(OnConflict::new().do_nothing());
					},
				)
				.await?
			};
			if inserted == 1
				&& let Some(handoff) = handoff
			{
				for result in handoff.inputs {
					let mut sources = vec![("message".into(), result.message)];
					sources.extend(
						result
							.attachments
							.into_iter()
							.map(|file| ("attachment".into(), file.id)),
					);
					crate::apps::federation::remote::models::AuthorizationRemoteGrantRead::record_sources(
						&mut **access.tx, input.id, result.thread, &sources,
					)
					.await?;
				}
			}
			Ok(inserted)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn persist_semantic(&mut self, id: Uuid, semantic: &Value) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			{
				let query_bind_1 = id;
				let query_bind_2 = semantic;
				crate::database::native::query(
					&reinhardt::query::Query::update()
						.table(reinhardt::query::Alias::new("authorization_remote_grants"))
						.value_expr(
							reinhardt::query::Alias::new("semantic"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn revocation_grant(&mut self, task_id: Uuid, id: Uuid) -> Result<Option<Grant>> {
		let result: NativeResult<Option<GrantRow>> = async {
			let identity = self.access.identity.clone();
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = id;
				let query_bind_2 = task_id;
				let query_bind_3 = &identity.tenant;
				let query_bind_4 = &identity.subject;
				crate::database::lock_order::queries::query_optional_as::<GrantRow>(
					&mut **access.tx,
					crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
					vec![crate::database::lock_order::LockKey::Uuid(query_bind_1)],
					crate::database::lock_order::LockMode::Update,
					None,
					Query::select()
						.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
						.from(Alias::new("authorization_remote_grants"))
						.and_where(Expr::col("id").eq(Expr::value(query_bind_1)))
						.and_where(Expr::col("task_id").eq(Expr::value(query_bind_2)))
						.and_where(Expr::col("tenant").eq(Expr::value(query_bind_3)))
						.and_where(Expr::col("root_subject").eq(Expr::value(query_bind_4)))
						.to_owned(),
				)
				.await?
			})
		}
		.await;
		result.map(|r| r.map(Into::into)).map_err(Into::into)
	}
	async fn revoke_locked(&mut self, id: Uuid) -> Result<()> {
		let access = &mut *self.access;
		revoke_in(&mut **access.tx, &access.identity.tenant, id)
			.await
			.map_err(Into::into)
	}
	async fn finish(self, result: Result<()>) -> Result<()> {
		self.access
			.end_access(result.map_err(Into::into))
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl GrantRepository for Repository {
	type Scope = Scope;
	type SourceScope<'o> = Scope<crate::database::native::Open<'o, Access>>;
	fn peer_cache(
		&self,
	) -> std::sync::Arc<aidash_application::authorization::source::grants::GrantPeerCache> {
		self.runtime.store.grant_peer_cache.clone()
	}
	async fn check_dependency(
		&self,
		route: &aidash_domain::federation::route::Route,
		input: &aidash_domain::federation::dependencies::Input,
		remaining: std::time::Duration,
	) -> aidash_application::ports::federation::dependencies::Check {
		use aidash_application::ports::federation::dependencies::DependencyTransport as _;
		crate::apps::federation::remote::services::wire::Wire::of(&self.runtime)
			.check(route, input, remaining)
			.await
	}
	fn source_identity(&self) -> Option<ExecutionPrincipal> {
		HomeRepository::identity(self)
	}
	fn validation(&self) -> aidash_application::registry::DefinitionValidation {
		crate::bootstrap::registry_validation_for(&self.runtime.store)
	}
	async fn require_onward_parent(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		task: Uuid,
	) -> Result<()> {
		let parent =
			self.runtime
				.store
				.pool
				.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
					let route = handoff(tx.as_mut(), task).await?;
					let Some(route) = route.filter(|route| route.path.len() > 2) else {
						return Ok(None);
					};
					let run = crate::apps::execution::repositories::operations::remote_tools::bounding_run(
					tx.as_mut(),
					route.asking_run,
				)
				.await?;
					crate::apps::execution::models::RunInput::read_run(tx.as_mut(), run)
						.await
						.map(Some)
				})
				.await?;
		let Some(run) = parent else {
			return Ok(());
		};
		let (parent, _) = crate::authorization::peer::admission::worker_lease(
			outside,
			&self.runtime,
			&run.metadata(),
		)
		.await?
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let held = if parent.identity.tenant == tenant {
			Ok(())
		} else {
			Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			))
		};
		parent.finish(held).await.map_err(Into::into)
	}
	async fn source_begin<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
	) -> Result<Self::SourceScope<'o>> {
		let Some(crate::authorization::identity::Actor::Subject(identity)) = &self.actor else {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::forbidden::ForbiddenReason::CrossNodeGrantRevoked,
			)
			.into());
		};
		let access = if let Some(run) = &self.worker {
			crate::apps::identity::services::execution::access_for_run(
				outside,
				&self.runtime.store,
				run,
				true,
			)
			.await?
			.ok_or(crate::Error::ForbiddenBecause(
				aidash_domain::forbidden::ForbiddenReason::CrossNodeGrantRevoked,
			))?
		} else {
			let mut access = crate::database::native::Open::with(outside, async |opening| {
				Access::open(&opening, &self.runtime.store, identity).await
			})
			.await?;
			if let Some(chain) = &self.chain {
				if chain.len() < 2 || chain.first() != Some(&identity.subject) {
					return match access
						.finish(Err::<(), _>(crate::Error::ForbiddenBecause(
							aidash_domain::forbidden::ForbiddenReason::CrossNodeGrantRevoked,
						)))
						.await
					{
						Ok(()) => Err(crate::Error::ForbiddenBecause(
							aidash_domain::forbidden::ForbiddenReason::CrossNodeGrantRevoked,
						)
						.into()),
						Err(error) => Err(error.into()),
					};
				}
				access.subjects = chain.clone();
			}
			access
		};
		Ok(Scope {
			runtime: self.runtime.clone(),
			access,
			chain: self.chain.clone(),
		})
	}
	async fn begin_grant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		grant: &Grant,
	) -> Result<Scope> {
		let identity = SubjectIdentity {
			http_session: None,
			tenant: grant.tenant.clone(),
			subject: grant.root_subject.clone(),
			credential_id: grant.credential_id,
		};
		Ok(Scope {
			runtime: self.runtime.clone(),
			access: Box::new(
				crate::database::native::Open::with(outside, async |opening| {
					Access::open(&opening, &self.runtime.store, &identity).await
				})
				.await?
				.detach(),
			),
			chain: None,
		})
	}
	async fn source_grant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		node: &str,
	) -> Result<Option<Grant>> {
		// A remote worker names the grant, not its Tenant (#241).
		let scope = TenancyScope::Deployment(DeploymentScopeReason::FederationInbound);
		source_grant_in(
			self.runtime.store.pool.in_scope_with(outside, &scope),
			id,
			node,
		)
		.await
		.map_err(Into::into)
	}
	async fn source_request<T: DeserializeOwned + Send>(
		&self,
		home: &str,
		node: &str,
		path: &str,
		input: &Value,
		identity: &ExecutionPrincipal,
	) -> Result<T> {
		let sender = aidash_domain::federation::route::Sender {
			node: Some(aidash_domain::nodes::NodeAddress::parse(home)?.node),
			subject: Some(identity.subject.clone()),
			..crate::authorization::peer::node_sender(&identity.tenant)?
		};
		crate::authorization::peer::authority_request(&self.runtime, &sender, node, path, input)
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl<A: std::ops::DerefMut<Target = Access> + Send>
	aidash_application::ports::authorization::source::SourcePeerScope for Scope<A>
{
	async fn route(
		&mut self,
		node: &str,
	) -> Result<Option<aidash_domain::federation::route::Route>> {
		self.access.route_to(node).await.map_err(Into::into)
	}
}

/// Revocation is irreversible and shares the grant row with Home command leases.
pub(crate) async fn revoke_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> NativeResult<()> {
	crate::database::native::query(
		&Query::update()
			.table(Alias::new("authorization_remote_grants"))
			.value(Alias::new("revoked"), true)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// The lifecycle caller holds exclusive policy; retain the existing revocation
/// event in that same transaction and make duplicate cleanup idempotent.
pub(crate) async fn revoke_for_node_in(
	store: &crate::store::Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> NativeResult<()> {
	let grant: GrantRow = crate::database::lock_order::queries::query_one_as(
		&mut *tx,
		crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(tenant))
			.to_owned(),
	)
	.await?;
	if !grant.revoked {
		revoke_in(tx, tenant, id).await?;
		store
			.event_in_executor(
				tx,
				Some(grant.thread_id),
				"task.remote_grant_revoked",
				serde_json::json!({"grant_id":id,"task_id":grant.task_id}),
			)
			.await?;
	}
	Ok(())
}
