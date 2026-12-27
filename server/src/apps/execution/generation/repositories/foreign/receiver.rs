//! Receiver queries preserve their update lock, replay fence and publication transaction.
use crate::{
	authorization::{access::Access, peer},
	federation::Federation,
};
use aidash_application::{
	Result,
	ports::generation::foreign::receiver::{
		ForeignGenerationReceiver, ForeignGenerationReceiverScope,
	},
};
use aidash_domain::{
	generation::{
		intent::{Intent, guards::Authority},
		policy::{Policy, Spec},
		requests::{Assignment, Request},
	},
	policy::Resource,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub(crate) struct NativeReceiver {
	pub federation: Federation,
	/// The Node the request arrived at.
	pub receiver: aidash_domain::nodes::NodeName,
	/// The receiver as a Node address.
	pub address: String,
}
struct Scope<'a> {
	federation: Federation,
	access: &'a mut Access,
}
#[async_trait]
impl ForeignGenerationReceiver for NativeReceiver {
	fn node_id(&self) -> &str {
		&self.address
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn describe(
		&self,
		outside: &mut aidash_application::OutsideTx,
		source: &str,
		id: Uuid,
	) -> Result<Intent> {
		let sender = aidash_domain::federation::route::Sender {
			tenant: self
				.federation
				.node_tenant_of(outside, &self.receiver)
				.await?,
			node: Some(self.receiver.clone()),
			subject: None,
		};
		peer::authority_request(
			&self.federation,
			&sender,
			source,
			"/scoped/generation/describe",
			&json!({"intent_id":id}),
		)
		.await
		.map_err(Into::into)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		source: String,
		subject: String,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn ForeignGenerationReceiverScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let federation = self.federation.clone();
		let receiver = self.receiver.clone();
		Box::pin(async move {
			let runtime = federation.clone();
			peer::with_mapped_access(
				outside,
				&federation,
				&receiver,
				&source,
				&subject,
				true,
				move |access, within| {
					Box::pin(async move {
						let mut scope = Scope {
							federation: runtime,
							access,
						};
						work(&mut scope, within).await.map_err(crate::Error::from)
					})
				},
			)
			.await
			.map_err(Into::into)
		})
	}
}
#[async_trait]
impl ForeignGenerationReceiverScope for Scope<'_> {
	async fn node_resource(&mut self) -> Result<Resource> {
		let node = self.access.catalog_node().await?;
		self.access.node_resource(&node).await.map_err(Into::into)
	}
	fn authority(&self) -> Authority {
		Authority {
			tenant: self.access.identity.tenant.clone(),
			credential_id: self.access.identity.credential_id,
			subjects: self.access.subjects.clone(),
		}
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn policy(&mut self, id: &str) -> Result<Policy> {
		crate::apps::execution::generation::services::policy::load(
			&mut self.access.tx,
			&self.access.identity.tenant,
			id,
			true,
		)
		.await
		.map_err(Into::into)
	}
	async fn existing(&mut self, source: &str, task: Uuid) -> Result<Option<Request>> {
		let existing: Option<Request> = {
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node=? AND task_id=? AND status IN ('PENDING_APPROVAL','QUEUED','ACTIVE'))".to_owned(),
					vec![Expr::value(source.to_owned()).into(), Expr::value(task).into()],
				));
			crate::database::lock_order::query_optional(
				self.access.tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRequests,
				vec![crate::database::lock_order::LockKey::Uuid(task)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
				None,
			)
			.await?
			.map(|row| crate::database::Record::decode(&row))
			.transpose()?
		};
		Ok(existing)
	}
	async fn replayed(&mut self, source: &str, id: Uuid) -> Result<bool> {
		let replayed: bool = {
			let query_bind_1 = source;
			let query_bind_2 = id.to_string();
			crate::database::native::query_scalar(&Query::select()
					.expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM generation_requests WHERE home_node=? AND foreign_intent->>'id'=?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into()]))
					.to_string(PostgresQueryBuilder))
			.scalar_one(&mut **self.access.tx)
			.await?
		};
		Ok(replayed)
	}
	async fn create(&mut self, intent: &Intent, policy: Policy) -> Result<Assignment> {
		aidash_application::generation::assignment::create_in(
			&mut crate::bootstrap::generation_assignment_scope(&self.federation, self.access),
			&intent.task,
			policy,
			&intent.reason,
			Some(intent),
			&crate::bootstrap::registry_validation_for(&self.federation.store),
		)
		.await
	}
	async fn publish(&mut self, job: &Request, spec: &Spec) -> Result<()> {
		aidash_application::generation::publication::publish(
			&mut crate::bootstrap::generation_publication_scope(&self.federation, self.access),
			job,
			spec,
		)
		.await
	}
	async fn mark_prepared(&mut self, id: Uuid) -> Result<()> {
		{
			let query_bind_1 = id;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_requests"))
					.value(Alias::new("prepared"), true)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=? AND status='QUEUED')".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **self.access.tx)
			.await?
		};
		Ok(())
	}
}
