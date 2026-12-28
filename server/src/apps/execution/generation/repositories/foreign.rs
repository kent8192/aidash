//! Foreign-generation query adapters retain their original row locks and transaction.
use crate::{authorization::access::Access, federation::Federation};
use aidash_application::{
	Result,
	ports::generation::foreign::{ForeignGenerationBinding, ForeignGenerationGuard},
};
use aidash_domain::{
	Task,
	federation::execution::Description,
	generation::{
		intent::guards::{Authority, Record},
		remote::Ancestor,
		requests::Request,
	},
	policy::Resource,
	registry::EntityRef,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::QueryStatementBuilder as _;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, PostgresQueryBuilder, Query, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

struct StoredIntent {
	tenant: String,
	credential_id: Uuid,
	root_subject: String,
	subject_chain: Vec<String>,
	binding: Value,
	cancelled: bool,
}
crate::native_record!(StoredIntent {
	tenant,
	credential_id,
	root_subject,
	subject_chain,
	binding,
	cancelled
});

impl From<StoredIntent> for Record {
	fn from(row: StoredIntent) -> Self {
		Self {
			tenant: row.tenant,
			credential_id: row.credential_id,
			root_subject: row.root_subject,
			subject_chain: row.subject_chain,
			binding: row.binding,
			cancelled: row.cancelled,
		}
	}
}
pub(crate) struct NativeForeignGuard<'a> {
	pub access: &'a mut Access,
}
#[async_trait]
impl ForeignGenerationGuard for NativeForeignGuard<'_> {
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
		let access = &mut *self.access;
		let job: Option<Request> = {
			let query_bind_1 = &agent.id;
			let query_bind_2 = &agent.version;
			crate::database::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_requests"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(agent_id=? AND agent_version=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await?
		};
		Ok(job)
	}
	async fn intent(&mut self, id: Uuid) -> Result<Option<Record>> {
		let access = &mut *self.access;
		let record: Option<StoredIntent> = {
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(Alias::new("generation_remote_intents"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			crate::database::lock_order::query_optional(
				access.tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRemoteIntents,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				query,
				None,
			)
			.await?
			.map(|row| crate::database::native::Decode::decode(&row, &[]))
			.transpose()?
		};
		Ok(record.map(Into::into))
	}
	async fn lineage(&mut self, node: &str) -> Result<Vec<Ancestor>> {
		aidash_application::generation::reservation::lineage(
			&mut crate::bootstrap::generation_usage_authority_scope(self.access),
			node,
		)
		.await
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn active(&mut self, description: &Description, run: Uuid) -> Result<bool> {
		let access = &mut *self.access;
		let live: bool = {
			let query_bind_1 = &description.source_node;
			let query_bind_2 = description.task.id;
			let query_bind_3 = description.grant_id;
			let query_bind_4 = run;
			crate::database::native::query_scalar(&Query::select().expr(Expr::cust("COUNT(*)=1")).from(Alias::new("generation_requests"))
    .and_where(SimpleExpr::CustomWithExpr("(home_node=? AND task_id=? AND grant_id=? AND admission_id=? AND status='ACTIVE' AND NOT quota_released AND expires_at>CLOCK_TIMESTAMP())".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into(), Expr::value(query_bind_4.to_owned()).into()]))
    .to_string(PostgresQueryBuilder)).scalar_one(&mut **access.tx).await?
		};
		Ok(live)
	}
}
pub(crate) struct NativeForeignBinding<'a> {
	pub access: &'a mut Access,
	pub federation: Federation,
}
#[async_trait]
impl ForeignGenerationBinding for NativeForeignBinding<'_> {
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn prepared(&mut self, home: &str, task: Uuid) -> Result<Request> {
		let access = &mut *self.access;
		let job: Request = {
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node=? AND task_id=? AND status IN ('PENDING_APPROVAL','QUEUED','ACTIVE'))".to_owned(),
					vec![Expr::value(home.to_owned()).into(), Expr::value(task).into()],
				));
			let row = crate::database::lock_order::query_one(
				access.tx.as_mut(),
				crate::database::lock_order::LockResource::GenerationRequests,
				vec![crate::database::lock_order::LockKey::Uuid(task)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await?;
			crate::database::Record::decode(&row)?
		};
		Ok(job)
	}
	async fn bind(&mut self, job: Uuid, grant: Uuid, admission: Uuid) -> Result<()> {
		let access = &mut *self.access;

		{
			let query_bind_1 = job;
			let query_bind_2 = grant;
			let query_bind_3 = admission;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_requests"))
					.value_expr(
						Alias::new("grant_id"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("admission_id"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **access.tx)
			.await?
		};
		Ok(())
	}
	async fn activate(&mut self, job: &Request) -> Result<()> {
		crate::apps::execution::generation::services::lifecycle::transition(
			&self.federation,
			&mut self.access.tx,
			job,
			aidash_domain::generation::lifecycle::GenerationRequestStatus::Active,
			"generation-service",
			"bound foreign admission activated",
		)
		.await
		.map(|_| ())
		.map_err(Into::into)
	}
}

pub(crate) mod home;

pub(crate) mod receiver;

pub(crate) mod maintenance;
