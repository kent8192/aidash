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
	OutsideTx, Result,
	capabilities::withdrawal::{
		CapturedStopPlan, WithdrawalPlan, captured_stop_outcome, plan_captured_stop,
		plan_withdrawal, withdrawal_outcome,
	},
	ports::capabilities::withdrawal::OperationWithdrawalRepository,
};
use aidash_domain::capabilities::operations::withdrawal::{Change, Snapshot, WriterStop};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::Value;

use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) store: &'a Store,
	/// The Tenant of the operation being withdrawn.
	pub(crate) scope: aidash_application::tenancy::TenancyScope,
}

fn snapshot_of(area: &Area, operation: &Operation) -> Snapshot {
	Snapshot {
		operation_id: operation.id,
		digest: operation.digest.clone(),
		runner_instance: operation.runner_instance.clone(),
		kind: operation.kind.clone(),
		state: operation.state,
		result: operation.result.clone(),
		epoch: operation.epoch,
		generation: operation.generation,
		area_epoch: area.epoch,
		area_generation: area.generation,
		area_state: area.state.clone(),
		pod: aidash_domain::capabilities::operations::runs_in_pod(&operation.input),
	}
}

async fn lock_rows(
	tx: &mut crate::database::native::Transaction,
	area: Uuid,
	id: Uuid,
) -> crate::Result<(Area, Operation)> {
	crate::transactions::gate::read_in(tx).await?;
	// Keep the normal area-before-operation lock order and recheck committed
	// state: a stale worker snapshot cannot declare a dispatched writer safe.
	let area: Area = sessions::locked_area(
		&mut **tx,
		&sessions::select("core_execution_scopes")
			.and_where(SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
				SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(area).into()]),
			))
			.to_owned(),
		vec![crate::database::lock_order::LockKey::Uuid(area)],
		crate::database::lock_order::LockMode::Update,
	)
	.await?
	.ok_or_else(|| crate::Error::NotFound("area unavailable".into()))?;
	let operation: Operation = crate::database::lock_order::queries::query_one_as(
		&mut *tx,
		crate::database::lock_order::LockResource::CoreOperations,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		sessions::select("core_operations")
			.and_where(SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
				SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(id).into()]),
			))
			.to_owned(),
	)
	.await?;
	Ok((area, operation))
}

async fn apply_change(
	tx: &mut crate::database::native::Transaction,
	operation: &Operation,
	change: Change,
) -> crate::Result<()> {
	crate::database::native::query(
		&Query::update()
			.table(Alias::new("core_operations"))
			.value_expr(
				Alias::new("state"),
				SimpleExpr::CustomWithExpr(
					"(?)".to_owned(),
					vec![Expr::value(change.state.as_str()).into()],
				),
			)
			.value_expr(
				Alias::new("result"),
				SimpleExpr::CustomWithExpr(
					"(?)".to_owned(),
					vec![Expr::value(change.result).into()],
				),
			)
			.and_where(SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
				SimpleExpr::CustomWithExpr(
					"(?)".to_owned(),
					vec![Expr::value(operation.id).into()],
				),
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	if operation.kind != aidash_domain::external_agent::TOOL
		&& let Some(area_state) = change.area_state
	{
		crate::database::native::query(
			&Query::update()
				.table(Alias::new("core_execution_scopes"))
				.value_expr(Alias::new("state"), Expr::val(area_state))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(operation.area_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}

#[async_trait]
impl OperationWithdrawalRepository for Repository<'_> {
	async fn prepare_withdrawal(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		id: Uuid,
	) -> Result<Option<Snapshot>> {
		self.store
			.pool
			.scoped_with(outside, &self.scope, async |tx| {
				let (area, operation) = lock_rows(tx, area, id).await?;
				let snapshot = snapshot_of(&area, &operation);
				match plan_withdrawal(&snapshot).map_err(crate::Error::from)? {
					WithdrawalPlan::Skip => Ok(None),
					WithdrawalPlan::Commit(change) => {
						let cancel = !snapshot.never_dispatched();
						apply_change(tx, &operation, change).await?;
						Ok(cancel.then_some(snapshot))
					}
					WithdrawalPlan::Cancel(snapshot) => Ok(Some(snapshot)),
				}
			})
			.await
			.map_err(Into::into)
	}
	async fn finish_withdrawal(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		id: Uuid,
		reply: &Value,
	) -> Result<()> {
		self.store
			.pool
			.scoped_with(outside, &self.scope, async |tx| {
				let (area, operation) = lock_rows(tx, area, id).await?;
				let settled = snapshot_of(&area, &operation);
				let stop = WriterStop::from_reply(reply);
				if let Some(change) =
					withdrawal_outcome(&settled, reply, stop).map_err(crate::Error::from)?
				{
					apply_change(tx, &operation, change).await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
	async fn prepare_captured_stop(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		id: Uuid,
	) -> Result<Option<Snapshot>> {
		self.store
			.pool
			.scoped_with(outside, &self.scope, async |tx| {
				let (area, operation) = lock_rows(tx, area, id).await?;
				let snapshot = snapshot_of(&area, &operation);
				match plan_captured_stop(&snapshot).map_err(crate::Error::from)? {
					CapturedStopPlan::Skip => Ok(None),
					CapturedStopPlan::Commit(change) => {
						apply_change(tx, &operation, change).await?;
						Ok(None)
					}
					CapturedStopPlan::Cancel(snapshot) => Ok(Some(snapshot)),
				}
			})
			.await
			.map_err(Into::into)
	}
	async fn finish_captured_stop(
		&self,
		outside: &mut OutsideTx,
		area: Uuid,
		id: Uuid,
		expected: &Snapshot,
		stop: WriterStop,
	) -> Result<()> {
		self.store
			.pool
			.scoped_with(outside, &self.scope, async |tx| {
				let (area, operation) = lock_rows(tx, area, id).await?;
				let current = snapshot_of(&area, &operation);
				if let Some(change) =
					captured_stop_outcome(expected, &current, stop).map_err(crate::Error::from)?
				{
					apply_change(tx, &operation, change).await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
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
		_refusal: Option<Value>,
	) -> Result<Value> {
		// A Pod operation has no `/v1` record: stop the Run's foreground work in
		// its Pod, and report a stop only when the Runner shows it ended (#745).
		let row: Option<Operation> = crate::database::native::query_as(
			&sessions::select("core_operations")
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(operation)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(self.store.pool.in_scope_with(outside, &self.scope))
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
						// A login or a replay writes no files of the Task.
						false,
					)
					.await?;
					if follow_up["termination_confirmed"] != true {
						return Ok(
							serde_json::json!({"operation_id": operation, "digest": row.digest, "termination_confirmed": false}),
						);
					}
					if replay == Some(job) {
						let records = replayed_records(records);
						let saved = self
							.store
							.pool
							.scoped_with(outside, &self.scope, async |tx| {
								use super::external_agent_history as history;
								if records.is_empty() {
									// The previous attempt may have archived and acknowledged the replay.
									match history::get(tx, &row.tenant, row.run_id, job).await {
										Ok(_) => Ok(true),
										// Nothing of an erased Run is archived again.
										Err(crate::Error::JournalExpired) => Ok(true),
										Err(crate::Error::NotFound(_)) => Ok(false),
										Err(error) => Err(error),
									}
								} else {
									history::capture(tx, &row.tenant, row.run_id, job, records)
										.await?;
									Ok(true)
								}
							})
							.await?;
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
					row.result["dispatch_pending"] != true,
				)
				.await?;
				if !records.is_empty() {
					self.store
						.pool
						.scoped_with(outside, &self.scope, async |tx| {
							super::external_agent_history::capture(
								tx,
								&row.tenant,
								row.run_id,
								operation,
								records,
							)
							.await
						})
						.await?;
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
		// A retired writer cannot supply a stop proof.
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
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
		.ok_or(crate::Error::Internal(
			"a Pod operation has no Scratch Space id".into(),
		))?;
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
