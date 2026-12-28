//! Setup used only by the repository tests.
use crate::apps::execution::test_database::DatabaseFixture;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{memory::Bank, registry::EntityRef};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::{registry::Registry, store::Store};
use serde_json::json;
use uuid::Uuid;

#[path = "shared.rs"]
mod shared;
pub(super) use shared::{administrator, agent, reference, register, setup_endpoint};

pub(super) async fn setup(database: &DatabaseFixture) -> (Store, Registry, Uuid) {
	setup_endpoint(
		database,
		"http://127.0.0.1:9/v1",
		"deployment_administrator",
	)
	.await
}

/// The built-in memory provider every Agent uses (ADR 0126); Tenants no
/// longer register their own memory, reranker or tokenizer definitions.
pub(super) fn builtin_memory() -> EntityRef {
	use aidash_domain::registry::bindings::memory_defaults;
	EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	}
}

/// A completed Run of Agent "a" in the bank's Thread, bound to its
/// participant when the bank has one, which recorded nothing yet.
pub(super) async fn completed_run(store: &Store, bank: &Bank) -> Uuid {
	let thread = bank.thread;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Learned facts".into(),
				description: "The Run whose Journal the facts cite".into(),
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
	let run = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let columns = [
		"id",
		"task_id",
		"thread_id",
		"home_node",
		"node",
		"agent_id",
		"agent_version",
		"phase",
		"pending",
		"revision",
		"tenant",
	];
	let mut row = Query::select();
	for value in [
		Expr::value(run),
		Expr::value(task.id),
		Expr::value(thread),
		Expr::value(
			aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
				.to_string(),
		),
		Expr::value(aidash_domain::nodes::NodeName::derived("acme").to_string()),
		Expr::value("a"),
		Expr::value("1.0.0"),
		Expr::value("COMPLETED"),
		Expr::value(pending),
		Expr::value(1_i64),
		Expr::value("acme"),
	] {
		row.expr(value);
	}
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert.columns(columns.map(Alias::new)).from_subquery(row);
		},
	)
	.await
	.unwrap();
	if let Some(participant) = bank.participant {
		let mut binding = Query::select();
		for value in [
			Expr::value(run),
			Expr::value(participant),
			Expr::value(1_i64),
			Expr::value(builtin_memory().id),
			Expr::value(builtin_memory().version),
			Expr::value("acme"),
		] {
			binding.expr(value);
		}
		aidash_server::database::native::query(
			&Query::insert()
				.into_table(Alias::new("memory_run_bindings"))
				.columns(
					[
						"run_id",
						"participant_id",
						"participant_revision",
						"provider_id",
						"provider_version",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(binding)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	run
}
