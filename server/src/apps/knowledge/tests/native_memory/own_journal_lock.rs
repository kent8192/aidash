//! #1121: a Run that recalls a fact learned from its own Journal must not lock
//! its own Run row. Its Journal writes and lease renewal take that row for
//! update on other connections while the recall waits on them, so the lock
//! hung the Run. A library test, because the evidence check is crate-private.
use super::fixture::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::knowledge::repositories::{access::Lease, units};
use crate::database::native;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::context::{ContextEvent, HistoryEntry};
use aidash_domain::memory::*;
use aidash_domain::provider::progress::InferenceAttemptId;
use aidash_domain::run_state::{RecoveryState, RunState, TerminalState, encode};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

/// A Run in `thread` whose Journal holds one event at seq 1.
async fn journal_run(store: &crate::store::Store, thread: Uuid, state: RunState) -> Uuid {
	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&aidash_domain::NewTask {
				title: "Own Journal".into(),
				description: "Recall a fact learned here".into(),
				requirements: json!({}),
				goal: None,
				dependencies: vec![],
				parent_id: None,
				task_model: None,
			},
			"deployment_administrator",
			None,
		)
		.await
		.unwrap();
	let run = Uuid::now_v7();
	let pending = encode(&state, &RecoveryState::default()).unwrap();
	let event = json!({"source": "own journal fixture"});
	let digest = aidash_domain::registry::rules::digest(&event);
	let home =
		aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme").to_string();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns(
					[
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
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(task.id))
						.expr(Expr::value(thread))
						.expr(Expr::value(home))
						.expr(Expr::value(node))
						.expr(Expr::value("a"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value(state.phase().as_str()))
						.expr(Expr::value(pending))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("acme"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("run_context_events"))
			.columns(["run_id", "seq", "origin", "event", "digest", "tenant"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(Expr::value(1_i64))
					.expr(Expr::value("appended"))
					.expr(Expr::value(event))
					.expr(Expr::value(digest))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run
}

/// Open the leased Run's Stint, as worker entry does: an inference attempt
/// needs exactly one owner (execution/0155).
async fn open_stint(store: &crate::store::Store, run: Uuid, worker: Uuid) {
	let execution = Query::select()
		.expr(Expr::value(Uuid::new_v4()))
		.columns(["tenant", "id", "agent_id", "agent_version", "node"].map(Alias::new))
		.expr(Expr::current_timestamp())
		.column(Alias::new("lease_owner"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
		.to_owned();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("stints"))
			.columns(
				[
					"id",
					"tenant",
					"run_id",
					"agent_id",
					"agent_version",
					"node",
					"started_at",
					"lease_owner",
				]
				.map(Alias::new),
			)
			.from_subquery(execution)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn try_lock_run(
	tx: &mut native::Transaction,
	run: Uuid,
	mode: aidash_server::database::lock_order::LockMode,
) -> crate::Result<Option<Uuid>> {
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)));
	aidash_server::database::lock_order::scalar_optional(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
		mode,
		Some(aidash_server::database::lock_order::NonBlocking::Nowait),
		query,
	)
	.await
}

/// The reading Run's own row stays unlocked. Another Run's row is kept from
/// removal (`FOR UPDATE` waits) but its ordinary updates (`FOR NO KEY UPDATE`,
/// as lease renewal and step saves take) do not wait.
#[rstest]
#[case::own_run_update(true, aidash_server::database::lock_order::LockMode::Update, false)]
#[case::own_run_no_key_update(
	true,
	aidash_server::database::lock_order::LockMode::NoKeyUpdate,
	false
)]
#[case::another_run_update(false, aidash_server::database::lock_order::LockMode::Update, true)]
#[case::another_run_no_key_update(
	false,
	aidash_server::database::lock_order::LockMode::NoKeyUpdate,
	false
)]
#[tokio::test]
async fn journal_evidence_check_never_blocks_the_runs_own_updates(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] own: bool,
	#[case] mode: aidash_server::database::lock_order::LockMode,
	#[case] locked: bool,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let run = journal_run(&store, thread, RunState::Completed(TerminalState {})).await;
	let proof = Evidence::JournalRange {
		run_id: run,
		from_seq: 1,
		through_seq: 1,
	};
	let reader = if own { run } else { Uuid::now_v7() };
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
			// Act: check the evidence and keep the transaction open, as a recall does.
			units::current_for_run(
				lease,
				thread,
				std::slice::from_ref(&proof),
				64,
				Some(reader),
			)
			.await
			.unwrap();
			let mut other = store.pool.begin(&TEST_FIXTURE).await.unwrap();
			let update = try_lock_run(&mut other, run, mode).await;

			// Assert
			if locked {
				let error = update.expect_err("a key-share reader holds the Run row");
				assert!(error.has_database_code("55P03"), "{error:?}");
			} else {
				assert_eq!(update.unwrap(), Some(run));
			}
			other.rollback().await.unwrap();
			Ok(())
		})
		.await
		.unwrap();
	}))
	.await;
}

#[rstest]
#[tokio::test]
async fn background_journal_evidence_allows_worker_journal_inference_and_save_writes(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	// Arrange: lease an active Run and give its worker an event to journal.
	let database = database.await;
	let (mut store, _, thread) = setup(&database, bounds).await;
	let run_id = journal_run(&store, thread, RunState::default()).await;
	let worker = Uuid::new_v4();
	let mut run = store.lease_run(worker, 120).await.unwrap().unwrap();
	assert_eq!(run.id, run_id);
	open_stint(&store, run_id, worker).await;
	run.context.journal.head = 1;
	let event = ContextEvent::ModelMediaObservation {
		text: "new observation".into(),
		through_seq: None,
		truncated: false,
	};
	run.context.push(event.clone());

	let options: sqlx::postgres::PgConnectOptions = database.url.parse().unwrap();
	store.pool = sqlx::postgres::PgPoolOptions::new()
		.max_connections(2)
		.connect_with(options.options([("lock_timeout", "1s")]))
		.await
		.unwrap()
		.into();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
			let proof = Evidence::JournalRange {
				run_id,
				from_seq: 1,
				through_seq: 1,
			};
			// A background evidence check has no reading Run and keeps KEY SHARE.
			units::current_for_run(lease, thread, &[proof], 64, None)
				.await
				.unwrap();
			let mut probe = store.pool.begin(&TEST_FIXTURE).await.unwrap();
			let blocked = try_lock_run(
				&mut probe,
				run_id,
				aidash_server::database::lock_order::LockMode::Update,
			)
			.await
			.expect_err("the evidence check still holds a row lock");
			assert!(blocked.has_database_code("55P03"), "{blocked:?}");
			probe.rollback().await.unwrap();

			// Act: both writes must commit while the evidence transaction is open.
			store
				.journal_context(&TEST_FIXTURE, &run, worker)
				.await
				.expect("journal append must coexist with the evidence check");
			store
				.start_inference(&TEST_FIXTURE, run_id, worker, InferenceAttemptId::new())
				.await
				.expect("inference start must coexist with the evidence check");
			// An accepted response takes the Run row lock that message admission
			// shares; it must not wait on the evidence check's KEY SHARE either.
			store
				.save_run(
					&TEST_FIXTURE,
					&run,
					worker,
					aidash_domain::run_state::RunEventKind::ModelCompleted,
				)
				.await
				.expect("an accepted response save must coexist with the evidence check");
			Ok(())
		})
		.await
		.unwrap();
	}))
	.await;

	// Assert: the fenced Journal append committed the new event.
	let entries = store
		.context_journal(&TEST_FIXTURE, run_id, 2, 2)
		.await
		.unwrap();
	assert_eq!(entries, vec![HistoryEntry::new(2, event)]);
}
