//! Pass admission and Task failure must survive a full Journal reload.
use super::super::journal;
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, DatabaseFuture, database};
use crate::apps::identity::services::interaction::StartPlaybooks;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	NewTask,
	nodes::DeploymentId,
	topology::{self, journal::AppliedTopology},
};

// The nested dispatch and settlement futures exceed the default test stack in debug builds.
pub(crate) fn run_settlement_test<F: std::future::Future<Output = ()> + 'static>(
	database: DatabaseFuture,
	test: impl FnOnce(DatabaseFixture) -> F + Send + 'static,
) {
	std::thread::Builder::new()
		.stack_size(64 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move { test(database.await).await })
		})
		.unwrap()
		.join()
		.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// Run `test` with a tokio runtime whose workers have the debug stack of the
/// server and the worker. Setup may use the larger stack of the calling thread;
/// only what the test spawns is held to the worker's.
fn run_worker_stack_test<F: std::future::Future<Output = ()> + 'static>(
	database: DatabaseFuture,
	test: impl FnOnce(DatabaseFixture) -> F + Send + 'static,
) {
	std::thread::Builder::new()
		.stack_size(64 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(2)
				.thread_stack_size(crate::bootstrap::management::DEBUG_WORKER_STACK_BYTES)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move { test(database.await).await })
		})
		.unwrap()
		.join()
		.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

#[test]
fn work_queue_evaluation_and_settlement_futures_stay_bounded() {
	// An early sign that a phase lost its box (#2127). The stack in use is
	// covered by `the_evaluator_settles_an_item_on_the_worker_stack`.
	const MAX_FUTURE_BYTES: usize = 64 * 1024;
	fn assert_future_size<'a, Fut: std::future::Future>(
		name: &str,
		_: impl FnOnce(
			&'a mut aidash_application::OutsideTx,
			&'a Federation,
			&'a TenancyScope,
			&'a str,
		) -> Fut,
	) {
		let bytes = std::mem::size_of::<Fut>();
		assert!(
			bytes <= MAX_FUTURE_BYTES,
			"{name} future is {bytes} bytes (limit {MAX_FUTURE_BYTES} bytes); box inner phases"
		);
	}

	assert_future_size("work_queues::evaluation_pass", |_, f, _, _| {
		evaluation_pass(f)
	});
	assert_future_size("work_queues::evaluate_card", |outside, f, _, tenant| {
		evaluate_card(outside, f, tenant, Uuid::nil(), Utc::now())
	});
	assert_future_size("work_queues::card_pass", |outside, f, scope, _| {
		card_pass(outside, f, scope, Uuid::nil(), Uuid::nil(), None)
	});
	assert_future_size("judge::settle_ready_items", |outside, f, scope, _| {
		judge::settle_ready_items(outside, f, scope, Uuid::nil(), false)
	});
	assert_future_size("judge::drive_settlement", |outside, f, scope, _| {
		judge::drive_settlement(outside, f, scope, Uuid::nil(), false, None)
	});
}

pub(crate) async fn queue_card(
	database: &DatabaseFixture,
	entries: &[&str],
) -> (Store, TenancyScope, Uuid) {
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let card = store
		.create_thread(&scope, "alice", "Queue pass")
		.await
		.unwrap();
	let participants = ["feeder", "collector"]
		.into_iter()
		.chain(entries.iter().copied())
		.map(|id| json!({"id":id,"agent":"worker@1.0.0","why":"Handle work"}))
		.collect::<Vec<_>>();
	let threads = entries
		.iter()
		.flat_map(|&entry| [("feeder", entry), (entry, "collector")])
		.map(|(from, to)| {
			json!({
				"id":format!("{from}-{to}"), "participants":[from,to],"writers":[from,to],
				"pass":[[from,to]],"ask":[],"why":"Forward work"
			})
		})
		.collect::<Vec<_>>();
	let doc = topology::parse(&json!({
		"participants":participants, "threads":threads,
		"entry_points":["feeder"],"exit_points":["collector"],"why_entry_exit":"Collect the result",
		"load_balancing":[{"queue":"pages","members":entries,"completion_criteria":"Read","why":"Read pages"}]
	}).to_string(),&topology::ALL_PARTICIPANTS).unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let mut state = Saved {
		document: doc.clone(),
		revision: 1,
		subnode: None,
		stream: Some(journal::stream(&mut *tx, card.id).await.unwrap()),
		state: Default::default(),
		pending_stop_effects: false,
		runtime: teams::Runtime::default(),
	};
	state
		.change(
			&mut *tx,
			JournalChange::TopologyApplied(Box::new(AppliedTopology {
				document: doc,
				conductor: Uuid::new_v4(),
				links: Default::default(),
				bindings: Default::default(),
				limits: Default::default(),
				confirmed_inputs: Default::default(),
			})),
			"apply".into(),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	(store, scope, card.id)
}

/// One queued item whose own Task is `task`, on the queue of `card`. The
/// team's Conductor has ended, so nothing waits for its notices; its Run is
/// recorded on `task`.
pub(crate) async fn dispatched_item(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	task: Uuid,
) -> String {
	let item = pass(store, scope, card, false, Uuid::new_v4()).await;
	let mut tx = store.pool.begin(scope).await.unwrap();
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", task)
		.await
		.unwrap();
	let mut state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	state
		.change_in(
			store,
			&mut *tx,
			JournalChange::ItemDispatched {
				queue: "pages".into(),
				item: item.clone(),
				task,
				investigate: false,
				budget_refused: false,
				thread: None,
			},
			"dispatch".into(),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let ended = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	sqlx::query(
		"INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, phase, pending, revision)
		 SELECT $1, 'acme', tasks.id, threads.id, threads.node, 'aidash://journal', 'fixture', '1.0.0', 'COMPLETED', $3, 1
		 FROM tasks JOIN threads ON threads.id = tasks.thread_id WHERE tasks.id = $2",
	)
	.bind(state.runtime.conductor.unwrap())
	.bind(task)
	.bind(ended)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	item
}

pub(crate) async fn item_status(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	item: &str,
) -> QueueItemStatus {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	state.state.queues["pages"].state.items[item].status
}

async fn pass(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	carried: bool,
	source: Uuid,
) -> String {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let mut state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	state
		.runtime
		.work
		.handoff(&state.document, "Start batch")
		.unwrap();
	let pass = state
		.runtime
		.work
		.pass(&state.document, "feeder", "Fan out to entries", None, 4)
		.unwrap();
	let initial = carried.then(|| std::mem::take(&mut state.runtime.work));
	let touched = enqueue_pass_notices(
		store,
		&mut tx,
		&mut state,
		&pass.notices,
		source,
		initial.as_ref(),
		Some(ItemSourceLink {
			from_queue: carried.then(|| "upstream".into()),
			from_item_id: carried.then(|| "first".into()),
			member: Some("feeder".into()),
			is_back: false,
		}),
		&[],
	)
	.await
	.unwrap();
	assert_eq!(touched, ["pages"]);
	let q = &state.state.queues["pages"];
	assert_eq!(q.state.items.len(), 1);
	let item = q.state.items.keys().next().unwrap().clone();
	assert!(q.executions.contains_key(&item));
	state.persist_in(&mut *tx, card).await.unwrap();
	tx.commit().await.unwrap();
	item
}

#[rstest::rstest]
#[case::single(&["reader"], false)]
#[case::multiple(&["reader","planner"], false)]
#[case::carried(&["reader","planner"], true)]
fn pass_reloads_one_execution_with_all_entries(
	#[case] entries: &'static [&'static str],
	#[case] carried: bool,
	database: DatabaseFuture,
) {
	run_settlement_test(database, move |database| {
		reload_pass(database, entries, carried)
	});
}

async fn reload_pass(database: DatabaseFixture, entries: &[&str], carried: bool) {
	let (store, scope, card) = queue_card(&database, entries).await;
	let source = Uuid::new_v4();
	let item = pass(&store, &scope, card, carried, source).await;
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	let q = &state.runtime.queues["pages"];
	let expected = entries
		.iter()
		.map(|id| id.to_string())
		.collect::<BTreeSet<_>>();
	assert_eq!(q.state.items.len(), 1);
	assert_eq!(q.executions.len(), 1);
	let row = &q.state.items[&item];
	assert_eq!(row.entries, expected);
	assert_eq!(row.source_task_id, Some(source));
	assert_eq!(q.wave_waiters[&row.wave], None);
	let exec = &q.executions[&item];
	assert_eq!(exec.entries, expected);
	assert_eq!(
		exec.source_link.as_ref().unwrap().member.as_deref(),
		Some("feeder")
	);
	// The history names each entry that received the Pass on its own line.
	assert!(exec.history.iter().all(|event| event.operation == "pass"));
	assert_eq!(
		exec.history
			.iter()
			.map(|event| event.to.clone().unwrap())
			.collect::<Vec<_>>(),
		expected.into_iter().collect::<Vec<_>>()
	);
	assert_eq!(exec.initial_work.is_some(), carried);
	for entry in entries {
		assert_eq!(state.runtime.work.holds_item(entry, &item), !carried);
		if let Some(work) = &exec.initial_work {
			assert!(work.held_by(entry));
		}
	}
}

#[rstest::rstest]
fn failed_item_task_on_the_card_requires_a_fresh_attempt(database: DatabaseFuture) {
	run_settlement_test(database, retry_failed_item);
}

async fn retry_failed_item(database: DatabaseFixture) {
	let (store, scope, card) = queue_card(&database, &["reader"]).await;
	let item = pass(&store, &scope, card, false, Uuid::new_v4()).await;
	let task = store
		.create_task(
			&scope,
			card,
			&NewTask {
				title: "Read".into(),
				description: "Read page".into(),
				goal: None,
				task_model: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	// Every Card is conducted, which decides how a Task write locks its Thread.
	crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(card)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("conducted"), true)
				.and_where(Expr::col("id").eq(Expr::value(card)));
		},
	)
	.await
	.unwrap();
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", task.id)
		.await
		.unwrap();
	let mut state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	let dispatch = |task| JournalChange::ItemDispatched {
		queue: "pages".into(),
		item: item.clone(),
		task,
		investigate: false,
		budget_refused: false,
		thread: None,
	};
	state
		.change_in(&store, &mut *tx, dispatch(task.id), "first".into())
		.await
		.unwrap();
	tx.commit().await.unwrap();
	// The item's Task ends after its dispatch committed, in a transaction of its own.
	let mut tx = store.pool.begin(&scope).await.unwrap();
	store
		.transition_in(
			&mut tx,
			task.id,
			task.revision,
			"alice",
			TaskStatus::Failed,
			&crate::apps::execution::repositories::settlement::terminal::Ending::default(),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let mut tx = store.pool.begin(&scope).await.unwrap();
	let mut state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	assert!(
		state
			.state
			.current_attempt("pages", &item)
			.unwrap()
			.item_task_ended
	);
	assert_eq!(
		state.state.queues["pages"].state.items[&item].status,
		QueueItemStatus::Pending
	);
	assert!(state.runtime.work.holds_item("reader", &item));
	let (event, _) = state
		.append_in(
			&store,
			&mut *tx,
			JournalChange::Readmitted {
				queue: "pages".into(),
				item: item.clone(),
				task: task.id,
				attempt: 1,
			},
			"readmit".into(),
			None,
			Utc::now(),
		)
		.await
		.unwrap();
	assert!(matches!(
		event.change,
		JournalChange::Refused(JournalRefusal::Ended)
	));
	let replacement = Uuid::new_v4();
	state
		.change_in(&store, &mut *tx, dispatch(replacement), "next".into())
		.await
		.unwrap();
	let attempt = state.state.current_attempt("pages", &item).unwrap();
	assert_eq!((attempt.item_task, attempt.attempt), (replacement, 2));
	assert_ne!(
		item_task_key("k", "pages", &item, 1, 0, None),
		item_task_key("k", "pages", &item, 2, 0, None)
	);
}

#[rstest::rstest]
fn two_items_and_the_card_settle_apart_under_one_conductor_run(database: DatabaseFuture) {
	run_settlement_test(database, settle_items_under_one_run);
}

/// The Conductor's Run ends its items' Tasks and works on. Each item has an
/// attempt of its own, and the Run's open call belongs to the Run's own end.
async fn settle_items_under_one_run(database: DatabaseFixture) {
	use crate::apps::{
		execution::repositories::settlement::{
			latest_for_task_in,
			terminal::{Ending, attempt_in, end_task_in, settle_folded_item_in},
		},
		workspaces::repositories::{goals, topology::test_fixtures::FixtureEnv},
	};
	use aidash_domain::settlement::{AttemptId, QueueItemDisposition, SettlementOutcome};
	use reinhardt::query::UpdateStatement;

	fn ends(task: Uuid) -> UpdateStatement {
		// The settlement names the table and locks the row (ADR 0256).
		let mut update = Query::update();
		update
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.and_where(Expr::col("id").eq(Expr::value(task)));
		update
	}

	async fn end(
		tx: &mut crate::database::native::Transaction,
		task: Uuid,
		run: Uuid,
		status: TaskStatus,
	) -> aidash_domain::settlement::SettlementRecord {
		let locked = goals::locked_task(tx.as_mut(), task).await.unwrap();
		let attempt = attempt_in(tx.as_mut(), &locked, Some(run)).await.unwrap();
		end_task_in(
			tx.as_mut(),
			&locked,
			attempt,
			status,
			&Ending::default(),
			&mut ends(task),
		)
		.await
		.unwrap()
		.unwrap();
		latest_for_task_in(tx.as_mut(), task)
			.await
			.unwrap()
			.unwrap()
	}

	let env = FixtureEnv::new(&database, "queue-attempts").await;
	let mut tx = env.begin().await;
	let (card, run) = env.seed_conducted_card(&mut tx, "Queue attempts").await;
	let document = json!({
		"participants":[
			{"id":"feeder","agent":"worker@1.0.0","why":"Hand out work"},
			{"id":"reader","agent":"worker@1.0.0","why":"Read pages"},
			{"id":"collector","agent":"worker@1.0.0","why":"Collect pages"}
		],
		"threads":[
			{"id":"feed","participants":["feeder","reader"],"writers":["feeder","reader"],"pass":[["feeder","reader"]],"ask":[],"why":"Forward work"},
			{"id":"collect","participants":["reader","collector"],"writers":["reader","collector"],"pass":[["reader","collector"]],"ask":[],"why":"Forward pages"}
		],
		"entry_points":["feeder"],"exit_points":["collector"],"why_entry_exit":"Collect the result",
		"load_balancing":[{"queue":"pages","members":["reader"],"completion_criteria":"Read","why":"Read pages"}]
	});
	env.seed_saved_topology(&mut tx, card, run.id, &document, None)
		.await;
	native::query("INSERT INTO invocations (idempotency_key, run_id, tool, input, status, replay_safe, tenant) VALUES ($1, $2, 'workspace_write', '{}', 'STARTED', false, $3)")
		.bind(format!("{}:write", run.id))
		.bind(run.id)
		.bind(env.tenant.as_str())
		.execute(&mut *tx)
		.await
		.unwrap();
	let mut items = Vec::new();
	for item in ["p1", "p2"] {
		let task = env
			.store
			.create_task_in(
				&mut tx,
				card,
				&NewTask {
					title: item.into(),
					description: "Read page".into(),
					goal: None,
					task_model: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(run.task_id),
				},
				"alice",
				None,
			)
			.await
			.unwrap();
		work_queue_signals::mark_work_queue_item(&mut tx, &env.tenant, task.id)
			.await
			.unwrap();
		items.push((item, task.id));
	}
	let mut state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	let feeder = Uuid::new_v4();
	let mut changes = vec![
		(
			None,
			JournalChange::ParticipantJoined {
				participant: "feeder".into(),
				task: feeder,
			},
		),
		// A member enqueues under its own Task.
		(
			Some(feeder),
			JournalChange::Enqueued {
				queue: "pages".into(),
				waiter: Some("feeder".into()),
				wave: Some("w1".into()),
				items: items
					.iter()
					.map(|(item, _)| QueueItemSpec {
						item_id: (*item).into(),
						instruction: "Read page".into(),
						inputs: vec![],
						completion_criteria: None,
						evidence_requirements: vec![],
					})
					.collect(),
			},
		),
	];
	changes.extend(items.iter().map(|(item, task)| {
		(
			None,
			JournalChange::ItemDispatched {
				queue: "pages".into(),
				item: (*item).into(),
				task: *task,
				investigate: false,
				budget_refused: false,
				thread: None,
			},
		)
	}));
	for (index, (sender, change)) in changes.into_iter().enumerate() {
		let (event, _) = state
			.append_in(
				&env.store,
				&mut *tx,
				change,
				format!("seed-{index}"),
				sender,
				Utc::now(),
			)
			.await
			.unwrap();
		assert!(
			!matches!(event.change, JournalChange::Refused(_)),
			"{:?}",
			event.change
		);
	}

	// An item whose Task still has a Fold to come completes unsettled, and is
	// settled once, by what ends that Fold (ADR 0255 Section 3c).
	tx.savepoint("folding").await.unwrap();
	let folding = items[0].1;
	let locked = goals::locked_task(tx.as_mut(), folding).await.unwrap();
	let attempt = attempt_in(tx.as_mut(), &locked, Some(run.id))
		.await
		.unwrap();
	let completed = end_task_in(
		tx.as_mut(),
		&locked,
		attempt,
		TaskStatus::Completed,
		&Ending {
			awaits_fold: true,
			..Ending::default()
		},
		&mut ends(folding),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(completed.status, TaskStatus::Completed);
	let settlement = latest_for_task_in(tx.as_mut(), folding).await.unwrap();
	assert_eq!(settlement, None);
	settle_folded_item_in(tx.as_mut(), &completed, &Ending::default())
		.await
		.unwrap();
	let settlement = latest_for_task_in(tx.as_mut(), folding).await.unwrap();
	assert!(
		matches!(
			settlement.as_ref().unwrap().outcome(),
			SettlementOutcome::QueueItemAttempt {
				disposition: QueueItemDisposition::Completed { .. },
				..
			}
		),
		"{settlement:?}"
	);
	let mut conflict = Ending::default();
	conflict.evidence.fold_conflict = true;
	settle_folded_item_in(tx.as_mut(), &completed, &conflict)
		.await
		.unwrap();
	assert_eq!(
		latest_for_task_in(tx.as_mut(), folding).await.unwrap(),
		settlement
	);
	tx.rollback_to_savepoint("folding").await.unwrap();

	for ((item, task), status) in items
		.iter()
		.zip([TaskStatus::Completed, TaskStatus::Failed])
	{
		let settled = end(&mut tx, *task, run.id, status).await;
		let SettlementOutcome::QueueItemAttempt {
			queue,
			item_id,
			attempt_id,
			disposition,
		} = settled.outcome()
		else {
			panic!("{settled:?}");
		};
		assert_eq!((queue.as_str(), item_id.as_str()), ("pages", *item));
		assert_eq!(*attempt_id, AttemptId::for_queue_item(*task));
		assert_eq!(
			matches!(disposition, QueueItemDisposition::Completed { .. }),
			status == TaskStatus::Completed
		);
		assert!(settled.unrecorded_calls().is_empty());
		let open: String = native::query_scalar("SELECT status FROM invocations WHERE run_id = $1")
			.bind(run.id)
			.scalar_one(&mut *tx)
			.await
			.unwrap();
		assert_eq!(open, "STARTED", "the Conductor is still in its call");
	}

	let settled = end(&mut tx, run.task_id, run.id, TaskStatus::Failed).await;
	assert_eq!(
		settled.outcome().attempt_id(),
		Some(AttemptId::for_run(run.id, 0))
	);
	assert_eq!(settled.unrecorded_calls().len(), 1);
	tx.commit().await.unwrap();
}

#[test]
fn retry_replays_inputs_without_reusing_a_previous_attempts_output() {
	let mut progress = ItemExecutionProgress::from_execution(&ItemExecution::new(
		"page",
		BTreeSet::from(["reader".into()]),
	));
	let source = Uuid::new_v4();
	progress.delivered_files.insert(
		"reader".into(),
		vec![topology::work_queue::execution::Exchange {
			source,
			thread: Uuid::new_v4(),
			publisher: Uuid::new_v4(),
			sender: "feeder".into(),
			request_id: None,
			files: 0,
		}],
	);
	progress
		.participant_outputs
		.insert("reader".into(), "stale".into());
	progress.pending_notices.push(PendingItemNotice {
		recipient: Some("reader".into()),
		messages: vec![aidash_domain::agent_result::NoticeText::agent("corrected")],
		pieces: Vec::new(),
	});
	reset_attempt_progress(&mut progress, true);
	assert!(progress.participant_outputs.is_empty());
	assert!(progress.delivered_files.is_empty());
	assert_eq!(progress.files["reader"][0].source, source);
	assert_eq!(
		progress.pending_notices[0].messages,
		[aidash_domain::agent_result::NoticeText::agent("corrected")]
	);
	reset_attempt_progress(&mut progress, false);
	assert!(progress.pending_notices.is_empty());
	assert_eq!(progress.files["reader"].len(), 1);
}

#[test]
fn a_migrated_seat_keeps_its_open_ask_and_gets_its_files_again() {
	let ask = |asker: &str| topology::work_queue::execution::OpenRequest {
		request_id: format!("ask-{asker}"),
		asker: asker.into(),
		asker_task: Uuid::from_u128(1),
		target: "reviewer".into(),
		thread: "review".into(),
		kind: topology::work_queue::execution::OpenRequestKind::Internal,
		child_task_id: None,
		files: None,
	};
	let mut progress = ItemExecutionProgress::from_execution(&ItemExecution::new(
		"page",
		BTreeSet::from(["reader".into()]),
	));
	progress.open_requests = vec![ask("reader"), ask("checker")];
	let source = Uuid::new_v4();
	progress.delivered_files.insert(
		"reader".into(),
		vec![topology::work_queue::execution::Exchange {
			source,
			thread: Uuid::new_v4(),
			publisher: Uuid::new_v4(),
			sender: "feeder".into(),
			request_id: None,
			files: 0,
		}],
	);
	// Another seat finished before the move and starts no Run.
	let read = progress.delivered_files["reader"].clone();
	progress.delivered_files.insert("done".into(), read.clone());
	rebind_carried_seat(&mut progress, "reader", Uuid::from_u128(2));
	assert_eq!(progress.files["reader"][0].source, source);
	// Its files stay delivered: queued again, nobody would ever read them and
	// the queue could not settle.
	assert_eq!(progress.files.len(), 1);
	assert_eq!(progress.delivered_files.len(), 1);
	assert_eq!(progress.delivered_files["done"][0].source, read[0].source);
	// Only the seat that bound again takes its Ask along.
	assert_eq!(progress.open_requests[0].asker_task, Uuid::from_u128(2));
	assert_eq!(progress.open_requests[1].asker_task, Uuid::from_u128(1));
}

#[rstest::rstest]
fn dispatch_pending_for_thread_and_settlement_reject_open_transaction(database: DatabaseFuture) {
	run_settlement_test(database, reject_open_transaction);
}

async fn reject_open_transaction(database: DatabaseFixture) {
	use futures_util::FutureExt as _;
	use std::panic::AssertUnwindSafe;

	let (store, scope, card) = queue_card(&database, &["reader"]).await;
	let f = database.federation(store.clone());

	let tx = store.pool.begin(&scope).await.unwrap();
	let open = crate::database::provider_io::open();
	assert!(open >= 1, "expected an open transaction, got {open}");

	let dispatch_err = AssertUnwindSafe(crate::database::run_owner(crate::database::run_root(
		async |outside| dispatch_pending_for_thread(outside, &f, &scope, card).await,
	)))
	.catch_unwind()
	.await
	.expect_err("dispatch_pending_for_thread must panic when a transaction is open (ADR 0224)");
	let dispatch_msg = dispatch_err
		.downcast_ref::<String>()
		.map(String::as_str)
		.or_else(|| dispatch_err.downcast_ref::<&str>().copied())
		.unwrap_or_default();
	assert!(
		dispatch_msg.contains("ADR 0224"),
		"unexpected panic message: {dispatch_msg}"
	);

	let settle_err = AssertUnwindSafe(crate::database::run_owner(crate::database::run_root(
		async |outside| {
			Box::pin(judge::drive_settlement(
				outside, &f, &scope, card, false, None,
			))
			.await
		},
	)))
	.catch_unwind()
	.await
	.expect_err("drive_settlement must panic when a transaction is open (ADR 0224)");
	let settle_msg = settle_err
		.downcast_ref::<String>()
		.map(String::as_str)
		.or_else(|| settle_err.downcast_ref::<&str>().copied())
		.unwrap_or_default();
	assert!(
		settle_msg.contains("ADR 0224"),
		"unexpected panic message: {settle_msg}"
	);

	tx.commit().await.unwrap();
	assert_eq!(crate::database::provider_io::open(), 0);
	crate::database::run_owner(crate::database::run_root(async |outside| {
		dispatch_pending_for_thread(outside, &f, &scope, card).await
	}))
	.await
	.unwrap();
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Box::pin(judge::drive_settlement(
			outside, &f, &scope, card, false, None,
		))
		.await
	}))
	.await
	.unwrap();
}

#[rstest::rstest]
fn conduct_and_home_complete_dispatch_outside_transaction(database: DatabaseFuture) {
	run_worker_stack_test(database, |database| exercise_queue(database, false));
}

/// #2127: judging and settling the first ready item overflowed the stack of the
/// server and the worker. The pass runs as it does there, on a runtime worker.
#[rstest::rstest]
fn the_evaluator_settles_an_item_on_the_worker_stack(database: DatabaseFuture) {
	run_worker_stack_test(database, |database| exercise_queue(database, true));
}

async fn exercise_queue(database: DatabaseFixture, settle_via_evaluator: bool) {
	use crate::apps::identity::services::interaction;
	use reinhardt::test::{fixtures::server::test_server_guard, stub::StubRouter};

	database.tenant("acme").await;
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	let mut profile = (*store.capabilities.0).clone();
	profile.admission = true;
	profile.storage = database.recovery_directory.path().join("queue");
	store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
	let f = database.federation(store.clone());
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let (calls, mut requests) = tokio::sync::mpsc::channel(1);
	let router = StubRouter::new()
		.post("/v1/chat/completions", move |request: reinhardt::Request| {
			let body = request.json::<Value>().unwrap();
			let calls = calls.clone();
			async move {
				let (release, wait) = tokio::sync::oneshot::channel::<()>();
				calls.send((body, release)).await.unwrap();
				wait.await.unwrap();
				let verdict = json!({"verdict":"met","reason":"Page verified"});
				Ok(reinhardt::Response::ok().with_json(&json!({
					"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":verdict.to_string()}}],
					"usage":{"prompt_tokens":4,"completion_tokens":3}
				})).unwrap())
			}
		})
		.into_server_router();
	let server = test_server_guard(router).await;
	let endpoint = format!("{}/v1", server.url);
	store.keyless.permit_origin_of(&endpoint).unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = |kind: &str, id: &str, config: Value| {
		serde_json::from_value(json!({
			"kind":kind,"id":id,"version":"1.0.0","name":{"en":id},
			"description":{"en":"Queue regression"},"config":config
		}))
		.unwrap()
	};
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&tenant,
				entry(
					"model",
					"model",
					json!({
						"provider":"openai_compatible","model_id":"fixture","endpoint":endpoint,
						"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}
					}),
				),
			)
			.await
	})
	.await
	.unwrap();
	for id in ["feeder", "reader", "collector"] {
		let config = json!({
			"model":{"id":"model","version":"1.0.0"},
			"instructions":"Work","bindings":[],"remove_default":[]
		});
		let agent = test_root(async |outside| {
			f.registry
				.register(outside, &tenant, entry("agent", id, config))
				.await
		})
		.await
		.unwrap();
		crate::tenant_roots::approve_agent(&f, "acme", &agent).await;
	}
	let authorization = crate::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let current =
		crate::database::test_root(async |outside| authorization.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut bundle = current.bundle;
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&crate::tenant_roots::default_node(&store, "acme").await,
	);
	authorization
		.replace("acme", current.revision, bundle, "deployment_administrator")
		.await
		.unwrap();
	let token = crate::tenant_roots::subject_credential(&store, "acme", "alice").await;
	let crate::authorization::identity::Actor::Subject(identity) =
		crate::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap()
	else {
		panic!("expected subject credential")
	};
	let opened = crate::database::run_owner(crate::database::run_root(async |outside| {
		Box::pin(interaction::conducted(
			outside,
			&f,
			&identity,
			interaction::ConductedStart {
				title: "Conduct ADR 0224",
				request: "Read page one",
				node: None,
				task_model: Some(aidash_domain::TaskModel {
					model: EntityRef {
						id: "model".into(),
						version: "1.0.0".into(),
					},
					reasoning_effort: None,
				}),
				playbooks: interaction::StartPlaybooks::Design,
				scratch_space_id: None,
				correction: None,
				share_intended: false,
				completion_review: None,
			},
		))
		.await
	}))
	.await
	.expect("start Conductor");
	let card = opened.thread;
	let root = opened.task.unwrap();
	// The worker normally opens the Stint that owns the Conductor's auxiliary model calls.
	let worker = Uuid::new_v4();
	let creator = store.lease_run(worker, 300).await.unwrap().unwrap();
	assert_eq!(creator.task_id, root.id);
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let execution = Query::select()
		.expr(Expr::value(Uuid::new_v4()))
		.columns(["tenant", "id", "agent_id", "agent_version", "node"].map(Alias::new))
		.expr(Expr::current_timestamp())
		.column(Alias::new("lease_owner"))
		.from("task_executions")
		.and_where(Expr::col("id").eq(Expr::value(creator.id)))
		.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
		.to_owned();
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
	let start = async |id| {
		let task =
			crate::database::test_root(async |outside| store.task(outside, &scope, id).await)
				.await
				.unwrap();
		store
			.transition(
				&scope,
				id,
				task.revision,
				task.owner.as_deref().unwrap(),
				TaskStatus::Running,
			)
			.await
			.unwrap()
	};

	let doc = topology::parse(
		&json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Forward work"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Process queue item"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collect forwarded work"}
			],
			"threads": [{
				"id": "feed",
				"participants": ["feeder", "reader"],
				"writers": ["feeder", "reader"],
				"pass": [["feeder", "reader"]],
				"ask": [],
				"why": "Forward work"
			}, {
				"id":"collect", "participants":["reader","collector"], "writers":["reader","collector"],
				"pass":[["reader","collector"]], "ask":[], "why":"Forward reviewed pages"
			}],
			"entry_points": ["feeder"],
			"exit_points": ["reader","collector"],
			"why_entry_exit": "Queue work",
			"load_balancing": [{
				"queue": "pages",
				"members": ["reader"],
				"completion_criteria": "Read",
				"why": "Read pages"
			}]
		})
		.to_string(),
		&topology::ALL_PARTICIPANTS,
	)
	.unwrap();
	let mut access = Access::begin(&store, &identity).await.unwrap();
	Box::pin(super::super::handoff_document(
		&mut access,
		&f,
		&creator,
		&root,
		&doc,
		super::super::Handoff::Work {
			goal: "Read page one",
			seat_instructions: Default::default(),
		},
		"handoff",
	))
	.await
	.expect("hand off to feeder");
	access.finish(Ok(())).await.unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let saved = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
	let feeder_run_id = saved.runtime.members["feeder"].run.unwrap();
	tx.commit().await.unwrap();
	let run =
		crate::database::test_root(async |outside| store.run(outside, &scope, feeder_run_id).await)
			.await
			.unwrap();
	let feeder_task = start(run.task_id).await;

	// `pass` invokes `dispatch_pending_for_thread`, which asserts open == 0.
	// Production opens `OutsideTx` at the task root before acquiring `Access`,
	// and one turn keeps both until its Run has settled.
	crate::database::run_owner(crate::database::run_root(async |outside| {
		let access = super::super::super::access_for_run(outside, &store, &run.metadata(), true)
			.await
			.unwrap()
			.unwrap();
		let authority = super::super::super::WorkerAuthority::new(
			store.clone(),
			run.metadata(),
			None,
			super::super::super::ToolBatchLease::of_calls(access.detach()),
		);
		assert_eq!(
			crate::database::provider_io::open(),
			1,
			"worker authority starts with one open transaction"
		);
		Box::pin(authority.conduct(
			outside,
			&f,
			&run,
			"pass",
			json!({"content": "Hand off to queue"}),
			"pass-1",
		))
		.await
		.unwrap();
		assert_eq!(
			crate::database::provider_io::open(),
			1,
			"conduct must restore its authority transaction after dispatch"
		);

		// `Home::complete` with an active worker authority also dispatches with open == 0.
		let home = crate::federation::Home::new(f.clone(), run.clone())
			.with_authority(Some(authority.clone()));
		let key = run.completion_key();
		let completion = Completion::new(feeder_task.id, &key, "Completed".into(), None);
		Box::pin(home.complete(outside, &key, &completion, &[]))
			.await
			.unwrap();
		drop(home);
		assert_eq!(
			crate::database::provider_io::open(),
			1,
			"Home::complete must restore its authority transaction after dispatch"
		);

		assert!(authority.is_held().await);
		authority.finish(Ok(())).await.unwrap();
		assert_eq!(crate::database::provider_io::open(), 0);
	}))
	.await;

	let mut tx = store.pool.begin(&scope).await.unwrap();
	let saved = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
	let queue = &saved.state.queues["pages"];
	assert_eq!(queue.executions.len(), 1);
	let (item, exec) = queue.executions.iter().next().unwrap();
	let reader_id = exec.participants["reader"].run.unwrap();
	tx.commit().await.unwrap();
	let reader =
		crate::database::test_root(async |outside| store.run(outside, &scope, reader_id).await)
			.await
			.unwrap();
	let reader_task = start(reader.task_id).await;
	if settle_via_evaluator {
		// Commit the return without the dispatch that follows it in a worker, so
		// that the evaluator finds the item ready for judgment.
		use crate::apps::execution::models::subnode_journal::batch;
		let returned = crate::database::test_root(async |outside| {
			let mut access =
				super::super::super::access_for_run(outside, &store, &reader.metadata(), true)
					.await
					.unwrap()
					.unwrap();
			access.set_node(reader.node.clone());
			let returned = batch::scope(async {
				batch::begin(&mut **access.tx).await?;
				let returned = teams::participate(
					&mut access,
					&f,
					&reader,
					"work_return",
					json!({"content":"Page one transcribed"}),
					&Default::default(),
					"return-1",
				)
				.await;
				batch::finish(&mut **access.tx, returned).await
			})
			.await;
			access.finish(returned).await.unwrap()
		})
		.await;
		assert_eq!(returned["status"], "returned");
		// The reader's Run ends with words of its own, which the judge needs too.
		let key = reader.completion_key();
		store
			.complete(
				&scope,
				reader_task.id,
				reader_task.owner.as_deref().unwrap(),
				&key,
				&Completion::new(reader_task.id, &key, "No line is missing".into(), None),
			)
			.await
			.unwrap();

		let federation = f.clone();
		let mut pass = tokio::spawn(async move { evaluation_pass(&federation).await });
		let mut judged = 0;
		loop {
			tokio::select! {
				passed = &mut pass => {
					passed.unwrap().unwrap();
					break;
				},
				Some((body, release)) = requests.recv() => {
					judged += 1;
					for words in ["Page one transcribed", "No line is missing"] {
						assert!(body.to_string().contains(words), "{words}: {body}");
					}
					release.send(()).unwrap();
				}
			}
		}
		assert_eq!(judged, 1);
		// The Card Writer settles the verdict in a task of its own.
		let status = async || {
			let mut tx = store.pool.begin(&scope).await.unwrap();
			let saved = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
			tx.commit().await.unwrap();
			saved.state.queues["pages"].state.items[item].status
		};
		tokio::time::timeout(std::time::Duration::from_secs(60), async {
			while status().await != QueueItemStatus::Completed {
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("the Card Writer settles the judged item");
		return;
	}
	// Keep fixture setup on the large caller stack. Run work_return and
	// the transaction observer in the same bounded worker task, just as
	// the evaluator case above runs its pass on a runtime worker.
	let worker_store = store.clone();
	let observed = tokio::spawn(async move {
		let store = worker_store;
		let mut observed = Vec::new();
		let mut result = Box::pin(crate::database::run_owner(crate::database::run_root(
			async |outside| {
				let access =
					super::super::super::access_for_run(outside, &store, &reader.metadata(), true)
						.await
						.unwrap()
						.unwrap();
				let authority = super::super::super::WorkerAuthority::new(
					store.clone(),
					reader.metadata(),
					None,
					super::super::super::ToolBatchLease::of_calls(access.detach()),
				);
				assert_eq!(crate::database::provider_io::open(), 1);
				let returned = Box::pin(authority.conduct(
					outside,
					&f,
					&reader,
					"work_return",
					json!({"content":"Page one transcribed"}),
					"return-1",
				))
				.await;
				assert_eq!(crate::database::provider_io::open(), 1);
				assert!(authority.is_held().await);
				authority.finish(Ok(())).await.unwrap();
				assert_eq!(crate::database::provider_io::open(), 0);
				returned
			},
		)));
		loop {
			tokio::select! {
				result = &mut result => {
					assert_eq!(result.unwrap()["status"],"returned");
					break;
				},
				Some((body, release)) = requests.recv() => {
					// The HTTP handler has its own task. Sample the caller while the response is blocked.
					observed.push(crate::database::provider_io::open());
					assert!(body.to_string().contains("Page one transcribed"), "{body}");
					release.send(()).unwrap();
				}
			}
		}
		drop(result);
		assert_eq!(crate::database::provider_io::open(), 0);
		observed
	})
	.await
	.expect("work_return must finish on the worker stack");

	let mut tx = store.pool.begin(&scope).await.unwrap();
	let settled = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
	assert_eq!(
		observed,
		[0],
		"{:?}",
		settled.state.queues["pages"].state.items[item]
	);
	assert_eq!(
		settled.state.queues["pages"].state.items[item].status,
		QueueItemStatus::Completed
	);
	tx.commit().await.unwrap();
}

/// A Card whose Conductor runs, with the approved Agents `feeder`, `reader` and `collector`.
struct ConductorCard {
	store: Store,
	f: Federation,
	scope: TenancyScope,
	identity: crate::authorization::identity::SubjectIdentity,
	card: Uuid,
	root: Task,
	creator: Run,
}

async fn conductor_card(
	database: &DatabaseFixture,
	playbooks: StartPlaybooks<'_>,
) -> ConductorCard {
	use crate::apps::identity::services::interaction;

	database.tenant("acme").await;
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	let mut profile = (*store.capabilities.0).clone();
	profile.admission = true;
	profile.storage = database.recovery_directory.path().join("conductor-card");
	store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
	let f = database.federation(store.clone());
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = |kind: &str, id: &str, config: Value| {
		serde_json::from_value(json!({
			"kind": kind, "id": id, "version": "1.0.0", "name": {"en": id},
			"description": {"en": "Conductor Card"}, "config": config
		}))
		.unwrap()
	};
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&tenant,
				entry(
					"model",
					"model",
					json!({
						"provider": "openai_compatible", "model_id": "fixture",
						"endpoint": "http://127.0.0.1:9/v1",
						"context_window": 128000, "provider_max_output_tokens": 4096,
						"modalities": ["text"], "cost": {}
					}),
				),
			)
			.await
	})
	.await
	.unwrap();
	for id in ["feeder", "reader", "collector"] {
		let agent = test_root(async |outside| {
			f.registry
				.register(
					outside,
					&tenant,
					entry(
						"agent",
						id,
						json!({
							"model": {"id": "model", "version": "1.0.0"},
							"instructions": "Work", "bindings": [], "remove_default": []
						}),
					),
				)
				.await
		})
		.await
		.unwrap();
		crate::tenant_roots::approve_agent(&f, "acme", &agent).await;
	}
	let authorization = crate::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let current =
		crate::database::test_root(async |outside| authorization.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut bundle = current.bundle;
	if matches!(&playbooks, StartPlaybooks::Configurator) {
		// Tenant administration requires explicit actions even in this fixture.
		bundle.policies.push(
			serde_json::from_value(json!({
				"id": "configure", "effect": "allow", "subjects": {"ids": ["alice"]},
				"actions": aidash_domain::identity::tenant_administration::ADMINISTRATION_ACTIONS,
				"resources": {"kinds": ["*"]}
			}))
			.unwrap(),
		);
	}
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&crate::tenant_roots::default_node(&store, "acme").await,
	);
	authorization
		.replace("acme", current.revision, bundle, "deployment_administrator")
		.await
		.unwrap();
	let token = crate::tenant_roots::subject_credential(&store, "acme", "alice").await;
	let crate::authorization::identity::Actor::Subject(identity) =
		crate::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap()
	else {
		panic!("expected subject credential")
	};
	if matches!(&playbooks, StartPlaybooks::Configurator) {
		// Only a person who signed in to the dashboard may start the Configurator.
		let person = Uuid::new_v4();
		let mut tx = database.begin_fixture().await;
		for insert in [
			Query::insert()
				.into_table(Alias::new("dashboard_identities"))
				.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
				.values_panic([
					Expr::value(person),
					Expr::value("https://issuer.example.test"),
					Expr::value("alice"),
					Expr::value(Utc::now()),
				])
				.to_string(PostgresQueryBuilder),
			Query::insert()
				.into_table(Alias::new("dashboard_mappings"))
				.columns(
					["id", "identity_id", "tenant", "subject", "credential_id"].map(Alias::new),
				)
				.values_panic([
					Expr::value(Uuid::new_v4()),
					Expr::value(person),
					Expr::value("acme"),
					Expr::value("alice"),
					Expr::value(identity.credential_id),
				])
				.to_string(PostgresQueryBuilder),
		] {
			native::query(&insert).execute(&mut *tx).await.unwrap();
		}
		tx.commit().await.unwrap();
	}
	let opened = crate::database::run_owner(crate::database::run_root(async |outside| {
		Box::pin(interaction::conducted(
			outside,
			&f,
			&identity,
			interaction::ConductedStart {
				title: "Conductor Card",
				request: "Read page one",
				node: None,
				task_model: Some(aidash_domain::TaskModel {
					model: EntityRef {
						id: "model".into(),
						version: "1.0.0".into(),
					},
					reasoning_effort: None,
				}),
				playbooks,
				scratch_space_id: None,
				correction: None,
				share_intended: false,
				completion_review: None,
			},
		))
		.await
	}))
	.await
	.expect("start Conductor");
	let card = opened.thread;
	let root = opened.task.unwrap();
	let creator = store.lease_run(Uuid::new_v4(), 300).await.unwrap().unwrap();
	ConductorCard {
		store,
		f,
		scope,
		identity,
		card: card.id,
		root,
		creator,
	}
}

/// A retry is identified by the same root Task, not by the request text (#1695).
#[rstest::rstest]
fn retrying_configurator_installation_keeps_the_original_worker(database: DatabaseFuture) {
	run_settlement_test(database, |database| async move {
		let ConductorCard {
			store,
			f,
			scope,
			identity,
			card,
			root,
			..
		} = conductor_card(&database, StartPlaybooks::Configurator).await;
		let worker = async || {
			store
				.pool
				.scoped(&scope, async |tx| {
					let saved = journal::read(&mut **tx, card).await?.unwrap();
					assert_eq!(saved.runtime.members.len(), 1);
					Ok((saved.revision, saved.runtime.members["worker"].task))
				})
				.await
				.unwrap()
		};
		let original = worker().await;
		assert_ne!(original.1, root.id);
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Access::scoped(outside, &store, &identity, async |access| {
				let node = access.thread_node(card).await?;
				access.set_node(node);
				Box::pin(super::super::install_configurator(access, &f, &root)).await
			})
			.await
		}))
		.await
		.expect("reapply the same Configurator installation");
		assert_eq!(worker().await, original);
	});
}

#[rstest::rstest]
fn access_scoped_drops_transaction_before_after_commit_and_skips_on_rollback(
	database: DatabaseFuture,
) {
	run_settlement_test(database, verify_access_scoped_post_commit);
}

async fn verify_access_scoped_post_commit(database: DatabaseFixture) {
	let ConductorCard {
		store,
		f,
		scope,
		identity,
		card,
		root,
		creator,
	} = conductor_card(&database, StartPlaybooks::Design).await;
	let doc = topology::parse(
		&json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Forward work"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Process queue item"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collect forwarded work"}
			],
			"threads": [{
				"id": "feed",
				"participants": ["feeder", "reader"],
				"writers": ["feeder", "reader"],
				"pass": [["feeder", "reader"]],
				"ask": [],
				"why": "Forward work"
			}, {
				"id": "collect",
				"participants": ["reader", "collector"],
				"writers": ["reader", "collector"],
				"pass": [["reader", "collector"]],
				"ask": [],
				"why": "Forward reviewed pages"
			}],
			"entry_points": ["feeder"],
			"exit_points": ["reader", "collector"],
			"why_entry_exit": "Queue work",
			"load_balancing": [{
				"queue": "pages",
				"members": ["reader"],
				"completion_criteria": "Read",
				"why": "Read pages"
			}]
		})
		.to_string(),
		&topology::ALL_PARTICIPANTS,
	)
	.unwrap();
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &store, &identity, async |access| {
			Box::pin(super::super::handoff_document(
				access,
				&f,
				&creator,
				&root,
				&doc,
				super::super::Handoff::Work {
					goal: "Read page",
					seat_instructions: Default::default(),
				},
				"handoff",
			))
			.await
		})
		.await
		.unwrap();
	}))
	.await;
	let item = pass(&store, &scope, card, false, root.id).await;

	// Case 1: Error return rolls back and skips after_commit.
	let rollback_err = crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &store, &identity, async |access| {
			assert_eq!(crate::database::provider_io::open(), 1);
			let state = super::super::saved(access, card).await?.unwrap();
			PendingStarts::remember(access, &f, &state, "pages")?;
			Err::<(), _>(Error::Conflict("force rollback".into()))
		})
		.await
	}))
	.await
	.unwrap_err();
	assert!(matches!(rollback_err, Error::Conflict(ref msg) if msg == "force rollback"));
	assert_eq!(crate::database::provider_io::open(), 0);
	let after_rollback = store
		.pool
		.scoped(&scope, async |tx| {
			Ok(journal::read(&mut **tx, card).await?.unwrap())
		})
		.await
		.unwrap();
	assert_eq!(
		after_rollback.state.queues["pages"].state.items[&item].status,
		QueueItemStatus::Pending
	);

	// Case 2: Poisoned transaction cannot commit and skips after_commit even if closure returns Ok.
	let poison_err = crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &store, &identity, async |access| {
			let state = super::super::saved(access, card).await?.unwrap();
			PendingStarts::remember(access, &f, &state, "pages")?;
			access.tx.native_mut().cancel_borrow();
			Ok(())
		})
		.await
	}))
	.await
	.expect_err("poisoned transaction must not commit");
	assert!(
		poison_err.to_string().contains("cancelled")
			|| matches!(poison_err, Error::Conflict(_) | Error::ForbiddenBecause(_)),
		"unexpected poison error: {poison_err:?}"
	);
	assert_eq!(crate::database::provider_io::open(), 0);
	let after_poison = store
		.pool
		.scoped(&scope, async |tx| {
			Ok(journal::read(&mut **tx, card).await?.unwrap())
		})
		.await
		.unwrap();
	assert_eq!(
		after_poison.state.queues["pages"].state.items[&item].status,
		QueueItemStatus::Pending
	);

	// Case 3: Confirmed commit drops the physical transaction and releases the Card row lock
	// BEFORE PendingStarts::after_commit runs Turn::start_one (which locks the same row NOWAIT).
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &store, &identity, async |access| {
			assert_eq!(crate::database::provider_io::open(), 1);
			assert!(super::super::teams::lock_open_root(access, card).await?);
			let state = super::super::saved(access, card).await?.unwrap();
			PendingStarts::remember(access, &f, &state, "pages")?;
			Ok(())
		})
		.await
		.unwrap();
	}))
	.await;
	assert_eq!(crate::database::provider_io::open(), 0);
	let after_commit = store
		.pool
		.scoped(&scope, async |tx| {
			Ok(journal::read(&mut **tx, card).await?.unwrap())
		})
		.await
		.unwrap();
	assert_eq!(
		after_commit.state.queues["pages"].state.items[&item].status,
		QueueItemStatus::Running
	);
}

#[rstest::rstest]
fn one_handoff_starts_a_seat_and_the_items_of_a_queue_source(database: DatabaseFuture) {
	run_settlement_test(database, hand_off_to_a_seat_and_a_queue);
}

/// One transaction creates the Subnode, claims the seat's Task and dispatches the queue's
/// items, so the later locks meet rows the earlier steps already hold (ADR 0256).
async fn hand_off_to_a_seat_and_a_queue(database: DatabaseFixture) {
	let ConductorCard {
		store,
		f,
		scope,
		identity,
		card,
		root,
		creator,
	} = conductor_card(&database, StartPlaybooks::Design).await;
	let doc = topology::parse(
		&json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Read the preface"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Read one page"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collect what was read"}
			],
			"threads": [{
				"id": "feed",
				"participants": ["feeder", "reader"],
				"writers": ["feeder", "reader"],
				"pass": [["feeder", "reader"]],
				"ask": [],
				"why": "Hand over what the preface adds"
			}, {
				"id": "collect",
				"participants": ["reader", "collector"],
				"writers": ["reader", "collector"],
				"pass": [["reader", "collector"]],
				"ask": [],
				"why": "Bring the pages together"
			}],
			"entry_points": ["feeder", "reader"],
			"exit_points": ["collector"],
			"why_entry_exit": "The preface and the pages start at once",
			"load_balancing": [{
				"queue": "pages",
				"members": ["reader"],
				"source": {"items": [{"item_id": "page-1", "instruction": "Read page one"}]},
				"completion_criteria": "Read",
				"why": "Read pages"
			}]
		})
		.to_string(),
		&topology::ALL_PARTICIPANTS,
	)
	.unwrap();
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &store, &identity, async |access| {
			Box::pin(super::super::handoff_document(
				access,
				&f,
				&creator,
				&root,
				&doc,
				super::super::Handoff::Work {
					goal: "Read the book",
					seat_instructions: Default::default(),
				},
				"handoff",
			))
			.await
		})
		.await
		.expect("hand off to the seat and the queue");
	}))
	.await;

	let saved = store
		.pool
		.scoped(&scope, async |tx| {
			Ok(journal::read(&mut **tx, card).await?.unwrap())
		})
		.await
		.unwrap();
	let seat = saved.runtime.members["feeder"]
		.run
		.expect("the seat has a Run");
	let queue = &saved.state.queues["pages"];
	assert_eq!(queue.state.items["page-1"].status, QueueItemStatus::Running);
	let item = queue.executions["page-1"].participants["reader"]
		.run
		.expect("the item has a Run");
	let (seat, item) = crate::database::test_root(async |outside| {
		(
			store.run(outside, &scope, seat).await.unwrap(),
			store.run(outside, &scope, item).await.unwrap(),
		)
	})
	.await;
	assert_eq!(seat.agent_id, "feeder");
	assert_eq!(item.agent_id, "reader");
	assert_ne!(seat.task_id, item.task_id);
}

#[rstest::rstest]
fn cancelled_worker_step_and_goal_judge_bridge_fence_next_generation_until_disposed(
	database: DatabaseFuture,
) {
	run_settlement_test(
		database,
		verify_cancelled_worker_step_and_bridge_fence_next_generation,
	);
}

async fn verify_cancelled_worker_step_and_bridge_fence_next_generation(database: DatabaseFixture) {
	use aidash_application::{
		ports::{ExecutionRecoveryStore, execution::worker::WorkerStep},
		task_group::current_drain_supervisor,
	};
	use aidash_domain::{
		RecoveryState, Run, RunControl, RunMetadata, RunState, StateVersion, ThinkingState,
		context::Context,
	};
	use async_trait::async_trait;
	use reinhardt::query::{LockBehavior, LockType};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	use std::time::Duration;
	use tokio::time::timeout;

	let (direct_store, scope, card) = queue_card(&database, &["reader"]).await;
	let proxy = native::tests::DelayProxy::start(&database.url).await;
	let proxied_store = Store::from_pool(
		crate::database::runtime::connect(&proxy.url, 4)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	let run_id = Uuid::new_v4();
	let run = Run {
		node: direct_store
			.deployment
			.to_string()
			.parse()
			.unwrap_or_else(|_| "brave-otter-k3m9q2xa".parse().unwrap()),
		id: run_id,
		task_id: Uuid::new_v4(),
		thread_id: card,
		home_node: "aidash://journal".into(),
		agent_id: "reader".into(),
		agent_version: "1.0.0".into(),
		state_version: StateVersion::default(),
		state: RunState::Thinking(ThinkingState::default()),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 0,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: Some(Uuid::nil()),
		updated_at: chrono::Utc::now(),
	};

	enum StepBehavior {
		HoldBridgeLock {
			store: Box<Store>,
			scope: TenancyScope,
			card: Uuid,
			locked: Option<tokio::sync::oneshot::Sender<()>>,
		},
		RecordClaim(Arc<AtomicUsize>),
	}

	struct BridgeStep {
		run: Run,
		recovery: crate::apps::execution::repositories::RecoveryRepository,
		behavior: StepBehavior,
	}

	#[async_trait]
	impl WorkerStep for BridgeStep {
		fn metadata(&self) -> RunMetadata {
			self.run.metadata()
		}
		fn recovery_store(&self) -> &dyn ExecutionRecoveryStore {
			&self.recovery
		}
		fn classify_failure(
			&self,
			error: aidash_application::Error,
		) -> aidash_application::recovery::ExecutionFailure {
			panic!("unexpected step failure: {error:?}")
		}
		async fn cancel_scoped(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
			_: Uuid,
		) -> aidash_application::Result<bool> {
			Ok(false)
		}
		async fn admit(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
		) -> aidash_application::Result<()> {
			Ok(())
		}
		async fn invoke(
			&mut self,
			_: &mut aidash_application::OutsideTx,
			_: Uuid,
		) -> aidash_application::Result<()> {
			match &mut self.behavior {
				StepBehavior::HoldBridgeLock {
					store,
					scope,
					card,
					locked,
				} => {
					let run_sup = store
						.run_drains
						.current_run_supervisor(self.run.id)
						.await
						.expect("admitted Run supervisor must exist");
					let active_sup = current_drain_supervisor()
						.expect("keepalive work must expose its surviving DrainSupervisor");
					assert!(
						run_sup.same_instance(&active_sup),
						"step work must run under the Run's surviving DrainSupervisor"
					);
					let store = store.clone();
					let scope = scope.clone();
					let card = *card;
					let locked = locked.take().unwrap();
					crate::database::provider_io::try_isolated_root(move |_child| {
						Box::pin(async move {
							let nested_sup = current_drain_supervisor()
								.expect("isolated bridge must inherit the Run DrainSupervisor");
							assert!(
								run_sup.same_instance(&nested_sup),
								"nested bridge must register with the Run's DrainSupervisor instead of a local one"
							);
							let mut tx = store.pool.begin(&scope).await.unwrap();
							let lock_card = Query::select()
								.column(Alias::new("id"))
								.from(Alias::new("threads"))
								.and_where(Expr::col("id").eq(Expr::value(card)))
								.lock(LockType::Update)
								.lock_behavior(LockBehavior::Nowait)
								.to_string(PostgresQueryBuilder);
							let id = native::query_scalar::<Uuid>(&lock_card)
								.scalar_one(&mut *tx)
								.await
								.unwrap();
							assert_eq!(id, card);
							let _ = locked.send(());
							std::future::pending::<()>().await;
						})
					})
					.await
					.unwrap();
					Ok(())
				}
				StepBehavior::RecordClaim(claims) => {
					claims.fetch_add(1, Ordering::SeqCst);
					Ok(())
				}
			}
		}
		async fn finish_authority(
			&mut self,
			result: aidash_application::Result<()>,
		) -> aidash_application::Result<()> {
			result
		}
		async fn resume_visibility(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
		) -> aidash_application::Result<()> {
			Ok(())
		}
	}

	let baseline = crate::database::disposal::in_flight_count();
	let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
	let first_leases = Arc::new(crate::bootstrap::worker_leases(&proxied_store));
	let first_step = Box::new(BridgeStep {
		run: run.clone(),
		recovery: crate::bootstrap::recovery_store(&proxied_store),
		behavior: StepBehavior::HoldBridgeLock {
			store: Box::new(proxied_store.clone()),
			scope: scope.clone(),
			card,
			locked: Some(locked_tx),
		},
	});
	let mut parent = Box::pin(crate::database::run_owner(crate::database::run_root(
		async move |outside| {
			aidash_harness::execution::advance(outside, first_step, first_leases, Uuid::nil(), 60)
				.await
		},
	)));

	tokio::select! {
		outcome = &mut parent => panic!("first worker step finished before lock: {outcome:?}"),
		res = locked_rx => res.unwrap(),
	}
	let pause = proxy.pause().await;
	drop(parent);

	timeout(Duration::from_secs(2), async {
		while crate::database::disposal::in_flight_count() == baseline {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("cancelled nested bridge transaction must register its physical disposal hold");

	let nowait_card = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(card)))
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::Nowait)
		.to_string(PostgresQueryBuilder);
	let mut observer = direct_store.pool.begin(&scope).await.unwrap();
	let locked = native::query_scalar::<Uuid>(&nowait_card)
		.scalar_one(&mut *observer)
		.await
		.expect_err("Card row lock must remain held while bridge rollback is paused");
	observer.rollback().await.unwrap();
	assert!(
		locked.has_database_code("55P03"),
		"expected lock_not_available (55P03), got {locked:?}"
	);

	let run_supervisor = proxied_store
		.run_drains
		.current_run_supervisor(run_id)
		.await
		.expect("admitted Run supervisor must exist");
	assert!(run_supervisor.active_count() >= 1);

	let claims = Arc::new(AtomicUsize::new(0));
	let next_claims = Arc::clone(&claims);
	let next_store = proxied_store.clone();
	let mut next_run = run.clone();
	next_run.revision = run.revision + 1;
	let mut replacement = Box::pin(async move {
		// Exact monotonic recovery admission executed once by Harness::advance_leased.
		let admitted = next_store
			.run_drains
			.try_claim_run(next_run.id, next_run.revision, Uuid::nil())
			.await
			.expect("genuinely newer claim revision must wait and succeed");
		let next_leases = Arc::new(crate::bootstrap::worker_leases(&next_store));
		let next_step = Box::new(BridgeStep {
			run: next_run,
			recovery: crate::bootstrap::recovery_store(&next_store),
			behavior: StepBehavior::RecordClaim(next_claims),
		});
		crate::database::run_owner(crate::database::run_root(async move |outside| {
			aidash_harness::execution::advance_admitted(
				outside,
				admitted,
				next_step,
				next_leases,
				Uuid::nil(),
				60,
			)
			.await
		}))
		.await
		.unwrap();
	});
	assert!(
		timeout(Duration::from_millis(200), &mut replacement)
			.await
			.is_err(),
		"replacement worker must stay fenced while cancelled bridge rollback is paused"
	);
	assert_eq!(claims.load(Ordering::SeqCst), 0);
	let mut observer = direct_store.pool.begin(&scope).await.unwrap();
	let still_locked = native::query_scalar::<Uuid>(&nowait_card)
		.scalar_one(&mut *observer)
		.await
		.expect_err("Card row lock must stay held until proxy pause drops");
	observer.rollback().await.unwrap();
	assert!(
		still_locked.has_database_code("55P03"),
		"expected lock_not_available (55P03), got {still_locked:?}"
	);

	drop(pause);
	timeout(Duration::from_secs(5), replacement)
		.await
		.expect("replacement worker must proceed once physical rollback completes");
	assert_eq!(claims.load(Ordering::SeqCst), 1);
	assert_eq!(run_supervisor.active_count(), 0);
	assert_eq!(crate::database::disposal::in_flight_count(), baseline);

	// Fresh observer transaction so Remembering does not replay the prior 55P03.
	let mut observer = direct_store.pool.begin(&scope).await.unwrap();
	let unlocked_card = timeout(
		Duration::from_secs(1),
		native::query_scalar::<Uuid>(&nowait_card).scalar_one(&mut *observer),
	)
	.await
	.expect("NOWAIT Card lock must succeed immediately after physical disposal")
	.unwrap();
	assert_eq!(unlocked_card, card);
	observer.rollback().await.unwrap();
}

#[rstest::rstest]
fn two_activation_slots_isolate_siblings_and_fence_replacement_and_shutdown_until_disposed(
	database: DatabaseFuture,
) {
	run_settlement_test(
		database,
		verify_two_activation_slots_isolate_siblings_and_fence_shutdown,
	);
}

async fn verify_two_activation_slots_isolate_siblings_and_fence_shutdown(
	database: DatabaseFixture,
) {
	use aidash_application::{
		ports::{ExecutionRecoveryStore, execution::worker::WorkerStep},
		task_group::{current_drain_supervisor, run_under_drain_slot},
	};
	use aidash_domain::{
		RecoveryState, Run, RunControl, RunMetadata, RunState, StateVersion, ThinkingState,
		context::Context,
	};
	use async_trait::async_trait;
	use reinhardt::query::{LockBehavior, LockType};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	use std::time::Duration;
	use tokio::time::timeout;

	let (direct_store, scope, card) = queue_card(&database, &["reader"]).await;
	let direct_fed = database.federation(direct_store.clone());

	// 1. Exercise real production bootstrap activation service + 2 worker slots
	// under aidash_runtime::Supervisor, verifying distinct owners and clean shutdown
	// with no bare group.spawn fallback in race_with_stop.
	let mut tasks = aidash_runtime::Supervisor::new(Duration::from_secs(5));
	let activation = crate::activation::Runtime::new(
		direct_fed.clone(),
		crate::activation::Settings::default(),
		true,
	);
	let activation_slot =
		crate::bootstrap::spawn_activation_service(&mut tasks, &direct_fed, &activation);
	let worker_slots =
		crate::bootstrap::spawn_activation_workers(&mut tasks, &direct_fed, &activation, 2);
	assert_eq!(worker_slots.len(), 2);
	let terminal_slot = direct_store.run_drains.service_slot("terminal_delivery");
	{
		let a = activation_slot.lock().await;
		let t = terminal_slot.lock().await;
		let s0 = worker_slots[0].lock().await;
		let s1 = worker_slots[1].lock().await;
		assert!(!a.same_instance(&t));
		assert!(!a.same_instance(&s0));
		assert!(!a.same_instance(&s1));
		assert!(!s0.same_instance(&s1));
	}
	tokio::time::sleep(Duration::from_millis(100)).await;
	tasks.shutdown().await.unwrap();
	crate::bootstrap::await_runtime_drains(
		vec![
			activation_slot.clone(),
			terminal_slot.clone(),
			worker_slots[0].clone(),
			worker_slots[1].clone(),
		],
		direct_store.run_drains.clone(),
	)
	.await;

	// 2. Verify cross-supervisor DisposalHold chaining (slot 0 -> run_drain -> try_isolated_root),
	// sibling isolation (slot 1 stays live), slot replacement fencing, and shutdown drain fencing
	// while PostgreSQL physical rollback bytes are paused on the wire.
	let proxy = native::tests::DelayProxy::start(&database.url).await;
	let proxied_store = Store::from_pool(
		crate::database::runtime::connect(&proxy.url, 4)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));

	let slot_0 = proxied_store.run_drains.worker_slot_for(0);
	let slot_1 = proxied_store.run_drains.worker_slot_for(1);
	let p_activation_slot = proxied_store.run_drains.service_slot("activation");
	let p_terminal_slot = proxied_store.run_drains.service_slot("terminal_delivery");
	let run_id = Uuid::new_v4();
	let run = Run {
		node: direct_store
			.deployment
			.to_string()
			.parse()
			.unwrap_or_else(|_| "brave-otter-k3m9q2xa".parse().unwrap()),
		id: run_id,
		task_id: Uuid::new_v4(),
		thread_id: card,
		home_node: "aidash://journal".into(),
		agent_id: "reader".into(),
		agent_version: "1.0.0".into(),
		state_version: StateVersion::default(),
		state: RunState::Thinking(ThinkingState::default()),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 0,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: Some(Uuid::nil()),
		updated_at: chrono::Utc::now(),
	};

	struct LockingStep {
		run: Run,
		recovery: crate::apps::execution::repositories::RecoveryRepository,
		store: Store,
		scope: TenancyScope,
		card: Uuid,
		locked: Option<tokio::sync::oneshot::Sender<()>>,
	}

	#[async_trait]
	impl WorkerStep for LockingStep {
		fn metadata(&self) -> RunMetadata {
			self.run.metadata()
		}
		fn recovery_store(&self) -> &dyn ExecutionRecoveryStore {
			&self.recovery
		}
		fn classify_failure(
			&self,
			error: aidash_application::Error,
		) -> aidash_application::recovery::ExecutionFailure {
			panic!("unexpected step failure: {error:?}")
		}
		async fn cancel_scoped(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
			_: Uuid,
		) -> aidash_application::Result<bool> {
			Ok(false)
		}
		async fn admit(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
		) -> aidash_application::Result<()> {
			Ok(())
		}
		async fn invoke(
			&mut self,
			_: &mut aidash_application::OutsideTx,
			_: Uuid,
		) -> aidash_application::Result<()> {
			let store = self.store.clone();
			let scope = self.scope.clone();
			let card = self.card;
			let locked = self.locked.take().unwrap();
			crate::database::provider_io::try_isolated_root(move |_child| {
				Box::pin(async move {
					let mut tx = store.pool.begin(&scope).await.unwrap();
					let lock_card = Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(card)))
						.lock(LockType::Update)
						.lock_behavior(LockBehavior::Nowait)
						.to_string(PostgresQueryBuilder);
					let id = native::query_scalar::<Uuid>(&lock_card)
						.scalar_one(&mut *tx)
						.await
						.unwrap();
					assert_eq!(id, card);
					let _ = locked.send(());
					std::future::pending::<()>().await;
				})
			})
			.await
			.unwrap();
			Ok(())
		}
		async fn finish_authority(
			&mut self,
			result: aidash_application::Result<()>,
		) -> aidash_application::Result<()> {
			result
		}
		async fn resume_visibility(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
		) -> aidash_application::Result<()> {
			Ok(())
		}
	}

	let sibling_ticks = Arc::new(AtomicUsize::new(0));
	let (stop_sibling_tx, mut stop_sibling_rx) = tokio::sync::watch::channel(false);
	let sibling_slot = slot_1.clone();
	let ticks = Arc::clone(&sibling_ticks);
	let sibling_task = tokio::spawn(crate::database::run_owner(crate::database::run_root(
		async move |outside| {
			run_under_drain_slot(outside, &sibling_slot, move |_child| {
				Box::pin(async move {
					assert!(current_drain_supervisor().is_some());
					while !*stop_sibling_rx.borrow() {
						ticks.fetch_add(1, Ordering::SeqCst);
						let _ = timeout(Duration::from_millis(20), stop_sibling_rx.changed()).await;
					}
				})
			})
			.await;
		},
	)));

	let baseline = crate::database::disposal::in_flight_count();
	let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
	let blocked_slot = slot_0.clone();
	let blocked_store = proxied_store.clone();
	let blocked_scope = scope.clone();
	let blocked_run = run.clone();
	let slot_0_task = tokio::spawn(crate::database::run_owner(crate::database::run_root(
		async move |outside| {
			run_under_drain_slot(outside, &blocked_slot, move |child| {
				Box::pin(async move {
					let leases = Arc::new(crate::bootstrap::worker_leases(&blocked_store));
					let step = Box::new(LockingStep {
						run: blocked_run,
						recovery: crate::bootstrap::recovery_store(&blocked_store),
						store: blocked_store,
						scope: blocked_scope,
						card,
						locked: Some(locked_tx),
					});
					let _ =
						aidash_harness::execution::advance(child, step, leases, Uuid::nil(), 60)
							.await;
				})
			})
			.await;
		},
	)));

	timeout(Duration::from_secs(5), locked_rx)
		.await
		.expect("slot 0 child must acquire Card lock")
		.unwrap();
	let pause = proxy.pause().await;

	let slot_0_sup = slot_0.lock().await.clone();
	let run_sup = proxied_store
		.run_drains
		.current_run_supervisor(run_id)
		.await
		.expect("admitted Run supervisor must exist");
	let replaced = Arc::new(AtomicUsize::new(0));
	let replaced_flag = Arc::clone(&replaced);
	let replace_slot = slot_0.clone();
	let mut replacement = Box::pin(crate::database::run_owner(crate::database::run_root(
		async move |outside| {
			run_under_drain_slot(outside, &replace_slot, move |_child| {
				Box::pin(async move {
					replaced_flag.fetch_add(1, Ordering::SeqCst);
				})
			})
			.await;
		},
	)));

	assert!(
		timeout(Duration::from_millis(200), &mut replacement)
			.await
			.is_err(),
		"slot 0 replacement must remain fenced while physical rollback is paused"
	);
	assert_eq!(replaced.load(Ordering::SeqCst), 0);
	timeout(Duration::from_secs(2), async {
		while crate::database::disposal::in_flight_count() == baseline {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("aborted slot 0 child must register its physical disposal hold");
	assert!(slot_0_sup.active_count() >= 1);
	assert!(run_sup.active_count() >= 1);

	let nowait_card = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(card)))
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::Nowait)
		.to_string(PostgresQueryBuilder);
	let mut observer = direct_store.pool.begin(&scope).await.unwrap();
	let locked = native::query_scalar::<Uuid>(&nowait_card)
		.scalar_one(&mut *observer)
		.await
		.expect_err("Card lock must remain held while slot 0 rollback is paused");
	observer.rollback().await.unwrap();
	assert!(
		locked.has_database_code("55P03"),
		"expected lock_not_available (55P03), got {locked:?}"
	);

	// Unaffected sibling slot 1 must keep running while slot 0 drains.
	let before_ticks = sibling_ticks.load(Ordering::SeqCst);
	timeout(Duration::from_secs(2), async {
		while sibling_ticks.load(Ordering::SeqCst) <= before_ticks {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("sibling slot 1 must remain live while slot 0 is draining");

	// Stop sibling cleanly while slot 0 is still fenced.
	stop_sibling_tx.send_replace(true);
	timeout(Duration::from_secs(2), sibling_task)
		.await
		.expect("sibling slot 1 must exit cleanly on stop")
		.unwrap();

	// Release rollback bytes: replacement and old slot 0 task finish cleanly
	// without an unpolled shutdown future stealing the FIFO slot_0 mutex.
	drop(pause);
	timeout(Duration::from_secs(5), replacement)
		.await
		.expect("slot 0 replacement must proceed after physical disposal");
	timeout(Duration::from_secs(5), slot_0_task)
		.await
		.expect("cancelled slot 0 task must exit cleanly after takeover")
		.unwrap();

	assert_eq!(replaced.load(Ordering::SeqCst), 1);
	assert_eq!(slot_0_sup.active_count(), 0);
	assert_eq!(run_sup.active_count(), 0);
	assert_eq!(crate::database::disposal::in_flight_count(), baseline);

	let mut observer = direct_store.pool.begin(&scope).await.unwrap();
	let unlocked = timeout(
		Duration::from_secs(1),
		native::query_scalar::<Uuid>(&nowait_card).scalar_one(&mut *observer),
	)
	.await
	.expect("NOWAIT Card lock must succeed immediately after disposal")
	.unwrap();
	assert_eq!(unlocked, card);
	observer.rollback().await.unwrap();

	// 3. Verify bootstrap::await_runtime_drains itself cannot overtake physical
	// disposal of a blocked slot 0 child (no competing replacement holding the lock).
	let (locked2_tx, locked2_rx) = tokio::sync::oneshot::channel();
	let shutdown_run_id = Uuid::new_v4();
	let mut shutdown_run = run.clone();
	shutdown_run.id = shutdown_run_id;
	shutdown_run.task_id = Uuid::new_v4();
	let blocked_slot2 = slot_0.clone();
	let blocked_store2 = proxied_store.clone();
	let blocked_scope2 = scope.clone();
	let slot_0_task2 = tokio::spawn(crate::database::run_owner(crate::database::run_root(
		async move |outside| {
			run_under_drain_slot(outside, &blocked_slot2, move |child| {
				Box::pin(async move {
					let leases = Arc::new(crate::bootstrap::worker_leases(&blocked_store2));
					let step = Box::new(LockingStep {
						run: shutdown_run,
						recovery: crate::bootstrap::recovery_store(&blocked_store2),
						store: blocked_store2,
						scope: blocked_scope2,
						card,
						locked: Some(locked2_tx),
					});
					let _ =
						aidash_harness::execution::advance(child, step, leases, Uuid::nil(), 60)
							.await;
				})
			})
			.await;
		},
	)));
	timeout(Duration::from_secs(5), locked2_rx)
		.await
		.expect("second slot 0 child must acquire Card lock")
		.unwrap();
	let pause2 = proxy.pause().await;
	let mut shutdown_drain = Box::pin(crate::bootstrap::await_runtime_drains(
		vec![p_activation_slot, p_terminal_slot, slot_0.clone()],
		proxied_store.run_drains.clone(),
	));
	assert!(
		timeout(Duration::from_millis(200), &mut shutdown_drain)
			.await
			.is_err(),
		"runtime shutdown drain must not overtake slot 0 physical disposal"
	);
	timeout(Duration::from_secs(2), async {
		while crate::database::disposal::in_flight_count() == baseline {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("aborted second slot 0 child must register its physical disposal hold");
	drop(pause2);
	timeout(Duration::from_secs(5), shutdown_drain)
		.await
		.expect("runtime shutdown drain must complete after physical disposal");
	timeout(Duration::from_secs(5), slot_0_task2)
		.await
		.expect("second cancelled slot 0 task must exit cleanly after shutdown drain")
		.unwrap();
	assert_eq!(crate::database::disposal::in_flight_count(), baseline);
	let mut observer = direct_store.pool.begin(&scope).await.unwrap();
	let unlocked2 = timeout(
		Duration::from_secs(1),
		native::query_scalar::<Uuid>(&nowait_card).scalar_one(&mut *observer),
	)
	.await
	.expect("NOWAIT Card lock must succeed immediately after shutdown drain")
	.unwrap();
	assert_eq!(unlocked2, card);
	observer.rollback().await.unwrap();
}

#[rstest::rstest]
#[case::delayed_after_claim(false)]
#[case::delayed_after_outer_drain(true)]
fn stale_older_claim_cannot_abort_newer_live_generation(
	#[case] delay_after_outer_drain: bool,
	database: DatabaseFuture,
) {
	run_settlement_test(database, move |database| {
		verify_stale_older_claim_cannot_abort_newer_live_generation(
			database,
			delay_after_outer_drain,
		)
	});
}

async fn verify_stale_older_claim_cannot_abort_newer_live_generation(
	database: DatabaseFixture,
	delay_after_outer_drain: bool,
) {
	use crate::apps::identity::services::interaction;
	use crate::database::visibility::VisibilityEpoch;
	use aidash_application::ports::{ExecutionRecoveryStore, execution::worker::WorkerStep};
	use aidash_domain::{Run, RunMetadata};
	use async_trait::async_trait;
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	use std::time::Duration;
	use tokio::time::timeout;

	database.tenant("acme").await;
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	let mut profile = (*store.capabilities.0).clone();
	profile.admission = true;
	profile.storage = database.recovery_directory.path().join("stale-claim");
	store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
	let f = database.federation(store.clone());
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = |kind: &str, id: &str, config: Value| {
		serde_json::from_value(json!({
			"kind": kind, "id": id, "version": "1.0.0", "name": {"en": id},
			"description": {"en": "Stale claim fence"}, "config": config
		}))
		.unwrap()
	};
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&tenant,
				entry(
					"model",
					"model",
					json!({
						"provider": "openai_compatible", "model_id": "fixture",
						"endpoint": "http://127.0.0.1:9/v1",
						"context_window": 128000, "provider_max_output_tokens": 4096,
						"modalities": ["text"], "cost": {}
					}),
				),
			)
			.await
	})
	.await
	.unwrap();
	let agent = test_root(async |outside| {
		f.registry
			.register(
				outside,
				&tenant,
				entry(
					"agent",
					"worker",
					json!({
						"model": {"id": "model", "version": "1.0.0"},
						"instructions": "Work", "bindings": [], "remove_default": []
					}),
				),
			)
			.await
	})
	.await
	.unwrap();
	crate::tenant_roots::approve_agent(&f, "acme", &agent).await;
	let authorization = crate::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let current =
		crate::database::test_root(async |outside| authorization.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut bundle = current.bundle;
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&crate::tenant_roots::default_node(&store, "acme").await,
	);
	authorization
		.replace("acme", current.revision, bundle, "deployment_administrator")
		.await
		.unwrap();
	let token = crate::tenant_roots::subject_credential(&store, "acme", "alice").await;
	let crate::authorization::identity::Actor::Subject(identity) =
		crate::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap()
	else {
		panic!("expected subject credential")
	};
	let _opened = crate::database::run_owner(crate::database::run_root(async |outside| {
		Box::pin(interaction::conducted(
			outside,
			&f,
			&identity,
			interaction::ConductedStart {
				title: "Stale claim fence",
				request: "Guard live generation B from delayed claim A",
				node: None,
				task_model: Some(aidash_domain::TaskModel {
					model: EntityRef {
						id: "model".into(),
						version: "1.0.0".into(),
					},
					reasoning_effort: None,
				}),
				playbooks: interaction::StartPlaybooks::Design,
				scratch_space_id: None,
				correction: None,
				share_intended: false,
				completion_review: None,
			},
		))
		.await
	}))
	.await
	.unwrap();

	// Actor A commits the initial lease (revision = rev_a, token = token_a).
	let token_a = Uuid::new_v4();
	let run_a = store.lease_run(token_a, 1).await.unwrap().unwrap();
	let a_admitted = if delay_after_outer_drain {
		Some(
			store
				.run_drains
				.try_claim_run(run_a.id, run_a.revision, token_a)
				.await
				.expect("actor A wins initial admission before delay"),
		)
	} else {
		None
	};

	// Lease expires; actor B commits a strictly newer DB claim (revision = rev_b > rev_a).
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let expired = crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::RunLeases,
		vec![crate::database::lock_order::LockKey::Uuid(run_a.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("until"),
					Expr::cust("CURRENT_TIMESTAMP - interval '5 seconds'"),
				)
				.and_where(Expr::col("run_id").eq(Expr::value(run_a.id)))
				.and_where(Expr::col("owner").eq(Expr::value(token_a)));
		},
	)
	.await
	.unwrap();
	assert_eq!(expired, 1, "only actor A's lease must expire");
	tx.commit().await.unwrap();
	let token_b = Uuid::new_v4();
	let run_b = store.lease_run(token_b, 30).await.unwrap().unwrap();
	assert_eq!(run_b.id, run_a.id);
	assert!(run_b.revision > run_a.revision);

	struct ActorStep {
		run: Run,
		recovery: crate::apps::execution::repositories::RecoveryRepository,
		entered: Option<tokio::sync::oneshot::Sender<()>>,
		release: Option<tokio::sync::oneshot::Receiver<()>>,
		completions: Arc<AtomicUsize>,
	}

	#[async_trait]
	impl WorkerStep for ActorStep {
		fn metadata(&self) -> RunMetadata {
			self.run.metadata()
		}
		fn recovery_store(&self) -> &dyn ExecutionRecoveryStore {
			&self.recovery
		}
		fn classify_failure(
			&self,
			error: aidash_application::Error,
		) -> aidash_application::recovery::ExecutionFailure {
			panic!("unexpected failure: {error:?}")
		}
		async fn cancel_scoped(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
			_: Uuid,
		) -> aidash_application::Result<bool> {
			Ok(false)
		}
		async fn admit(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
		) -> aidash_application::Result<()> {
			Ok(())
		}
		async fn invoke(
			&mut self,
			_: &mut aidash_application::OutsideTx,
			_: Uuid,
		) -> aidash_application::Result<()> {
			if let Some(entered) = self.entered.take() {
				let _ = entered.send(());
			}
			if let Some(release) = self.release.take() {
				release.await.unwrap();
			}
			self.completions.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}
		async fn finish_authority(
			&mut self,
			result: aidash_application::Result<()>,
		) -> aidash_application::Result<()> {
			result
		}
		async fn resume_visibility(
			&mut self,
			_outside: &mut aidash_application::OutsideTx,
		) -> aidash_application::Result<()> {
			Ok(())
		}
	}

	let b_admitted = store
		.run_drains
		.try_claim_run(run_b.id, run_b.revision, token_b)
		.await
		.expect("actor B with newer revision must be admitted");
	let b_supervisor = b_admitted.supervisor().clone();
	if let Some(ref a_adm) = a_admitted {
		assert!(a_adm.supervisor().is_draining());
		assert!(!b_supervisor.same_instance(a_adm.supervisor()));
	}
	let (b_entered_tx, b_entered_rx) = tokio::sync::oneshot::channel();
	let (b_release_tx, b_release_rx) = tokio::sync::oneshot::channel();
	let b_completions = Arc::new(AtomicUsize::new(0));
	let b_step = Box::new(ActorStep {
		run: run_b.clone(),
		recovery: crate::bootstrap::recovery_store(&store),
		entered: Some(b_entered_tx),
		release: Some(b_release_rx),
		completions: Arc::clone(&b_completions),
	});
	let b_leases = Arc::new(crate::bootstrap::worker_leases(&store));
	let b_task = tokio::spawn(crate::database::run_owner(crate::database::run_root(
		async move |outside| {
			aidash_harness::execution::advance_admitted(
				outside, b_admitted, b_step, b_leases, token_b, 30,
			)
			.await
		},
	)));

	timeout(Duration::from_secs(5), b_entered_rx)
		.await
		.expect("actor B must start")
		.unwrap();

	// Now resume delayed actor A (either before advance_leased or right after outer drain).
	let a_runs = Arc::new(AtomicUsize::new(0));
	match a_admitted {
		None => {
			let vis = crate::database::test_root(async |outside| {
				VisibilityEpoch::begin_for(outside, &store, "step").await
			})
			.await
			.unwrap();
			let harness = crate::apps::execution::services::runtime::Harness {
				federation: f.clone(),
			};
			let ran = crate::database::run_owner(crate::database::run_root(async move |outside| {
				harness.advance_leased(outside, run_a, token_a, vis).await
			}))
			.await
			.unwrap();
			assert!(!ran, "stale actor A must be rejected by advance_leased");
		}
		Some(a_adm) => {
			let a_step = Box::new(ActorStep {
				run: run_a.clone(),
				recovery: crate::bootstrap::recovery_store(&store),
				entered: None,
				release: None,
				completions: Arc::clone(&a_runs),
			});
			let a_leases = Arc::new(crate::bootstrap::worker_leases(&store));
			crate::database::run_owner(crate::database::run_root(async move |outside| {
				aidash_harness::execution::advance_admitted(
					outside, a_adm, a_step, a_leases, token_a, 30,
				)
				.await
			}))
			.await
			.unwrap();
		}
	}

	assert_eq!(a_runs.load(Ordering::SeqCst), 0);
	assert!(
		!b_supervisor.is_draining(),
		"delayed actor A must never seal or abort live actor B"
	);
	assert!(
		!b_task.is_finished(),
		"actor B must keep running until released"
	);
	assert!(
		store
			.renew_lease(
				&crate::apps::execution::repositories::worker::claimed(),
				run_b.id,
				token_b,
				30
			)
			.await
			.unwrap(),
		"actor B must retain and continue renewing its live DB lease"
	);

	b_release_tx.send(()).unwrap();
	timeout(Duration::from_secs(5), b_task)
		.await
		.expect("actor B must finish once released")
		.unwrap()
		.unwrap();
	assert_eq!(b_completions.load(Ordering::SeqCst), 1);
	assert_eq!(a_runs.load(Ordering::SeqCst), 0);
}
