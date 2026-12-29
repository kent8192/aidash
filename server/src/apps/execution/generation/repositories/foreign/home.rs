//! Home persistence retains idempotency, shared row locks and the authority transaction.
use super::{NativeForeignGuard, StoredIntent};
use crate::{
	Error,
	authorization::{
		access::Access,
		identity::{Actor, SubjectIdentity},
		peer,
	},
	federation::Federation,
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	authorization::Snapshot,
	ports::generation::foreign::{
		ForeignGenerationGuard,
		home::{HomeGenerationRepository, HomeGenerationScope},
	},
};
use aidash_domain::{
	Task,
	federation::execution::Description,
	generation::{
		intent::{
			Intent, Prepared,
			guards::{Authority, Record},
		},
		remote::Ancestor,
		requests::Request,
	},
	identity::Principal,
	policy::Resource,
	registry::EntityRef,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) struct NativeHome {
	pub federation: Federation,
	/// The local actor, or `None` for a request that a peer Node authenticated,
	/// which has no local actor.
	pub actor: Option<Actor>,
	pub principal: Option<Principal>,
	/// The address of the Node the request arrived at, for a peer's request.
	pub receiver: Option<String>,
}
struct Scope<'a> {
	access: &'a mut Access,
}
impl Scope<'_> {
	fn guard(&mut self) -> NativeForeignGuard<'_> {
		NativeForeignGuard {
			access: self.access,
		}
	}
}
impl NativeHome {
	/// A subject reads its own Tenant's intents; a request that a peer Node
	/// authenticated reads across Tenants. A Deployment Administrator reads
	/// none (#484).
	fn tenancy(&self) -> crate::Result<TenancyScope> {
		match &self.actor {
			Some(Actor::Subject(identity)) => identity.tenancy(),
			Some(Actor::DeploymentAdministrator) => Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
			None => Ok(TenancyScope::Deployment(
				aidash_application::tenancy::DeploymentScopeReason::FederationInbound,
			)),
		}
	}
}

#[async_trait]
impl HomeGenerationRepository for NativeHome {
	fn principal(&self) -> Option<&Principal> {
		self.principal.as_ref()
	}
	fn credential_id(&self) -> Option<Uuid> {
		match &self.actor {
			Some(Actor::Subject(identity)) => Some(identity.credential_id),
			Some(Actor::DeploymentAdministrator) | None => None,
		}
	}
	fn node_id(&self) -> &str {
		self.federation.config.deployment.as_str()
	}
	fn receiver(&self) -> Option<&str> {
		self.receiver.as_deref()
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn load(&self, outside: &mut aidash_application::OutsideTx, id: Uuid) -> Result<Record> {
		let f = &self.federation;
		let row = {
			let query_bind_1 = id;
			crate::database::native::query_as::<StoredIntent>(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_remote_intents"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(f.store.pool.in_scope_with(outside, &self.tenancy()?))
			.await?
		}
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
		Ok(row?.into())
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn HomeGenerationScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let Some(Actor::Subject(identity)) = &self.actor else {
			return Box::pin(async {
				Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				))
			});
		};
		let fut = Access::scoped_boxed_mode(
			outside,
			&self.federation.store,
			identity,
			false,
			move |access, _within| {
				Box::pin(async move {
					let mut scope = Scope { access };
					work(&mut scope, std::marker::PhantomData)
						.await
						.map_err(Error::from)
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}
	fn with_saved<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		record: &'o Record,
		exclusive: bool,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn HomeGenerationScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let store = &self.federation.store;
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: record.credential_id,
			tenant: record.tenant.clone(),
			subject: record.root_subject.clone(),
		};
		let fut = Access::scoped_boxed_exclusive(
			outside,
			store,
			&identity,
			exclusive,
			move |access, _within| {
				Box::pin(async move {
					let mut scope = Scope { access };
					work(&mut scope, std::marker::PhantomData)
						.await
						.map_err(Error::from)
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}
	async fn prepare(&self, home: &str, target: &str, id: Uuid) -> Result<Prepared> {
		let Some(Actor::Subject(identity)) = &self.actor else {
			return Err(
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ActorNotAllowed).into(),
			);
		};
		let home = aidash_domain::nodes::NodeAddress::parse(home)?;
		peer::authority_request(
			&self.federation,
			&aidash_domain::federation::route::Sender {
				node: Some(home.node),
				..peer::node_sender(&identity.tenant)?
			},
			target,
			"/scoped/generation/prepare",
			&json!({"intent_id":id}),
		)
		.await
		.map_err(Into::into)
	}
}
#[async_trait]
impl ForeignGenerationGuard for Scope<'_> {
	fn authority(&self) -> Authority {
		Authority {
			tenant: self.access.identity.tenant.clone(),
			credential_id: self.access.identity.credential_id,
			subjects: self.access.subjects.clone(),
		}
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn job(&mut self, agent: &EntityRef) -> Result<Option<Request>> {
		self.guard().job(agent).await
	}
	async fn intent(&mut self, id: Uuid) -> Result<Option<Record>> {
		self.guard().intent(id).await
	}
	async fn lineage(&mut self, node: &str) -> Result<Vec<Ancestor>> {
		self.guard().lineage(node).await
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.guard().thread(id).await
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.guard().task_resource(task).await
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.guard().require(resource, action).await
	}
	async fn active(&mut self, description: &Description, admission: Uuid) -> Result<bool> {
		self.guard().active(description, admission).await
	}
}
#[async_trait]
impl HomeGenerationScope for Scope<'_> {
	fn home_address(&self) -> String {
		self.access.node_reference().to_owned()
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) {
		self.access.subjects = subjects;
	}
	fn snapshot(&self) -> &Snapshot {
		&self.access.snapshot
	}
	fn snapshot_mut(&mut self) -> &mut Snapshot {
		&mut self.access.snapshot
	}
	async fn inherit_task_origin(&mut self, id: Uuid) -> Result<()> {
		crate::authorization::execution::inherit_task_origin(self.access, id).await?;
		Ok(())
	}
	async fn task(&mut self, id: Uuid) -> Result<Task> {
		self.access.task_read(id).await.map_err(Into::into)
	}
	async fn task_row(&mut self, id: Uuid) -> Result<Task> {
		use aidash_application::ports::authorization::visibility::resources::ResourceAccessScope as _;
		crate::bootstrap::run_visibility_scope(self.access)
			.task_any(id)
			.await?
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))
	}
	async fn insert(&mut self, intent: &Intent) -> Result<()> {
		let access = &mut self.access;
		let identity = &access.identity;
		crate::database::native::query(&format!(
			"{} ON CONFLICT DO NOTHING",
			Query::insert()
				.into_table(Alias::new("generation_remote_intents"))
				.columns(
					[
						"id",
						"task_id",
						"tenant",
						"credential_id",
						"root_subject",
						"subject_chain",
						"binding",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(Expr::cust("$3"))
						.expr(Expr::cust("$4"))
						.expr(Expr::cust("$5"))
						.expr(Expr::cust("$6"))
						.expr(Expr::cust("$7"))
						.to_owned()
				)
				.to_owned()
				.to_string(PostgresQueryBuilder)
		))
		.bind(intent.id)
		.bind(intent.task.id)
		.bind(&identity.tenant)
		.bind(identity.credential_id)
		.bind(&identity.subject)
		.bind(&access.subjects)
		.bind(json!(intent))
		.execute(&mut **access.tx)
		.await?;
		Ok(())
	}
	async fn saved(&mut self, id: Uuid) -> Result<Record> {
		let access = &mut self.access;
		let saved: StoredIntent = {
			let query_bind_1 = id;
			crate::database::native::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_remote_intents"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **access.tx)
			.await?
		};
		Ok(saved.into())
	}
	async fn current(&mut self, id: Uuid) -> Result<Record> {
		let access = &mut self.access;
		let current: StoredIntent = {
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(Alias::new("generation_remote_intents"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			let row = crate::database::lock_order::query_one(
				access.tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRemoteIntents,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				query,
			)
			.await?;
			crate::database::native::Decode::decode(&row, &[])?
		};
		Ok(current.into())
	}
	async fn save_snapshot(&mut self) -> Result<()> {
		let access = &mut self.access;

		{
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = access.snapshot.revision;
			let query_bind_3 = json!(access.snapshot.bundle);
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("authorization_bundles"))
					.value_expr(
						Alias::new("revision"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("document"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **access.tx)
			.await?
		};
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("authorization_revisions"))
				.columns(["tenant", "revision", "document", "actor"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(Expr::cust("$3"))
						.expr(Expr::cust("$4"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.bind(&access.identity.tenant)
		.bind(access.snapshot.revision)
		.bind(json!(access.snapshot.bundle))
		.bind(&access.identity.subject)
		.execute(&mut **access.tx)
		.await?;
		Ok(())
	}
	async fn set_cancelled(&mut self, id: Uuid) -> Result<()> {
		set_cancelled_in(&mut **self.access.tx, id)
			.await
			.map_err(Into::into)
	}
}

/// Persist cancellation before transport, in the caller's exact transaction.
pub(crate) async fn set_cancelled_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> crate::Result<()> {
	crate::database::native::query(
		&Query::update()
			.table(Alias::new("generation_remote_intents"))
			.value(Alias::new("cancelled"), true)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}
