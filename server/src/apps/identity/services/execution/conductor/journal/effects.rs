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

use crate::apps::execution::repositories::{interventions, settlement::terminal::Ending};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use aidash_domain::settlement::{CancelReason, NonEmptyReason};
use aidash_domain::topology::journal::{DeferredStops, State, Stop};
use reinhardt::query::{Expr, ExprTrait, Order, Query};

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
	let rows = lock_order::query_all(
		&mut *tx,
		LockResource::TaskExecutions,
		live.keys().copied().map(LockKey::Uuid).collect(),
		LockMode::NoKeyUpdate,
		Some(NonBlocking::SkipLocked),
		Query::select()
			.columns(["id", "control", "phase"].map(reinhardt::query::Alias::new))
			.from("task_executions")
			.and_where(Expr::col("id").is_in(live.keys().copied().map(Expr::value)))
			.order_by("id", Order::Asc)
			.to_owned(),
		None,
		Some("id"),
	)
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
	use crate::apps::execution::models::CardHead;
	use crate::apps::execution::repositories::{store::finalization, subnodes};
	use crate::database::{lock_order::SortedIds, native};
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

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
	// Pre-lock CardHeads (1550) for cancelled root Conductor Runs and their
	// planned Subnodes before Threads/Tasks/Runs/RunInboxHeads, matching
	// stops::stop_thread_and_planned_subnodes (ADR 0222 / ADR 0256). A stop
	// applies its effects one by one, and a root Task ends before its Run: the
	// Task takes the same locks, because ending it alone would hold its Thread
	// in a weaker mode that the Run's end cannot raise.
	let mut card_threads = BTreeSet::new();
	if !tasks.is_empty() {
		use crate::apps::workspaces::models::Task;
		use reinhardt::db::orm::Model as _;
		let ended = Task::objects()
			.filter(Task::field_id().is_in(tasks.iter().copied().collect::<Vec<_>>()))
			.all_with_executor(&mut *tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		let roots = ended
			.into_iter()
			.filter(|task| task.parent_id.is_none())
			.map(|task| task.thread_id);
		for thread in roots {
			card_threads.insert(thread);
			card_threads.extend(super::super::plan::subnode_threads(&mut *tx, thread).await?);
		}
	}
	if !runs.is_empty() || !card_threads.is_empty() {
		for run in &runs {
			let root: Option<Uuid> = native::query_scalar(
				&Query::select()
					.column((Alias::new("tasks"), Alias::new("thread_id")))
					.from(Alias::new("task_executions"))
					.inner_join(
						Alias::new("tasks"),
						Expr::col((Alias::new("tasks"), Alias::new("id")))
							.equals((Alias::new("task_executions"), Alias::new("task_id"))),
					)
					.and_where(
						Expr::col((Alias::new("task_executions"), Alias::new("id")))
							.eq(Expr::value(*run)),
					)
					.and_where(Expr::col((Alias::new("tasks"), Alias::new("parent_id"))).is_null())
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			if let Some(thread) = root {
				card_threads.insert(thread);
				for subnode in super::super::plan::subnode_threads(&mut *tx, thread).await? {
					card_threads.insert(subnode);
				}
			}
		}
		let sorted_cards = SortedIds::new(card_threads);
		CardHead::lock_all_ordered(&mut *tx, sorted_cards.iter().copied()).await?;
		// Hold Threads (1560) as stops::stop_thread_and_planned_subnodes does, so
		// finalization::task's KeyShare check never triggers a KeyShare ->
		// NoKeyUpdate upgrade.
		super::super::stops::hold_card_threads(&mut *tx, &sorted_cards).await?;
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
	finalization::task_inboxes(tx, &inboxes).await?;
	Ok(protected)
}

/// Whether `run` failed and only has to record that its Task has ended. Its
/// report can be what settles an item for good, so a stop would change the row
/// under the worker that reports, and that worker would lose its lease. The
/// Run ends by itself. A paused Run does not, so it is still stopped.
pub(super) async fn reports_ended_task(
	tx: &mut dyn TransactionExecutor,
	run: &crate::domain::Run,
) -> Result<bool> {
	Ok(run.control == RunControl::Active
		&& run.state.failure_delivery()
		&& goals::task(tx, run.task_id, false)
			.await?
			.status
			.is_terminal())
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
					transition_terminal(
						tx,
						store,
						*task,
						TaskStatus::Cancelled,
						&Ending::cancelled(stopped(parent)?),
					)
					.await?;
				}
			}
			Effect::FailItemTask { task } => {
				if !protected.contains(task) {
					// Why comes from what the item's Participants settled as.
					transition_terminal(tx, store, *task, TaskStatus::Failed, &Ending::default())
						.await?;
				}
			}
			Effect::CancelRun { run } => {
				let current = RunInput::queue_receiver(tx, *run).await?;
				if !current.metadata().phase.is_terminal()
					&& current.control != RunControl::Cancelled
					&& !reports_ended_task(tx, &current).await?
					&& !interventions::protected(tx, &current, parent).await?
				{
					store
						.control_in_executor(tx, *run, RunControlAction::Cancel)
						.await?;
				}
			}
			Effect::RequestNodeStop { task } => {
				if !protected.contains(task) {
					close_open_node_task(tx, store, *task, &Ending::cancelled(stopped(parent)?))
						.await?;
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
/// Returns `true` when at least one effect remains queued for the Card Writer.
pub(crate) async fn queue_stop(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	card: Uuid,
	effects: &[Effect],
	parent: bool,
) -> Result<bool> {
	use crate::database::native;
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	const SAVEPOINT: &str = "card_effect";
	let Some(tenant) = native::query_scalar::<String>(
		&Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	else {
		return Err(crate::Error::NotFound("Card".into()));
	};
	let mut deferred = false;
	for (position, effect) in effects.iter().enumerate() {
		let id = Uuid::new_v4();
		let payload = if parent {
			serde_json::json!({"parent_cancel":effect})
		} else {
			serde_json::to_value(effect)?
		};
		crate::database::lock_order::execute_fresh_row(
			&mut *tx,
			crate::database::lock_order::LockResource::CardEffects,
			crate::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns(["id", "tenant", "card_id", "position", "effect"].map(Alias::new))
					.values_panic([
						Expr::value(id),
						Expr::value(tenant.clone()),
						Expr::value(card),
						Expr::value(i32::try_from(position).unwrap_or(i32::MAX)),
						Expr::value(payload),
					]);
			},
		)
		.await?;
		tx.savepoint(SAVEPOINT).await?;
		match apply_stop(tx, store, std::slice::from_ref(effect), parent).await {
			Ok(()) => {
				tx.release_savepoint(SAVEPOINT).await?;
				crate::apps::execution::repositories::settle::forget_effect(&mut *tx, id).await?;
			}
			Err(error) if crate::apps::execution::repositories::settle::retryable(&error) => {
				tx.rollback_to_savepoint(SAVEPOINT).await?;
				tx.release_savepoint(SAVEPOINT).await?;
				deferred = true;
				tracing::debug!(%card, ?effect, %error, "stop effect left for the Card Writer");
			}
			Err(error) => return Err(error),
		}
	}
	Ok(deferred)
}

/// Why a stop of the Card's work cancels a Task.
fn stopped(parent: bool) -> Result<CancelReason> {
	Ok(if parent {
		CancelReason::ParentEnded
	} else {
		CancelReason::ConductorStopped {
			reason: NonEmptyReason::parse("The Card no longer needs this work.")?,
		}
	})
}

async fn transition_terminal(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	task_id: Uuid,
	next: TaskStatus,
	ending: &Ending<'_>,
) -> Result<()> {
	let task = goals::task(tx, task_id, false).await?;
	if task.status.is_terminal() {
		return Ok(());
	}
	let owner = task.owner.as_deref().unwrap_or(&task.created_by);
	store
		.transition_item_task_in(tx, task_id, task.revision, owner, next, ending)
		.await?;
	Ok(())
}

async fn close_open_node_task(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	task_id: Uuid,
	ending: &Ending<'_>,
) -> Result<()> {
	let task = goals::task(tx, task_id, false).await?;
	// Unclaimed remote Node work is cancelled immediately in the DB; claimed
	// or running Node work remains in State::ends_unconfirmed for reconcile.
	if task.status == TaskStatus::Open {
		let owner = task.owner.as_deref().unwrap_or(&task.created_by);
		store
			.transition_item_task_in(
				tx,
				task_id,
				task.revision,
				owner,
				TaskStatus::Cancelled,
				ending,
			)
			.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::fixture::AccessFixture as _;
	use crate::database::fixture::PoolFixture as _;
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
		crate::database::test_root(async |outside| {
			registry
				.register(
					outside,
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
		})
		.await
		.unwrap();
		crate::database::test_root(async |outside| {
			registry
				.register(
					outside,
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
		})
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
		for tid in crate::database::lock_order::SortedIds::new([
			item_cancel.id,
			item_fail.id,
			node_running.id,
		])
		.iter()
		.copied()
		{
			crate::database::lock_order::execute_update_for_mode(
				&mut *tx,
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(tid)],
				crate::database::lock_order::LockMode::Update,
				true,
				|update| {
					update
						.value(Alias::new("status"), TaskStatus::Running.as_str())
						.value(Alias::new("owner"), "alice")
						.and_where(Expr::col("id").eq(Expr::value(tid)));
				},
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();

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

		tx.commit().await.unwrap();
		// Staged events flush at commit (ADR 0256).
		let mut check = store.pool.begin(&scope).await.unwrap();
		let updated_events: i64 = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("events"))
				.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
				.and_where(Expr::col("kind").eq("task.updated"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *check)
		.await
		.unwrap();
		check.commit().await.unwrap();
		assert_eq!(updated_events, 4);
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
		crate::database::test_root(async |outside| {
			crate::apps::execution::repositories::settle::drain(outside, &store, &scope, card.id)
				.await
		})
		.await;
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

	#[rstest::rstest]
	#[tokio::test]
	async fn failed_effect_accounting_does_not_charge_a_later_healthy_effect(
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
			.create_thread(&scope, "alice", "Effect failure accounting")
			.await
			.unwrap();
		let mut runs = Vec::new();
		for title in ["effect-a", "effect-b"] {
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
		let (run_a, run_b) = (runs[0], runs[1]);

		// Queue both A and B while both Runs are busy so both remain in `card_effects`.
		let mut holder_a = store.pool.begin_elsewhere(&scope).await.unwrap();
		RunInput::locked_run(&mut *holder_a, run_a).await.unwrap();
		let mut holder_b = store.pool.begin_elsewhere(&scope).await.unwrap();
		RunInput::locked_run(&mut *holder_b, run_b).await.unwrap();

		let mut tx = store.pool.begin(&scope).await.unwrap();
		let deferred = queue_stop(
			&mut *tx,
			&store,
			card.id,
			&[
				Effect::CancelRun { run: run_a },
				Effect::CancelRun { run: run_b },
			],
			false,
		)
		.await
		.unwrap();
		assert!(deferred);
		tx.commit().await.unwrap();
		holder_b.rollback().await.unwrap();

		// Force A to fail while its Run is still locked; capture its effect ID across rollback.
		let (step_err, attempted_a) = crate::database::test_root(async |outside| {
			crate::apps::execution::repositories::settle::effect_step_for_test(
				outside, &store, &scope, card.id,
			)
			.await
		})
		.await;
		assert!(step_err.is_err(), "A must fail while run_a is locked");
		let id_a = attempted_a.expect("failed step must return attempted effect A's ID");

		// Release A and let a competing Card Writer apply and delete A before accounting runs.
		holder_a.rollback().await.unwrap();
		let (competing_ok, competing_id) = crate::database::test_root(async |outside| {
			crate::apps::execution::repositories::settle::effect_step_for_test(
				outside, &store, &scope, card.id,
			)
			.await
		})
		.await;
		assert!(competing_ok.unwrap());
		assert_eq!(competing_id, Some(id_a));

		// Even repeated non-transient failure accounting for A must no-op and never touch B.
		let fatal = crate::Error::Invalid("simulated non-transient failure on A".into());
		for _ in 0..4 {
			crate::database::test_root(async |outside| {
				crate::apps::execution::repositories::settle::effect_failed_for_test(
					outside, &store, &scope, card.id, id_a, &fatal, false,
				)
				.await
			})
			.await
			.unwrap();
		}

		let mut check = store.pool.begin(&scope).await.unwrap();
		let row = crate::database::native::query(
			&Query::select()
				.columns(["id", "attempts", "failures", "last_error", "failed_at"].map(Alias::new))
				.from(Alias::new("card_effects"))
				.and_where(Expr::col("card_id").eq(Expr::value(card.id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *check)
		.await
		.unwrap();
		let id_b: Uuid = row.try_get("id").unwrap();
		let attempts: i32 = row.try_get("attempts").unwrap();
		let failures: i32 = row.try_get("failures").unwrap();
		let last_error: Option<String> = row.try_get("last_error").unwrap();
		let failed_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("failed_at").unwrap();
		check.rollback().await.unwrap();
		assert_ne!(id_b, id_a);
		assert_eq!(attempts, 0);
		assert_eq!(failures, 0);
		assert!(last_error.is_none());
		assert!(failed_at.is_none());

		// Healthy B then applies once via the Card Writer and empties the queue.
		crate::database::test_root(async |outside| {
			crate::apps::execution::repositories::settle::drain(outside, &store, &scope, card.id)
				.await
		})
		.await;
		let mut verify = store.pool.begin(&scope).await.unwrap();
		assert_eq!(
			RunInput::read_run(&mut *verify, run_a)
				.await
				.unwrap()
				.control,
			RunControl::Cancelled
		);
		assert_eq!(
			RunInput::read_run(&mut *verify, run_b)
				.await
				.unwrap()
				.control,
			RunControl::Cancelled
		);
		let remaining: i64 = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("card_effects"))
				.and_where(Expr::col("card_id").eq(Expr::value(card.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *verify)
		.await
		.unwrap();
		verify.rollback().await.unwrap();
		assert_eq!(remaining, 0);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn deferred_task_cancellation_keeps_stop_unsettled_until_card_writer_applies_it(
		#[future] database: DatabaseFixture,
	) {
		use super::super::super::{journal, stops};
		use aidash_domain::topology::journal::{AppliedTopology, Change, ParticipantBinding, Stop};
		use std::collections::{BTreeMap, BTreeSet};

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
		let authorization = crate::authorization::Authorization {
			pool: store.pool.clone(),
		};
		let token = crate::database::test_root(async |outside| {
			authorization
				.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
				.await
		})
		.await
		.unwrap()
		.token;
		let crate::authorization::identity::Actor::Subject(identity) =
			crate::database::test_root(async |outside| {
				authorization.authenticate(outside, &token).await
			})
			.await
			.unwrap()
		else {
			panic!("expected subject credential");
		};

		let card = store
			.create_thread(&scope, "alice", "Deferred task stop")
			.await
			.unwrap();
		let conductor_task = store
			.create_task(
				&scope,
				card.id,
				&crate::domain::NewTask {
					task_model: None,
					title: "conductor".into(),
					description: "conductor".into(),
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
		let conductor_run =
			crate::tenant_roots::local_run(&store, &scope, &conductor_task, &agent).await;
		let item_task = store
			.create_task(
				&scope,
				card.id,
				&crate::domain::NewTask {
					task_model: None,
					title: "item-task".into(),
					description: "item-task".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(conductor_task.id),
				},
				"alice",
				None,
			)
			.await
			.unwrap();

		let doc = aidash_domain::topology::parse(
			&json!({
				"participants": [
					{"id": "feeder", "agent": "worker@1.0.0", "why": "Submits work"},
					{"id": "reader", "agent": "worker@1.0.0", "why": "Reads item"},
					{"id": "collector", "agent": "worker@1.0.0", "why": "Collects results"}
				],
				"threads": [
					{
						"id": "intake",
						"why": "Feeder enters queue",
						"participants": ["feeder", "reader"],
						"writers": ["feeder"],
						"ask": [],
						"pass": [["feeder", "reader"]]
					},
					{
						"id": "exit",
						"why": "Reader outputs to collector",
						"participants": ["reader", "collector"],
						"writers": ["reader"],
						"ask": [],
						"pass": [["reader", "collector"]]
					}
				],
				"load_balancing": [
					{
						"queue": "pages",
						"why": "Isolate each page.",
						"members": ["reader"]
					}
				],
				"entry_points": ["feeder"],
				"exit_points": ["collector"],
				"why_entry_exit": "The feeder submits pages and the collector returns results."
			})
			.to_string(),
			&aidash_domain::topology::ALL_PARTICIPANTS,
		)
		.expect("valid topology");

		// Seed a Work Queue item with an open Item Task and NO live Runs.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let stream = journal::stream(&mut *tx, card.id).await.unwrap();
		let mut saved = super::super::super::Saved {
			document: doc.clone(),
			revision: 1,
			subnode: Some(aidash_domain::subnodes::SubnodeId(card.id)),
			stream: Some(stream),
			state: Default::default(),
			pending_stop_effects: false,
			runtime: super::super::super::teams::Runtime::default(),
		};
		let binding = ParticipantBinding {
			agent: aidash_domain::registry::EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			allowance: aidash_domain::subnodes::Allowance::default(),
			model: None,
			role_prompt: None,
			external_agent: None,
		};
		saved
			.change(
				&mut *tx,
				Change::TopologyApplied(Box::new(AppliedTopology {
					document: doc,
					conductor: conductor_run.id,
					links: BTreeMap::from([
						("feeder".into(), conductor_task.id),
						("reader".into(), conductor_task.id),
						("collector".into(), conductor_task.id),
					]),
					limits: BTreeMap::new(),
					bindings: BTreeMap::from([
						("feeder".into(), binding.clone()),
						("reader".into(), binding.clone()),
						("collector".into(), binding),
					]),
					confirmed_inputs: Default::default(),
				})),
				"apply".into(),
			)
			.await
			.unwrap();
		saved
			.change(
				&mut *tx,
				Change::ParticipantJoined {
					participant: "feeder".into(),
					task: conductor_task.id,
				},
				"join-feeder".into(),
			)
			.await
			.unwrap();
		saved
			.append(
				&mut *tx,
				Change::Enqueued {
					queue: "pages".into(),
					waiter: Some("feeder".into()),
					wave: Some("w1".into()),
					items: vec![aidash_domain::topology::QueueItemSpec {
						item_id: "p1".into(),
						instruction: "Read page 1".into(),
						inputs: vec![],
						evidence_requirements: vec![],
						completion_criteria: None,
					}],
				},
				"enqueue".into(),
				Some(conductor_task.id),
				chrono::Utc::now(),
			)
			.await
			.unwrap();
		saved
			.change(
				&mut *tx,
				Change::ItemDispatched {
					queue: "pages".into(),
					item: "p1".into(),
					task: item_task.id,
					budget_refused: false,
					thread: None,
				},
				"dispatch".into(),
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();

		// Hold `item_task` locked so `CancelItemTask` is deferred to `card_effects`.
		let mut holder = store.pool.begin(&scope).await.unwrap();
		crate::database::lock_order::query_one(
			&mut *holder,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(item_task.id)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(item_task.id)))
				.to_owned(),
		)
		.await
		.unwrap();

		let mut stop_tx = store.pool.begin(&scope).await.unwrap();
		let mut team = journal::read(&mut *stop_tx, card.id)
			.await
			.unwrap()
			.unwrap();
		team.change_in(
			&store,
			&mut *stop_tx,
			Change::Stopped {
				scope: Stop::Subnode,
				reason: "Stop team while item task is busy".into(),
			},
			"stop-1".into(),
		)
		.await
		.unwrap();
		assert!(
			!team.is_stop_settled(),
			"in-transaction stop with deferred task cancellation must stay unsettled"
		);
		stop_tx.commit().await.unwrap();

		// Domain state alone sees no live runs, yet `card_effects` still holds the cancellation:
		// `read`, `read_many`, and `stops::team_running` must all keep the stop unsettled.
		let mut check_tx = store.pool.begin(&scope).await.unwrap();
		let reloaded = journal::read(&mut *check_tx, card.id)
			.await
			.unwrap()
			.unwrap();
		assert!(reloaded.state.is_stop_settled());
		assert!(
			!reloaded.is_stop_settled(),
			"journal::read must report unsettled while CancelItemTask is queued"
		);
		let many = journal::read_many(&mut *check_tx, BTreeSet::from([card.id]))
			.await
			.unwrap();
		assert!(
			!many[&card.id].is_stop_settled(),
			"journal::read_many must report unsettled while CancelItemTask is queued"
		);
		check_tx.rollback().await.unwrap();

		let mut access = crate::apps::identity::services::access::Access::begin(&store, &identity)
			.await
			.unwrap();
		let running_before = stops::team_running(&mut access, card.id).await.unwrap();
		access.finish(Ok(())).await.unwrap();
		assert!(
			running_before,
			"stops::team_running must keep blocking Task Plan admission until CancelItemTask commits"
		);

		// Once the lock clears and the Card Writer drains `card_effects`, the task cancels and
		// stop settlement completes.
		holder.rollback().await.unwrap();
		crate::database::test_root(async |outside| {
			crate::apps::execution::repositories::settle::drain(outside, &store, &scope, card.id)
				.await
		})
		.await;

		let mut after_tx = store.pool.begin(&scope).await.unwrap();
		let task_after = goals::task(&mut *after_tx, item_task.id, false)
			.await
			.unwrap();
		assert_eq!(task_after.status, TaskStatus::Cancelled);
		let settled = journal::read(&mut *after_tx, card.id)
			.await
			.unwrap()
			.unwrap();
		assert!(settled.is_stop_settled());
		after_tx.rollback().await.unwrap();

		let mut access = crate::apps::identity::services::access::Access::begin(&store, &identity)
			.await
			.unwrap();
		let running_after = stops::team_running(&mut access, card.id).await.unwrap();
		access.finish(Ok(())).await.unwrap();
		assert!(!running_after);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn contended_settle_request_does_not_starve_ready_stop_effect(
		#[future] database: DatabaseFixture,
	) {
		use std::time::Duration;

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
			.create_thread(&scope, "alice", "Settle request vs stop effect")
			.await
			.unwrap();
		let settle_task = store
			.create_task(
				&scope,
				card.id,
				&crate::domain::NewTask {
					task_model: None,
					title: "contended-settle".into(),
					description: "contended-settle".into(),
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
		let settle_run = crate::tenant_roots::local_run(&store, &scope, &settle_task, &agent).await;
		let cancel_task = store
			.create_task(
				&scope,
				card.id,
				&crate::domain::NewTask {
					task_model: None,
					title: "free-cancel".into(),
					description: "free-cancel".into(),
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
		let cancel_run = crate::tenant_roots::local_run(&store, &scope, &cancel_task, &agent).await;

		// Seed a pending Settle Request for `settle_run` and a queued stop effect for `cancel_run`.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let completion = aidash_domain::deliverable::Completion {
			message_id: Uuid::new_v4(),
			text: "done".into(),
			report: vec![],
			verdict: None,
			outcome: None,
			outcome_reason: None,
			harness_failure: None,
			attachments: vec![],
			deliverable: aidash_domain::deliverable::Deliverable {
				drive_versions: vec![],
				outside_versions: vec![],
			},
			fold: None,
			external_agent_signal: None,
		};
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("settle_requests"))
				.columns(
					[
						"run_id",
						"tenant",
						"card_id",
						"task_id",
						"owner",
						"completion_key",
						"completion",
						"abandon",
						"tracked",
						"control_revision",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(settle_run.id),
					Expr::value("acme"),
					Expr::value(card.id),
					Expr::value(settle_task.id),
					Expr::value("alice"),
					Expr::value("settle-key-1"),
					Expr::value(serde_json::to_value(&completion).unwrap()),
					Expr::value(json!([])),
					Expr::value(false),
					Expr::value(0_i64),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();

		let mut hold_cancel = store.pool.begin(&scope).await.unwrap();
		RunInput::locked_run(&mut *hold_cancel, cancel_run.id)
			.await
			.unwrap();
		assert!(
			queue_stop(
				&mut *tx,
				&store,
				card.id,
				&[Effect::CancelRun { run: cancel_run.id }],
				false,
			)
			.await
			.unwrap()
		);
		tx.commit().await.unwrap();
		hold_cancel.rollback().await.unwrap();

		// Hold `settle_task` locked so `step` fails with 55P03 across the entire turn.
		let mut hold_settle = store.pool.begin_elsewhere(&scope).await.unwrap();
		crate::database::lock_order::query_one(
			&mut *hold_settle,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(settle_task.id)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(settle_task.id)))
				.to_owned(),
		)
		.await
		.unwrap();

		tokio::time::timeout(
			Duration::from_secs(5),
			crate::database::test_root(async |outside| {
				crate::apps::execution::repositories::settle::drain_for_test(
					outside,
					&store,
					&scope,
					card.id,
					Duration::from_secs(2),
				)
				.await
			}),
		)
		.await
		.expect("the turn must end on time");
		hold_settle.rollback().await.unwrap();

		// The ready stop effect was applied despite the persistently contended Settle Request.
		let mut check = store.pool.begin(&scope).await.unwrap();
		assert_eq!(
			RunInput::read_run(&mut *check, cancel_run.id)
				.await
				.unwrap()
				.control,
			RunControl::Cancelled
		);
		let remaining: i64 = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("card_effects"))
				.and_where(Expr::col("card_id").eq(Expr::value(card.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *check)
		.await
		.unwrap();
		check.rollback().await.unwrap();
		assert_eq!(remaining, 0);
	}
}
