//! Native provisioning retains authority, visibility and request-lock ownership.
use super::contracts::RequestAccess;
use crate::{
	Error,
	apps::identity::repositories::remote_grants::clock_timestamp,
	authorization::{Authorization, access::Access, catalog, execution, identity::SubjectIdentity},
	database::visibility::VisibilityEpoch,
	federation::Federation,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	authorization::Snapshot,
	ports::generation::{
		provisioning::{
			GenerationActivationScope, GenerationProvisionRead, GenerationProvisioning,
			GenerationTerminalScope,
		},
		publication::GenerationPublication,
	},
};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	generation::{policy::Policy, requests::Request},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, JoinType, Query, QueryStatementBuilder, SimpleExpr, TableRef,
};
use serde_json::Value;

use uuid::Uuid;

pub(crate) struct NativeProvisioning {
	pub runtime: Federation,
}
struct Activation<'a> {
	runtime: &'a Federation,
	access: &'a mut Access,
}
struct Terminal<'a> {
	runtime: &'a Federation,
	transaction: &'a mut crate::database::native::Transaction,
}

/// Whether another chain of the root person who generated the agent of the
/// request `g` uses it (#1012 decision 49): an unfinished Run of the agent in
/// any of that person's chains, or a Duty of theirs that names it and has not
/// stopped for good (a paused one still counts, so resuming it works).
const IN_USE: &str = "(EXISTS (SELECT 1 FROM task_executions u JOIN authorization_execution ue ON ue.run_id = u.id WHERE u.tenant = g.tenant AND u.agent_id = g.agent_id AND u.agent_version = g.agent_version AND u.phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED') AND ue.root_subject = g.root_subject AND u.task_id <> g.task_id) OR EXISTS (SELECT 1 FROM duties d WHERE d.tenant = g.tenant AND d.agent_id = g.agent_id AND d.agent_version = g.agent_version AND d.requester = g.root_subject AND (d.halt IS NULL OR d.halt IN ('paused', 'failures'))))";
/// Whether a script still holds the agent of request `g`: an agent a script
/// asked for stays until the script's own Task ends (#1657 d19).
fn held_by_script() -> SimpleExpr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1_i32))
			.from_as(Alias::new("script_tool_agent_calls"), Alias::new("c"))
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("tasks"), Alias::new("ct")),
				Expr::col(("ct", "id")).eq(Expr::col(("c", "caller_task_id"))),
			)
			.and_where(Expr::col(("c", "tenant")).eq(Expr::col(("g", "tenant"))))
			.and_where(Expr::col(("c", "task_id")).eq(Expr::col(("g", "local_task_id"))))
			.and_where(Expr::col(("ct", "status")).is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
				"ABANDONED",
			]))
			.to_owned(),
	)
	.into()
}
struct Read {
	runtime: Federation,
	_visibility: VisibilityEpoch,
}

#[async_trait]
impl GenerationProvisioning for NativeProvisioning {
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn dispatch_remote(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<()> {
		crate::apps::execution::repositories::node_cancellations::reconcile(outside, &self.runtime)
			.await?;
		// The loop behind this port runs every 500 ms. The whole reconciler has
		// its own service at 30 seconds (ADR 0218).
		crate::authorization::execution::conductor::journal::reconcile::reconcile_node_stops(
			outside,
			&self.runtime,
		)
		.await?;
		crate::generation::remote::dispatch::reconcile(outside, &self.runtime)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn reconcile_foreign(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<()> {
		crate::generation::foreign::reconcile(outside, &self.runtime)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn reconcile_retirements(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<()> {
		Ok(super::lifecycle::retirement_cleanup::reconcile(outside, &self.runtime.store).await?)
	}
	async fn begin_read(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Box<dyn GenerationProvisionRead>> {
		let visibility =
			VisibilityEpoch::begin_for(outside, &self.runtime.store, "provisioning").await?;
		Ok(Box::new(Read {
			runtime: self.runtime.clone(),
			_visibility: visibility,
		}))
	}
	async fn visible_shared(
		&self,
		outside: &mut aidash_application::OutsideTx,
		job: &Request,
	) -> aidash_application::Result<bool> {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: job.credential_id,
			tenant: job.tenant.clone(),
			subject: job.root_subject.clone(),
		};
		let subjects = job.subject_chain.clone();
		Access::scoped_deciding(outside, &self.runtime.store, &identity, async |access| {
			access.subjects = subjects;
			job.visible(access).await
		})
		.await
		.map_err(aidash_application::Error::from)
	}
	fn with_activation<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		job: &'o Request,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationActivationScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<
					's,
					aidash_application::Result<()>,
				> + Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		let runtime = &self.runtime;
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: job.credential_id,
			tenant: job.tenant.clone(),
			subject: job.root_subject.clone(),
		};
		let fut = Access::scoped_boxed_exclusive(
			outside,
			&runtime.store,
			&identity,
			true,
			move |access, _within| {
				Box::pin(async move {
					crate::apps::execution::repositories::node_cancellations::require_generation_open(
						&mut **access.tx,
						job.id,
					)
					.await?;
					if job.is_local() {
						crate::apps::execution::repositories::node_cancellations::require_task_open(
							&mut **access.tx,
							job.task_id,
						)
						.await?;
					}
					crate::apps::execution::models::subnode_journal::batch::begin(&mut **access.tx)
						.await?;
					let mut scope = Activation { runtime, access };
					let result = work(&mut scope, std::marker::PhantomData)
						.await
						.map_err(Error::from);
					crate::apps::execution::models::subnode_journal::batch::finish(
						&mut **scope.access.tx,
						result,
					)
					.await
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}
	fn with_terminal<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		job: &'o Request,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationTerminalScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<
					's,
					aidash_application::Result<()>,
				> + Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		let runtime = &self.runtime;
		let tenant = job.tenant.clone();
		Box::pin(async move {
			let scope = TenancyScope::tenant(&tenant)?;
			runtime
				.store
				.pool
				.scoped_boxed(outside, &scope, move |transaction, _within| {
					Box::pin(async move {
						Authorization::load_with_mode(transaction, &tenant, true).await?;
						crate::apps::execution::models::subnode_journal::batch::begin(
							&mut **transaction,
						)
						.await?;
						let mut terminal = Terminal {
							runtime,
							transaction,
						};
						let result = work(&mut terminal, std::marker::PhantomData)
							.await
							.map_err(Error::from);
						crate::apps::execution::models::subnode_journal::batch::finish(
							&mut **terminal.transaction,
							result,
						)
						.await
					})
				})
				.await
				.map_err(Into::into)
		})
	}
}

#[async_trait]
impl GenerationProvisionRead for Read {
	async fn jobs(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Vec<Request>> {
		let f = &self.runtime;
		let pending = Expr::exists(
			Query::select()
				.expr(Expr::value(1_i32))
				.from_as(Alias::new("node_cancellation_jobs"), Alias::new("j"))
				.and_where(
					Expr::col((Alias::new("j"), Alias::new("tenant")))
						.eq(Expr::col((Alias::new("g"), Alias::new("tenant")))),
				)
				.and_where(Expr::col((Alias::new("j"), Alias::new("kind"))).eq("generation"))
				.and_where(
					Expr::col((Alias::new("j"), Alias::new("work_id")))
						.eq(Expr::col((Alias::new("g"), Alias::new("id")))),
				)
				.to_owned(),
		)
		.not();
		// Its expiry still ends an agent that a script holds.
		let held = Expr::col(("g", "status"))
			.eq("ACTIVE")
			.and(Expr::col(("g", "foreign_intent")).is_null())
			.and(Expr::col(("g", "expires_at")).gt(clock_timestamp()))
			.and(held_by_script())
			.not();
		let jobs:Vec<Request>=crate::database::query_as(&reinhardt::query::Query::select().expr(reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(reinhardt::query::ColumnRef::table_asterisk("g")))).from_as(reinhardt::query::Alias::new("generation_requests"), reinhardt::query::Alias::new("g")).join(reinhardt::query::JoinType::LeftJoin, reinhardt::query::TableRef::table_alias(reinhardt::query::Alias::new("task_executions"), reinhardt::query::Alias::new("r")), reinhardt::query::Expr::cust("r.task_id = g.task_id AND r.agent_id = g.agent_id AND r.agent_version = g.agent_version")).and_where(pending).and_where(held).and_where(reinhardt::query::Expr::cust(format!("g.local_task_id IS NOT NULL AND g.status IN ('PENDING_APPROVAL', 'QUEUED', 'ACTIVE') AND (g.status = 'QUEUED' OR g.expires_at <= CLOCK_TIMESTAMP() OR (g.status = 'PENDING_APPROVAL' AND EXISTS (SELECT 1 FROM tasks t WHERE t.id = g.local_task_id AND t.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'ABANDONED'))) OR (r.phase IN ('COMPLETED', 'FAILED', 'CANCELLED') AND NOT (g.status = 'ACTIVE' AND g.foreign_intent IS NULL AND {IN_USE})))"))).order_by_expr(reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col((reinhardt::query::Alias::new("g"), reinhardt::query::Alias::new("created_at")))), reinhardt::query::Order::Asc).order_by_expr(reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col((reinhardt::query::Alias::new("g"), reinhardt::query::Alias::new("id")))), reinhardt::query::Order::Asc).limit(32).to_string(reinhardt::query::PostgresQueryBuilder))
        .fetch_all(f.store.pool.in_scope_with(outside, &TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile))).await?;
		Ok(jobs)
	}
	fn notify(&self) {
		self.runtime.notify.notify_waiters();
	}
}

impl Activation<'_> {
	fn publication(&mut self) -> super::publication::NativePublication<'_> {
		super::publication::NativePublication {
			runtime: self.runtime,
			access: self.access,
		}
	}
}
#[async_trait]
impl GenerationPublication for Activation<'_> {
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	fn snapshot(&self) -> &Snapshot {
		&self.access.snapshot
	}
	fn replace_snapshot(&mut self, snapshot: Snapshot) {
		self.access.snapshot = snapshot;
	}
	async fn save_authority(&mut self, job: &Request) -> aidash_application::Result<()> {
		self.publication().save_authority(job).await
	}
	async fn register(&mut self, entry: &Entry) -> aidash_application::Result<()> {
		self.publication().register(entry).await
	}
	async fn approve(&mut self, job: &Request, entry: &Entry) -> aidash_application::Result<()> {
		self.publication().approve(job, entry).await
	}
	async fn catalog_history(
		&mut self,
		job: &Request,
		entry: &Entry,
		actor: &str,
	) -> aidash_application::Result<()> {
		self.publication().catalog_history(job, entry, actor).await
	}
	async fn approver(&mut self, job: &Request) -> aidash_application::Result<Option<String>> {
		self.publication().approver(job).await
	}
	async fn may_approve(
		&mut self,
		subject: &str,
		entry: &Entry,
	) -> aidash_application::Result<bool> {
		self.publication().may_approve(subject, entry).await
	}
}
#[async_trait]
impl GenerationActivationScope for Activation<'_> {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> aidash_application::Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let node = self.runtime.config.deployment.to_string();
		crate::apps::registry::repositories::bindings::preview(
			&mut *self.access.tx,
			&node,
			entry,
			self.runtime.store.provider_credentials.is_some(),
		)
		.await
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) {
		self.access.subjects = subjects;
	}
	async fn load(&mut self, tenant: &str, id: Uuid) -> aidash_application::Result<Request> {
		crate::generation::lifecycle::load(&mut self.access.tx, tenant, id)
			.await
			.map_err(Into::into)
	}
	async fn visible_row(&mut self, job: &Request) -> aidash_application::Result<bool> {
		aidash_application::generation::visibility::visible_row(
			&mut crate::bootstrap::generation_visibility_scope(self.access),
			job,
		)
		.await
	}
	async fn require_request(&mut self, job: &Request) -> aidash_application::Result<()> {
		let resource = crate::generation::resource(self.access, &job.policy_id);
		self.access
			.require(&resource, "generation.request")
			.await
			.map_err(Into::into)
	}
	async fn current_policy(&mut self, job: &Request) -> aidash_application::Result<Policy> {
		// The activation only reads the policy. Its writers hold the Tenant's
		// authorization policy, which this transaction holds exclusively.
		crate::generation::policy::read(&mut self.access.tx, &job.tenant, &job.policy_id)
			.await
			.map_err(Into::into)
	}
	async fn pinned_policy(&mut self, job: &Request) -> aidash_application::Result<Value> {
		let access = &mut self.access;
		let document: Value = {
			let query_bind_1 = &job.tenant;
			let query_bind_2 = &job.policy_id;
			let query_bind_3 = job.policy_revision;
			crate::database::native::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::SimpleExpr::from(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("spec")),
					))
					.from(reinhardt::query::Alias::new("generation_policy_history"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant = ? AND policy_id = ? AND revision = ?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
						],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?
		};
		Ok(document)
	}
	async fn catalog_entry(
		&mut self,
		reference: &EntityRef,
		action: &str,
	) -> aidash_application::Result<Entry> {
		catalog::entry(self.access, reference, action)
			.await
			.map_err(Into::into)
	}
	async fn activate(
		&mut self,
		job: &Request,
		actor: &str,
		reason: &str,
	) -> aidash_application::Result<()> {
		aidash_application::generation::lifecycle::activate(
			&mut crate::bootstrap::generation_lifecycle_scope(self.runtime, &mut self.access.tx),
			job,
			actor,
			reason,
		)
		.await
	}
	async fn announce_active(&mut self, job: &Request) -> aidash_application::Result<()> {
		aidash_application::generation::lifecycle::announce(
			&mut crate::bootstrap::generation_lifecycle_scope(self.runtime, &mut self.access.tx),
			job,
			aidash_domain::generation::lifecycle::GenerationRequestStatus::Active,
		)
		.await
	}
	async fn delegate(&mut self, task: Uuid, agent: &EntityRef) -> aidash_application::Result<()> {
		let tenant = self.access.identity.tenant.clone();
		crate::apps::registry::repositories::script_tools::hold_wanted(
			&mut **self.access.tx,
			&tenant,
			task,
		)
		.await?;
		execution::delegate_in(self.runtime, self.access, task, agent).await?;
		crate::authorization::execution::conductor::teams::generated(
			self.access,
			self.runtime,
			task,
			agent,
		)
		.await?;
		Ok(())
	}
}

#[async_trait]
impl GenerationTerminalScope for Terminal<'_> {
	async fn load(&mut self, tenant: &str, id: Uuid) -> aidash_application::Result<Request> {
		crate::generation::lifecycle::load(self.transaction, tenant, id)
			.await
			.map_err(Into::into)
	}
	async fn run_phase(&mut self, job: &Request) -> aidash_application::Result<Option<String>> {
		let f = self.runtime;
		let tx = &mut self.transaction;
		let phase: Option<String> = {
			let query_bind_1 = job.task_id;
			let query_bind_2 = f.config.deployment.as_str();
			crate::database::native::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::SimpleExpr::from(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("phase")),
					))
					.from(reinhardt::query::Alias::new("task_executions"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(task_id = ? AND home_node = ? || '/' || node)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?
		};
		Ok(phase)
	}
	async fn in_use(&mut self, job: &Request) -> aidash_application::Result<bool> {
		if !job.is_local() {
			return Ok(false);
		}
		let used: bool = crate::database::native::query_scalar(
			&reinhardt::query::Query::select()
				.expr(Expr::cust(IN_USE).or(held_by_script()))
				.from_as(
					reinhardt::query::Alias::new("generation_requests"),
					reinhardt::query::Alias::new("g"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(g.tenant = ? AND g.id = ?)".to_owned(),
					vec![
						Expr::value(job.tenant.clone()).into(),
						Expr::value(job.id).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.scalar_one(&mut **self.transaction)
		.await?;
		Ok(used)
	}
	async fn transition(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> aidash_application::Result<()> {
		crate::generation::lifecycle::transition(
			self.runtime,
			self.transaction,
			job,
			status,
			actor,
			reason,
		)
		.await
		.map(|_| ())
		.map_err(Into::into)
	}
}
