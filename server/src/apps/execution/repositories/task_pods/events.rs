//! Server events for the Task Layer machine that come from the database: a
//! Task that ended, a Stint that ended and the server clock (#1731).
use super::*;
use crate::apps::execution::models::task_pods::LayerStintEnd;
use crate::database::sweep;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::scratch::lifecycle::WAIT_WARNING;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, Func, JoinType, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, TableRef,
};

/// Slots taken per pass of each feed.
const BATCH: u64 = 32;
const ENDED_TASKS: [&str; 4] = ["COMPLETED", "CANCELLED", "ABANDONED", "FAILED"];
/// Background processes that still run.
const ACTIVE_OPERATIONS: [&str; 4] = ["prepared", "submitted", "running", "cancelling"];

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
}

/// Feed ended Tasks and ended Stints to their Layers.
pub(crate) async fn deliver(store: &Store) -> Result<()> {
	let _pass = sweep::Pass::start("layer_events");
	let ended = task_ends(store).await;
	let stints = stint_ends(store).await;
	// Retry after a crash between the upload commit and Fold, or a transient
	// error reading an immutable object. A failed Fold must not delay release.
	let folds = resume_folds(store).await;
	ended.and(stints).and(folds)
}

async fn resume_folds(store: &Store) -> Result<()> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	let saved = Query::select()
		.column("layer_id")
		.from("execution_layer_checkpoints")
		.and_where(Expr::col("state").eq("saved"))
		.to_owned();
	let layers = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("fold_pending").eq(true))
			.and_where(
				Condition::any()
					.add(Expr::col("id").in_subquery(saved))
					.add(Expr::col("has_volume").eq(false))
					.add(Expr::col("discarded").eq(true)),
			)
			.order_by("last_active_at", reinhardt::query::Order::Asc)
			.limit(BATCH)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	tx.commit().await?;
	let mut result = Ok(());
	for layer in layers {
		if let Err(err) =
			sweep::attempt("layer_fold", layer, fold::complete_pending(store, layer)).await
			&& !sweep::busy(&err)
		{
			result = Err(err);
		}
	}
	result
}

/// When an ended Task's Pod stops: at the latest limit of a remaining Live
/// preview or time-limited Background process, or now (ADR 0181, #1577).
pub(super) async fn stop_at(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	now: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
	let preview = crate::database::native::query_scalar::<Option<DateTime<Utc>>>(
		&Query::select()
			.expr(Func::max(Expr::col(("p", "expires_at")).into()))
			.from_as("core_live_previews", "p")
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
				Expr::col(("r", "id")).equals(("p", "run_id")),
			)
			.and_where(Expr::col(("r", "task_id")).eq(Expr::value(task)))
			.and_where(Expr::col(("p", "state")).is_in(["starting", "running"]))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	let operations = crate::database::native::query(
		&Query::select()
			.column(("o", "created_at"))
			.column(("o", "input"))
			.from_as("core_operations", "o")
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
				Expr::col(("r", "id")).equals(("o", "run_id")),
			)
			.and_where(Expr::col(("r", "task_id")).eq(Expr::value(task)))
			.and_where(Expr::col(("o", "state")).is_in(ACTIVE_OPERATIONS))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let mut stop = preview.max(Some(now));
	for row in operations {
		let created: DateTime<Utc> = row.try_get("created_at")?;
		let input: serde_json::Value = row.try_get("input")?;
		if input["background"] != true {
			continue;
		}
		let Some(limit) = input["timeout_seconds"].as_u64() else {
			continue;
		};
		let limit =
			created + chrono::Duration::seconds(i64::try_from(limit).unwrap_or(i64::MAX / 2));
		stop = stop.max(Some(limit));
	}
	Ok(stop.unwrap_or(now))
}

/// `TaskEnded` for each Layer whose Task reached a terminal status.
async fn task_ends(store: &Store) -> Result<()> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	let layers = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column(("l", "id"))
			.from_as("execution_task_layers", "l")
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
				Condition::all()
					.add(Expr::col(("t", "id")).equals(("l", "task_id")))
					.add(Expr::col(("t", "tenant")).equals(("l", "tenant"))),
			)
			.and_where(Expr::col(("l", "task_ended")).eq(false))
			.and_where(Expr::col(("t", "status")).is_in(ENDED_TASKS))
			.order_by(("l", "last_active_at"), reinhardt::query::Order::Asc)
			.limit(BATCH)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	tx.commit().await?;
	let mut outcome = Ok(());
	for layer in layers {
		if let Err(error) = sweep::attempt("layer_end", layer, end_task(store, layer)).await
			&& !sweep::busy(&error)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	outcome
}

async fn end_task(store: &Store, layer: Uuid) -> Result<()> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	let Some(rows) = lifecycle::load(&mut tx, layer).await? else {
		return Ok(());
	};
	if rows.layer.task_ended
		|| !inspection::task_info(&mut *tx, rows.layer.task_id, true)
			.await?
			.is_some_and(|(_, status)| status.is_terminal())
	{
		return Ok(());
	}
	let now = Utc::now();
	let stop_at = stop_at(&mut *tx, rows.layer.task_id, now).await?;
	lifecycle::apply_rows(&mut tx, rows, &Event::TaskEnded { stop_at }, now).await?;
	tx.commit().await?;
	outbox::wake();
	Ok(())
}

/// `StintEnded` for each Stint end the database recorded.
async fn stint_ends(store: &Store) -> Result<()> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	let ended = LayerStintEnd::objects()
		.filter(LayerStintEnd::field_id().is_not_null())
		.order_by(&["ended_at"])
		.limit(BATCH as usize)
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	let mut outcome = Ok(());
	for end in ended {
		if let Err(error) = sweep::attempt("layer_stint", end.id, end_stint(store, &end)).await
			&& !sweep::busy(&error)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	outcome
}

async fn end_stint(store: &Store, end: &LayerStintEnd) -> Result<()> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	lifecycle::apply(
		&mut tx,
		end.layer_id,
		&Event::StintEnded { stint_id: end.id },
		Utc::now(),
	)
	.await?;
	LayerStintEnd::objects()
		.delete_with_executor(&mut *tx, end.id)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	outbox::wake();
	Ok(())
}

/// The server clock for every slot with something due: a lease that ran
/// out, an ended Task's stop time, a checkpoint retry or answer deadline,
/// and a wait long enough to warn about. One slot per transaction, so no
/// transaction holds two Space locks.
pub(crate) async fn tick(store: &Store) -> Result<()> {
	let _pass = sweep::Pass::start("layer_tick");
	let now = Utc::now();
	let mut tx = store.control_pool.begin(&scope()).await?;
	let live = [
		PodState::Provisioning.as_str(),
		PodState::Pooled.as_str(),
		PodState::Running.as_str(),
		PodState::Draining.as_str(),
	];
	let pods = crate::database::native::query(
		&Query::select()
			.columns(["id", "layer_id"])
			.from("execution_task_pods")
			.and_where(Expr::col("state").is_in(live))
			.cond_where(
				Condition::any()
					.add(Expr::col("lease_expires_at").lte(Expr::value(now)))
					.add(Expr::col("stop_at").lte(Expr::value(now))),
			)
			.limit(BATCH * 4)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let checkpoints = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.distinct()
			.column("layer_id")
			.from("execution_layer_checkpoints")
			.and_where(Expr::col("state").is_in(["pending", "lost"]))
			.and_where(Expr::col("retry_at").lte(Expr::value(now)))
			.limit(BATCH * 4)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	// A slot that waits for an outside report is warned about once
	// (`Phase::waits` in the domain, R2-Q4).
	let waiting = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column(("l", "id"))
			.from_as("execution_task_layers", "l")
			.join(
				JoinType::LeftJoin,
				TableRef::table_alias(Alias::new("execution_task_pods"), Alias::new("p")),
				Expr::col(("p", "layer_id")).equals(("l", "id")),
			)
			.and_where(Expr::col(("l", "warned")).eq(false))
			.and_where(Expr::col(("l", "phase_since")).lte(Expr::value(now - WAIT_WARNING)))
			.cond_where(
				Condition::any()
					.add(Expr::col(("l", "state")).is_in(["saving", "recovering", "releasing"]))
					.add(Expr::col(("l", "storage_phase")).eq("growing"))
					.add(Expr::col(("p", "state")).is_in(["provisioning", "draining"]))
					.add(Expr::cust("jsonb_array_length(p.retiring) > 0")),
			)
			.limit(BATCH * 4)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	tx.commit().await?;
	let mut layers = std::collections::BTreeSet::new();
	let mut warm = Vec::new();
	for row in pods {
		match row.try_get::<Option<Uuid>>("layer_id")? {
			Some(layer) => {
				layers.insert(layer);
			}
			None => warm.push(row.try_get::<Uuid>("id")?),
		}
	}
	layers.extend(checkpoints);
	layers.extend(waiting);
	let mut outcome = Ok(());
	for layer in layers {
		let result = sweep::attempt("layer_tick", layer, async {
			let mut tx = store.control_pool.begin(&scope()).await?;
			lifecycle::apply(&mut tx, layer, &Event::Tick, Utc::now()).await?;
			tx.commit().await?;
			Ok::<_, Error>(())
		})
		.await;
		if let Err(error) = result
			&& !sweep::busy(&error)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	for pod in warm {
		let result = sweep::attempt("warm_tick", pod, async {
			let mut tx = store.control_pool.begin(&scope()).await?;
			lifecycle::apply_warm(&mut tx, pod, None, Utc::now()).await?;
			tx.commit().await?;
			Ok::<_, Error>(())
		})
		.await;
		if let Err(error) = result
			&& !sweep::busy(&error)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	outbox::wake();
	outcome
}
