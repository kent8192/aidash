//! Native authority transactions and unchanged PostgreSQL statements implement outbound ports.
use super::{
	capability_objects::NewObject,
	capability_records::{domain, native},
};
use crate::apps::execution::capabilities::services::{
	approvals,
	records::{self, Record as NativeRecord},
	sessions,
};
use crate::{
	Result as NativeResult,
	authorization::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::{
	OutsideTx, Result,
	ports::capabilities::outbound::{FetchPolicy, OutboundRepository},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::capabilities::{
	approvals::ApprovalState,
	outbound::{attempted, completed},
	records::Record,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::json;
use uuid::Uuid;

/// The outbound loop reaches every Tenant's capability operations.
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
pub(crate) struct Repository {
	pub(crate) store: Store,
}
fn identity_for(record: &Record) -> NativeResult<SubjectIdentity> {
	Ok(SubjectIdentity {
		http_session: None,
		credential_id: serde_json::from_value(record.data["credential_id"].clone())?,
		tenant: record.tenant.clone(),
		subject: record.owner.clone(),
	})
}

#[async_trait]
impl OutboundRepository for Repository {
	fn fetch_policy(&self) -> FetchPolicy {
		FetchPolicy {
			origins: self.store.capabilities.0.outbound_origins.clone(),
			output_bytes: self.store.capabilities.0.output_bytes,
		}
	}
	async fn active_operations(&self) -> Result<Vec<Uuid>> {
		let result: NativeResult<Vec<Uuid>> = async {
			let ids: Vec<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_records"))
					.and_where(
						Expr::col(Alias::new("kind")).eq(reinhardt::query::Expr::value("outbound")),
					)
					.and_where(
						Condition::any()
							.add(
								Expr::col(Alias::new("state")).eq(reinhardt::query::Expr::value(
									ApprovalState::Approved.as_str(),
								)),
							)
							.add(
								Condition::all()
									.add(Expr::col(Alias::new("state")).eq(
										reinhardt::query::Expr::value(
											ApprovalState::Attempted.as_str(),
										),
									))
									.add(Expr::cust(
										"(data->>'attempt_deadline')::timestamptz < CURRENT_TIMESTAMP",
									)),
							),
					)
					.order_by(Alias::new("id"), Order::Asc)
					.limit(8)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(self.store.pool.in_scope(&MAINTENANCE))
			.await?;
			Ok(ids)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn snapshot(&self, id: Uuid) -> Result<Record> {
		let result: NativeResult<Record> = async {
			let snapshot: NativeRecord = {
				let query_bind_1 = id;
				crate::database::native::query_as(
					&sessions::select("core_records")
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
				.fetch_one(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(domain(snapshot))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn check_withdrawn(&self, outside: &mut OutsideTx, record: &Record) -> Result<()> {
		let identity = identity_for(record)?;
		Access::scoped(outside, &self.store, &identity, async |access| {
			let current = domain(records::get(access, record.id, "outbound").await?);
			approvals::authorize(&self.store, access, &native(&current)).await?;
			Ok(())
		})
		.await
		.map_err(Into::into)
	}
	async fn admit_attempt(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Record,
		now: DateTime<Utc>,
		deadline: DateTime<Utc>,
	) -> Result<Option<Record>> {
		let identity = identity_for(snapshot)?;
		Access::scoped(outside, &self.store, &identity, async |access| {
			let mut record = domain(records::get(access, snapshot.id, "outbound").await?);
			if record.approval_state()? != ApprovalState::Approved {
				return Ok(None);
			}
			attempted(&mut record, now, deadline)?;
			approvals::authorize(&self.store, access, &native(&record)).await?;
			let mut current = native(&record);
			records::update(access, &mut current).await?;
			record.revision = current.revision;
			Ok(Some(record))
		})
		.await
		.map_err(Into::into)
	}
	async fn complete_attempt(
		&self,
		outside: &mut OutsideTx,
		record: &Record,
		status: u16,
		bytes: &[u8],
		final_url: &str,
	) -> Result<()> {
		let identity = identity_for(record)?;
		let object = self
			.store
			.capabilities
			.stage_bytes(
				outside,
				&self.store.pool,
				&identity.tenant,
				NewObject {
					area: record.area_id,
					kind: "network_output",
					size: bytes.len() as u64,
					grandfather_existing: false,
				},
				bytes,
				None,
			)
			.await?;
		let area = record.area_id;
		Access::scoped(outside, &self.store, &identity, async |access| {
			let mut record = domain(records::get(access, record.id, "outbound").await?);
			let run = approvals::authorize(&self.store, access, &native(&record)).await?;
			if record.area_id != area {
				return Err(crate::Error::Conflict(
					"Web request output area changed".into(),
				));
			}
			let (file_id, digest) = object.publish(access).await?;
			completed(&mut record, file_id, digest, status, bytes, final_url)?;
			let mut current = native(&record);
			records::update(access, &mut current).await?;
			self.store
				.event(
					&mut access.tx,
					Some(run.thread_id),
					"capability.outbound_completed",
					json!({"operation_id":record.id,"run_id":run.id,"http_status":status}),
				)
				.await?;
			Ok(())
		})
		.await
		.map_err(Into::into)
	}
	async fn fail(&self, id: Uuid, message: &str) -> Result<()> {
		let result: NativeResult<()> = async {
			{
				let query_bind_1 = id;
				let query_bind_2 =
					aidash_domain::capabilities::outbound::failure_disclosure(message);
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("core_records"))
						.value_expr(
							Alias::new("state"),
							Expr::val(ApprovalState::Uncertain.as_str()),
						)
						.value_expr(
							Alias::new("data"),
							SimpleExpr::CustomWithExpr(
								"(data || ?::jsonb)".into(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.value_expr(
							Alias::new("revision"),
							Expr::col(Alias::new("revision")).add(reinhardt::query::Expr::value(1)),
						)
						.and_where(
							Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())),
						)
						.and_where(Expr::col(Alias::new("state")).is_in([
							ApprovalState::Approved.as_str(),
							ApprovalState::Attempted.as_str(),
						]))
						.to_string(PostgresQueryBuilder),
				)
				.execute(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
}
