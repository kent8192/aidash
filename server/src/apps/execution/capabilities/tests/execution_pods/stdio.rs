//! One stdio MCP session per Run, from discovery through teardown (ADR 0073).
use super::*;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::agent_plugin::{
	self, AgentPluginRef, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile, PluginName, ServerName,
	model_alias,
};
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt_test::msw::MockResponse;

const PLUGIN: &str = "pod-tools";
const SERVER: &str = "notes";
const VERSION: &str = "2.0.0";
const SOURCE: &str = "https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567";

async fn attach_plugin(p: &mut Pod) {
	let file = |path: &str, value: Value| PluginFile {
		path: path.to_owned(),
		bytes: value.to_string().into_bytes(),
	};
	let files = [
		file(
			"plugin.json",
			json!({"$schema":PLUGIN_SCHEMA,"name":PLUGIN,"version":"1.0.0"}),
		),
		file(
			"mcp.json",
			json!({"$schema":MCP_SCHEMA,"mcpServers":{SERVER:{"type":"stdio","command":"./notes.sh"}}}),
		),
		PluginFile {
			path: "notes.sh".into(),
			bytes: b"#!/bin/sh\nexit 0\n".to_vec(),
		},
	];
	let loaded = agent_plugin::load(&files).unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut tx =
		p.f.store
			.pool
			.begin(&TenancyScope::Tenant(tenant.clone()))
			.await
			.unwrap();
	aidash_server::apps::registry::repositories::agent_plugins::insert(
		&mut *tx,
		SOURCE,
		&loaded,
		&files,
		&[],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let node = aidash_domain::nodes::NodeName::derived("acme");
	p.policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme"),
		"research",
		VERSION,
	)] = json!({"kind":"agent", "node":node});
	common::replace_policy(&p.f.store, "acme", p.policy.clone()).await;

	let mut entry =
		crate::common::registry_entry(&p.f.registry, &tenant, "research", "1.1.0").await;
	entry.version = VERSION.into();
	entry.binding_normalization = None;
	entry.config["agent_plugins"] = json!([AgentPluginRef::of(&loaded, SOURCE)]);
	let (status, result) = p.post("/api/registry", json!(entry)).await;
	assert_eq!(status, 200, "{result}");
	let (status, result) = p
		.post(
			"/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":"research","version":VERSION},
				"expected_revision":0,"enabled":true,"scope":"node"}),
		)
		.await;
	assert_eq!(status, 200, "{result}");
}

fn seed_plugin_data(p: &Pod, run: Uuid) {
	let plugin_name = PluginName::try_from(PLUGIN.to_owned()).unwrap();
	p.runner.lock().files.insert(
		format!(
			"{}/state.json",
			aidash_domain::agent_plugin::stdio_session::plugin_data(run, &plugin_name)
		),
		br#"{"saved":true}"#.to_vec(),
	);
}

fn assert_saved_plugin_data(p: &Pod, agent: &str) {
	let path = format!(
		"{}/{PLUGIN}",
		agent_plugin::stdio_session::saved_data_directory(agent)
	);
	let state = p.runner.lock();
	let saved = agent_plugin::stdio_session::unpack_data(&state.files[&path]).unwrap();
	assert_eq!(
		saved,
		vec![PluginFile {
			path: "state.json".to_owned(),
			bytes: br#"{"saved":true}"#.to_vec(),
		}]
	);
}

fn serve_notes_plugin(p: &Pod) {
	p.runner.route("/v2/mcp/start", |_, body| {
		MockResponse::json(json!({"operation_id":body["operation_id"]}))
	});
	p.runner.route("/v2/mcp/call", |_, body| {
		let message = &body["message"];
		let result = match message["method"].as_str() {
			Some("initialize") => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
			Some("notifications/initialized") => return MockResponse::json(json!({"message":{}})),
			Some("tools/list") => {
				json!({"tools":[{"name":"lookup","inputSchema":{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}}]})
			}
			Some("tools/call") => json!({"content":[{"type":"text","text":message["params"]["arguments"]["q"]}]}),
			other => panic!("unexpected MCP method {other:?}"),
		};
		MockResponse::json(json!({"message":{"jsonrpc":"2.0","id":message["id"],"result":result}}))
	});
	p.runner.route("/v2/mcp/stop", |_, body| {
		MockResponse::json(json!({"operation_id":body["operation_id"],"status":"stopped"}))
	});
}

#[rstest::rstest]
#[tokio::test]
async fn a_run_reuses_its_stdio_session_and_stops_it_at_completion(#[future] pod: Pod) {
	let mut p = pod.await;
	attach_plugin(&mut p).await;
	let run = p.admit_version(VERSION).await;
	seed_plugin_data(&p, run.id);
	let discovery = CapabilityWorker::start(&p);
	let space = p.scratch_space(&run).await;
	serve_notes_plugin(&p);
	p.runner.route("/v2/mcp/stop_run", |_, _| {
		MockResponse::json(json!({"stopped": []}))
	});

	let alias = model_alias(
		&PluginName::try_from(PLUGIN.to_owned()).unwrap(),
		&ServerName::try_from(SERVER.to_owned()).unwrap(),
		"lookup",
	);
	p.runner.script([
		call("capability_load", json!({"alias": alias})),
		call(&alias, json!({"q":"first note"})),
		call(&alias, json!({"q":"second note"})),
	]);

	// Transfer the lease after discovery. The old worker's local terminal state
	// must not tear down the session now owned by the recovery worker.
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	tokio::time::timeout(Duration::from_secs(180), async {
		while p.runner.bodies("/v2/mcp/start").is_empty() {
			if !harness.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			assert!(
				!aidash_server::database::test_root(async |outside| p
					.f
					.store
					.run(outside, &TEST_FIXTURE, run.id)
					.await)
				.await
				.unwrap()
				.phase()
				.is_terminal()
			);
		}
	})
	.await
	.expect("stdio session was opened");
	// Stop the Layer machine while the fixture presents a terminal Task.
	discovery.stop().await;
	lose_terminal_save(&p, &run, &harness).await;
	let _worker = CapabilityWorker::start(&p);
	let current = p.drive(run.id).await;

	assert_eq!(current.phase(), aidash_server::domain::RunPhase::Completed);
	let outputs: Vec<_> = tool_results(&current)
		.into_iter()
		.filter_map(|(name, result)| (name == alias).then_some(result))
		.collect();
	assert_eq!(outputs.len(), 2, "{outputs:?}");
	for (output, expected) in outputs.iter().zip(["first note", "second note"]) {
		assert!(output.to_string().contains(expected), "{output}");
	}
	let starts = p.runner.bodies("/v2/mcp/start");
	assert_eq!(starts.len(), 1, "{starts:?}");
	let start = &starts[0];
	assert_eq!(start["run_id"], run.id.to_string());
	assert_eq!(start["scratch_space_id"], space.to_string());
	assert!(
		start["proxy_credential"]
			.as_str()
			.is_some_and(|value| !value.is_empty())
	);
	assert!(
		start["plugin_data"]
			.as_str()
			.unwrap()
			.contains(&run.id.to_string())
	);
	assert!(p.runner.bodies("/v2/files/write").iter().any(|write| {
		write["path"].as_str().unwrap().ends_with("/notes.sh") && write["mode"] == 0o755
	}));
	let calls = p.runner.bodies("/v2/mcp/call");
	assert!(
		calls
			.iter()
			.all(|body| body["operation_id"] == start["operation_id"])
	);
	let methods: Vec<_> = calls
		.iter()
		.map(|body| body["message"]["method"].as_str().unwrap())
		.collect();
	assert_eq!(
		methods,
		[
			"initialize",
			"notifications/initialized",
			"tools/list",
			"tools/call",
			"tools/call"
		]
	);
	let stops = p.runner.bodies("/v2/mcp/stop");
	assert_eq!(stops.len(), 1);
	assert_saved_plugin_data(&p, &run.agent_id);
	assert_eq!(stops[0]["operation_id"], start["operation_id"]);
	assert_eq!(stops[0]["placement"]["task_id"], run.task_id.to_string());
	p.close().await;
}

async fn set_home_status(p: &Pod, task: Uuid, status: &str) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut tx = p.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::execute_update_for_mode(
		&mut *tx,
		LockResource::Tasks,
		vec![LockKey::Uuid(task)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", status.to_owned())
				.and_where(Expr::col("id").eq(Expr::value(task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn lose_terminal_save(
	p: &Pod,
	run: &aidash_server::domain::Run,
	harness: &aidash_server::harness::Harness,
) {
	// Simulate a Home whose Task already ended. Executor must reconcile it,
	// without collecting a deliverable (which would close the session early).
	let pool = p.f.store.pool.fixture_driver();
	let prior: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
		.bind(run.task_id)
		.fetch_one(pool)
		.await
		.unwrap();
	set_home_status(p, run.task_id, "COMPLETED").await;

	// run_end_in reads the settlement after the in-memory terminal mutation
	// and before the fenced UPDATE. Only the fixture schema is locked.
	let mut barrier = pool.begin().await.unwrap();
	sqlx::query("LOCK TABLE execution_task_settlements IN ACCESS EXCLUSIVE MODE")
		.execute(&mut *barrier)
		.await
		.unwrap();
	let mut worker = Box::pin(harness.worker_once());
	let revoke = async {
		loop {
			// PostgreSQL caches activity snapshots for the transaction.
			sqlx::query("SELECT pg_stat_clear_snapshot()")
				.execute(&mut *barrier)
				.await
				.unwrap();
			let saving: bool = sqlx::query_scalar(
				"SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid)
				 WHERE l.relation = 'execution_task_settlements'::regclass AND NOT l.granted
				   AND pg_backend_pid() = ANY(pg_blocking_pids(l.pid))
				   AND a.query ILIKE '%attempt_id%')",
			)
			.fetch_one(&mut *barrier)
			.await
			.unwrap();
			if saving {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		// The separate lease clock can be withdrawn while the save holds the Run row.
		let owner: Uuid =
			sqlx::query_scalar("DELETE FROM run_leases WHERE run_id = $1 RETURNING owner")
				.bind(run.id)
				.fetch_one(&mut *barrier)
				.await
				.unwrap();
		barrier.commit().await.unwrap();
		owner
	};
	let old = tokio::select! {
		result = &mut worker => panic!("worker skipped the terminal save barrier: {result:?}"),
		owner = tokio::time::timeout(Duration::from_secs(60), revoke) => owner.expect("worker reached terminal save"),
	};
	assert!(
		tokio::time::timeout(Duration::from_secs(60), worker)
			.await
			.unwrap()
			.unwrap()
	);
	// The failed worker has finished authority. Restore the live Home and
	// claim the same nonterminal Run before inspecting the Runner.
	set_home_status(p, run.task_id, &prior).await;
	p.f.store
		.release_lease(&TEST_FIXTURE, run.id, old)
		.await
		.unwrap();
	let recovery = Uuid::new_v4();
	let recovered = p.f.store.lease_run(recovery, 60).await.unwrap().unwrap();
	assert_eq!(recovered.id, run.id);
	assert!(!recovered.phase().is_terminal());
	// Wait for any close mistakenly queued by finish_authority. A momentary
	// empty HTTP log would otherwise race the detached task.
	let slot = p.f.store.run_drains.service_slot("plugin_session_close");
	{
		let mut supervisor = slot.lock().await;
		let drained = tokio::time::timeout(Duration::from_secs(60), supervisor.drain())
			.await
			.unwrap();
		*supervisor = supervisor.next_generation(drained).unwrap();
	}
	assert!(p.runner.bodies("/v2/mcp/stop").is_empty());
	assert!(p.runner.bodies("/v2/mcp/stop_run").is_empty());
	p.f.store
		.release_lease(&TEST_FIXTURE, run.id, recovery)
		.await
		.unwrap();
}

async fn assert_step_released(store: &aidash_server::store::Store, run: Uuid) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
	let pool = store.pool.fixture_driver();
	// The fixture owns a database, with the tables in its default schema.
	// Count only step transactions, excluding unrelated capability maintenance.
	tokio::time::timeout(Duration::from_secs(15), async {
		let held: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a USING (pid)
			 WHERE a.datname = current_database() AND a.application_name LIKE '%/step'
			   AND l.granted AND l.relation IN ('authorization_execution'::regclass,
			       'task_executions'::regclass, 'tasks'::regclass, 'threads'::regclass)",
		)
		.fetch_one(pool)
		.await
		.unwrap();
		assert_eq!(held, 0, "worker still holds locks at browser_stop");
		// Also prove the row exists and can be locked independently of session labels.
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let locked: Uuid = lock_order::scalar_one(
			&mut tx,
			LockResource::AuthorizationExecution,
			vec![LockKey::Uuid(run)],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			Query::select()
				.column(Alias::new("run_id"))
				.from(Alias::new("authorization_execution"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await
		.expect("the step released this Run's authority before browser_stop");
		tx.commit().await.unwrap();
		assert_eq!(locked, run);
	})
	.await
	.expect("checking step locks during browser_stop");
}

fn cookie_state(value: &str) -> Value {
	json!({
		"cookies": [{
			"name": "sid",
			"value": value,
			"domain": ".example.com",
			"path": "/",
			"expires": -1,
			"httpOnly": true,
			"secure": true,
			"sameSite": "Lax"
		}],
		"origins": []
	})
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_teardown_ends_step_lease_before_runner_stop_and_exports_browser_signin_before_stdio_stop(
	#[future] pod: Pod,
) {
	use aidash_application::site_signins::{Service, SiteSignins as _};
	use aidash_server::apps::identity::repositories::{
		secret_store::PostgresStore, site_signins::NativeRepository,
	};
	use reinhardt_test::msw::{InterceptedRequest, rest};
	use std::collections::BTreeSet;
	use std::sync::Mutex;

	struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
	impl Drop for ReleaseOnDrop {
		fn drop(&mut self) {
			if let Some(tx) = self.0.take() {
				let _ = tx.send(());
			}
		}
	}

	let mut p = pod.await;
	let secret_store = Arc::new(
		aidash_server::database::test_root(async |outside| {
			PostgresStore::new(
				outside,
				p.f.store.control_pool.clone(),
				"22".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	let site_signins = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: p.f.store.control_pool.clone(),
		}),
		store: secret_store.clone(),
		reader: Some(secret_store),
	});
	p.f.store.site_signins = Some(site_signins.clone());
	p.app.context.set_singleton(p.f.clone());
	aidash_server::database::test_root(async |outside| {
		site_signins
			.save(
				outside,
				"acme",
				"alice",
				None,
				&cookie_state("prior-secret"),
			)
			.await
	})
	.await
	.unwrap();

	attach_plugin(&mut p).await;
	let _worker = CapabilityWorker::start(&p);

	let mcp_stopped_runs: Arc<Mutex<BTreeSet<String>>> = Arc::default();
	let teardown_events: Arc<Mutex<Vec<(String, &'static str)>>> = Arc::default();
	let (browser_stop_entered_tx, browser_stop_entered_rx) =
		std::sync::mpsc::channel::<(String, std::sync::mpsc::Sender<()>)>();
	let browser_stop_entered_rx = Arc::new(Mutex::new(browser_stop_entered_rx));

	p.runner.route("/v2/browser/start", |_, _| {
		MockResponse::json(json!({"handover_port": 9222, "handover_token": "fixture-token"}))
	});
	p.runner.route("/v2/browser/call", |_, _| {
		MockResponse::json(json!({
			"content": [{"type": "text", "text": "signed-in snapshot"}],
			"is_error": false
		}))
	});
	{
		let mcp_stopped_runs = mcp_stopped_runs.clone();
		let teardown_events = teardown_events.clone();
		let entered_tx = browser_stop_entered_tx.clone();
		// Register directly on `p.runner.worker` so `FakeRunner::state` is never held
		// while this slow stop handler waits for the observer's PostgreSQL checks.
		p.runner
			.worker
			.handle(rest::post("/v3/tasks/:task/browser/stop").respond_with(
				move |request: &InterceptedRequest| {
					let body = request.body_json::<Value>().unwrap_or(Value::Null);
					let run_id = body["run_id"].as_str().unwrap().to_owned();
					teardown_events
						.lock()
						.unwrap()
						.push((run_id.clone(), "browser_stop"));
					let (resume_tx, resume_rx) = std::sync::mpsc::channel();
					let _ = entered_tx.send((run_id.clone(), resume_tx));
					tokio::task::block_in_place(|| {
						resume_rx.recv_timeout(Duration::from_secs(30)).expect(
							"observer verified open transactions and released browser_stop",
						);
					});
					// Runner guest `mcp_stop_run` kills every MCP session of the Run,
					// including the browser's supervisor, so export fails if stdio closed first.
					if mcp_stopped_runs.lock().unwrap().contains(&run_id) {
						MockResponse::json(json!({"storage_state": null}))
					} else {
						MockResponse::json(
							json!({"storage_state": cookie_state("updated-during-run")}),
						)
					}
				},
			));
	}
	serve_notes_plugin(&p);
	{
		let mcp_stopped_runs = mcp_stopped_runs.clone();
		let teardown_events = teardown_events.clone();
		p.runner.route("/v2/mcp/stop_run", move |_, body| {
			let run_id = body["run_id"].as_str().unwrap().to_owned();
			mcp_stopped_runs.lock().unwrap().insert(run_id.clone());
			teardown_events
				.lock()
				.unwrap()
				.push((run_id, "mcp_stop_run"));
			MockResponse::json(json!({}))
		});
	}

	let alias = model_alias(
		&PluginName::try_from(PLUGIN.to_owned()).unwrap(),
		&ServerName::try_from(SERVER.to_owned()).unwrap(),
		"lookup",
	);

	// Run 1: owns BOTH browser + stdio plugin sessions, updates cookie after prior save,
	// experiences a slow Runner stop with competing lease renewal, and completes normally.
	let run1 = p.admit_version(VERSION).await;
	seed_plugin_data(&p, run1.id);
	p.runner.script([
		call("browser_snapshot", json!({})),
		call("capability_load", json!({"alias": alias})),
		call(&alias, json!({"q": "session note"})),
		json!({"role": "assistant", "content": "Finished with browser and stdio."}),
	]);

	let observer_pool = p.f.store.pool.fixture_driver().clone();
	let observer_store = p.f.store.clone();
	let rx1 = browser_stop_entered_rx.clone();
	let expected_run1 = run1.id;
	let observer1 = tokio::spawn(async move {
		let (stopped_run, release_tx) = tokio::task::spawn_blocking(move || {
			rx1.lock()
				.unwrap()
				.recv_timeout(Duration::from_secs(180))
				.expect("Run 1 reached browser_stop")
		})
		.await
		.unwrap();
		let _release = ReleaseOnDrop(Some(release_tx));
		assert_eq!(stopped_run, expected_run1.to_string());
		// Assert physical parent authority transaction ended before Runner HTTP send (ADR 0219).
		assert_step_released(&observer_store, expected_run1).await;
		let owner: Uuid = tokio::time::timeout(
			Duration::from_secs(15),
			sqlx::query_scalar("SELECT owner FROM run_leases WHERE run_id = $1")
				.bind(expected_run1)
				.fetch_one(&observer_pool),
		)
		.await
		.expect("run_leases read timed out")
		.unwrap();
		assert!(
			tokio::time::timeout(
				Duration::from_secs(15),
				observer_store.renew_lease(&TEST_FIXTURE, expected_run1, owner, 30),
			)
			.await
			.expect("renew_lease timed out")
			.unwrap(),
			"competing lease renewal must succeed without row-lock wait during slow Runner stop"
		);
		tokio::time::sleep(Duration::from_millis(50)).await;
	});

	let completed = p.drive(run1.id).await;
	observer1.await.unwrap();
	assert_eq!(
		completed.phase(),
		aidash_server::domain::RunPhase::Completed,
		"{:?}",
		completed.causes
	);
	let run1_events: Vec<_> = teardown_events
		.lock()
		.unwrap()
		.iter()
		.filter(|(id, _)| id == &run1.id.to_string())
		.map(|(_, kind)| *kind)
		.collect();
	assert_eq!(
		run1_events,
		vec!["browser_stop", "mcp_stop_run"],
		"browser export must complete before stdio mcp_stop_run stops guest sessions"
	);
	let saved = aidash_server::database::test_root(async |outside| {
		site_signins.load(outside, "acme", "alice").await
	})
	.await
	.unwrap()
	.expect("Saved Site Sign-in present");
	assert_eq!(
		saved["cookies"][0]["value"], "updated-during-run",
		"updated cookie from browser_stop must overwrite prior Saved Site Sign-in"
	);
	assert_saved_plugin_data(&p, &run1.agent_id);
	let not_saved: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM events WHERE thread_id = $1 AND kind = 'agent_plugin_data_not_saved' AND data->>'plugin' = $2",
	)
	.bind(run1.thread_id)
	.bind(PLUGIN)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		not_saved, 0,
		"teardown must recheck data access after releasing the step lease"
	);

	// Restart / extra worker pass performs no duplicate cleanup and preserves updated state.
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	assert!(!harness.worker_once().await.unwrap());
	let run1_events_after: Vec<_> = teardown_events
		.lock()
		.unwrap()
		.iter()
		.filter(|(id, _)| id == &run1.id.to_string())
		.map(|(_, kind)| *kind)
		.collect();
	assert_eq!(run1_events_after, vec!["browser_stop", "mcp_stop_run"]);
	assert_eq!(
		aidash_server::database::test_root(async |outside| site_signins
			.load(outside, "acme", "alice")
			.await)
		.await
		.unwrap()
		.unwrap()["cookies"][0]["value"],
		"updated-during-run"
	);

	// Run 2: competing authority withdrawal while slow Runner stop is in flight.
	// Because the physical step transaction ended before Runner HTTP send, revoking
	// the Run's execution grant commits immediately without blocking on the Runner,
	// and `rejoin()` refuses completion after teardown while keeping Saved Site Sign-in intact.
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, opened2) = p
		.post(
			"/api/threads",
			json!({
				"title": "Revoked during teardown",
				"request": "Run browser and stdio then finish",
				"target_kind": "node",
				"target": {"id": node, "version": "1"}
			}),
		)
		.await;
	assert_eq!(status, 200, "{opened2}");
	let task2: Uuid = serde_json::from_value(opened2["task"]["id"].clone()).unwrap();
	let (status, delegated2) = p
		.post(
			&format!("/api/tasks/{task2}/delegate"),
			json!({
				"node_id": p.f.config.deployment,
				"agent": {"id": "research", "version": VERSION}
			}),
		)
		.await;
	assert_eq!(status, 200, "{delegated2}");
	let run2 = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task2)
	.expect("Run 2");
	p.runner.script([
		call("browser_snapshot", json!({})),
		call("capability_load", json!({"alias": alias})),
		call(&alias, json!({"q": "second note"})),
		json!({"role": "assistant", "content": "Attempt completion after revoke."}),
	]);

	let observer_store2 = p.f.store.clone();
	let rx2 = browser_stop_entered_rx.clone();
	let expected_run2 = run2.id;
	let observer2 = tokio::spawn(async move {
		let (stopped_run, release_tx) = tokio::task::spawn_blocking(move || {
			rx2.lock()
				.unwrap()
				.recv_timeout(Duration::from_secs(180))
				.expect("Run 2 reached browser_stop")
		})
		.await
		.unwrap();
		let _release = ReleaseOnDrop(Some(release_tx));
		assert_eq!(stopped_run, expected_run2.to_string());
		assert_step_released(&observer_store2, expected_run2).await;
		// Competing authority revocation commits immediately without waiting on slow Runner stop.
		let revoked = tokio::time::timeout(
			Duration::from_secs(5),
			sqlx::query("DELETE FROM authorization_execution WHERE run_id = $1")
				.bind(expected_run2)
				.execute(observer_store2.pool.fixture_driver()),
		)
		.await
		.expect("authorization_execution row is not locked during Runner stop")
		.unwrap();
		assert_eq!(revoked.rows_affected(), 1);
	});

	for _ in 0..10 {
		let _ = tokio::time::timeout(Duration::from_secs(60), harness.worker_once())
			.await
			.expect("Run 2 worker_once timed out")
			.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			p.f.store.run(outside, &TEST_FIXTURE, run2.id).await
		})
		.await
		.unwrap();
		if current.control == aidash_domain::RunControl::Paused || current.phase().is_terminal() {
			break;
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	observer2.await.unwrap();
	let after_revoke = aidash_server::database::test_root(async |outside| {
		p.f.store.run(outside, &TEST_FIXTURE, run2.id).await
	})
	.await
	.unwrap();
	assert_ne!(
		after_revoke.phase(),
		aidash_server::domain::RunPhase::Completed,
		"rejoin() after teardown must refuse completion when execution authority was revoked"
	);
	let run2_events: Vec<_> = teardown_events
		.lock()
		.unwrap()
		.iter()
		.filter(|(id, _)| id == &run2.id.to_string())
		.map(|(_, kind)| *kind)
		.collect();
	assert_eq!(run2_events, vec!["browser_stop", "mcp_stop_run"]);
	assert_eq!(
		aidash_server::database::test_root(async |outside| site_signins
			.load(outside, "acme", "alice")
			.await)
		.await
		.unwrap()
		.unwrap()["cookies"][0]["value"],
		"updated-during-run"
	);

	p.close().await;
}
