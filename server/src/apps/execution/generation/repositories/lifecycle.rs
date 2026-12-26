//! Native lifecycle queries preserve caller-owned lock and mutation order.
use crate::{Error, Result, federation::Federation};
use aidash_application::{
	authorization::Snapshot, ports::generation::lifecycle::GenerationLifecycleScope,
};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::generation::requests::{Control, Request};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use serde_json::{Value, json};

use uuid::Uuid;

pub(super) mod retirement_cleanup;

pub(crate) struct NativeLifecycle<'a> {
	pub runtime: &'a Federation,
	pub transaction: &'a mut crate::database::native::Transaction,
}
#[async_trait]
impl GenerationLifecycleScope for NativeLifecycle<'_> {
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}

	async fn unused(
		&mut self,
		job: &Request,
	) -> aidash_application::Result<aidash_domain::generation::policy::Allowances> {
		let tx = &mut *self.transaction;
		let mut budget_query = Query::select();
		budget_query
			.expr(Expr::cust("embedding_call_limit - embedding_calls"))
			.from(Alias::new("generation_budgets"))
			.and_where(Expr::col("request_id").eq(Expr::value(job.id)));
		// The request is locked already; its budget row precedes it.
		let resource = crate::database::lock_order::LockResource::GenerationBudgets;
		let keys = vec![crate::database::lock_order::LockKey::Uuid(job.id)];
		let behavior = crate::database::lock_order::late(tx, resource, &keys);
		let embedding_calls = crate::database::lock_order::scalar_one(
			tx.as_mut(),
			resource,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			budget_query,
		)
		.await?;
		Ok(aidash_domain::generation::policy::Allowances { embedding_calls })
	}

	async fn release_policy(
		&mut self,
		job: &Request,
		unused_calls: &aidash_domain::generation::policy::Allowances,
	) -> aidash_application::Result<()> {
		let tx = &mut *self.transaction;

		let query_bind_1 = &job.tenant;
		let query_bind_2 = &job.policy_id;
		let query_bind_5 = unused_calls.embedding_calls;
		crate::database::native::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("generation_policies"))
				.value_expr(
					reinhardt::query::Alias::new("allocated_embedding_calls"),
					SimpleExpr::CustomWithExpr(
						"(allocated_embedding_calls - ?)".to_owned(),
						vec![Expr::value(query_bind_5.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(tenant = ? AND id = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}

	async fn mark_quota_released(&mut self, job: &Request) -> aidash_application::Result<()> {
		let tx = &mut *self.transaction;

		let query_bind_1 = job.id;
		crate::database::native::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("generation_requests"))
				.value_expr(
					reinhardt::query::Alias::new("quota_released"),
					reinhardt::query::Expr::cust("TRUE"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}

	async fn cancel_runs(&mut self, job: &Request) -> aidash_application::Result<()> {
		let mut query = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("tenant"),
				Expr::value(job.tenant.clone()),
			))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("node"),
				Expr::value(job.node.as_str().to_owned()),
			))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("home_node"),
				Expr::value(job.home_node.clone()),
			))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("agent_id"),
				Expr::value(job.agent_id.clone()),
			))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("agent_version"),
				Expr::value(job.agent_version.clone()),
			))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned();
		// A local generated agent may work on any Task of its root person's
		// chains (#1012 decision 49), so stopping it reaches every one of
		// them; a foreign one works only on the Task it was prepared for.
		if !job.is_local() {
			query.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("task_id"),
				Expr::value(job.task_id),
			));
		}
		if let Some(id) = job.admission_id {
			query.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("id"),
				Expr::value(id),
			));
		}
		// The locked request names these Runs, which precede it.
		let resource = crate::database::lock_order::LockResource::TaskExecutions;
		let keys = vec![crate::database::lock_order::LockKey::All];
		let behavior = crate::database::lock_order::late(self.transaction, resource, &keys);
		let ids: Vec<Uuid> = crate::database::lock_order::locked_ids(
			self.transaction.as_mut(),
			resource,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			query,
			"id",
		)
		.await?;
		// Every end must take its Subnode locks before any control appends an event.
		for &id in &ids {
			crate::apps::execution::repositories::subnodes::lock_for_end(
				&mut **self.transaction,
				id,
			)
			.await?;
		}
		for id in ids {
			// An earlier creator's cascade may already have cancelled this Run.
			let raw: aidash_domain::run_state::RawRun = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **self.transaction)
			.await?;
			if raw.metadata.phase.is_terminal()
				|| raw.metadata.control == aidash_domain::RunControl::Cancelled
			{
				continue;
			}
			self.runtime
				.store
				.control_in(
					self.transaction,
					id,
					aidash_domain::RunControlAction::Cancel,
				)
				.await?;
		}
		Ok(())
	}

	async fn authority(&mut self, tenant: &str) -> aidash_application::Result<Snapshot> {
		crate::authorization::Authorization::load_with_mode(self.transaction, tenant, true)
			.await
			.map_err(Into::into)
	}

	async fn save_authority(
		&mut self,
		job: &Request,
		snapshot: &Snapshot,
		actor: &str,
	) -> aidash_application::Result<()> {
		let tx = &mut *self.transaction;

		let query_bind_1 = &job.tenant;
		let query_bind_2 = snapshot.revision;
		let query_bind_3 = json!(snapshot.bundle);
		crate::database::native::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("authorization_bundles"))
				.value_expr(
					reinhardt::query::Alias::new("revision"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.value_expr(
					reinhardt::query::Alias::new("document"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_3.to_owned()).into()],
					),
				)
				.value_expr(
					reinhardt::query::Alias::new("updated_at"),
					reinhardt::query::Expr::cust("CURRENT_TIMESTAMP"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(tenant = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;

		let query_bind_1 = &job.tenant;
		let query_bind_2 = snapshot.revision;
		let query_bind_3 = json!(snapshot.bundle);
		let query_bind_4 = actor;
		crate::database::native::query(
			&reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new("authorization_revisions"))
				.columns([
					reinhardt::query::Alias::new("tenant"),
					reinhardt::query::Alias::new("revision"),
					reinhardt::query::Alias::new("document"),
					reinhardt::query::Alias::new("actor"),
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
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						))
						.to_owned(),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}

	async fn retire_catalog(&mut self, job: &Request) -> aidash_application::Result<Option<i64>> {
		let tx = &mut *self.transaction;
		let revision = {
			let query_bind_1 = &job.tenant;
			let query_bind_2 = &job.agent_id;
			let query_bind_3 = &job.agent_version;
			crate::database::native::query_scalar(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("authorization_catalog"))
					.value_expr(
						reinhardt::query::Alias::new("enabled"),
						reinhardt::query::Expr::cust("FALSE"),
					)
					.value_expr(
						reinhardt::query::Alias::new("revision"),
						reinhardt::query::Expr::cust("revision + 1"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant = ? AND node = ? AND entry_id = ? AND entry_version = ? AND enabled)"
							.to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(job.node.as_str().to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
						],
					))
					.returning_exprs([reinhardt::query::SimpleExpr::from(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("revision")),
					)])
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?
		};
		// A prepared or active version may have only its subject retired,
		// including foreign versions previously published without Catalog Approval.
		if revision.is_some() || job.prepared || job.status == GenerationStatus::Active {
			retirement_cleanup::enqueue(tx, job.id).await?;
		}
		Ok(revision)
	}

	async fn record_retirement(
		&mut self,
		job: &Request,
		revision: i64,
		actor: &str,
	) -> aidash_application::Result<()> {
		let tx = &mut *self.transaction;

		let query_bind_1 = job.id;
		let query_bind_2 = revision;
		crate::database::native::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("generation_requests"))
				.value_expr(
					reinhardt::query::Alias::new("retired_catalog_revision"),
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
		.execute(&mut **tx)
		.await?;

		let query_bind_1 = &job.tenant;
		let query_bind_2 = &job.agent_id;
		let query_bind_3 = &job.agent_version;
		let query_bind_4 = revision;
		let query_bind_5 = actor;
		crate::database::native::query(
			&reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new(
					"authorization_catalog_history",
				))
				.columns([
					reinhardt::query::Alias::new("tenant"),
					reinhardt::query::Alias::new("node"),
					reinhardt::query::Alias::new("entry_id"),
					reinhardt::query::Alias::new("entry_version"),
					reinhardt::query::Alias::new("revision"),
					reinhardt::query::Alias::new("enabled"),
					reinhardt::query::Alias::new("actor"),
				])
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(Expr::value(job.node.as_str().to_owned()))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						))
						.expr(reinhardt::query::Expr::cust("FALSE"))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_5.to_owned()).into()],
						))
						.to_owned(),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}

	async fn update_status(
		&mut self,
		job: &Request,
		status: GenerationStatus,
	) -> aidash_application::Result<Request> {
		let tx = &mut *self.transaction;
		Ok({
			let query_bind_1 = job.id;
			let query_bind_2 = status.as_str();
			crate::database::query_as(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("generation_requests"))
					.value_expr(
						reinhardt::query::Alias::new("status"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.returning_all()
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(&mut **tx)
			.await?
		})
	}

	async fn history(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> aidash_application::Result<()> {
		let tx = &mut *self.transaction;

		let query_bind_1 = job.id;
		let query_bind_2 = status.as_str();
		let query_bind_3 = actor;
		let query_bind_4 = reason;
		crate::database::native::query(
			&reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new("generation_history"))
				.columns([
					reinhardt::query::Alias::new("request_id"),
					reinhardt::query::Alias::new("status"),
					reinhardt::query::Alias::new("actor"),
					reinhardt::query::Alias::new("reason"),
					reinhardt::query::Alias::new("tenant"),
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
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						))
						.expr(crate::database::scope::tenant_of(
							"generation_requests",
							"id",
							query_bind_1,
						))
						.to_owned(),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}

	async fn event(
		&mut self,
		thread: Uuid,
		kind: &str,
		data: Value,
	) -> aidash_application::Result<()> {
		self.runtime
			.store
			.event(self.transaction, Some(thread), kind, data)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}

	async fn replay(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		input: &Control,
	) -> aidash_application::Result<bool> {
		let tx = &mut *self.transaction;
		let replay: bool = {
			let query_bind_1 = job.id;
			let query_bind_2 = status.as_str();
			let query_bind_3 = actor;
			let query_bind_4 = &input.reason;
			crate::database::native::query_scalar(&Query::select().expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM generation_history WHERE request_id = ? AND status = ? AND actor = ? AND reason = ?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into(), Expr::value(query_bind_4.to_owned()).into()])).to_string(PostgresQueryBuilder)).scalar_one(&mut **tx).await?
		};

		Ok(replay)
	}

	async fn load(&mut self, tenant: &str, id: Uuid) -> aidash_application::Result<Request> {
		load(self.transaction, tenant, id).await.map_err(Into::into)
	}
}
/// The request, which nobody else changes until this transaction ends.
///
/// Whoever changes the status of a request holds the authorization policy of
/// its Tenant. A caller that holds the policy exclusively therefore has the
/// request to itself, and goes on to the Task and its Runs, which precede the
/// request (ADR 0256). Any other caller locks the row.
pub(crate) async fn load(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	id: Uuid,
) -> Result<Request> {
	use crate::database::lock_order::{LockKey, LockMode, LockResource, is_held};
	let mut query = Query::select();
	query
		.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
		.from(Alias::new("generation_requests"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	let request = if is_held(
		tx,
		LockResource::AuthorizationBundles,
		&LockKey::Text(tenant.to_owned()),
		LockMode::Update,
	) {
		crate::database::query_as(&query.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **tx)
			.await?
	} else {
		crate::database::lock_order::query_optional(
			tx.as_mut(),
			LockResource::GenerationRequests,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			query,
			None,
		)
		.await?
		.map(|row| crate::database::Record::decode(&row))
		.transpose()?
	};
	request.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}
