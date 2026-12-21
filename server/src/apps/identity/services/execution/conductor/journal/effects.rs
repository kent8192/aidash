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

/// The journal decision has already excluded ended and orphaned work. Reserve
/// its remaining Tasks in order, then their Runs and any explicit control
/// targets, before issuing a single state transition or cancellation.
async fn reserve_effects(tx: &mut dyn TransactionExecutor, effects: &[Effect]) -> Result<()> {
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
	if !tasks.is_empty() {
		let active = finalization::active(
			tx,
			Expr::col("id").is_in(tasks.into_iter().map(Expr::value)),
		)
		.await?;
		for task in active {
			finalization::run_inboxes(tx, task.id).await?;
		}
	}
	for run in runs {
		let current = RunInput::queue_receiver(tx, run).await?;
		if !current.metadata().phase.is_terminal() && current.control != RunControl::Cancelled {
			subnodes::lock_for_end(tx, run).await?;
		}
	}
	Ok(())
}

pub(crate) async fn apply_effects(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	effects: &[Effect],
) -> Result<()> {
	reserve_effects(tx, effects).await?;
	for effect in effects {
		match effect {
			Effect::CancelItemTask { task } | Effect::CancelParticipantTask { task } => {
				transition_terminal(tx, store, *task, TaskStatus::Cancelled).await?;
			}
			Effect::FailItemTask { task } => {
				transition_terminal(tx, store, *task, TaskStatus::Failed).await?;
			}
			Effect::CancelRun { run } => {
				let current = RunInput::queue_receiver(tx, *run).await?;
				if !current.metadata().phase.is_terminal()
					&& current.control != RunControl::Cancelled
				{
					store
						.control_in_executor(tx, *run, RunControlAction::Cancel)
						.await?;
				}
			}
			Effect::RequestNodeStop { task } => {
				close_open_node_task(tx, store, *task).await?;
			}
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
}
