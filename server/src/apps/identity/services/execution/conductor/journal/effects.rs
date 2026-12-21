//! Server-side applier for Subnode Journal `Effect`s (#1732).
//!
//! This is the only writer under `conductor/` for Item/Participant Task status
//! transitions and Run cancellations emitted by Journal decisions.
use super::super::goals;
use crate::{
	Result,
	apps::execution::models::RunInput,
	domain::{RunControl, RunControlAction, TaskStatus},
};
use aidash_domain::topology::journal::Effect;
use reinhardt::db::backends::TransactionExecutor;
use std::collections::BTreeSet;
use uuid::Uuid;

use crate::apps::execution::repositories::interventions;
use aidash_domain::topology::journal::{DeferredStops, State, Stop};
use reinhardt::query::{
	Expr, ExprTrait, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};

/// Do not wait for a single busy member. Preserve its Task, Asks and
/// attempt until the writer can distinguish a pause from a cancellation.
pub(super) async fn deferred(
	tx: &mut dyn TransactionExecutor,
	state: &State,
	scope: &Stop,
) -> Result<DeferredStops> {
	let mut held = DeferredStops::default();
	let mut live: std::collections::BTreeMap<_, _> = state
		.member_runs
		.values()
		.chain(
			state
				.queues
				.values()
				.flat_map(|q| q.attempts.values())
				.flat_map(|attempts| attempts.values())
				.flat_map(|a| a.runs.values()),
		)
		.filter(|r| r.is_live() && !matches!(scope,Stop::Orphaned(id) if *id==r.task))
		.map(|r| (r.run, r.task))
		.collect();
	if live.is_empty() {
		return Ok(held);
	}
	let rows = crate::database::native::query(
		&Query::select()
			.columns(["id", "control", "phase"].map(reinhardt::query::Alias::new))
			.from("task_executions")
			.and_where(Expr::col("id").is_in(live.keys().copied().map(Expr::value)))
			.order_by("id", Order::Asc)
			.lock(LockType::NoKeyUpdate)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	for row in rows {
		let run: Uuid = row.try_get("id")?;
		let Some(task) = live.remove(&run) else {
			continue;
		};
		if row.try_get::<String>("control")? == "PAUSED"
			&& !matches!(
				row.try_get::<String>("phase")?.as_str(),
				"FAILED" | "CANCELLED" | "COMPLETED"
			) {
			let current = RunInput::read_run(tx, run).await?;
			if interventions::protected(tx, &current, matches!(scope, Stop::Parent)).await? {
				held.awaiting_human.insert(run, task);
			}
		}
	}
	held.busy = live;
	Ok(held)
}

/// The journal decision has already excluded ended and orphaned work. Reserve
/// its remaining Tasks in order, then their Runs and any explicit control
/// targets, before issuing a single state transition or cancellation.
async fn reserve_effects(
	tx: &mut dyn TransactionExecutor,
	effects: &[Effect],
	parent: bool,
) -> Result<BTreeSet<Uuid>> {
	use crate::apps::execution::repositories::{store::finalization, subnodes};
	use reinhardt::query::{Expr, ExprTrait as _};

	let mut tasks = BTreeSet::new();
	let mut runs = BTreeSet::new();
	for effect in effects {
		match effect {
			Effect::CancelItemTask { task }
			| Effect::CancelParticipantTask { task }
			| Effect::FailItemTask { task }
			| Effect::RequestNodeStop { task } => {
				tasks.insert(*task);
			}
			Effect::CancelRun { run } => {
				runs.insert(*run);
			}
		}
	}
	let mut protected = BTreeSet::new();
	let mut inboxes = Vec::new();
	if !tasks.is_empty() {
		let active = finalization::active(
			tx,
			Expr::col("id").is_in(tasks.into_iter().map(Expr::value)),
		)
		.await?;
		for task in active {
			if interventions::task_protected(tx, task.id, parent).await? {
				protected.insert(task.id);
			} else {
				inboxes.push(task.id);
			}
		}
	}
	for run in runs {
		let current = RunInput::queue_receiver(tx, run).await?;
		if !current.metadata().phase.is_terminal() && current.control != RunControl::Cancelled {
			subnodes::lock_for_end(tx, run).await?;
		}
	}
	// Reserve every control target before the first leaf inbox (I-5).
	for task in inboxes {
		finalization::run_inboxes(tx, task).await?;
	}
	Ok(protected)
}

pub(crate) async fn apply_effects(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	effects: &[Effect],
) -> Result<()> {
	apply_stop(tx, store, effects, false).await
}

pub(crate) async fn apply_stop(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	effects: &[Effect],
	parent: bool,
) -> Result<()> {
	let protected = reserve_effects(tx, effects, parent).await?;
	for effect in effects {
		match effect {
			Effect::CancelItemTask { task } | Effect::CancelParticipantTask { task } => {
				if !protected.contains(task) {
					transition_terminal(tx, store, *task, TaskStatus::Cancelled).await?;
				}
			}
			Effect::FailItemTask { task } => {
				if !protected.contains(task) {
					transition_terminal(tx, store, *task, TaskStatus::Failed).await?;
				}
			}
			Effect::CancelRun { run } => {
				let current = RunInput::queue_receiver(tx, *run).await?;
				if !current.metadata().phase.is_terminal()
					&& current.control != RunControl::Cancelled
					&& !interventions::protected(tx, &current, parent).await?
				{
					store
						.control_in_executor(tx, *run, RunControlAction::Cancel)
						.await?;
				}
			}
			Effect::RequestNodeStop { task } => {
				if !protected.contains(task) {
					close_open_node_task(tx, store, *task).await?;
				}
			}
		}
	}
	Ok(())
}

/// The effects of a team-wide stop (#1847, ADR 0222). They are queued for
/// `card` one per row, in order, then each is applied at once in its own
/// savepoint. An effect whose member is busy rolls back to its savepoint and
/// stays queued for the Card Writer, so one busy member no longer fails the
/// stop of the whole team. Any other error fails the stop, as before.
pub(crate) async fn queue_stop(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	card: Uuid,
	effects: &[Effect],
	parent: bool,
) -> Result<()> {
	use crate::database::native;
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	const SAVEPOINT: &str = "card_effect";
	for (position, effect) in effects.iter().enumerate() {
		let id = Uuid::new_v4();
		let source = Query::select()
			.expr(Expr::value(id))
			.column(Alias::new("tenant"))
			.expr(Expr::value(card))
			.expr(Expr::value(i32::try_from(position).unwrap_or(i32::MAX)))
			.expr(Expr::value(if parent {
				serde_json::json!({"parent_cancel":effect})
			} else {
				serde_json::to_value(effect)?
			}))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.to_owned();
		let inserted = native::query(
			&Query::insert()
				.into_table(Alias::new("card_effects"))
				.columns(["id", "tenant", "card_id", "position", "effect"].map(Alias::new))
				.from_subquery(source)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		if inserted.rows_affected() != 1 {
			return Err(crate::Error::NotFound("Card".into()));
		}
		tx.savepoint(SAVEPOINT).await?;
		match apply_stop(tx, store, std::slice::from_ref(effect), parent).await {
			Ok(()) => {
				tx.release_savepoint(SAVEPOINT).await?;
				crate::apps::execution::repositories::settle::forget_effect(&mut *tx, id).await?;
			}
			Err(error) if crate::apps::execution::repositories::settle::retryable(&error) => {
				tx.rollback_to_savepoint(SAVEPOINT).await?;
				tx.release_savepoint(SAVEPOINT).await?;
				tracing::debug!(%card, ?effect, %error, "stop effect left for the Card Writer");
			}
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

async fn transition_terminal(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	task_id: Uuid,
	next: TaskStatus,
) -> Result<()> {
	let task = goals::task(tx, task_id, false).await?;
	if task.status.is_terminal() {
		return Ok(());
	}
	let owner = task.owner.as_deref().unwrap_or(&task.created_by);
	store
		.transition_item_task_in(tx, task_id, task.revision, owner, next)
		.await?;
	Ok(())
}

async fn close_open_node_task(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	task_id: Uuid,
) -> Result<()> {
	let task = goals::task(tx, task_id, false).await?;
	// Unclaimed remote Node work is cancelled immediately in the DB; claimed
	// or running Node work remains in State::ends_unconfirmed for reconcile.
	if task.status == TaskStatus::Open {
		let owner = task.owner.as_deref().unwrap_or(&task.created_by);
		store
			.transition_item_task_in(tx, task_id, task.revision, owner, TaskStatus::Cancelled)
			.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use aidash_domain::{nodes::DeploymentId, tenancy::TenantName};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use serde_json::{Value, json};

	fn test_entry(kind: &str, id: &str, config: Value) -> crate::registry::Entry {
		serde_json::from_value(json!({
			"id": id,
			"version": "1.0.0",
			"kind": kind,
			"name": {"en": id, "ja": id},
			"description": {"en": "test fixture"},
			"capabilities": ["web.search"],
			"languages": ["en"],
			"config": config
		}))
		.unwrap()
	}

	async fn seed_agent(store: &crate::store::Store) -> crate::registry::Entry {
		let acme = TenantName::new("acme").unwrap();
		let registry =
			crate::registry::Registry::new(store.pool.clone(), &store.deployment).unwrap();
		registry
			.register(
				&acme,
				test_entry(
					"model",
					"model",
					json!({
						"provider": "openai_compatible",
						"model_id": "fixture",
						"endpoint": "http://127.0.0.1:9999/v1",
						"context_window": 128000,
						"provider_max_output_tokens": 4096,
						"modalities": ["text"],
						"cost": {}
					}),
				),
			)
			.await
			.unwrap();
		registry
			.register(
				&acme,
				test_entry(
					"agent",
					"worker",
					json!({
						"model": {"id": "model", "version": "1.0.0"},
						"instructions": "Work",
						"bindings": [],
						"remove_default": []
					}),
				),
			)
			.await
			.unwrap()
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn apply_effects_transitions_tasks_cancels_runs_and_is_idempotent(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
				.await
				.unwrap()
				.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let agent = seed_agent(&store).await;
		let card = store
			.create_thread(&scope, "alice", "Journal effects")
			.await
			.unwrap();

		let new_task = |title: &str| crate::domain::NewTask {
			task_model: None,
			title: title.into(),
			description: title.into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};

		let item_cancel = store
			.create_task(&scope, card.id, &new_task("item-cancel"), "alice", None)
			.await
			.unwrap();
		let item_fail = store
			.create_task(&scope, card.id, &new_task("item-fail"), "alice", None)
			.await
			.unwrap();
		let part_open = store
			.create_task(&scope, card.id, &new_task("part-open"), "alice", None)
			.await
			.unwrap();
		let node_open = store
			.create_task(&scope, card.id, &new_task("node-open"), "alice", None)
			.await
			.unwrap();
		let node_running = store
			.create_task(&scope, card.id, &new_task("node-running"), "alice", None)
			.await
			.unwrap();
		let run_task = store
			.create_task(&scope, card.id, &new_task("live-run"), "alice", None)
			.await
			.unwrap();
		let run = crate::tenant_roots::local_run(&store, &scope, &run_task, &agent).await;

		let mut tx = store.pool.begin(&scope).await.unwrap();
		for tid in [item_cancel.id, item_fail.id, node_running.id] {
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("tasks"))
					.value(Alias::new("status"), TaskStatus::Running.as_str())
					.value(Alias::new("owner"), "alice")
					.and_where(Expr::col("id").eq(Expr::value(tid)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await
			.unwrap();
		}

		let effects = vec![
			Effect::CancelItemTask {
				task: item_cancel.id,
			},
			Effect::FailItemTask { task: item_fail.id },
			Effect::CancelParticipantTask { task: part_open.id },
			Effect::RequestNodeStop { task: node_open.id },
			Effect::RequestNodeStop {
				task: node_running.id,
			},
			Effect::CancelRun { run: run.id },
		];
		apply_effects(&mut *tx, &store, &effects).await.unwrap();
		// Re-applying the same effects on already-terminal targets must be a no-op.
		apply_effects(&mut *tx, &store, &effects).await.unwrap();

		assert_eq!(
			goals::task(&mut *tx, item_cancel.id, false)
				.await
				.unwrap()
				.status,
			TaskStatus::Cancelled
		);
		assert_eq!(
			goals::task(&mut *tx, item_fail.id, false)
				.await
				.unwrap()
				.status,
			TaskStatus::Failed
		);
		assert_eq!(
			goals::task(&mut *tx, part_open.id, false)
				.await
				.unwrap()
				.status,
			TaskStatus::Cancelled
		);
		assert_eq!(
			goals::task(&mut *tx, node_open.id, false)
				.await
				.unwrap()
				.status,
			TaskStatus::Cancelled
		);
		assert_eq!(
			goals::task(&mut *tx, node_running.id, false)
				.await
				.unwrap()
				.status,
			TaskStatus::Running,
			"claimed running Node task stays live until remote grant stop confirms"
		);

		let cancelled_run = RunInput::locked_run(&mut *tx, run.id).await.unwrap();
		assert_eq!(cancelled_run.control, RunControl::Cancelled);

		let updated_events: i64 = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("events"))
				.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
				.and_where(Expr::col("kind").eq("task.updated"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		assert_eq!(updated_events, 4);

		tx.commit().await.unwrap();
	}

	/// A team-wide stop's effects: a busy member's effect stays queued while
	/// the others apply at once, and the Card Writer applies it after the
	/// member lets go (#1847, ADR 0222).
	#[rstest::rstest]
	#[case(None)]
	#[case(Some(aidash_domain::ControlSource::Tenant))]
	#[case(Some(aidash_domain::ControlSource::DeploymentAdministrator))]
	#[case(Some(aidash_domain::ControlSource::System))]
	#[tokio::test]
	async fn a_busy_member_leaves_its_stop_effect_to_the_card_writer(
		#[case] pause: Option<aidash_domain::ControlSource>,
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
				.await
				.unwrap()
				.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let agent = seed_agent(&store).await;
		let card = store
			.create_thread(&scope, "alice", "Stop effects")
			.await
			.unwrap();
		let mut runs = Vec::new();
		for title in ["busy", "free"] {
			let task = store
				.create_task(
					&scope,
					card.id,
					&crate::domain::NewTask {
						task_model: None,
						title: title.into(),
						description: title.into(),
						goal: None,
						requirements: json!({}),
						dependencies: vec![],
						parent_id: None,
					},
					"alice",
					None,
				)
				.await
				.unwrap();
			runs.push(
				crate::tenant_roots::local_run(&store, &scope, &task, &agent)
					.await
					.id,
			);
		}
		let (busy, free) = (runs[0], runs[1]);
		let queued = async || -> i64 {
			let mut tx = store.pool.begin(&scope).await.unwrap();
			let count = crate::database::native::query_scalar(
				&Query::select()
					.expr(Expr::cust("COUNT(*)"))
					.from(Alias::new("card_effects"))
					.and_where(Expr::col("card_id").eq(Expr::value(card.id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut *tx)
			.await
			.unwrap();
			tx.rollback().await.unwrap();
			count
		};
		let control = async |run: Uuid| {
			let mut tx = store.pool.begin(&scope).await.unwrap();
			let control = RunInput::read_run(&mut *tx, run).await.unwrap().control;
			tx.rollback().await.unwrap();
			control
		};

		// A worker step holds the busy member's Run.
		let mut holder = store.pool.begin(&scope).await.unwrap();
		RunInput::locked_run(&mut *holder, busy).await.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		tokio::time::timeout(
			std::time::Duration::from_secs(5),
			queue_stop(
				&mut *tx,
				&store,
				card.id,
				&[
					Effect::CancelRun { run: busy },
					Effect::CancelRun { run: free },
				],
				false,
			),
		)
		.await
		.expect("a busy member must not hold up the stop")
		.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(control(free).await, RunControl::Cancelled);
		assert_ne!(control(busy).await, RunControl::Cancelled);
		assert_eq!(queued().await, 1);

		// The Card Writer applies it once the member lets go.
		holder.rollback().await.unwrap();
		if let Some(source) = pause {
			let mut tx = store.pool.begin(&scope).await.unwrap();
			store
				.control_one_in_as(
					&mut *tx,
					busy,
					aidash_domain::RunControlAction::Pause,
					source,
				)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		crate::apps::execution::repositories::settle::drain(&store, &scope, card.id).await;
		assert_eq!(
			control(busy).await,
			if pause.is_some() {
				RunControl::Paused
			} else {
				RunControl::Cancelled
			}
		);
		assert_eq!(queued().await, 0);
	}
}
