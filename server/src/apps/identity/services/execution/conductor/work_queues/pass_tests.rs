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

fn test_federation(store: Store) -> Federation {
	let deployment = DeploymentId::parse("aidash://journal").unwrap();
	let registry = crate::registry::Registry::new(store.pool.clone(), &deployment).unwrap();
	let config = crate::config::Config {
		smtp: None,
		scratch_policy: Default::default(),
		egress_prices: Default::default(),
		credential_max_seconds: 90 * 24 * 60 * 60,
		deployment,
		endpoint: "http://localhost:8080".into(),
		database_url: "postgres://localhost/test".into(),
		nats_url: "nats://localhost:4222".into(),
		web_dir: "web/dist".into(),
		lease_seconds: 30,
		tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
			aidash_domain::offering::Offering::SelfHosted,
		),
		demo_data: false,
		oidc: None,
		sign_in: None,
		marketplace: crate::config::marketplace::MarketplaceSettings {
			endpoint: None,
			connections: Vec::new(),
			poll_seconds: 60,
		},
		common_auth: None,
		common_issuers: None,
		federation: true,
		deployment_key: None,
		tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
		preview: None,
		dashboard_origin: "http://localhost:3000".into(),
		transaction_seed_key: [7; 32],
		upload_expiry_seconds: 86_400,
	};
	Federation {
		sandbox: Default::default(),
		store,
		registry,
		config,
		client: reqwest::Client::new(),
		notify: std::sync::Arc::new(tokio::sync::Notify::new()),
	}
}

#[rstest::rstest]
#[tokio::test]
async fn dispatch_pending_for_thread_and_settlement_reject_open_transaction(
	#[future] database: DatabaseFixture,
) {
	use futures_util::FutureExt as _;
	use std::panic::AssertUnwindSafe;

	let database = database.await;
	let (store, scope, card) = queue_card(&database, &["reader"]).await;
	let f = test_federation(store.clone());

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

	let settle_err = AssertUnwindSafe(judge::drive_settlement(&f, &scope, card, false, None))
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
	judge::drive_settlement(&f, &scope, card, false, None)
		.await
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn conduct_and_home_complete_dispatch_outside_transaction(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::run_state::{ReadyState, RunState, encode};
	use aidash_domain::subnodes::SubnodeId;
	use reinhardt::query::OnConflict;
	use std::sync::Arc;
	use tokio::sync::RwLock;

	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	let f = test_federation(store.clone());
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let home_node = format!("{}/{}", store.deployment, node);
	let agent_subj = aidash_domain::entities::agent_subject(&home_node, "worker", "1.0.0");

	let conductor_subj = aidash_domain::entities::agent_subject(&home_node, "conductor", "1");

	let mut subjects = serde_json::Map::new();
	subjects.insert("alice".into(), json!({ "kind": "user" }));
	subjects.insert(agent_subj.clone(), json!({ "kind": "agent" }));
	subjects.insert(conductor_subj.clone(), json!({ "kind": "agent" }));
	crate::authorization::Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		"acme",
		0,
		serde_json::from_value(json!({
			"tenant": "acme",
			"subjects": subjects,
			"policies": [{
				"id": "allow-all",
				"effect": "allow",
				"subjects": { "any": true },
				"actions": ["*"],
				"resources": { "kinds": ["*"] }
			}]
		}))
		.unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();

	let card = store
		.create_thread(&scope, "alice", "Conduct ADR 0224")
		.await
		.unwrap();
	let sub_thread = store
		.create_thread(&scope, "alice", "Team thread")
		.await
		.unwrap();
	let task_input = |title: &str| NewTask {
		title: title.into(),
		description: title.into(),
		goal: None,
		task_model: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	let conductor_task = store
		.create_task(&scope, card.id, &task_input("Conductor"), "alice", None)
		.await
		.unwrap();
	let feeder_task = store
		.create_task(&scope, sub_thread.id, &task_input("Feeder"), "alice", None)
		.await
		.unwrap();
	store
		.transition(
			&scope,
			feeder_task.id,
			feeder_task.revision,
			"alice",
			TaskStatus::Running,
		)
		.await
		.unwrap();

	let credential = Uuid::new_v4();
	let conductor_run_id = Uuid::new_v4();
	let feeder_run_id = Uuid::new_v4();
	let subnode_id = Uuid::new_v4();
	let pending = encode(&RunState::Ready(ReadyState::default()), &Default::default()).unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("card_thread_id"), Expr::value(card.id))
			.and_where(Expr::col("id").eq(Expr::value(sub_thread.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	for thread_id in [card.id, sub_thread.id] {
		native::query(
			&Query::insert()
				.into_table(Alias::new("authorization_threads"))
				.columns(["thread_id", "tenant", "owner_subject"].map(Alias::new))
				.values_panic([
					Expr::value(thread_id),
					Expr::value("acme"),
					Expr::value("alice"),
				])
				.on_conflict(
					OnConflict::column(Alias::new("thread_id"))
						.do_nothing()
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	native::query(
		&Query::insert()
			.into_table(Alias::new("authorization_credentials"))
			.columns(
				[
					"id",
					"tenant",
					"subject",
					"token_hash",
					"created_at",
					"expires_at",
					"issued_by",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(credential),
				Expr::value("acme"),
				Expr::value("alice"),
				Expr::value(vec![1_u8; 32]),
				Expr::cust("clock_timestamp()"),
				Expr::cust("clock_timestamp() + interval '1 day'"),
				Expr::value("fixture"),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	for (run_id, task_id, thread_id, agent_id, agent_version) in [
		(
			conductor_run_id,
			conductor_task.id,
			card.id,
			"conductor",
			"1",
		),
		(
			feeder_run_id,
			feeder_task.id,
			sub_thread.id,
			"worker",
			"1.0.0",
		),
	] {
		native::query(
			&Query::insert()
				.into_table(Alias::new("task_executions"))
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(run_id),
					Expr::value("acme"),
					Expr::value(task_id),
					Expr::value(thread_id),
					Expr::value(node.as_str()),
					Expr::value(home_node.as_str()),
					Expr::value(agent_id),
					Expr::value(agent_version),
					Expr::value("READY"),
					Expr::value("ACTIVE"),
					Expr::value(pending.clone()),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	for (run_id, task_id, thread_id, subj) in [
		(
			conductor_run_id,
			conductor_task.id,
			card.id,
			&conductor_subj,
		),
		(feeder_run_id, feeder_task.id, sub_thread.id, &agent_subj),
	] {
		native::query(
			&Query::insert()
				.into_table(Alias::new("authorization_execution"))
				.columns(
					[
						"run_id",
						"task_id",
						"thread_id",
						"tenant",
						"credential_id",
						"root_subject",
						"subject_chain",
					]
					.map(Alias::new),
				)
				.values_expr(vec![
					Expr::value(run_id).into(),
					Expr::value(task_id).into(),
					Expr::value(thread_id).into(),
					Expr::value("acme").into(),
					Expr::value(credential).into(),
					Expr::value("alice").into(),
					Expr::cust(format!("ARRAY['alice', '{subj}']")).into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	native::query(
		&Query::insert()
			.into_table(Alias::new("subnodes"))
			.columns(
				[
					"id",
					"tenant",
					"node",
					"creator_run_id",
					"creator_task_id",
					"creator_agent_id",
					"creator_agent_version",
					"leader_agent_id",
					"leader_agent_version",
					"allowance",
					"thread_id",
					"title",
					"state",
					"created_at",
					"creation_key",
					"creation_fingerprint",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				Expr::value(subnode_id).into(),
				Expr::value("acme").into(),
				Expr::value(node.as_str()).into(),
				Expr::value(conductor_run_id).into(),
				Expr::value(conductor_task.id).into(),
				Expr::value("conductor").into(),
				Expr::value("1").into(),
				Expr::value("worker").into(),
				Expr::value("1.0.0").into(),
				Expr::value(json!({"tools": [], "secrets": []})).into(),
				Expr::value(sub_thread.id).into(),
				Expr::value("Team").into(),
				Expr::value("active").into(),
				Expr::cust("clock_timestamp()").into(),
				Expr::value("team-key").into(),
				Expr::value("team-fp").into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();

	let doc = topology::parse(
		&json!({
			"participants": [
				{"id": "feeder", "agent": "worker@1.0.0", "why": "Forward work"},
				{"id": "reader", "agent": "worker@1.0.0", "why": "Process queue item"}
			],
			"threads": [{
				"id": "feed",
				"participants": ["feeder", "reader"],
				"writers": ["feeder", "reader"],
				"pass": [["feeder", "reader"]],
				"ask": [],
				"why": "Forward work"
			}],
			"entry_points": ["feeder"],
			"exit_points": ["reader"],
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
	let mut state = Saved {
		document: doc.clone(),
		revision: 1,
		subnode: Some(SubnodeId(subnode_id)),
		stream: Some(journal::stream(&mut *tx, card.id).await.unwrap()),
		state: Default::default(),
		runtime: teams::Runtime::default(),
	};
	state
		.change(
			&mut *tx,
			JournalChange::TopologyApplied(Box::new(AppliedTopology {
				document: doc,
				conductor: conductor_run_id,
				links: Default::default(),
				bindings: Default::default(),
				limits: Default::default(),
			})),
			"apply".into(),
		)
		.await
		.unwrap();
	state.runtime.conductor = Some(conductor_run_id);
	state.runtime.members.insert(
		"feeder".into(),
		teams::Member {
			task: feeder_task.id,
			run: Some(feeder_run_id),
			pending: Vec::new(),
			allowance: Allowance::default(),
			agent: EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			receives_node_inputs: false,
			model: None,
			role_prompt: None,
			returned: false,
		},
	);
	state
		.runtime
		.work
		.handoff(&state.document, "Start batch")
		.unwrap();
	state.persist_in(&mut *tx, card.id).await.unwrap();
	tx.commit().await.unwrap();

	let run = store.run(&scope, feeder_run_id).await.unwrap();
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
	authority
		.conduct(
			&f,
			&run,
			"pass",
			json!({"content": "Hand off to queue"}),
			"pass-1",
		)
		.await
		.unwrap();
	assert_eq!(
		crate::database::provider_io::open(),
		1,
		"conduct must restore its authority transaction after dispatch"
	);

	// `work_return` hits the same dispatch boundary.
	authority
		.conduct(
			&f,
			&run,
			"work_return",
			json!({"content": "Done handing off"}),
			"return-1",
		)
		.await
		.unwrap();
	assert_eq!(crate::database::provider_io::open(), 1);

	// `Home::complete` with an active worker authority also dispatches with open == 0.
	let home = crate::federation::Home::new(f.clone(), run.clone())
		.with_authority(Some(authority.clone()));
	let key = run.completion_key();
	let completion = Completion::new(feeder_task.id, &key, "Completed".into(), None);
	home.complete(&key, &completion, &[]).await.unwrap();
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
}
