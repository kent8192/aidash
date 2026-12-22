//! Pass admission and Task failure must survive a full Journal reload.
use super::super::journal;
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, DatabaseFuture, database};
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
	assert_eq!(exec.history[0].operation, "pass");
	assert_eq!(
		exec.history[0].to.as_deref(),
		Some(expected.into_iter().collect::<Vec<_>>().join(",").as_str())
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
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", task.id)
		.await
		.unwrap();
	let mut state = journal::read(&mut *tx, card).await.unwrap().unwrap();
	let dispatch = |task| JournalChange::ItemDispatched {
		queue: "pages".into(),
		item: item.clone(),
		task,
		budget_refused: false,
		thread: None,
	};
	state
		.change_in(&store, &mut *tx, dispatch(task.id), "first".into())
		.await
		.unwrap();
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
		// The settlement names the table and locks the row (ADR 0231).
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
	let mut changes = vec![
		JournalChange::ParticipantJoined {
			participant: "feeder".into(),
			task: Uuid::new_v4(),
		},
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
	];
	changes.extend(
		items
			.iter()
			.map(|(item, task)| JournalChange::ItemDispatched {
				queue: "pages".into(),
				item: (*item).into(),
				task: *task,
				budget_refused: false,
				thread: None,
			}),
	);
	for (index, change) in changes.into_iter().enumerate() {
		state
			.change_in(&env.store, &mut *tx, change, format!("seed-{index}"))
			.await
			.unwrap();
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
		1,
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
		messages: vec!["corrected".into()],
		pieces: Vec::new(),
	});
	reset_attempt_progress(&mut progress, true);
	assert!(progress.participant_outputs.is_empty());
	assert!(progress.delivered_files.is_empty());
	assert_eq!(progress.files["reader"][0].source, source);
	assert_eq!(progress.pending_notices[0].messages, ["corrected"]);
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
		1,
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

	let dispatch_err = AssertUnwindSafe(dispatch_pending_for_thread(&f, &scope, card))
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

	let settle_err = AssertUnwindSafe(Box::pin(judge::drive_settlement(
		&f, &scope, card, false, None,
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
	dispatch_pending_for_thread(&f, &scope, card).await.unwrap();
	Box::pin(judge::drive_settlement(&f, &scope, card, false, None))
		.await
		.unwrap();
}

#[rstest::rstest]
fn conduct_and_home_complete_dispatch_outside_transaction(database: DatabaseFuture) {
	run_settlement_test(database, exercise_queue);
}

async fn exercise_queue(database: DatabaseFixture) {
	use crate::apps::identity::services::interaction;
	use reinhardt::test::{fixtures::server::test_server_guard, stub::StubRouter};
	use std::sync::Arc;
	use tokio::sync::RwLock;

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
	f.registry
		.register(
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
		.unwrap();
	for id in ["feeder", "reader", "collector"] {
		let config = json!({
			"model":{"id":"model","version":"1.0.0"},
			"instructions":"Work","bindings":[],"remove_default":[]
		});
		let agent = f
			.registry
			.register(&tenant, entry("agent", id, config))
			.await
			.unwrap();
		crate::tenant_roots::approve_agent(&f, "acme", &agent).await;
	}
	let authorization = crate::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let current = authorization.snapshot("acme").await.unwrap();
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
		authorization.authenticate(&token).await.unwrap()
	else {
		panic!("expected subject credential")
	};
	let opened = Box::pin(interaction::conducted(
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
		},
	))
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
		let task = store.task(&scope, id).await.unwrap();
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
	let run = store.run(&scope, feeder_run_id).await.unwrap();
	let feeder_task = start(run.task_id).await;
	let access = super::super::super::access_for_run(&store, &run.metadata(), true)
		.await
		.unwrap()
		.unwrap();
	let authority = super::super::super::WorkerAuthority {
		access: Arc::new(RwLock::new(access)),
		remote: None,
	};
	assert_eq!(
		crate::database::provider_io::open(),
		1,
		"worker authority starts with one open transaction"
	);

	// `pass` invokes `dispatch_pending_for_thread`, which asserts open == 0.
	Box::pin(authority.conduct(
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
	Box::pin(home.complete(&key, &completion, &[]))
		.await
		.unwrap();
	drop(home);
	assert_eq!(
		crate::database::provider_io::open(),
		1,
		"Home::complete must restore its authority transaction after dispatch"
	);

	let access = Arc::try_unwrap(authority.access)
		.ok()
		.expect("no dangling authority handle")
		.into_inner();
	access.finish(Ok(())).await.unwrap();
	assert_eq!(crate::database::provider_io::open(), 0);

	let mut tx = store.pool.begin(&scope).await.unwrap();
	let saved = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
	let queue = &saved.state.queues["pages"];
	assert_eq!(queue.executions.len(), 1);
	let (item, exec) = queue.executions.iter().next().unwrap();
	let reader_id = exec.participants["reader"].run.unwrap();
	tx.commit().await.unwrap();
	let reader = store.run(&scope, reader_id).await.unwrap();
	start(reader.task_id).await;
	let access = super::super::super::access_for_run(&store, &reader.metadata(), true)
		.await
		.unwrap()
		.unwrap();
	let authority = super::super::super::WorkerAuthority {
		access: Arc::new(RwLock::new(access)),
		remote: None,
	};
	assert_eq!(crate::database::provider_io::open(), 1);
	let mut observed = Vec::new();
	{
		let mut result = Box::pin(authority.conduct(
			&f,
			&reader,
			"work_return",
			json!({"content":"Page one transcribed"}),
			"return-1",
		));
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
	}

	assert_eq!(crate::database::provider_io::open(), 1);
	let access = Arc::try_unwrap(authority.access).ok().unwrap().into_inner();
	assert!(access.tx.is_active());
	access.finish(Ok(())).await.unwrap();
	assert_eq!(crate::database::provider_io::open(), 0);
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
