//! Withdrawal rechecks committed rows under the original Area-before-operation locks.
use crate::{
	apps::execution::capabilities::services::{
		contracts::Area,
		operations::{self, Operation},
		sessions,
	},
	store::Store,
};
use aidash_application::{
	Result,
	ports::capabilities::withdrawal::{OperationWithdrawalRepository, OperationWithdrawalScope},
};
use aidash_domain::capabilities::operations::withdrawal::{Change, Snapshot, WriterStop};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::Value;

use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) store: &'a Store,
	/// The Tenant of the operation being withdrawn.
	pub(crate) scope: aidash_application::tenancy::TenancyScope,
}
struct Scope {
	tx: crate::database::native::Transaction,
	area: Area,
	operation: Operation,
}
#[async_trait]
impl OperationWithdrawalRepository for Repository<'_> {
	async fn lock(&self, area: Uuid, id: Uuid) -> Result<Box<dyn OperationWithdrawalScope>> {
		struct Seed {
			area_id: Uuid,
			id: Uuid,
		}
		let operation = Seed { area_id: area, id };
		let store = self.store;
		let mut tx = store.pool.begin(&self.scope).await?;
		crate::transactions::gate::read_in(&mut tx).await?;
		// Keep the normal area-before-operation lock order and recheck committed
		// state: a stale worker snapshot cannot declare a dispatched writer safe.
		let area: Area = {
			let query_bind_1 = operation.area_id;
			sessions::locked_area(
				&mut *tx,
				&sessions::select("core_execution_scopes")
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.to_owned(),
				LockType::Update,
			)
			.await?
			.ok_or_else(|| crate::Error::NotFound("area unavailable".into()))?
		};
		let operation: Operation = {
			let query_bind_1 = operation.id;
			crate::database::native::query_as(
				&sessions::select("core_operations")
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.lock(LockType::Update)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut *tx)
			.await?
		};

		Ok(Box::new(Scope {
			tx,
			area,
			operation,
		}))
	}
	async fn cancel_bound(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: Uuid,
		digest: &str,
		instance: &str,
		refusal: Option<Value>,
	) -> Result<WriterStop> {
		let health = operations::remote(
			self.store,
			outside,
			reqwest::Method::GET,
			"/v1/health",
			None,
		)
		.await?;
		if health["instance"].as_str() != Some(instance) {
			return Err(aidash_application::Error::Conflict(
				"captured runner changed".into(),
			));
		}
		let reply = self.cancel(outside, operation, refusal).await?;
		let health = operations::remote(
			self.store,
			outside,
			reqwest::Method::GET,
			"/v1/health",
			None,
		)
		.await?;
		if reply["operation_id"].as_str() != Some(operation.to_string().as_str())
			|| reply["digest"].as_str() != Some(digest)
			|| health["instance"].as_str() != Some(instance)
		{
			return Err(aidash_application::Error::Conflict(
				"captured writer proof changed".into(),
			));
		}
		Ok(WriterStop::from_reply(&reply))
	}
	async fn cancel(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: Uuid,
		refusal: Option<Value>,
	) -> Result<Value> {
		// A Pod operation has no `/v1` record: stop the Run's foreground work in
		// its Pod, and report a stop only when the Runner shows it ended (#745).
		let row: Option<Operation> = crate::database::native::query_as(
			&sessions::select("core_operations")
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(operation)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(self.store.pool.in_scope(&self.scope))
		.await?;
		if let Some(row) = row {
			if row.kind == aidash_domain::external_agent::TOOL {
				let instance = row.runner_instance.as_deref().ok_or_else(|| {
					aidash_application::Error::Conflict("External Agent job has no runner".into())
				})?;
				let runner = crate::bootstrap::operation_runner(self.store)?;
				use aidash_application::external_agent::{login_job, replay_job, replayed_records};
				let replay = replay_job(&row.result);
				let mut saved_replay = None;
				if let Some(job) = login_job(&row.result).or(replay) {
					use aidash_application::ports::capabilities::runner::RunnerTransport as _;
					let (follow_up, records) = aidash_application::external_agent::cancel(
						outside,
						&runner,
						job,
						&row.digest,
						instance,
					)
					.await?;
					if follow_up["termination_confirmed"] != true {
						return Ok(
							serde_json::json!({"operation_id": operation, "digest": row.digest, "termination_confirmed": false}),
						);
					}
					if replay == Some(job) {
						let records = replayed_records(records);
						let mut tx = self.store.pool.begin(&self.scope).await?;
						use super::external_agent_history as history;
						let saved = if records.is_empty() {
							// The previous attempt may have archived and acknowledged the replay.
							match history::get(&mut tx, &row.tenant, row.run_id, job).await {
								Ok(_) => true,
								Err(crate::Error::NotFound(_)) => false,
								Err(error) => return Err(error.into()),
							}
						} else {
							history::capture(&mut tx, &row.tenant, row.run_id, job, records)
								.await?;
							true
						};
						tx.commit().await?;
						saved_replay = saved.then_some(job);
					}
					let path = format!("{}/{job}/ack", aidash_domain::external_agent::JOBS_PATH);
					if runner.request(outside, "POST", &path, None).await?["acknowledged"] != true {
						return Err(aidash_application::Error::upstream(
							aidash_application::upstream::Service::Runner,
							"acknowledge External Agent follow-up",
							"External Agent follow-up acknowledgement failed",
						));
					}
				}
				let (mut reply, records) = aidash_application::external_agent::cancel(
					outside,
					&runner,
					operation,
					&row.digest,
					instance,
				)
				.await?;
				if !records.is_empty() {
					let mut tx = self.store.pool.begin(&self.scope).await?;
					super::external_agent_history::capture(
						&mut tx,
						&row.tenant,
						row.run_id,
						operation,
						records,
					)
					.await?;
					tx.commit().await?;
				}
				if let Some(job) = saved_replay {
					reply["recovered_exchange_id"] = serde_json::json!(job);
				}
				return Ok(reply);
			}
			if aidash_domain::capabilities::operations::runs_in_pod(&row.input) {
				return pod_cancel(self.store, outside, &row).await;
			}
		}
		operations::remote(
			self.store,
			outside,
			reqwest::Method::POST,
			&format!("/v1/operations/{operation}/cancel"),
			refusal,
		)
		.await
		.map_err(Into::into)
	}
}
#[async_trait]
impl OperationWithdrawalScope for Scope {
	async fn finish_read(self: Box<Self>) -> Result<()> {
		self.tx.commit().await?;
		Ok(())
	}
	fn snapshot(&self) -> Snapshot {
		Snapshot {
			operation_id: self.operation.id,
			digest: self.operation.digest.clone(),
			runner_instance: self.operation.runner_instance.clone(),
			kind: self.operation.kind.clone(),
			state: self.operation.state.clone(),
			result: self.operation.result.clone(),
			epoch: self.operation.epoch,
			generation: self.operation.generation,
			area_epoch: self.area.epoch,
			area_generation: self.area.generation,
			area_state: self.area.state.clone(),
			pod: aidash_domain::capabilities::operations::runs_in_pod(&self.operation.input),
		}
	}
	async fn commit(self: Box<Self>, change: Change) -> Result<()> {
		let Self {
			mut tx, operation, ..
		} = *self;

		{
			let query_bind_1 = operation.id;
			let query_bind_2 = change.state;
			let query_bind_3 = change.result;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("core_operations"))
					.value_expr(
						Alias::new("state"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("result"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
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
			.execute(&mut *tx)
			.await?
		};
		if operation.kind != aidash_domain::external_agent::TOOL
			&& let Some(area_state) = change.area_state
		{
			{
				let query_bind_1 = operation.area_id;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("core_execution_scopes"))
						.value_expr(Alias::new("state"), Expr::val(area_state))
						.and_where(
							Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
		}
		tx.commit().await?;
		Ok(())
	}
}

/// Stop a Pod operation for a withdrawal. The Runner serializes a Run's
/// foreground commands, so stopping the Run's foreground work stops this one.
/// Confirmation comes only from the Runner's own answer for this operation.
async fn pod_cancel(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	row: &Operation,
) -> Result<Value> {
	use aidash_application::{
		capabilities::pod::tool_error,
		ports::capabilities::execution_pod::{
			ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime as _,
		},
	};
	let space = row.input["scratch_space_id"]
		.as_str()
		.ok_or(crate::Error::Forbidden)?;
	let runner = crate::bootstrap::operation_runner(store)?;
	runner
		.cancel_waiting(outside, space, &row.run_id.to_string())
		.await
		.map_err(tool_error)?;
	let unconfirmed = serde_json::json!({"termination_confirmed": false});
	match runner.result(outside, &row.id.to_string()).await {
		Ok(reply) => Ok(match reply.status.as_str() {
			"completed" | "timed_out" | "stopped" | "cancelled" | "failed" => serde_json::json!({
				"termination_confirmed": true,
				"status": match reply.status.as_str() {
					"completed" => "completed",
					"stopped" | "cancelled" => "cancelled",
					_ => "failed",
				},
				"executed": reply.outcome.as_deref() != Some("not_started"),
			}),
			// Queued, running or lost: the sweep keeps asking.
			_ => unconfirmed,
		}),
		// The Runner never received it: refusing its id means a delayed send
		// can never start it, so it never ran. An accepted one is left to the sweep.
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandNotFound,
			..
		}) => Ok(
			match runner
				.refuse_command(outside, &row.id.to_string(), space, &row.run_id.to_string())
				.await
			{
				Ok(refusal) if refusal.refused => serde_json::json!({
					"termination_confirmed": true,
					"status": "cancelled",
					"executed": false,
				}),
				_ => unconfirmed,
			},
		),
		Err(error) => Err(tool_error(error)),
	}
}
