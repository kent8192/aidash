//! Server events for the Task Layer machine that come from the database: a
//! Task that ended, a Stint that ended and the server clock (#1731).
use super::*;
use crate::apps::execution::models::task_pods::LayerStintEnd;
use crate::database::sweep;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::scratch::lifecycle::WAIT_WARNING;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, Func, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SelectStatement, SimpleExpr, TableRef,
};

/// Slots taken per pass of each feed.
pub(super) const BATCH: u64 = 32;
const ENDED_TASKS: [&str; 4] = ["COMPLETED", "CANCELLED", "ABANDONED", "FAILED"];

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
}

/// Feed ended Tasks and ended Stints to their Layers.
pub(crate) async fn deliver(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let _pass = sweep::Pass::start("layer_events");
	let ended = drain(outside, store, Feed::Tasks).await;
	let stints = drain(outside, store, Feed::Stints).await;
	ended.and(stints)
}

/// Fold the completed Layers whose inputs are ready. A Fold reads and writes
/// blobs for as long as the storage takes, so only [`fold::worker`] runs this.
pub(super) async fn folds(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let _pass = sweep::Pass::start("layer_folds");
	drain(outside, store, Feed::Folds).await
}

/// Unlocked discovery only. The owner must recheck every required row.
/// The tie-breaker also fixes the delivery order of simultaneous Stint ends.
#[derive(Clone, Copy)]
pub(super) struct Candidate {
	pub id: Uuid,
	pub owner: Uuid,
	pub at: DateTime<Utc>,
}

pub(super) async fn page(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	mut query: SelectStatement,
	time: &'static str,
	owner: &'static str,
	after: Option<Candidate>,
) -> Result<Vec<Candidate>> {
	let timestamp = || {
		if time == "last_active_at" {
			heartbeat::feed_activity()
		} else {
			Expr::col(("c", time))
		}
	};
	if let Some(last) = after {
		query.and_where(
			Condition::any()
				.add(timestamp().gt(Expr::value(last.at)))
				.add(
					Condition::all()
						.add(timestamp().eq(Expr::value(last.at)))
						.add(Expr::col(("c", "id")).gt(Expr::value(last.id))),
				),
		);
	}
	query
		.column(("c", "id"))
		.expr_as(timestamp(), time)
		.expr_as(Expr::col(("c", owner)), "owner_id")
		.order_by_expr(timestamp(), Order::Asc)
		.order_by(("c", "id"), Order::Asc)
		.limit(BATCH);
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let rows = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **tx)
		.await?;
	tx.commit().await?;
	rows.into_iter()
		.map(|row| {
			Ok(Candidate {
				id: row.try_get("id")?,
				at: row.try_get(time)?,
				owner: row.try_get("owner_id")?,
			})
		})
		.collect()
}

#[derive(Clone, Copy)]
enum Feed {
	Tasks,
	Stints,
	Folds,
}

impl Feed {
	fn selection(self) -> (SelectStatement, &'static str, &'static str) {
		match self {
			Self::Tasks => (
				Query::select()
					.from_as("execution_task_layers", "c")
					.join(
						JoinType::InnerJoin,
						TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
						Condition::all()
							.add(Expr::col(("t", "id")).equals(("c", "task_id")))
							.add(Expr::col(("t", "tenant")).equals(("c", "tenant"))),
					)
					.and_where(Expr::col(("c", "task_ended")).eq(false))
					.and_where(Expr::col(("t", "status")).is_in(ENDED_TASKS))
					.to_owned(),
				"last_active_at",
				"task_id",
			),
			Self::Stints => (
				Query::select()
					.from_as("execution_layer_stint_ends", "c")
					.to_owned(),
				"ended_at",
				"layer_id",
			),
			Self::Folds => (
				Query::select()
					.from_as("execution_task_layers", "c")
					.and_where(Expr::col(("c", "fold_pending")).eq(true))
					.and_where(
						Condition::any()
							.add(Expr::exists(copy_since_completion()))
							.add(Expr::col(("c", "has_volume")).eq(false))
							.add(Expr::col(("c", "discarded")).eq(true)),
					)
					.and_where(
						Condition::any()
							.add(Expr::col(("c", "discarded")).eq(true))
							.add(Expr::not_exists(unbuilt_tree())),
					)
					.and_where(Expr::not_exists(unfolded_child()))
					.to_owned(),
				"last_active_at",
				"id",
			),
		}
	}
}

/// The saved copy the Fold of Layer `c` reads (`Slot::copy_since`): the one its
/// completion asked for or a later one. A Layer that was being saved already
/// was asked for none, so its final copy counts; one no sandbox mounted holds
/// what it started from. Until that copy is there, picking the Layer up would
/// only take a slot of the batch.
fn copy_since_completion() -> SelectStatement {
	// `fold::complete` names the copy after the Completion Message.
	let asked = Query::select()
		.column(("asked", "position"))
		.from_as("tasks", "t")
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("messages"), Alias::new("m")),
			Expr::col(("m", "idempotency_key")).equals(("t", "completion_key")),
		)
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(
				Alias::new("execution_layer_checkpoints"),
				Alias::new("asked"),
			),
			Condition::all()
				.add(Expr::col(("asked", "id")).equals(("m", "id")))
				.add(Expr::col(("asked", "layer_id")).equals(("c", "id"))),
		)
		.and_where(Expr::col(("t", "id")).equals(("c", "task_id")))
		.to_owned();
	let last = Query::select()
		.expr(Func::max(Expr::col(("f", "position")).into()))
		.from_as("execution_layer_checkpoints", "f")
		.and_where(Expr::col(("f", "layer_id")).equals(("c", "id")))
		.and_where(Expr::col(("f", "final_generation")).equals(("c", "task_generation")))
		.to_owned();
	let since = Func::coalesce(
		[asked, last]
			.map(|position| SimpleExpr::SubQuery(None, Box::new(position)))
			.into(),
	);
	Query::select()
		.expr(Expr::value(1))
		.from_as("execution_layer_checkpoints", "k")
		.and_where(Expr::col(("k", "layer_id")).equals(("c", "id")))
		.and_where(Expr::col(("k", "state")).eq("saved"))
		.and_where(
			Condition::any()
				.add(Expr::col(("c", "claim_uid")).is_null())
				.add(Expr::col(("k", "position")).gte(since)),
		)
		.to_owned()
}

/// The newest saved checkpoint of Layer `c` while its tree is being built or
/// waits for storage. The Fold reads that one once there is a copy since the
/// completion ([`copy_since_completion`]). The Materializer wakes the Fold
/// workers once the tree is settled, so picking the Layer up before would only
/// take a slot of the batch.
fn unbuilt_tree() -> SelectStatement {
	let selectable = |row: &'static str| {
		Condition::all()
			.add(Expr::col((row, "layer_id")).equals(("c", "id")))
			.add(Expr::col((row, "state")).eq("saved"))
			.add(Expr::col((row, "digest")).is_not_null())
			.add(
				Condition::any()
					.add(Expr::col(("c", "has_volume")).eq(true))
					.add(Expr::col(("c", "restore")).is_null())
					.add(Expr::col((row, "digest")).equals(("c", "restore"))),
			)
	};
	Query::select()
		.expr(Expr::value(1))
		.from_as("execution_layer_checkpoints", "k")
		.and_where(selectable("k"))
		.and_where(Expr::col(("k", "materialization_state")).is_in(["pending", "quota_blocked"]))
		.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::value(1))
				.from_as("execution_layer_checkpoints", "newer")
				.and_where(selectable("newer"))
				.and_where(Expr::col(("newer", "position")).gt(Expr::col(("k", "position"))))
				.to_owned(),
		))
		.to_owned()
}

/// A completed child of Layer `c`'s Task whose own Fold is pending: the
/// parent's Fold waits for its result (`fold::unfolded_children`).
fn unfolded_child() -> SelectStatement {
	Query::select()
		.expr(Expr::value(1))
		.from_as("tasks", "child")
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(
				Alias::new("execution_task_layers"),
				Alias::new("child_layer"),
			),
			Condition::all()
				.add(Expr::col(("child_layer", "task_id")).equals(("child", "id")))
				.add(
					Expr::col(("child_layer", "scratch_space_id"))
						.equals(("c", "scratch_space_id")),
				),
		)
		.and_where(Expr::col(("child", "parent_id")).equals(("c", "task_id")))
		.and_where(Expr::col(("child", "status")).eq("COMPLETED"))
		.and_where(Expr::col(("child_layer", "fold_pending")).eq(true))
		.to_owned()
}

async fn drain(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	feed: Feed,
) -> Result<()> {
	let (query, time, owner) = feed.selection();
	let mut after = None;
	let mut blocked = std::collections::HashSet::new();
	let mut remaining = BATCH;
	let mut outcome = Ok(());
	loop {
		let candidates = page(outside, store, query.clone(), time, owner, after).await?;
		let full = candidates.len() == BATCH as usize;
		for item in candidates {
			after = Some(item);
			if blocked.contains(&item.owner) {
				continue;
			}
			let result = match feed {
				Feed::Tasks => {
					sweep::attempt("layer_end", item.id, end_task(outside, store, item)).await
				}
				Feed::Stints => {
					sweep::attempt("layer_stint", item.id, end_stint(outside, store, item)).await
				}
				Feed::Folds => {
					let Some(_folding) = fold::Folding::start(item.id) else {
						continue;
					};
					sweep::attempt(
						"layer_fold",
						item.id,
						fold::complete_pending(outside, store, item.id),
					)
					.await
				}
			};
			if let Err(error) = result {
				blocked.insert(item.owner);
				if sweep::busy(&error) {
					continue;
				}
				if outcome.is_ok() {
					outcome = Err(error);
				}
			}
			remaining -= 1;
			if remaining == 0 {
				return outcome;
			}
		}
		if !full {
			return outcome;
		}
	}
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
			.and_where(
				Expr::col(("o", "state")).is_in(OperationState::ACTIVE.map(OperationState::as_str)),
			)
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

async fn end_task(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	item: Candidate,
) -> Result<()> {
	let layer = item.id;
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let Some(rows) = lifecycle::load(&mut **tx, layer).await? else {
		return Ok(());
	};
	if rows.layer.task_id != item.owner
		|| rows.layer.task_ended
		|| !inspection::task_info(&mut **tx, rows.layer.task_id, true)
			.await?
			.is_some_and(|(_, status)| status.is_terminal())
	{
		return Ok(());
	}
	let now = Utc::now();
	let stop_at = stop_at(&mut **tx, rows.layer.task_id, now).await?;
	lifecycle::apply_rows(&mut **tx, rows, &Event::TaskEnded { stop_at }, now).await?;
	tx.commit().await?;
	outbox::wake();
	Ok(())
}

/// Re-select the oldest end after taking the slot. A concurrent worker can
/// already have delivered it, but no worker may bypass a locked predecessor.
async fn end_stint(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	item: Candidate,
) -> Result<()> {
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let rows = lifecycle::load(&mut **tx, item.owner).await?;
	let Some(head) = crate::database::lock_order::queries::query_optional_model::<LayerStintEnd>(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionLayerStintEnds,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(LayerStintEnd::table_name()))
			.and_where(reinhardt::query::Expr::col("layer_id").eq(Expr::value(item.owner)))
			.order_by("ended_at", reinhardt::query::Order::Asc)
			.order_by("id", reinhardt::query::Order::Asc)
			.limit(1)
			.to_owned(),
	)
	.await?
	else {
		return Ok(());
	};
	if head.id != item.id || head.ended_at != item.at {
		return Ok(());
	}
	if let Some(rows) = rows {
		if rows.layer.tenant != head.tenant || rows.layer.scratch_space_id != head.scratch_space_id
		{
			return Err(Error::Invalid(
				"Stint end does not belong to the locked Layer".into(),
			));
		}
		lifecycle::apply_rows(
			&mut **tx,
			rows,
			&Event::StintEnded { stint_id: head.id },
			Utc::now(),
		)
		.await?;
	}
	LayerStintEnd::objects()
		.delete_with_executor(&mut **tx, head.id)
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
pub(crate) async fn tick(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	let _pass = sweep::Pass::start("layer_tick");
	let now = Utc::now();
	let live = [
		PodState::Provisioning.as_str(),
		PodState::Pooled.as_str(),
		PodState::Running.as_str(),
		PodState::Draining.as_str(),
	];
	let pods = Query::select()
		.from("execution_task_pods")
		.and_where(Expr::col("state").is_in(live))
		.cond_where(
			Condition::any()
				.add(heartbeat::deadline().lte(Expr::value(now)))
				.add(Expr::col("stop_at").lte(Expr::value(now))),
		)
		.to_owned();
	let checkpoints = Query::select()
		.column("layer_id")
		.from("execution_layer_checkpoints")
		.and_where(Expr::col("state").is_in(["pending", "lost"]))
		.and_where(Expr::col("retry_at").lte(Expr::value(now)))
		.to_owned();
	let waiting = Query::select()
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
		.to_owned();
	let mut assigned = pods.clone();
	assigned
		.column("layer_id")
		.and_where(Expr::col("layer_id").is_not_null());
	let layers = Query::select()
		.column("id")
		.from("execution_task_layers")
		.and_where(
			Condition::any()
				.add(Expr::col("id").in_subquery(assigned))
				.add(Expr::col("id").in_subquery(checkpoints))
				.add(Expr::col("id").in_subquery(waiting)),
		)
		.to_owned();
	let mut warm = pods;
	warm.column("id").and_where(Expr::col("layer_id").is_null());
	let assigned = tick_slots(outside, store, layers, false).await;
	let pooled = tick_slots(outside, store, warm, true).await;
	outbox::wake();
	assigned.and(pooled)
}

async fn tick_slots(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	query: SelectStatement,
	warm: bool,
) -> Result<()> {
	let stage = if warm { "warm_tick" } else { "layer_tick" };
	let mut after: Option<Uuid> = None;
	let mut remaining = BATCH * 4;
	let mut outcome = Ok(());
	loop {
		let mut page = query.clone();
		if let Some(id) = after {
			page.and_where(Expr::col("id").gt(Expr::value(id)));
		}
		let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
		let ids = crate::database::native::query_scalar::<Uuid>(
			&page
				.order_by("id", Order::Asc)
				.limit(BATCH)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		tx.commit().await?;
		let full = ids.len() == BATCH as usize;
		for id in ids {
			after = Some(id);
			let result = sweep::attempt(stage, id, async {
				let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
				if warm {
					lifecycle::apply_warm(&mut tx, id, None, Utc::now()).await?;
				} else {
					lifecycle::apply(&mut tx, id, &Event::Tick, Utc::now()).await?;
				}
				tx.commit().await?;
				Ok(())
			})
			.await;
			if let Err(error) = result {
				if sweep::busy(&error) {
					continue;
				}
				if outcome.is_ok() {
					outcome = Err(error);
				}
			}
			remaining -= 1;
			if remaining == 0 {
				return outcome;
			}
		}
		if !full {
			return outcome;
		}
	}
}
