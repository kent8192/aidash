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
fn run_settlement_test<F: std::future::Future<Output = ()> + 'static>(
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

	// `pass` invokes `dispatch_pending_for_thread`, which asserts open == 0.
	// Production opens `OutsideTx` at the task root before acquiring `Access`.
	let authority = crate::database::run_owner(crate::database::run_root(async |outside| {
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
		authority
	}))
	.await;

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
	let mut observed = Vec::new();
	{
		let mut result = Box::pin(crate::database::run_owner(crate::database::run_root(
			async |outside| {
				let access = super::super::super::access_for_run(&store, &reader.metadata(), true)
					.await
					.unwrap()
					.unwrap();
				let authority = super::super::super::WorkerAuthority {
					access: Arc::new(RwLock::new(access)),
					remote: None,
				};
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
				let access = Arc::try_unwrap(authority.access).ok().unwrap().into_inner();
				assert!(access.tx.is_active());
				access.finish(Ok(())).await.unwrap();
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
	}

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

#[rstest::rstest]
fn access_scoped_drops_transaction_before_after_commit_and_skips_on_rollback(
	database: DatabaseFuture,
) {
	run_settlement_test(database, verify_access_scoped_post_commit);
}

async fn verify_access_scoped_post_commit(database: DatabaseFixture) {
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
	profile.storage = database.recovery_directory.path().join("scoped-hook");
	store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
	let f = database.federation(store.clone());
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = |kind: &str, id: &str, config: Value| {
		serde_json::from_value(json!({
			"kind": kind, "id": id, "version": "1.0.0", "name": {"en": id},
			"description": {"en": "Access::scoped regression"}, "config": config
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
					"provider": "openai_compatible", "model_id": "fixture",
					"endpoint": "http://127.0.0.1:9/v1",
					"context_window": 128000, "provider_max_output_tokens": 4096,
					"modalities": ["text"], "cost": {}
				}),
			),
		)
		.await
		.unwrap();
	for id in ["feeder", "reader", "collector"] {
		let agent = f
			.registry
			.register(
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
			title: "Scoped post-commit",
			request: "Dispatch pending queue item after commit",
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
		},
	))
	.await
	.expect("start Conductor");
	let card = opened.thread;
	let root = opened.task.unwrap();
	let creator = store.lease_run(Uuid::new_v4(), 300).await.unwrap().unwrap();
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
	let item = pass(&store, &scope, card.id, false, root.id).await;

	// Case 1: Error return rolls back and skips after_commit.
	let rollback_err = crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &store, &identity, async |access| {
			assert_eq!(crate::database::provider_io::open(), 1);
			let state = super::super::saved(access, card.id).await?.unwrap();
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
			Ok(journal::read(&mut **tx, card.id).await?.unwrap())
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
			let state = super::super::saved(access, card.id).await?.unwrap();
			PendingStarts::remember(access, &f, &state, "pages")?;
			access.tx.try_native_mut()?.cancel_borrow();
			Ok(())
		})
		.await
	}))
	.await
	.expect_err("poisoned transaction must not commit");
	assert!(
		poison_err.to_string().contains("cancelled")
			|| matches!(poison_err, Error::Conflict(_) | Error::Forbidden),
		"unexpected poison error: {poison_err:?}"
	);
	assert_eq!(crate::database::provider_io::open(), 0);
	let after_poison = store
		.pool
		.scoped(&scope, async |tx| {
			Ok(journal::read(&mut **tx, card.id).await?.unwrap())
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
			assert!(super::super::teams::lock_open_root(access, card.id).await?);
			let state = super::super::saved(access, card.id).await?.unwrap();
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
			Ok(journal::read(&mut **tx, card.id).await?.unwrap())
		})
		.await
		.unwrap();
	assert_eq!(
		after_commit.state.queues["pages"].state.items[&item].status,
		QueueItemStatus::Running
	);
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
		task_group::{RunDrains, current_drain_supervisor},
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
		error: None,
		lease_owner: Some(Uuid::nil()),
		lease_until: None,
		updated_at: chrono::Utc::now(),
	};

	enum StepBehavior {
		HoldBridgeLock {
			store: Store,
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
		async fn cancel_scoped(&mut self, _: Uuid) -> aidash_application::Result<bool> {
			Ok(false)
		}
		async fn admit(&mut self) -> aidash_application::Result<()> {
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
					let run_sup = store.run_drains.slot(self.run.id).lock().await.clone();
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
		async fn resume_visibility(&mut self) -> aidash_application::Result<()> {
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
			store: proxied_store.clone(),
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

	let run_supervisor = proxied_store.run_drains.slot(run_id).lock().await.clone();
	assert!(run_supervisor.active_count() >= 1);

	let claims = Arc::new(AtomicUsize::new(0));
	let next_claims = Arc::clone(&claims);
	let next_store = proxied_store.clone();
	let next_run = run.clone();
	let mut replacement = Box::pin(async move {
		// Exact recovery fence executed by Harness::advance_leased before entering advance().
		let _ = RunDrains::drain_and_advance(&next_store.run_drains.slot(next_run.id)).await;
		let next_leases = Arc::new(crate::bootstrap::worker_leases(&next_store));
		let next_step = Box::new(BridgeStep {
			run: next_run,
			recovery: crate::bootstrap::recovery_store(&next_store),
			behavior: StepBehavior::RecordClaim(next_claims),
		});
		crate::database::run_owner(crate::database::run_root(async move |outside| {
			aidash_harness::execution::advance(outside, next_step, next_leases, Uuid::nil(), 60)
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
