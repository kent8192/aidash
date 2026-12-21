//! Pass admission and Task failure must survive a full Journal reload.
use super::super::journal;
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	NewTask,
	nodes::DeploymentId,
	topology::{self, journal::AppliedTopology},
};

async fn queue_card(database: &DatabaseFixture, entries: &[&str]) -> (Store, TenancyScope, Uuid) {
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
#[tokio::test]
async fn pass_reloads_one_execution_with_all_entries(
	#[case] entries: &[&str],
	#[case] carried: bool,
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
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
#[tokio::test]
async fn failed_item_task_on_the_card_requires_a_fresh_attempt(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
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
	};
	state
		.change_in(&store, &mut *tx, dispatch(task.id), "first".into())
		.await
		.unwrap();
	store
		.transition_in(&mut tx, task.id, task.revision, "alice", TaskStatus::Failed)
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
		item_task_key("k", "pages", &item, 1, 0),
		item_task_key("k", "pages", &item, 2, 0)
	);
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
		}],
	);
	progress
		.participant_outputs
		.insert("reader".into(), "stale".into());
	progress.pending_notices.push(PendingItemNotice {
		recipient: Some("reader".into()),
		messages: vec!["corrected".into()],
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
