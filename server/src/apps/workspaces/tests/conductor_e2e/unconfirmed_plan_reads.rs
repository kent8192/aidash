use super::*;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
struct PeerGate {
	silent: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl reinhardt::http::Middleware for PeerGate {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::http::Handler>,
	) -> reinhardt::http::ViewResult<reinhardt::Response> {
		if request.uri.path().starts_with("/federation/") && self.silent.load(Ordering::SeqCst) {
			return Ok(reinhardt::Response::new(
				http::StatusCode::SERVICE_UNAVAILABLE,
			));
		}
		next.handle(request).await
	}
}

#[rstest::fixture]
fn silent_switch() -> Arc<AtomicBool> {
	Arc::new(AtomicBool::new(false))
}

#[rstest::fixture]
fn silent_transform(
	#[default(Arc::new(AtomicBool::new(false)))] silent: Arc<AtomicBool>,
) -> common::RouterTransform {
	let gate = PeerGate { silent };
	Arc::new(move |router| router.with_middleware(gate.clone()))
}

fn plan_task(id: &str, deliverable: &str) -> Value {
	json!({
		"operation": "append",
		"task": {
			"id": id,
			"deliverable": deliverable,
			"completion_criteria": "Return a verified summary.",
			"topology": document(),
			"dependencies": []
		}
	})
}

async fn register_remote_discovery_peer(
	a: &Federation,
	a_app: &common::TestApplication,
	b: &Federation,
	b_app: &common::TestApplication,
	b_token: &str,
) -> (NodeAddress, NodeAddress) {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut entry = aidash_server::database::test_root(async |outside| {
		b.registry.get(outside, &tenant, "research", "1.0.0").await
	})
	.await
	.unwrap();
	entry.id = "remote-only".into();
	entry.binding_normalization = None;
	entry
		.description
		.insert("en".into(), "remote-private-metadata".into());
	test_root(async |outside| b.registry.register(outside, &tenant, entry).await)
		.await
		.unwrap();
	let b_node = common::default_node(&b.store, "acme").await;
	let a_node = common::default_node(&a.store, "acme").await;
	let (status, approved) = common::request(
		b_app,
		b_token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({
			"node": b_node.node,
			"entry": {"id": "remote-only", "version": "1.0.0"},
			"expected_revision": 0,
			"enabled": true
		}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	common::register_sender_only((b, b_app, "acme"), (a, "acme")).await;
	let issued = common::issued_credential(&b.store, "acme", "alice").await;
	let (status, map_body) = common::set_peer_mapping(
		b,
		"acme",
		"alice",
		json!({
			"node": b_node.node,
			"source_node": a_node,
			"source_subject": "alice",
			"credential_id": issued["credential"]["id"],
			"expected_revision": 0,
			"enabled": true
		}),
	)
	.await;
	assert_eq!(status, 200, "{map_body}");
	common::register_default_node((a, a_app, "acme"), (b, "acme")).await;
	(a_node, b_node)
}

fn script_participants_returning(scenario: &Scenario, return_remote: bool) {
	let responses = scenario.responses.clone();
	scenario.respond_with(move |request| {
		let is_participant = request["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		});
		let has_tools = request["tools"]
			.as_array()
			.is_some_and(|tools| !tools.is_empty());
		if !is_participant {
			if !has_tools {
				if request
					.to_string()
					.contains("Decide whether the new message continues")
				{
					return Some(say(
						r#"{"continues":true,"reason":"Follow-up continues the active plan."}"#,
					));
				}
				return Some(say(
					r#"{"verdict":"met","reason":"All planned work completed."}"#,
				));
			}
			return if responses.lock().unwrap().is_empty() {
				Some(say("Standing by."))
			} else {
				None
			};
		}
		if request["messages"]
			.as_array()
			.is_some_and(|msgs| msgs.iter().any(|msg| msg["role"] == "tool"))
		{
			return Some(say("Participant work completed."));
		}
		let raw = request["messages"].to_string();
		if raw.contains("remote-plan-task") {
			if return_remote {
				Some(call(
					"work_return",
					json!({"content": "remote verified", "result": "remote out"}),
				))
			} else {
				Some(say("Remote analysis finished without returning to root."))
			}
		} else {
			Some(call(
				"work_return",
				json!({"content": "local verified", "result": "local out"}),
			))
		}
	});
}

fn script_local_and_remote_participants(scenario: &Scenario) {
	script_participants_returning(scenario, true);
}

async fn attach_remote_registry_read_to_run(
	a: &Federation,
	run_id: Uuid,
	b: &Federation,
	b_node: &NodeAddress,
) {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let remote_entry = aidash_server::database::test_root(async |outside| {
		b.registry
			.get(outside, &tenant, "remote-only", "1.0.0")
			.await
	})
	.await
	.unwrap();
	let metadata = serde_json::to_value(&remote_entry).unwrap();
	let hash = aidash_domain::registry::rules::digest(&metadata);
	sqlx::query(
		"INSERT INTO authorization_run_remote_reads \
		 (run_id, tenant, node_id, entry_id, entry_version, digest, metadata, same_tenant, run_only) \
		 VALUES ($1, 'acme', $2, 'remote-only', '1.0.0', $3, $4, false, false)",
	)
	.bind(run_id)
	.bind(b_node.to_string())
	.bind(hash)
	.bind(metadata)
	.execute(a.store.pool.fixture_driver())
	.await
	.unwrap();
}

async fn latest_run_on_thread_or_child(a: &Federation, thread_id: Uuid) -> Option<(Uuid, String)> {
	let mut tx = a.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let found = sqlx::query_as(
		"SELECT id, phase::text FROM task_executions \
		 WHERE thread_id = $1 OR thread_id IN (SELECT id FROM threads WHERE card_thread_id = $1) \
		 ORDER BY updated_at DESC LIMIT 1",
	)
	.bind(thread_id)
	.fetch_optional(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	found
}

async fn attach_remote_registry_read(
	a: &Federation,
	card: &Value,
	b: &Federation,
	b_node: &NodeAddress,
	task_id: &str,
) -> String {
	let task_thread: Uuid = card["task_plan"]["results"]
		.as_array()
		.and_then(|list| {
			list.iter()
				.find(|r| r["task"] == task_id)
				.and_then(|r| r["thread"].as_str())
		})
		.or_else(|| card["task_plan"]["cards"][task_id].as_str())
		.and_then(|s| s.parse().ok())
		.unwrap_or_else(|| panic!("missing task thread for {task_id} in {card}"));
	let (run_id, _) = latest_run_on_thread_or_child(a, task_thread)
		.await
		.unwrap_or_else(|| panic!("missing run for task thread {task_thread}"));
	attach_remote_registry_read_to_run(a, run_id, b, b_node).await;
	task_thread.to_string()
}

async fn thread_card(app: &common::TestApplication, token: &str, thread: Uuid) -> Value {
	let (status, card) = common::get(app, token, &format!("/api/threads/{thread}/topology")).await;
	assert_eq!(status, 200, "{card}");
	card
}

async fn wait_for_thread_plan_results(
	app: &common::TestApplication,
	token: &str,
	thread: Uuid,
	worker: &Harness,
	requests: &Arc<Mutex<Vec<Value>>>,
	expected_tasks: &[&str],
) -> Value {
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let mut ticks = 0_u32;
	loop {
		let worked = worker.worker_once().await.unwrap();
		ticks += 1;
		if !worked || ticks.is_multiple_of(5) {
			let card = thread_card(app, token, thread).await;
			let results = card["task_plan"]["results"].as_array();
			let entries = card["task_plan"]["plan"]["entries"].as_object();
			let all_ready = expected_tasks.iter().all(|task_id| {
				let has_result =
					results.is_some_and(|list| list.iter().any(|r| r["task"] == *task_id));
				let is_finished = entries.is_some_and(|map| {
					map.get(*task_id).and_then(|e| e["execution"].as_str()) == Some("finished")
				});
				has_result && is_finished
			});
			if all_ready {
				return card;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"timed out waiting for {expected_tasks:?} plan results; card={card}; requests={:?}",
				requests.lock().unwrap()
			);
		}
		if !worked {
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		}
	}
}

async fn wait_for_plan_results(
	scenario: &Scenario,
	worker: &Harness,
	expected_tasks: &[&str],
) -> Value {
	let card = wait_for_thread_plan_results(
		&scenario.app,
		&scenario.token,
		scenario.thread,
		worker,
		&scenario.requests,
		expected_tasks,
	)
	.await;
	scenario.until(RunPhase::Completed).await;
	card
}

async fn setup_plan_scenario(
	a: Federation,
	aa: common::TestApplication,
	b: Federation,
	ba: common::TestApplication,
	ops: Vec<Value>,
	node_readable: bool,
) -> (Scenario, Harness, Value, Value, NodeAddress, NodeAddress) {
	let (b_policy, b_token) = common::bootstrap_subject(&b, &ba, "http://localhost:1").await;
	let scenario = Box::pin(Scenario::open_on(
		a.clone(),
		aa.clone(),
		false,
		node_readable,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal": "Coordinate local and remote reads."}),
			),
			call(
				"task_plan_apply",
				json!({"document": json!({"revision": 0, "operations": ops}).to_string()}),
			),
		],
		Start::Design,
	))
	.await;
	let (a_node, b_node) = register_remote_discovery_peer(&a, &aa, &b, &ba, &b_token).await;
	let mut a_bundle =
		serde_json::from_value(common::policy(a.config.deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut a_bundle, &a_node);
	let a_policy = json!(a_bundle);
	script_local_and_remote_participants(&scenario);
	let worker = Harness {
		federation: a.clone(),
	};
	(scenario, worker, a_policy, b_policy, a_node, b_node)
}

async fn answer_pending_human_request_for_run(
	runtime: &Federation,
	app: &common::TestApplication,
	token: &str,
	run_id: Uuid,
	answer: Value,
) {
	let mut tx = runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let question_id: Uuid = sqlx::query_scalar(
		"SELECT pending_human_request_id FROM task_executions \
		 WHERE id = $1 AND pending_human_request_id IS NOT NULL",
	)
	.bind(run_id)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (status, body) = common::post(
		app,
		token,
		&format!("/api/human-requests/{question_id}/answer"),
		answer,
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

async fn answer_pending_human_request(scenario: &Scenario, answer: Value) {
	answer_pending_human_request_for_run(
		&scenario.runtime,
		&scenario.app,
		&scenario.token,
		scenario.run,
		answer,
	)
	.await;
}

async fn setup_waiting_plan_scenario(
	a: Federation,
	aa: common::TestApplication,
	b: Federation,
	ba: common::TestApplication,
	ops: Vec<Value>,
	expected_tasks: &[&str],
) -> (
	Scenario,
	Harness,
	Value,
	Value,
	NodeAddress,
	NodeAddress,
	Value,
) {
	let (b_policy, b_token) = common::bootstrap_subject(&b, &ba, "http://localhost:1").await;
	let scenario = Box::pin(Scenario::open_on(
		a.clone(),
		aa.clone(),
		false,
		false,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal": "Coordinate local and remote reads."}),
			),
			call(
				"human_request",
				json!({"kind": "QUESTION", "prompt": "Ready to read plan?"}),
			),
		],
		Start::Design,
	))
	.await;
	let (a_node, b_node) = register_remote_discovery_peer(&a, &aa, &b, &ba, &b_token).await;
	let mut a_bundle =
		serde_json::from_value(common::policy(a.config.deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut a_bundle, &a_node);
	let a_policy = json!(a_bundle);
	script_participants_returning(&scenario, false);
	let worker = Harness {
		federation: a.clone(),
	};
	let root = scenario.until(RunPhase::Waiting).await;
	let authority = test_root(async |outside| {
		aidash_server::authorization::services::execution::StepAuthority::begin(outside, &a, &root)
			.await
	})
	.await
	.unwrap();
	let applied = authority
		.task_plan_call(
			&a,
			&root,
			"task_plan_apply",
			json!({"document": json!({"revision": 0, "operations": ops}).to_string()}),
			"setup-plan",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	drop(authority);
	let card_doc = scenario.card().await;
	let remote_card: Uuid =
		serde_json::from_value(card_doc["task_plan"]["cards"]["remote"].clone())
			.expect("remote subnode card");
	let _ = wait_for_run_on_thread_and_pause(&a, &worker, remote_card).await;
	let card = Box::pin(wait_for_thread_plan_results(
		&scenario.app,
		&scenario.token,
		scenario.thread,
		&worker,
		&scenario.requests,
		&["local"],
	))
	.await;
	let _ = expected_tasks;
	(scenario, worker, a_policy, b_policy, a_node, b_node, card)
}

#[rstest::rstest]
#[tokio::test]
async fn task_plan_read_distinguishes_refusal_silent_node_and_recovery(
	#[from(common::native_peer)] home: common::PeerFuture,
	#[from(silent_switch)] silent: Arc<AtomicBool>,
	#[from(silent_transform)]
	#[with(silent.clone())]
	_transform: common::RouterTransform,
	#[from(common::native_peer)]
	#[with("aidash://silent-plan-peer", _transform.clone())]
	receiver: common::PeerFuture,
) {
	let home = Box::pin(home).await;
	let receiver = Box::pin(receiver).await;
	let (a, a_url, a_schema) = home.runtime.parts();
	let (b, b_url, b_schema) = receiver.runtime.parts();
	let (scenario, worker, _a_policy, b_policy, _a_node, b_node, full) =
		Box::pin(setup_waiting_plan_scenario(
			a.clone(),
			home.application.clone(),
			b.clone(),
			receiver.application.clone(),
			vec![
				plan_task("local", "local-plan-task"),
				plan_task("remote", "remote-plan-task"),
			],
			&["local", "remote"],
		))
		.await;
	attach_remote_registry_read(&a, &full, &b, &b_node, "remote").await;
	let full = scenario.card().await;
	assert_eq!(full["unconfirmed"], json!(false), "{full}");
	assert_eq!(full["task_plan"]["unconfirmed"], json!(false), "{full}");
	assert!(
		full["task_plan"]["plan"]["entries"]["local"].is_object(),
		"{full}"
	);
	assert!(
		full["task_plan"]["plan"]["entries"]["remote"].is_object(),
		"{full}"
	);

	// 1. Confirmed refusal: hides affected remote Participant details without signaling outage or warning.
	let mut denied_b = b_policy.clone();
	denied_b["policies"].as_array_mut().unwrap().push(json!({
		"id": "deny-remote-registry",
		"effect": "deny",
		"subjects": {"ids": ["alice"]},
		"actions": ["registry.read"],
		"resources": {"kinds": ["agent"], "ids": ["remote-only"]}
	}));
	common::replace_policy(&b.store, "acme", denied_b).await;
	let refused = scenario.card().await;
	assert_eq!(refused["unconfirmed"], json!(false), "{refused}");
	assert_eq!(
		refused["task_plan"]["unconfirmed"],
		json!(false),
		"{refused}"
	);
	assert!(
		!refused["task_plan"]["plan"]["entries"]["local"]["members"]
			.as_array()
			.unwrap()
			.is_empty(),
		"{refused}"
	);
	assert_eq!(
		refused["task_plan"]["plan"]["entries"]["remote"]["members"],
		json!([]),
		"{refused}"
	);
	assert!(
		!refused["task_plan"]["results"]
			.as_array()
			.unwrap()
			.iter()
			.any(|r| r["task"] == "remote"),
		"{refused}"
	);

	// Restore refusal and verify full recovery.
	common::replace_policy(&b.store, "acme", b_policy).await;
	let recovered_refusal = scenario.card().await;
	assert_eq!(
		recovered_refusal["unconfirmed"],
		json!(false),
		"{recovered_refusal}"
	);
	assert!(
		!recovered_refusal["task_plan"]["plan"]["entries"]["remote"]["members"]
			.as_array()
			.unwrap()
			.is_empty(),
		"{recovered_refusal}"
	);

	// 2. Silent Node: Dashboard returns confirmed details + generic unconfirmed flag (no Node/Task/count leak);
	// Conductor task_plan_read never receives partial plan and enters ToolRetry.
	silent.store(true, Ordering::SeqCst);
	let partial = scenario.card().await;
	assert_eq!(partial["unconfirmed"], json!(true), "{partial}");
	assert_eq!(
		partial["task_plan"]["unconfirmed"],
		json!(true),
		"{partial}"
	);
	assert!(
		!partial["task_plan"]["plan"]["entries"]["local"]["members"]
			.as_array()
			.unwrap()
			.is_empty(),
		"{partial}"
	);
	assert_eq!(
		partial["task_plan"]["plan"]["entries"]["remote"]["members"],
		json!([]),
		"{partial}"
	);
	assert!(
		!partial["task_plan"]["results"]
			.as_array()
			.unwrap()
			.iter()
			.any(|r| r["task"] == "remote"),
		"{partial}"
	);
	assert!(
		!partial.to_string().contains("silent-plan-peer"),
		"{partial}"
	);
	// The counts do not tell which Node is silent, or how much is missing there.
	let rollup = &partial["task_plan"]["settlement_rollup"];
	assert!(
		rollup.is_object() && rollup.get("silent_nodes").is_none(),
		"{partial}"
	);

	scenario.responses.lock().unwrap().clear();
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("task_plan_read", json!({})));
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(say("Confirmed after recovery."));
	silent.store(false, Ordering::SeqCst);
	answer_pending_human_request(&scenario, json!({"ready": true})).await;
	silent.store(true, Ordering::SeqCst);
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		if run.recovery.retry.as_ref().is_some_and(|r| r.count >= 1) {
			assert_eq!(
				run.recovery.outage.as_ref().map(|o| o.service.as_str()),
				Some("Tool endpoint"),
				"{run:?}"
			);
			assert!(
				root_tool_result(&run, "task_plan_read").is_none(),
				"Conductor must never receive partial plan on silent Node: {run:?}"
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{run:?}");
		Box::pin(tick(&worker)).await;
	}

	// 3. Recovery clears unconfirmed flag on Dashboard and completes Conductor task_plan_read.
	silent.store(false, Ordering::SeqCst);
	let restored = scenario.card().await;
	assert_eq!(restored["unconfirmed"], json!(false), "{restored}");
	assert_eq!(
		restored["task_plan"]["unconfirmed"],
		json!(false),
		"{restored}"
	);
	assert!(restored["task_plan"]["plan"]["entries"]["remote"].is_object());

	let mut tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scenario.run,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					reinhardt::query::Expr::cust(
						"jsonb_set(pending, '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(scenario.run)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		if let Some(plan_result) = root_tool_result(&run, "task_plan_read") {
			assert_eq!(plan_result["unconfirmed"], json!(false), "{plan_result}");
			assert!(plan_result["plan"]["entries"]["local"].is_object());
			assert!(plan_result["plan"]["entries"]["remote"].is_object());
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{run:?}");
		Box::pin(tick(&worker)).await;
	}

	drop(receiver);
	common::cleanup(a, &a_url, &a_schema).await;
	common::cleanup(b, &b_url, &b_schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn dashboard_partial_read_with_zero_visible_entries_shows_unconfirmed_flag_and_clears(
	#[from(common::native_peer)] home: common::PeerFuture,
	#[from(silent_switch)] silent: Arc<AtomicBool>,
	#[from(silent_transform)]
	#[with(silent.clone())]
	_transform: common::RouterTransform,
	#[from(common::native_peer)]
	#[with("aidash://zero-entry-silent-peer", _transform.clone())]
	receiver: common::PeerFuture,
) {
	let home = Box::pin(home).await;
	let receiver = Box::pin(receiver).await;
	let (a, a_url, a_schema) = home.runtime.parts();
	let (b, b_url, b_schema) = receiver.runtime.parts();
	let (scenario, worker, mut a_policy, mut b_policy, a_node, b_node) =
		Box::pin(setup_plan_scenario(
			a.clone(),
			home.application.clone(),
			b.clone(),
			receiver.application.clone(),
			vec![plan_task("remote", "remote-plan-task")],
			true,
		))
		.await;
	let full = Box::pin(wait_for_plan_results(&scenario, &worker, &["remote"])).await;
	let remote = attach_remote_registry_read(&a, &full, &b, &b_node, "remote").await;
	let (member_run, _) = latest_run_on_thread_or_child(&a, remote.parse().unwrap())
		.await
		.unwrap();
	a_policy["subjects"]["bob"] = json!({"kind": "user"});
	common::replace_policy(&a.store, "acme", a_policy.clone()).await;
	b_policy["subjects"]["bob"] = json!({"kind": "user"});
	common::replace_policy(&b.store, "acme", b_policy).await;
	let _ = common::subject_credential(&b.store, "acme", "bob").await;
	let b_bob_issued = common::issued_credential(&b.store, "acme", "bob").await;
	let (map_status, map_body) = common::set_peer_mapping(
		&b,
		"acme",
		"bob",
		json!({
			"node": b_node.node,
			"source_node": a_node,
			"source_subject": "bob",
			"credential_id": b_bob_issued["credential"]["id"],
			"expected_revision": 0,
			"enabled": true
		}),
	)
	.await;
	assert_eq!(map_status, 200, "{map_body}");
	let bob_token = common::subject_credential(&a.store, "acme", "bob").await;

	let full = scenario.card().await;
	assert_eq!(full["task_plan"]["unconfirmed"], json!(false));

	silent.store(true, Ordering::SeqCst);
	let owner_partial = scenario.card().await;
	assert_eq!(owner_partial["unconfirmed"], json!(true), "{owner_partial}");
	assert_eq!(
		owner_partial["task_plan"]["unconfirmed"],
		json!(true),
		"{owner_partial}"
	);
	assert_eq!(
		owner_partial["task_plan"]["plan"]["entries"]["remote"]["members"],
		json!([]),
		"{owner_partial}"
	);
	assert_eq!(
		owner_partial["task_plan"]["results"],
		json!([]),
		"{owner_partial}"
	);

	// Non-owner reader with discovery permission sees zero entries + unconfirmed warning.
	let bob_partial = thread_card(&home.application, &bob_token, scenario.thread).await;
	assert_eq!(bob_partial["unconfirmed"], json!(true), "{bob_partial}");
	assert_eq!(
		bob_partial["task_plan"]["unconfirmed"],
		json!(true),
		"{bob_partial}"
	);
	assert_eq!(
		bob_partial["task_plan"]["plan"]["entries"],
		json!({}),
		"{bob_partial}"
	);

	// A refusal on the Run wins even when the Task source remains silent.
	let mut restricted = a_policy.clone();
	restricted["policies"].as_array_mut().unwrap().push(json!({
		"id": "deny-member-run",
		"effect": "deny",
		"subjects": {"ids": ["bob"]},
		"actions": ["run.read"],
		"resources": {"kinds": ["run"], "ids": [member_run.to_string()]}
	}));
	common::replace_policy(&a.store, "acme", restricted).await;
	let denied = thread_card(&home.application, &bob_token, scenario.thread).await;
	assert_eq!(denied["task_plan"]["plan"]["entries"], json!({}));
	assert_eq!(denied["task_plan"]["unconfirmed"], json!(false), "{denied}");
	common::replace_policy(&a.store, "acme", a_policy).await;

	silent.store(false, Ordering::SeqCst);
	let cleared = scenario.card().await;
	assert_eq!(cleared["unconfirmed"], json!(false), "{cleared}");
	assert_eq!(
		cleared["task_plan"]["unconfirmed"],
		json!(false),
		"{cleared}"
	);
	assert!(
		!cleared["task_plan"]["plan"]["entries"]["remote"]["members"]
			.as_array()
			.unwrap()
			.is_empty(),
		"{cleared}"
	);
	let bob_cleared = thread_card(&home.application, &bob_token, scenario.thread).await;
	assert_eq!(bob_cleared["unconfirmed"], json!(false), "{bob_cleared}");
	assert!(bob_cleared["task_plan"]["plan"]["entries"]["remote"].is_object());

	drop(receiver);
	common::cleanup(a, &a_url, &a_schema).await;
	common::cleanup(b, &b_url, &b_schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn undiscoverable_silent_node_preserves_disclosure_boundary_on_dashboard(
	#[from(common::native_peer)] home: common::PeerFuture,
	#[from(silent_switch)] silent: Arc<AtomicBool>,
	#[from(silent_transform)]
	#[with(silent.clone())]
	_transform: common::RouterTransform,
	#[from(common::native_peer)]
	#[with("aidash://hidden-peer", _transform.clone())]
	receiver: common::PeerFuture,
) {
	let home = Box::pin(home).await;
	let receiver = Box::pin(receiver).await;
	let (a, a_url, a_schema) = home.runtime.parts();
	let (b, b_url, b_schema) = receiver.runtime.parts();

	// World A: only a local confirmed task (no protected task on receiver exists at all).
	let (world_a_scenario, worker, mut a_policy, _b_policy, a_node, b_node) =
		Box::pin(setup_plan_scenario(
			a.clone(),
			home.application.clone(),
			b.clone(),
			receiver.application.clone(),
			vec![plan_task("local", "local-plan-task")],
			true,
		))
		.await;
	Box::pin(wait_for_plan_results(
		&world_a_scenario,
		&worker,
		&["local"],
	))
	.await;

	// World B: same setup on the same peer + protected "remote" task whose Run read from b_node.
	world_a_scenario.responses.lock().unwrap().clear();
	world_a_scenario.responses.lock().unwrap().extend([
		call("goal_propose", json!({"goal": "Protected read check."})),
		call(
			"task_plan_apply",
			json!({
				"document": json!({
					"revision": 0,
					"operations": [
						plan_task("local", "local-plan-task"),
						plan_task("remote", "remote-plan-task")
					]
				}).to_string()
			}),
		),
	]);
	let (status, opened_b) = common::post(
		&world_a_scenario.app,
		&world_a_scenario.token,
		"/api/threads",
		json!({
			"request": "Check the report.",
			"node": a_node.node,
			"task_model": {"model": {"id": "model", "version": "1.0.0"}}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened_b}");
	let world_b_thread: Uuid = serde_json::from_value(opened_b["id"].clone()).unwrap();
	let world_b_full = Box::pin(wait_for_thread_plan_results(
		&world_a_scenario.app,
		&world_a_scenario.token,
		world_b_thread,
		&worker,
		&world_a_scenario.requests,
		&["local", "remote"],
	))
	.await;
	let remote_thread = attach_remote_registry_read(&a, &world_b_full, &b, &b_node, "remote").await;

	// Grant bob broad thread access while denying bob `federation.discover` on `b_node`
	// and hiding "remote" subnode thread from bob (same access state as World A where "remote" is absent).
	a_policy["subjects"]["bob"] = json!({"kind": "user"});
	a_policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "bob-deny-discover-hidden-peer",
		"effect": "deny",
		"subjects": {"ids": ["bob"]},
		"actions": ["federation.discover"],
		"resources": {"kinds": ["node"], "ids": [b_node.to_string()]}
	}));
	let remote_subnode: String = world_b_full["task_plan"]["cards"]["remote"]
		.as_str()
		.unwrap()
		.to_owned();
	a_policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "bob-deny-remote-subnode",
		"effect": "deny",
		"subjects": {"ids": ["bob"]},
		"actions": ["thread.read"],
		"resources": {"kinds": ["thread"], "ids": [remote_subnode, remote_thread]}
	}));
	common::replace_policy(&a.store, "acme", a_policy).await;
	let bob_token = common::subject_credential(&a.store, "acme", "bob").await;

	silent.store(true, Ordering::SeqCst);

	let view_a = thread_card(&home.application, &bob_token, world_a_scenario.thread).await;
	let view_b = thread_card(&home.application, &bob_token, world_b_thread).await;

	// Unauthorized reader cannot tell absent protected task (World A) from silent source (World B).
	assert_eq!(view_a["unconfirmed"], json!(false), "{view_a}");
	assert_eq!(view_b["unconfirmed"], json!(false), "{view_b}");
	assert_eq!(view_a["task_plan"]["unconfirmed"], json!(false), "{view_a}");
	assert_eq!(view_b["task_plan"]["unconfirmed"], json!(false), "{view_b}");
	assert_eq!(view_a["can_write"], view_b["can_write"]);
	assert_eq!(
		view_a["task_plan"]["plan"]["entries"]
			.as_object()
			.unwrap()
			.keys()
			.collect::<Vec<_>>(),
		view_b["task_plan"]["plan"]["entries"]
			.as_object()
			.unwrap()
			.keys()
			.collect::<Vec<_>>(),
	);
	assert_eq!(
		view_a["task_plan"]["cards"]
			.as_object()
			.unwrap()
			.keys()
			.collect::<Vec<_>>(),
		view_b["task_plan"]["cards"]
			.as_object()
			.unwrap()
			.keys()
			.collect::<Vec<_>>(),
	);
	assert_eq!(
		view_a["task_plan"]["results"].as_array().unwrap().len(),
		view_b["task_plan"]["results"].as_array().unwrap().len(),
	);

	// Meanwhile alice (who can discover `b_node`) receives the unconfirmed warning on World B.
	let alice_b = thread_card(&home.application, &world_a_scenario.token, world_b_thread).await;
	assert_eq!(alice_b["unconfirmed"], json!(true), "{alice_b}");
	assert_eq!(
		alice_b["task_plan"]["unconfirmed"],
		json!(true),
		"{alice_b}"
	);

	drop(receiver);
	common::cleanup(a, &a_url, &a_schema).await;
	common::cleanup(b, &b_url, &b_schema).await;
}

async fn wait_for_run_on_thread_and_pause(
	a: &Federation,
	worker: &Harness,
	thread_id: Uuid,
) -> Uuid {
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	let (run_id, phase) = loop {
		if let Some((id, phase)) = latest_run_on_thread_or_child(a, thread_id).await {
			break (id, phase);
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"member run on {thread_id} never started"
		);
		Box::pin(tick(worker)).await;
	};
	if !matches!(phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED") {
		a.store
			.control(
				&TEST_FIXTURE,
				run_id,
				aidash_domain::RunControlAction::Pause,
			)
			.await
			.unwrap();
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
		loop {
			let run = aidash_server::database::test_root(async |outside| {
				a.store.run(outside, &TEST_FIXTURE, run_id).await
			})
			.await
			.unwrap();
			if run.control.as_str() == "PAUSED" {
				break;
			}
			assert!(tokio::time::Instant::now() < deadline, "{run:?}");
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	}
	run_id
}

#[rstest::rstest]
#[tokio::test]
async fn conductor_task_plan_read_retries_past_five_advances_journal_and_delivers_only_new_plan(
	#[from(common::native_peer)] home: common::PeerFuture,
	#[from(silent_switch)] silent: Arc<AtomicBool>,
	#[from(silent_transform)]
	#[with(silent.clone())]
	_transform: common::RouterTransform,
	#[from(common::native_peer)]
	#[with("aidash://retry-conductor-peer", _transform.clone())]
	receiver: common::PeerFuture,
) {
	let home = Box::pin(home).await;
	let receiver = Box::pin(receiver).await;
	let (a, a_url, a_schema) = home.runtime.parts();
	let (b, b_url, b_schema) = receiver.runtime.parts();
	let (_b_policy, b_token) =
		common::bootstrap_subject(&b, &receiver.application, "http://localhost:1").await;
	let scenario = Box::pin(Scenario::open_on(
		a.clone(),
		home.application.clone(),
		false,
		false,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal": "Coordinate local and remote reads."}),
			),
			call(
				"human_request",
				json!({"kind": "QUESTION", "prompt": "Ready to read plan?"}),
			),
		],
		Start::Design,
	))
	.await;
	let (_a_node, b_node) =
		register_remote_discovery_peer(&a, &home.application, &b, &receiver.application, &b_token)
			.await;
	let responses = scenario.responses.clone();
	scenario.respond_with(move |request| {
		let is_participant = request["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		});
		if is_participant {
			return Some(say("Still analyzing without returning."));
		}
		if request["tools"]
			.as_array()
			.is_none_or(|tools| tools.is_empty())
		{
			return Some(say(
				r#"{"verdict":"met","reason":"All planned work completed."}"#,
			));
		}
		if responses.lock().unwrap().is_empty() {
			Some(say("Standing by."))
		} else {
			None
		}
	});
	let worker = Harness {
		federation: a.clone(),
	};
	let root = scenario.until(RunPhase::Waiting).await;
	let authority = test_root(async |outside| {
		aidash_server::authorization::services::execution::StepAuthority::begin(outside, &a, &root)
			.await
	})
	.await
	.unwrap();
	let applied = authority
		.task_plan_call(
			&a,
			&root,
			"task_plan_apply",
			json!({"document": json!({"revision": 0, "operations": [plan_task("remote", "remote-plan-task")]}).to_string()}),
			"setup-waiting-remote",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	drop(authority);
	let card_doc = scenario.card().await;
	let remote_card: Uuid =
		serde_json::from_value(card_doc["task_plan"]["cards"]["remote"].clone())
			.expect("remote subnode card");
	let remote_run = wait_for_run_on_thread_and_pause(&a, &worker, remote_card).await;
	attach_remote_registry_read_to_run(&a, remote_run, &b, &b_node).await;

	// Silence peer BEFORE answering the human request so `task_plan_read` hits ToolRetry directly.
	scenario.responses.lock().unwrap().clear();
	scenario.requests.lock().unwrap().clear();
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("task_plan_read", json!({})));
	scenario.responses.lock().unwrap().push_back(call(
		"human_request",
		json!({"kind": "QUESTION", "prompt": "Ready for 24h outage check?"}),
	));
	silent.store(false, Ordering::SeqCst);
	answer_pending_human_request(&scenario, json!({"ready": true})).await;
	silent.store(true, Ordering::SeqCst);

	// Drive past 5 retries (up to attempt 6) without pausing/failing or returning partial plan.
	for attempt in 1..=6_u32 {
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
		loop {
			let run = aidash_server::database::test_root(async |outside| {
				a.store.run(outside, &TEST_FIXTURE, scenario.run).await
			})
			.await
			.unwrap();
			if run
				.recovery
				.retry
				.as_ref()
				.is_some_and(|r| r.count >= attempt)
			{
				assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
				assert_eq!(
					run.recovery.outage.as_ref().map(|o| o.service.as_str()),
					Some("Tool endpoint"),
					"{run:?}"
				);
				assert!(
					root_tool_result(&run, "task_plan_read").is_none(),
					"partial plan must never reach Conductor model on retry {attempt}"
				);
				break;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"retry {attempt}: {run:?}"
			);
			Box::pin(tick(&worker)).await;
		}
		if attempt < 6 {
			let mut retry_tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *retry_tx,
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(
					scenario.run,
				)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value_expr(
							reinhardt::query::Alias::new("pending"),
							reinhardt::query::Expr::cust(
								"jsonb_set(pending, '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
							),
						)
						.and_where(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
								.eq(reinhardt::query::Expr::value(scenario.run)),
						);
				},
			)
			.await
			.unwrap();
			retry_tx.commit().await.unwrap();
		}
	}

	// Advance PostgreSQL Task Plan state while the peer is still silent.
	let mut tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scenario.thread,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("task_plan"),
					reinhardt::query::Expr::cust(
						"jsonb_set(task_plan, '{plan,revision}', '7'::jsonb)",
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(scenario.thread)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Restore peer and wake attempt 7: Conductor re-reads PostgreSQL and delivers ONLY revision 7.
	silent.store(false, Ordering::SeqCst);
	let mut tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scenario.run,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					reinhardt::query::Expr::cust(
						"jsonb_set(pending, '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(scenario.run)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		if let Some(plan_result) = root_tool_result(&run, "task_plan_read") {
			assert_eq!(plan_result["plan"]["revision"], json!(7), "{plan_result}");
			assert_eq!(plan_result["unconfirmed"], json!(false), "{plan_result}");
			assert!(plan_result["plan"]["entries"]["remote"].is_object());
			assert!(run.recovery.outage.is_none(), "{run:?}");
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{run:?}");
		Box::pin(tick(&worker)).await;
	}
	scenario.until(RunPhase::Waiting).await;

	// Verify the 24-hour outage bound pauses a fresh Conductor Run on ToolRetry rather than retrying forever.
	scenario.responses.lock().unwrap().clear();
	scenario.responses.lock().unwrap().push_back(call(
		"goal_propose",
		json!({"goal": "Test 24h ToolRetry pause."}),
	));
	scenario.responses.lock().unwrap().push_back(call(
		"human_request",
		json!({"kind": "QUESTION", "prompt": "Ready for 24h outage check?"}),
	));
	let outage_thread_body = json!({
		"request": "Verify 24h ToolRetry outage pause.",
		"node": common::default_node(&a.store, "acme").await.node,
		"task_model": {"model": {"id": "model", "version": "1.0.0"}}
	});
	let (status, created) = common::post(
		&home.application,
		&scenario.token,
		"/api/threads",
		outage_thread_body,
	)
	.await;
	assert_eq!(status, 200, "{created}");
	let outage_thread: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	let outage_run_id = loop {
		if let Some(run) = aidash_server::database::test_root(async |outside| {
			a.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|r| r.thread_id == outage_thread && r.phase() == RunPhase::Waiting)
		{
			break run.id;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"outage run never reached Waiting"
		);
		Box::pin(tick(&worker)).await;
	};
	let outage_run = aidash_server::database::test_root(async |outside| {
		a.store.run(outside, &TEST_FIXTURE, outage_run_id).await
	})
	.await
	.unwrap();
	let authority = test_root(async |outside| {
		aidash_server::authorization::services::execution::StepAuthority::begin(
			outside,
			&a,
			&outage_run,
		)
		.await
	})
	.await
	.unwrap();
	let applied = authority
		.task_plan_call(
			&a,
			&outage_run,
			"task_plan_apply",
			json!({"document": json!({"revision": 0, "operations": [plan_task("remote", "remote-plan-task")]}).to_string()}),
			"setup-outage-remote",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	drop(authority);
	let outage_topo = thread_card(&home.application, &scenario.token, outage_thread).await;
	let outage_remote_card: Uuid =
		serde_json::from_value(outage_topo["task_plan"]["cards"]["remote"].clone()).unwrap();
	let outage_remote_run = wait_for_run_on_thread_and_pause(&a, &worker, outage_remote_card).await;
	attach_remote_registry_read_to_run(&a, outage_remote_run, &b, &b_node).await;

	scenario.responses.lock().unwrap().clear();
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("task_plan_read", json!({})));
	answer_pending_human_request_for_run(
		&a,
		&home.application,
		&scenario.token,
		outage_run_id,
		json!({"ready": true}),
	)
	.await;
	silent.store(true, Ordering::SeqCst);

	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, outage_run_id).await
		})
		.await
		.unwrap();
		if run.recovery.retry.is_some() && run.recovery.outage.is_some() {
			assert_eq!(
				run.recovery.outage.as_ref().map(|o| o.service.as_str()),
				Some("Tool endpoint"),
				"{run:?}"
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{run:?}");
		Box::pin(tick(&worker)).await;
	}
	let mut tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			outage_run_id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					reinhardt::query::Expr::cust(
						"jsonb_set(jsonb_set(pending, '{recovery,outage,started_at}', to_jsonb(clock_timestamp() - interval '24 hours 1 minute')), '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(outage_run_id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, outage_run_id).await
		})
		.await
		.unwrap();
		if run.control.as_str() == "PAUSED" {
			let events = test_root(async |outside| {
				a.store
					.events(outside, &TEST_FIXTURE, 0, Some(outage_thread), 200)
					.await
			})
			.await
			.unwrap();
			assert!(
				events
					.iter()
					.any(|event| event.kind == "execution.service_unavailable"),
				"{events:?}"
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{run:?}");
		Box::pin(tick(&worker)).await;
	}

	drop(receiver);
	common::cleanup(a, &a_url, &a_schema).await;
	common::cleanup(b, &b_url, &b_schema).await;
}
