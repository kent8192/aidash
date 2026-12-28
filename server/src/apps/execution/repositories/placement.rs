//! Resume the original Run or prepared command. No Space lock, new Tool key,
//! Queue admission or failure-recovery save belongs to this transition.
use super::worker::claimed;
use crate::{
	Error, Result,
	apps::execution::models::Run as RunRecord,
	database::native::{query, query_scalar},
	store::Store,
};
use aidash_application::{
	ports::capabilities::pod_operations::PodOperation, tenancy::TenancyScope,
};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::invocation::InvocationState;
use aidash_domain::{RunControl, run_state::PlacementWait};
use chrono::{DateTime, Utc};
use reinhardt::{
	db::backends::TransactionExecutor,
	query::{
		Alias, Condition, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	},
};
use serde_json::Value;
use uuid::Uuid;

mod candidates;
pub(crate) mod monitor;
pub(crate) use candidates::{admit, annotate, unlocked_turn};
pub(crate) use monitor::watch_releases;

pub(crate) const REASON: &str =
	"Waiting for Task Pod placement while the Scratch Space is busy. Retrying automatically.";

/// A failed placement is positive proof about exactly this unsent invocation.
/// Commit this proof before yielding the step, so even a crash before the wait
/// write can resume an unsafe Tool. Never touch submitted or completed siblings.
pub(super) async fn unsent(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	run: Uuid,
	token: Uuid,
	key: &str,
) -> Result<()> {
	store
		.pool
		.scoped_with(outside, scope, async |tx| {
			if !RunRecord::hold_worker_lease(tx.as_mut(), run, token).await? {
				return Err(Error::Conflict(
					"worker lease lost before placement journal".into(),
				));
			}
			// orm-query-exception: CAS update checks `rows_affected()` on `TransactionExecutor`
			let changed = query(
				&Query::update()
					.table("invocations")
					.value(Alias::new("delivery_pending"), true)
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.and_where(Expr::col("idempotency_key").eq(Expr::value(key.to_owned())))
					.and_where(Expr::col("status").eq(InvocationState::Started.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			if changed.rows_affected() != 1 {
				return Err(Error::Conflict(
					"placement invocation no longer pending".into(),
				));
			}
			Ok(())
		})
		.await
}

pub(crate) async fn clock(tx: &mut dyn TransactionExecutor) -> Result<DateTime<Utc>> {
	query_scalar(
		&Query::select()
			.expr(Expr::current_timestamp())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}

/// Re-read after rollback. In particular, a sibling may have committed results
/// or a checkpoint since the worker loaded its original projection.
pub(crate) async fn defer(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
	token: Uuid,
	space: Uuid,
) -> Result<()> {
	let saved = store
		.pool
		.scoped_with(outside, &claimed(), async |tx| {
			if !RunRecord::hold_worker_lease(tx.as_mut(), id, token).await? {
				return Ok(None);
			}
			let Some(mut run) = RunRecord::read_in(tx.as_mut(), id, None).await? else {
				return Ok(None);
			};
			if run.control != RunControl::Active || run.phase().is_terminal() {
				RunRecord::release_worker(tx.as_mut(), id, token).await?;
				return Ok(None);
			}
			let now = clock(tx.as_mut()).await?;
			let wait = PlacementWait::blocked(
				run.recovery.placement.as_ref(),
				PlacementWait::operation(&run),
				space,
				token,
				now,
			);
			run.recovery.placement = Some(wait.clone());
			// A successful yield ends an isolated step too. Keep every unrelated
			// retry budget, including any previous delivery failures.
			run.recovery.lease_recoveries = 0;
			RunRecord::worker_context(tx.as_mut()).await?;
			let pending = run.stored_pending()?;
			let changed = crate::database::lock_order::execute_update_for_mode(
				&mut **tx,
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("pending"), pending)
						.value_expr(Alias::new("lease_owner"), Expr::null())
						.value_expr(
							Alias::new("revision"),
							Expr::col("revision").add(Expr::value(1_i64)),
						)
						.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.and_where(Expr::col("revision").eq(Expr::value(run.revision)))
						.and_where(Expr::col("lease_owner").eq(Expr::value(token)))
						.and_where(crate::apps::execution::models::RunLease::live(
							"task_executions",
						))
						.and_where(Expr::col("control").eq("ACTIVE"));
				},
			)
			.await?;
			if changed != 1 {
				return Ok(None);
			}
			crate::apps::execution::models::RunLease::release(tx.as_mut(), id, token).await?;
			Ok(Some(wait))
		})
		.await?;
	if let Some(wait) = saved {
		recorded(&wait);
	}
	Ok(())
}

fn recorded(wait: &PlacementWait) {
	metrics::counter!("aidash_placement_contentions_total",
		"stage" => if wait.parked() { "parked" } else { "short" })
	.increment(1);
	metrics::histogram!("aidash_placement_consecutive_skips").record(wait.collisions as f64);
	if wait.parked() {
		monitor::CHANGED.notify_one();
	}
}

pub(crate) fn recovered(wait: &PlacementWait) {
	let now = Utc::now();
	let elapsed = (now - wait.since).num_milliseconds().max(0) as f64 / 1000.0;
	metrics::histogram!("aidash_placement_recovery_seconds").record(elapsed);
	metrics::counter!("aidash_placement_recoveries_total").increment(1);
	if wait.parked() {
		tracing::info!(operation = %wait.operation, space = %wait.space, seconds = elapsed,
			skips = wait.collisions, "Task Pod placement contention ended");
	}
}

pub(crate) fn command_wait(result: &Value) -> Result<Option<PlacementWait>> {
	result
		.get("placement_wait")
		.cloned()
		.map(serde_json::from_value)
		.transpose()
		.map_err(Into::into)
}

/// A genuine wait (for example, Pod startup) ends contention and must
/// leave the scheduling queue. Keep the original ticket until send intent
/// or terminal refusal so a later pass still has to prove current authority.
pub(crate) fn command_ticket(result: &Value, wait: Option<&PlacementWait>) -> Result<Option<Uuid>> {
	match (wait, result.get("placement_recheck")) {
		(Some(wait), None) => Ok(Some(wait.ticket)),
		(None, Some(ticket)) => Ok(Some(serde_json::from_value(ticket.clone())?)),
		(None, None) => Ok(None),
		(Some(_), Some(_)) => Err(Error::Conflict(
			"ambiguous prepared placement ticket".into(),
		)),
	}
}

pub(crate) fn command_identity(op: &PodOperation) -> Condition {
	Condition::all()
		.add(Expr::col("id").eq(Expr::value(op.id)))
		.add(Expr::col("tenant").eq(op.tenant.clone()))
		.add(Expr::col("run_id").eq(Expr::value(op.run_id)))
		.add(Expr::col("generation").eq(Expr::value(op.generation)))
		.add(Expr::col("kind").eq(op.kind.clone()))
		.add(Expr::col("input").eq(Expr::value(op.input.clone())))
		.add(Expr::col("state").eq(OperationState::Prepared.as_str()))
		.add(Expr::col("result").eq(Expr::value(op.result.clone())))
}

/// Multiple reconcilers may have read the same prepared command. Only one
/// can advance its exact observed result. A late attempt cannot re-arm it.
pub(crate) async fn defer_command(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	op: &PodOperation,
	space: Uuid,
) -> Result<()> {
	let previous = command_wait(&op.result)?;
	if op.state != OperationState::Prepared || op.input["scratch_space_id"] != space.to_string() {
		return Err(Error::Conflict(
			"placement no longer matches the prepared command".into(),
		));
	}
	let saved = store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(&op.tenant)?, async |tx| {
			let wait = PlacementWait::blocked(
				previous.as_ref(),
				format!("{}:{}", op.id, op.generation),
				space,
				Uuid::new_v4(),
				clock(tx.as_mut()).await?,
			);
			let mut fields = op.result.as_object().cloned().unwrap_or_default();
			// A new collision has its own ticket and clock. Do not report
			// startup or a past capacity wait as the cause of this retry.
			fields.remove("placement_recheck");
			fields.remove("waiting_reason");
			let mut result = Value::Object(fields);
			result["placement_wait"] = serde_json::to_value(&wait)?;
			if wait.parked() {
				result["waiting_reason"] = Value::String(REASON.into());
			}
			let changed = query(
				&Query::update()
					.table("core_operations")
					.value(Alias::new("result"), result)
					.cond_where(command_identity(op))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			Ok((changed.rows_affected() == 1).then_some(wait))
		})
		.await?;
	if let Some(wait) = saved {
		recorded(&wait);
	}
	Ok(())
}

pub(crate) async fn command_ready(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	op: &PodOperation,
) -> Result<bool> {
	let Some(wait) = command_wait(&op.result)? else {
		return Ok(true);
	};
	store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(&op.tenant)?, async |tx| {
			let now = clock(tx.as_mut()).await?;
			if wait.due() > now
				|| wait.operation != format!("{}:{}", op.id, op.generation)
				|| op.input["scratch_space_id"] != wait.space.to_string()
			{
				return Ok(false);
			}
			let current = query_scalar::<Uuid>(
				&Query::select()
					.column("id")
					.from("core_operations")
					.cond_where(command_identity(op))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			Ok(current.is_some() && admit(tx.as_mut(), op.id, true, wait.space, now).await?)
		})
		.await
}
