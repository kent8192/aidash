//! Builtin-to-isolated-Runner integration with a recording protocol peer.
use super::*;
use aidash_application::ports::execution::ExecutionStore as _;
use aidash_domain::context::ContextEvent;
use aidash_server::database::fixture::PoolFixture as _;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::sync::{
	Mutex,
	atomic::{AtomicBool, Ordering},
};

fn runner_health(profile: &Profile) -> Value {
	json!({"protocol":"aidash-runner/1","verified":true,"python_verified":true,
		"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"runtime_class":"fixture","instance":"00000000-0000-0000-0000-000000000001","probe":{"resources":{
		"cpu":profile.cpu,"memory_bytes":profile.memory_bytes,"swap_bytes":0,"processes":profile.processes,
		"working_bytes":profile.working_bytes,"temporary_bytes":profile.temporary_bytes}}})
}

fn set_runner(profile: &mut Profile, endpoint: &str) {
	profile.runner = Some(
		serde_json::from_value(json!({"endpoint":endpoint,
		"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"runtime_class":"fixture","namespace":"fixture"}))
		.unwrap(),
	);
}

#[rstest::rstest]
#[tokio::test]
async fn builtin_sends_the_current_journal_to_the_same_run_session(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = capability_fixture.await;
	let (status, body) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/tasks/{}/delegate", c.task),
		json!({"node_id":c.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let worker = Uuid::new_v4();
	let mut run = c.f.store.lease_run(worker, 300).await.unwrap().unwrap();
	let executor = c.f.store.for_run(TEST_FIXTURE);
	let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
	let records = calls.clone();
	let terminal_stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let observed_stops = terminal_stops.clone();
	let change_during_cell = Arc::new(AtomicBool::new(false));
	let interrupt_stop = Arc::new(AtomicBool::new(false));
	let stop_unconfirmed = Arc::new(AtomicBool::new(false));
	let change = change_during_cell.clone();
	let interrupt = interrupt_stop.clone();
	let stuck = stop_unconfirmed.clone();
	let cell_uncertain = Arc::new(AtomicBool::new(false));
	let uncertain = cell_uncertain.clone();
	let lose_stop_reply = Arc::new(AtomicBool::new(false));
	let lost_stop_reply = lose_stop_reply.clone();
	// The one session the Runner has no record of any more.
	let lost_session = Arc::new(Mutex::new(None::<String>));
	let lost = lost_session.clone();
	let driver = c.f.store.pool.fixture_driver().clone();
	let pool = c.f.store.pool.clone();
	let run_id = run.id;
	let profile = (*c.f.store.capabilities.0).clone();
	let health = runner_health(&profile);
	let router = reinhardt::ServerRouter::new().handler("/{*rest}", upstream_fixtures::any_handler(move |request: reinhardt::Request| {
		let path = request.uri.path().to_owned();
		let body = request.json::<Value>().unwrap_or(Value::Null);
		let mut calls = records.lock().unwrap();
		calls.push(json!({"path":path,"body":body}));
		let unknown = lost
			.lock()
			.unwrap()
			.as_ref()
			.is_some_and(|session| path.contains(session.as_str()));
		let response = if unknown {
			json!({"code":"operation_not_found","message":"unknown Journal session"})
		} else if path == "/v1/health" {
			health.clone()
		} else if path == "/v2/journal-eval/sessions" {
			json!({"session_id":Uuid::new_v4(),"instance":health["instance"],"run_id":body["run_id"]})
		} else if path.ends_with("/query") {
			let mut reply = json!({"profile":"journal_eval","operation_id":body["operation_id"],"termination_confirmed":false,"acknowledged":false,"writer_frozen":false});
			if uncertain.load(Ordering::SeqCst) {
				reply["status"] =
			json!("uncertain");
			} else if stuck.load(Ordering::SeqCst) {
				reply["status"] =
			json!("cancelling");
			} else {
			let bytes = STANDARD.decode(body["chunk"]["data"].as_str().unwrap()).unwrap();
			let latest = std::str::from_utf8(&bytes).unwrap().lines().last().unwrap_or("");
				reply["status"] =
			json!("completed");
				reply["writer_frozen"] = json!(true);
				reply["result_digest"] = json!("proof");
				reply["stdout"] = json!(STANDARD.encode(latest));
				reply["truncated"] = json!(false);
			}
			reply
		} else if path.ends_with("/stop") && lost_stop_reply.swap(false, Ordering::SeqCst) {
			// The session is closed, but the server cannot read that.
			json!({})
		} else if path.ends_with("/stop") {
			json!({"termination_confirmed":! stuck.load(Ordering::SeqCst) && !interrupt.swap(false, Ordering::SeqCst)}) }
		else if path.ends_with("/ack") {
			assert_eq!(body["result_digest"], "proof");
			json!({"acknowledged":true})
		} else {
			// Includes `GET /v2/journal-eval/sessions/{id}`: a query keeps no
			// state, so the server never asks whether a session lives (#2196).
			panic!("unexpected runner request: {path}")
		};
		let change = path.ends_with("/query") && change.swap(false, Ordering::SeqCst);
		let driver = driver.clone();
		let pool = pool.clone();
		let terminal_stops = observed_stops.clone();
		async move {
			if response["status"] == "cancelling" && body.get("chunk").is_none() {
				// Step through the polling budget in increments below the HTTP timeout.
				tokio::time::pause();
				tokio::time::advance(std::time::Duration::from_secs(5)).await;
				tokio::time::resume();
			}
			if path.starts_with("/v1/sessions/") || path.ends_with("/cancel") || path.ends_with("/ack") {
				// An independent writer must be able to take both locks before
				// the Runner answers, even during reclamation.
				use aidash_server::database::lock_order::{
					LockKey, LockMode, LockResource, NonBlocking, scalar_one,
				};
				let mut probe = pool.begin(&TEST_FIXTURE).await.unwrap();
				for (resource, key, table, filter) in [
					(
						LockResource::TaskExecutions,
						LockKey::Uuid(run_id),
						"task_executions",
						Expr::col("id").eq(Expr::value(run_id)),
					),
					(
						LockResource::CoreRecords,
						LockKey::All,
						"core_records",
						Expr::col("kind").eq("journal_session"),
					),
				] {
					scalar_one::<Uuid>(
						&mut *probe,
						resource,
						vec![key],
						LockMode::Update,
						Some(NonBlocking::Nowait),
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new(table))
							.and_where(filter)
							.to_owned(),
					)
					.await
					.unwrap_or_else(|error| panic!("{table} locked during {path}: {error}"));
				}
				probe.rollback().await.unwrap();
			}
			if path.ends_with("/stop") {
				let phase: String = sqlx::query_scalar(&Query::select()
					.column(Alias::new("phase")).from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run_id)))
					.to_string(PostgresQueryBuilder)).fetch_one(&driver).await.unwrap();
				if phase == "COMPLETED" && terminal_stops.fetch_add(1, Ordering::SeqCst) == 0 {
					// A concurrent revision must survive this reply and force another pass.
					sqlx::query(&Query::update().table(Alias::new("core_records"))
						.value_expr(Alias::new("revision"), Expr::col("revision").add(Expr::value(1)))
						.and_where(Expr::col("kind").eq("journal_session"))
						.to_string(PostgresQueryBuilder)).execute(&driver).await.unwrap();
				}
			}
			if change {
				let event = serde_json::to_value(ContextEvent::ModelMediaObservation {
					text: "changed during cell".into(), through_seq: None, truncated: false,
				}).unwrap();
				sqlx::query("UPDATE run_context_events SET event=$1, digest=$2 WHERE run_id=$3 AND seq=(SELECT max(seq) FROM run_context_events WHERE run_id=$3)")
					.bind(&event)
					.bind(aidash_domain::registry::rules::digest(&event))
					.bind(run_id)
					.execute(&driver)
					.await
					.unwrap();
			}
			let reply = if unknown {
				reinhardt::Response::not_found()
			} else {
				reinhardt::Response::ok()
			};
			reply.with_json(&response).unwrap()
		}
	}));
	let runner = upstream_fixtures::upstream(Arc::new(router)).await;
	let mut profile = profile;
	profile.operation_seconds = 1;
	profile.maximum_seconds = 1;
	profile.admission = true;
	let secure = aidash_integrations::runner::fixture::Fixture::new(&runner.url).await;
	set_runner(&mut profile, &secure.endpoint);
	c.f.store.capabilities = Runtime::new(profile).unwrap().with_runner_tls(secure.tls());
	let tool = aidash_server::tool::builtins()
		.remove("journal_query")
		.unwrap();
	for (index, text) in ["first journal entry", "second journal entry"]
		.into_iter()
		.enumerate()
	{
		run.context.push(ContextEvent::ModelMediaObservation {
			text: text.into(),
			through_seq: None,
			truncated: false,
		});
		executor.journal_context(&run, worker).await.unwrap();
		let key = format!("journal-cell-{index}");
		let input = json!({"code":"journal()"});
		c.f.store
			.invocation_start(
				&TEST_FIXTURE,
				&run,
				worker,
				&key,
				"journal_query",
				&input,
				true,
			)
			.await
			.unwrap();
		let context = aidash_server::tool::ToolContext {
			home: aidash_server::federation::Home::new(c.f.clone(), run.clone()),
			store: c.f.store.clone(),
			run: run.clone(),
			scope: TEST_FIXTURE,
		};
		let output = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| tool.invoke(outside, &context, input, &key).await,
		))
		.await
		.unwrap();
		assert!(
			output["stdout"].as_str().unwrap().contains(text),
			"{output}"
		);
		c.f.store
			.invocation_finish(&TEST_FIXTURE, &run, worker, &key, &output)
			.await
			.unwrap();
		if output["contract"] == "aidash.journal.query/1" {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| c.f.store.acknowledge_journal_query(outside, &run).await,
			))
			.await
			.unwrap();
		}
	}
	// A withdrawal in the exported Journal ends the old heap before another
	// cell can run, then a subsequent invocation receives a fresh session.
	run.context.push(ContextEvent::tool(
		aidash_domain::provider::ToolCall {
			id: "call-withdrawn".into(),
			name: "research_fetch".into(),
			arguments: json!({}),
		},
		ContextEvent::revoked_result("call-withdrawn"),
	));
	executor.journal_context(&run, worker).await.unwrap();
	let context = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(c.f.clone(), run.clone()),
		store: c.f.store.clone(),
		run: run.clone(),
		scope: TEST_FIXTURE,
	};
	let input = json!({"code":"journal()"});
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run,
			worker,
			"journal-reset",
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	let reset =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), "journal-reset")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		reset["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);
	// The new kernel is kept, so the Agent is told that part of the call happened.
	let seen = serde_json::to_value(aidash_domain::tool::builtin_result(
		"journal_query",
		reset.clone(),
		true,
	))
	.unwrap();
	assert_eq!(
		(
			seen["status"].as_str(),
			seen["error"]["may_have_run"].as_bool()
		),
		(Some("failed"), Some(true)),
		"{seen}"
	);
	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run, worker, "journal-reset", &reset)
		.await
		.unwrap();
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run,
			worker,
			"journal-fresh",
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	let fresh =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input, "journal-fresh").await
		}))
		.await
		.unwrap();
	assert!(fresh["stdout"].as_str().unwrap().contains("call-withdrawn"));
	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run, worker, "journal-fresh", &fresh)
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		c.f.store.acknowledge_journal_query(outside, &run).await
	}))
	.await
	.unwrap();
	let requests = calls.lock().unwrap().clone();
	let sessions: Vec<_> = requests
		.iter()
		.filter(|call| call["body"]["chunk"].is_object())
		.map(|call| json!(call["path"].as_str().unwrap().split('/').nth(4).unwrap()))
		.collect();
	for request in requests
		.iter()
		.filter(|call| call["body"]["chunk"].is_object())
	{
		assert_eq!(request["body"]["profile"], "journal_eval");
		assert_eq!(
			request["body"]["instance"],
			"00000000-0000-0000-0000-000000000001"
		);
		assert_eq!(request["body"]["input"]["path"], "journal.jsonl");
		assert!(request["body"].get("egress").is_none());
	}
	assert_eq!(sessions.len(), 3);
	assert_eq!(sessions[0], sessions[1]);
	assert_ne!(sessions[1], sessions[2]);
	assert!(requests.iter().any(|call| {
		call["path"]
			.as_str()
			.is_some_and(|path| path.ends_with("/stop"))
	}));
	assert!(
		requests
			.iter()
			.filter(|call| call["path"]
				.as_str()
				.is_some_and(|path| path.ends_with("/stop")))
			.all(|call| call["body"]["instance"] == "00000000-0000-0000-0000-000000000001")
	);
	assert_eq!(
		requests
			.iter()
			.filter(|call| call["path"]
				.as_str()
				.is_some_and(|path| path.ends_with("/ack")))
			.count(),
		3
	);
	// Change the generation after the cell runs, then lose the first stop confirmation.
	// Restoring exactly the old Journal makes the old authority fingerprint
	// match again, so only the durable discard can force a fresh session.
	let driver = c.f.store.pool.fixture_driver();
	let (seq, event, digest): (i64, Value, String) = sqlx::query_as(
		"SELECT seq, event, digest FROM run_context_events WHERE run_id=$1 ORDER BY seq DESC LIMIT 1",
	)
	.bind(run.id)
	.fetch_one(driver)
	.await
	.unwrap();
	let input = json!({"code":"journal()"});
	let key = "journal-withdrawn-during-cell";
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run,
			worker,
			key,
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	change_during_cell.store(true, Ordering::SeqCst);
	interrupt_stop.store(true, Ordering::SeqCst);
	let error =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("JOURNAL_TERMINATION_UNCONFIRMED"),
		"{error}"
	);
	sqlx::query("UPDATE run_context_events SET event=$1, digest=$2 WHERE run_id=$3 AND seq=$4")
		.bind(event)
		.bind(digest)
		.bind(run.id)
		.bind(seq)
		.execute(driver)
		.await
		.unwrap();
	let recovered =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert_eq!(
		recovered["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);
	let fresh =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input, key).await
		}))
		.await
		.unwrap();
	assert!(fresh["stdout"].as_str().unwrap().contains("call-withdrawn"));
	let recovered_session = current_session(driver).await;
	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run, worker, key, &fresh)
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		c.f.store.acknowledge_journal_query(outside, &run).await
	}))
	.await
	.unwrap();
	let requests = calls.lock().unwrap().clone();
	let submitted: Vec<_> = requests
		.iter()
		.filter(|call| call["body"]["chunk"].is_object())
		.collect();
	assert_eq!(submitted.len(), 5);
	let discarded = &submitted[3]["body"];
	let stopped = submitted[3]["path"]
		.as_str()
		.unwrap()
		.replace("/query", "/stop");
	assert_eq!(
		requests
			.iter()
			.filter(|call| call["path"] == stopped)
			.count(),
		2
	);
	assert_ne!(
		discarded["operation_id"],
		submitted[4]["body"]["operation_id"]
	);
	assert_eq!(
		submitted[4]["path"],
		format!("/v2/journal-eval/sessions/{}/query", recovered_session)
	);

	let input = json!({"code":"journal()"});
	let key = "journal-stop-unconfirmed";
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run,
			worker,
			key,
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	stop_unconfirmed.store(true, Ordering::SeqCst);
	let output =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert_eq!(
		output["refusal"]["knowledge"]["reason"],
		"journal_cell_pending"
	);
	// A worker can lose its lease before committing the tool result.
	let replay =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert_eq!(replay, output);
	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run, worker, key, &output)
		.await
		.unwrap();
	if output["contract"] == "aidash.journal.query/1" {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			c.f.store.acknowledge_journal_query(outside, &run).await
		}))
		.await
		.unwrap();
	}
	let finished =
		c.f.store
			.invocation_start(
				&TEST_FIXTURE,
				&run,
				worker,
				key,
				"journal_query",
				&input,
				true,
			)
			.await
			.unwrap();
	assert_eq!(finished.status, "COMPLETED");
	assert_eq!(finished.result, Some(output));

	let key = "journal-during-stop";
	let busy =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert_eq!(
		busy["refusal"]["knowledge"]["reason"],
		"journal_kernel_stopping"
	);
	let session_id = {
		let calls = calls.lock().unwrap();
		let submissions: Vec<_> = calls
			.iter()
			.filter(|call| call["body"]["chunk"].is_object())
			.collect();
		assert_eq!(
			submissions.len(),
			6,
			"the stuck kernel must not accept another cell"
		);
		submissions[5]["path"]
			.as_str()
			.unwrap()
			.split('/')
			.nth(4)
			.unwrap()
			.to_owned()
	};
	let session_stop = format!("/v2/journal-eval/sessions/{session_id}/stop");
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let cleanup = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		stopping,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let requests = calls.lock().unwrap().clone();
		if let Some(request) = requests.iter().find(|call| call["path"] == session_stop) {
			assert_eq!(
				request["body"],
				json!({"run_id":run_id,"instance":"00000000-0000-0000-0000-000000000001"})
			);
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the active Run's kernel was not cancelled"
		);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	let prior = calls
		.lock()
		.unwrap()
		.iter()
		.filter(|call| call["path"] == session_stop)
		.count();
	stop_unconfirmed.store(false, Ordering::SeqCst);
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	while calls
		.lock()
		.unwrap()
		.iter()
		.filter(|call| call["path"] == session_stop)
		.count()
		<= prior
	{
		assert!(
			tokio::time::Instant::now() < deadline,
			"termination was not acknowledged"
		);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	let reset =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), "journal-after-stop")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		reset["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);
	// A completed cell leaves its receipt pending until the worker commits the
	// invocation; commit it as the worker does, so the next call may proceed.
	let key = "journal-after-reset";
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run,
			worker,
			key,
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	let resumed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert!(
		resumed["stdout"]
			.as_str()
			.unwrap()
			.contains("call-withdrawn")
	);
	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run, worker, key, &resumed)
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		c.f.store.acknowledge_journal_query(outside, &run).await
	}))
	.await
	.unwrap();
	let requests = calls.lock().unwrap().clone();
	assert!(
		requests
			.iter()
			.filter(|call| call["path"] == session_stop)
			.count() >= 2
	);
	// An uncertain cell whose stop the Runner does not confirm is a call
	// error too; reclamation finishes the stop while the Run continues.
	cell_uncertain.store(true, Ordering::SeqCst);
	stop_unconfirmed.store(true, Ordering::SeqCst);
	let key = "journal-uncertain";
	let output =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert_eq!(
		output["refusal"]["knowledge"]["reason"],
		"journal_kernel_not_stopped"
	);
	let replay =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), key).await
		}))
		.await
		.unwrap();
	assert_eq!(replay, output);
	let session_stop = calls
		.lock()
		.unwrap()
		.iter()
		.rev()
		.find(|call| call["body"]["chunk"].is_object())
		.unwrap()["path"]
		.as_str()
		.unwrap()
		.replace("/query", "/stop");
	cell_uncertain.store(false, Ordering::SeqCst);
	let prior = calls
		.lock()
		.unwrap()
		.iter()
		.filter(|call| call["path"] == session_stop)
		.count();
	stop_unconfirmed.store(false, Ordering::SeqCst);
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	while calls
		.lock()
		.unwrap()
		.iter()
		.filter(|call| call["path"] == session_stop)
		.count()
		<= prior
	{
		assert!(
			tokio::time::Instant::now() < deadline,
			"the uncertain cell's termination was not acknowledged"
		);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	assert!(
		calls
			.lock()
			.unwrap()
			.iter()
			.any(|call| call["path"] == session_stop && call["body"]["run_id"] == json!(run_id))
	);
	let reset =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), "journal-after-uncertain")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		reset["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);

	// Another range needs another session. The Runner closes the old one even
	// when its reply to the stop is lost, so the first range must not find it
	// again (#2196).
	let closed = current_session(driver).await;
	let head = run.context.journal.head;
	let other_range = json!({
		"code":"journal()",
		"journal_range":{"from_seq":head,"through_seq":head},
	});
	interrupt_stop.store(true, Ordering::SeqCst);
	let error =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, other_range, "journal-other-range")
				.await
		}))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("JOURNAL_TERMINATION_UNCONFIRMED"),
		"{error}"
	);
	let reset =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), "journal-first-range")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		reset["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);
	assert_ne!(current_session(driver).await, closed);
	let closed_stop = format!("/v2/journal-eval/sessions/{closed}/stop");
	assert_eq!(
		calls
			.lock()
			.unwrap()
			.iter()
			.filter(|call| call["path"] == closed_stop)
			.count(),
		2
	);

	// The same loss after a failed cell must not leave the Run without a session.
	let closed = current_session(driver).await;
	cell_uncertain.store(true, Ordering::SeqCst);
	lose_stop_reply.store(true, Ordering::SeqCst);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		tool.invoke(outside, &context, input.clone(), "journal-lost-stop")
			.await
	}))
	.await
	.unwrap_err();
	assert!(!lose_stop_reply.load(Ordering::SeqCst));
	cell_uncertain.store(false, Ordering::SeqCst);
	let reset =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), "journal-after-lost-stop")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		reset["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);
	assert_ne!(current_session(driver).await, closed);

	// A Runner that lost the session runs nothing for it: the call answers with
	// a new session, and the next cell runs there.
	let gone = current_session(driver).await;
	*lost_session.lock().unwrap() = Some(gone.clone());
	let reset =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input.clone(), "journal-lost")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		reset["refusal"]["knowledge"]["reason"],
		"journal_session_reset"
	);
	assert_ne!(current_session(driver).await, gone);
	let resumed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context, input, "journal-lost").await
		}))
		.await
		.unwrap();
	assert!(
		resumed["stdout"]
			.as_str()
			.unwrap()
			.contains("call-withdrawn"),
		"{resumed}"
	);

	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut tx = c.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(run.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let cells = || {
		calls
			.lock()
			.unwrap()
			.iter()
			.filter(|call| call["body"]["chunk"].is_object())
			.count()
	};
	let sent = cells();
	let inactive =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(
				outside,
				&context,
				json!({"code":"journal()"}),
				"journal-inactive",
			)
			.await
		}))
		.await
		.unwrap();
	let seen = serde_json::to_value(aidash_domain::tool::builtin_result(
		"journal_query",
		inactive,
		true,
	))
	.unwrap();
	assert_eq!(
		(
			seen["status"].as_str(),
			seen["error"]["may_have_run"].as_bool(),
			seen["error"]["code"].as_str()
		),
		(Some("rejected"), Some(false), Some("run_not_active")),
		"{seen}"
	);
	assert_eq!(cells(), sent);
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let count: i64 = sqlx::query_scalar(
			&Query::select()
				.expr(reinhardt::query::Func::count(Expr::asterisk().into()))
				.from(Alias::new("core_records"))
				.and_where(Expr::col("kind").eq("journal_session"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
		.unwrap();
		if count == 0 {
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"terminal Run's kernel was not reclaimed"
		);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	assert!(terminal_stops.load(Ordering::SeqCst) >= 2);
	stop.send(true).unwrap();
	cleanup.await.unwrap().unwrap();
	assert!(
		calls
			.lock()
			.unwrap()
			.iter()
			.filter(|call| call["path"]
				.as_str()
				.is_some_and(|path| path.ends_with("/stop")))
			.count() >= 2
	);
	assert!(
		!secure.peers().is_empty(),
		"the Runner accepted a Workload certificate"
	);
	c.close().await;
	drop(runner);
}

/// The Runner session the Run's Journal Query record names. The receipt of a reset does not
/// carry it: the Agent has no use for it.
async fn current_session(driver: &sqlx::PgPool) -> String {
	sqlx::query_scalar(
		"SELECT data->>'session_id' FROM core_records WHERE kind = 'journal_session'",
	)
	.fetch_one(driver)
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn journal_pages_and_cells_export_only_the_selected_public_event(
	#[future] capability_fixture: CoreFixture,
) {
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let mut c = Box::pin(capability_fixture).await;
	let admitted = admit(&c).await;
	let worker = Uuid::new_v4();
	let mut run = c.f.store.lease_run(worker, 300).await.unwrap().unwrap();
	assert_eq!(run.id, admitted.id);
	run.context.push(ContextEvent::ModelMediaObservation {
		text: "outside the selected range".repeat(100),
		through_seq: None,
		truncated: false,
	});
	run.context.push(ContextEvent::Assistant {
		epoch: 1,
		text: "東京の調査".into(),
		calls: vec![],
		reasoning: Some(aidash_domain::provider::reasoning::Reasoning::ChatDetails {
			details: vec![json!({"type":"reasoning.text","text":"private thought"})],
		}),
		provider_activity: vec![],
	});
	let seq = run.context.journal.head;
	c.f.store
		.for_run(TEST_FIXTURE)
		.journal_context(&run, worker)
		.await
		.unwrap();
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.working_bytes = 1024;
	profile.output_bytes = 2048 + 6 * 5;
	let runner = MockServiceWorker::new();
	let health = runner_health(&profile);
	let unavailable = AtomicBool::new(true);
	runner.handle(rest::get("/v1/health").respond_with(move |_| {
		if unavailable.swap(false, Ordering::SeqCst) {
			MockResponse::text("maintenance").with_status(503)
		} else {
			MockResponse::json(health.clone())
		}
	}));
	runner.handle(
		rest::post("/v2/journal-eval/sessions")
			.expect(1)
			.respond_with(|request| {
				let body: Value = request.body_json().unwrap();
				MockResponse::json(json!({
					"run_id":body["run_id"],
					"instance":"00000000-0000-0000-0000-000000000001",
					"session_id":Uuid::new_v4()
				}))
			}),
	);
	runner.handle(
		rest::post("/v2/journal-eval/sessions/:sid/query")
			.expect(1)
			.respond_with(|request| {
				let body: Value = request.body_json().unwrap();MockResponse::json(json!({
					"profile":"journal_eval","operation_id":body["operation_id"],
					"termination_confirmed":false,"acknowledged":false,
		"status":"completed","writer_frozen":true,"result_digest":"proof","stdout":STANDARD.encode("東京の調査"),"truncated":false
	}))
			}),);
	runner.start().await;
	let secure = aidash_integrations::runner::fixture::Fixture::new(&runner.url()).await;
	set_runner(&mut profile, &secure.endpoint);
	c.f.store.capabilities = Runtime::new(profile).unwrap().with_runner_tls(secure.tls());
	let context = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(c.f.clone(), run.clone()),
		store: c.f.store.clone(),
		run: run.clone(),
		scope: TEST_FIXTURE,
	};
	let mut tools = aidash_server::tool::builtins();
	let query = tools.remove("journal_query").unwrap();
	let read = tools.remove("journal_read").unwrap();
	let range = json!({"from_seq":seq,"through_seq":seq});
	let bounded = json!({"code":"journal()","journal_range":range});
	let outage =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			query
				.invoke(outside, &context, bounded.clone(), "bounded")
				.await
		}))
		.await
		.unwrap_err();
	assert!(
		outage.to_string().contains("RUNTIME_UNAVAILABLE"),
		"{outage}"
	);
	let refused =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			query
				.invoke(outside, &context, json!({"code":"journal()"}), "oversize")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(
		refused["refusal"]["knowledge"]["reason"], "journal_export_limit",
		"{refused}"
	);
	assert_eq!(runner.calls_to("/v1/operations").count(), 0);
	let result =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			query.invoke(outside, &context, bounded, "bounded").await
		}))
		.await
		.unwrap();
	assert_eq!(result["stdout"], "東");
	assert_eq!(result["truncated"], true);
	runner.verify();
	let uploaded = runner
		.all_calls()
		.into_iter()
		.find(|call| call.url.ends_with("/query"))
		.unwrap();
	let payload: Value = uploaded.body_json().unwrap();
	let bytes = STANDARD
		.decode(payload["chunk"]["data"].as_str().unwrap())
		.unwrap();
	let expected: Value = serde_json::from_slice(&bytes).unwrap();
	assert_eq!(expected["seq"], seq);
	assert_eq!(expected["text"], "東京の調査");
	assert!(expected.get("reasoning").is_none());
	let mut text = String::new();
	let mut offset = 0;
	loop {
		let page = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				read.invoke(
					outside,
					&context,
					json!({"from_seq":seq,"through_seq":seq,"max_chars":11,"offset":offset}),
					"read",
				)
				.await
			},
		))
		.await
		.unwrap();
		assert_eq!(page["offset"], offset);
		let part = page["text"].as_str().unwrap();
		text.push_str(part);
		if page["next_offset"].is_null() {
			break;
		}
		assert_eq!(part.chars().count(), 11);
		offset += 11;
		assert_eq!(page["next_offset"], offset);
		assert!(offset <= bytes.len());
	}
	assert_eq!(text.as_bytes(), bytes);
	assert!(
		!secure.peers().is_empty(),
		"the Runner accepted a Workload certificate"
	);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn journal_lifecycle_expiration_is_not_an_empty_tool_result(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let run = admit(&c).await;
	let mut profile = (*c.f.store.capabilities.0).clone();
	set_runner(&mut profile, "https://127.0.0.1:9");
	c.f.store.capabilities = Runtime::new(profile).unwrap();
	let context = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(c.f.clone(), run.clone()),
		store: c.f.store.clone(),
		run: run.clone(),
		scope: TEST_FIXTURE,
	};
	let tools = aidash_server::tool::builtins();
	let search = json!({"query":"not-present-in-this-journal"});
	let read = json!({"from_seq":999,"through_seq":999});
	let empty =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tools["journal_search"]
				.invoke(outside, &context, search.clone(), "empty")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(empty["results"], json!([]));
	let empty =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tools["journal_read"]
				.invoke(outside, &context, read.clone(), "empty-read")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(empty["text"], "");
	let pool = c.f.store.pool.fixture_driver();
	sqlx::query("UPDATE run_context_journals SET journal_state='Closed' WHERE run_id=$1")
		.bind(run.id)
		.execute(pool)
		.await
		.unwrap();
	for state in ["Expired", "Erased"] {
		sqlx::query("UPDATE run_context_journals SET journal_state=$2 WHERE run_id=$1")
			.bind(run.id)
			.bind(state)
			.execute(pool)
			.await
			.unwrap();
		for (name, input) in [
			("journal_search", search.clone()),
			("journal_read", read.clone()),
			("journal_query", json!({"code":"journal()"})),
		] {
			let response = aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| tools[name].invoke(outside, &context, input, name).await,
			))
			.await
			.unwrap();
			assert_eq!(
				response["refusal"]["knowledge"]["reason"], "journal_expired",
				"{name}: {response}"
			);
			assert!(response.get("results").is_none() && response.get("text").is_none());
		}
	}
	c.close().await;
}

/// Real registered/pinned `journal_query` dispatch against a controlled Runner
/// transport (#2289):
/// 1. Allowed query sends one cell and persists its session/receipt.
/// 2. Denying only `tool.invoke` before the first authority transaction blocks
///    dispatch with zero new Runner session opens or cell submissions.
/// 3. Revoking `tool.invoke` at a barrier after Runner session open and before
///    the second authority transaction blocks with zero cell submissions.
/// 4. A cell already submitted to the Runner still settles, acknowledges its
///    receipt, and reclaims its session on Run completion after withdrawal.
#[rstest::rstest]
#[tokio::test]
async fn journal_query_rechecks_tool_invoke_across_authority_boundaries_and_settles_sent_cells(
	#[future] capability_fixture: CoreFixture,
) {
	use reinhardt::query::{Alias, Expr, ExprTrait as _};

	type BarrierSlot = Arc<
		Mutex<
			Option<(
				tokio::sync::oneshot::Sender<()>,
				tokio::sync::oneshot::Receiver<()>,
			)>,
		>,
	>;

	async fn publish_policy(
		app: &common::TestApplication,
		driver: &sqlx::PgPool,
		admin: &str,
		bundle: Value,
	) {
		let revision: i64 =
			sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
				.fetch_one(driver)
				.await
				.unwrap();
		let (status, body) = request(
			app,
			admin,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision": revision, "bundle": bundle}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}

	async fn session_row(driver: &sqlx::PgPool, run_id: Uuid) -> Option<(String, Value)> {
		sqlx::query_as::<_, (String, Value)>(
			"SELECT state, data FROM core_records WHERE kind = 'journal_session' AND data->>'run' = $1",
		)
		.bind(run_id.to_string())
		.fetch_optional(driver)
		.await
		.unwrap()
	}

	let mut c = Box::pin(capability_fixture).await;
	let driver = c.f.store.pool.fixture_driver().clone();
	let admin = common::administrator_token(&c.f.store.pool).await;

	let journal_query_ref = aidash_domain::registry::bindings::QualifiedRef::builtin(
		c.f.config.deployment.as_str(),
		"journal_query",
	);

	let agent_subject = aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(c.f.config.deployment.as_str(), "acme"),
		"research",
		"1.2.0",
	);
	let mut allowed_policy = c.policy.clone();
	allowed_policy["subjects"][&agent_subject] = json!({
		"kind": "agent",
		"node": aidash_domain::nodes::NodeName::derived("acme")
	});
	publish_policy(&c.app, &driver, &admin, allowed_policy.clone()).await;

	let mut entry = crate::common::registry_entry(
		&c.f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"research",
		"1.1.0",
	)
	.await;
	entry.version = "1.2.0".into();
	entry.binding_normalization = None;
	entry.config["bindings"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"kind": "tool",
			"target": {
				"registry_deployment": c.f.config.deployment,
				"id": journal_query_ref.id,
				"version": journal_query_ref.version
			},
			"alias": "journal_query",
			"narrow": {}
		}));
	let (status, registered) =
		request(&c.app, &c.token, "POST", "/api/registry", json!(entry)).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({
			"node": aidash_domain::nodes::NodeName::derived("acme"),
			"entry": {"id": "research", "version": "1.2.0"},
			"expected_revision": 0,
			"enabled": true,
			"carry_over": false,
			"scope": "node"
		}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");

	let mut denied_policy = allowed_policy.clone();
	denied_policy["policies"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"id": "deny-journal-query-invoke-only",
			"effect": "deny",
			"subjects": {"ids": [agent_subject]},
			"actions": ["tool.invoke"],
			"resources": {
				"kinds": ["tool"],
				"ids": ["builtin:journal_query", journal_query_ref.resource_id()]
			}
		}));

	let worker = Uuid::new_v4();
	let (status, delegated_a) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/tasks/{}/delegate", c.task),
		json!({"node_id": c.f.config.deployment, "agent": {"id": "research", "version": "1.2.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{delegated_a}");
	let mut run_a = c.f.store.lease_run(worker, 300).await.unwrap().unwrap();
	assert_eq!(run_a.task_id, c.task);

	let (status, opened_b) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/threads",
		json!({
			"title": "Second journal query task",
			"request": "Exercise pre-dispatch revocation barrier",
			"target_kind": "node",
			"target": {
				"id": aidash_domain::nodes::NodeName::derived("acme"),
				"version": "1"
			}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened_b}");
	let task_b: Uuid = serde_json::from_value(opened_b["task"]["id"].clone()).unwrap();
	let (status, delegated_b) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/tasks/{task_b}/delegate"),
		json!({"node_id": c.f.config.deployment, "agent": {"id": "research", "version": "1.2.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{delegated_b}");
	let mut run_b = c.f.store.lease_run(worker, 300).await.unwrap().unwrap();
	assert_eq!(run_b.task_id, task_b);

	for run in [&run_a, &run_b] {
		assert!(
			run.context
				.binding_snapshot
				.as_ref()
				.is_some_and(|snapshot| snapshot.bindings.iter().any(|binding| {
					binding.excluded_reason.is_none()
						&& binding.definition.config["operation"] == "journal_query"
				})),
			"Run {} must pin aidash.journal_query in binding_snapshot",
			run.id
		);
	}

	let executor = c.f.store.for_run(TEST_FIXTURE);
	run_a.context.push(ContextEvent::ModelMediaObservation {
		text: "case-1 entry".into(),
		through_seq: None,
		truncated: false,
	});
	executor.journal_context(&run_a, worker).await.unwrap();
	run_b.context.push(ContextEvent::ModelMediaObservation {
		text: "case-3 entry".into(),
		through_seq: None,
		truncated: false,
	});
	executor.journal_context(&run_b, worker).await.unwrap();

	let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
	let recorded = calls.clone();
	let session_open_barrier: BarrierSlot = Arc::new(Mutex::new(None));
	let cell_submit_barrier: BarrierSlot = Arc::new(Mutex::new(None));
	let open_barrier = session_open_barrier.clone();
	let submit_barrier = cell_submit_barrier.clone();

	let mut profile = (*c.f.store.capabilities.0).clone();
	let health = runner_health(&profile);
	let router = reinhardt::ServerRouter::new().handler(
		"/{*rest}",
		upstream_fixtures::any_handler(move |request: reinhardt::Request| {
			let path = request.uri.path().to_owned();
			let body = request.json::<Value>().unwrap_or(Value::Null);
			recorded
				.lock()
				.unwrap()
				.push(json!({"path": path, "body": body}));
			let barrier = if path == "/v2/journal-eval/sessions" {
				open_barrier.lock().unwrap().take()
			} else if path.ends_with("/query") {
				submit_barrier.lock().unwrap().take()
			} else {
				None
			};
			let response = if path == "/v1/health" {
				health.clone()
			} else if path == "/v2/journal-eval/sessions" {
				json!({
					"session_id": Uuid::new_v4(),
					"instance": health["instance"],
					"run_id": body["run_id"]
				})
			} else if path.ends_with("/query") {
				let bytes = STANDARD
					.decode(body["chunk"]["data"].as_str().unwrap())
					.unwrap();
				let latest = std::str::from_utf8(&bytes)
					.unwrap()
					.lines()
					.last()
					.unwrap_or("");
				json!({
					"profile": "journal_eval",
					"operation_id": body["operation_id"],
					"termination_confirmed": false,
					"acknowledged": false,
					"status": "completed",
					"writer_frozen": true,
					"result_digest": "proof",
					"stdout": STANDARD.encode(latest),
					"truncated": false
				})
			} else if path.ends_with("/ack") {
				assert_eq!(body["result_digest"], "proof");
				json!({"acknowledged": true})
			} else if path.ends_with("/stop") {
				json!({"termination_confirmed": true})
			} else {
				panic!("unexpected runner request: {path}")
			};
			async move {
				if let Some((entered, release)) = barrier {
					let _ = entered.send(());
					let _ = release.await;
				}
				reinhardt::Response::ok().with_json(&response).unwrap()
			}
		}),
	);
	let runner = upstream_fixtures::upstream(Arc::new(router)).await;
	profile.operation_seconds = 1;
	profile.maximum_seconds = 1;
	profile.admission = true;
	let secure = aidash_integrations::runner::fixture::Fixture::new(&runner.url).await;
	set_runner(&mut profile, &secure.endpoint);
	c.f.store.capabilities = Runtime::new(profile).unwrap().with_runner_tls(secure.tls());

	let tool = aidash_server::tool::builtins()
		.remove("journal_query")
		.unwrap();
	let count_path = |predicate: fn(&str) -> bool| {
		calls
			.lock()
			.unwrap()
			.iter()
			.filter(|call| call["path"].as_str().is_some_and(predicate))
			.count()
	};
	let session_creates = || count_path(|p| p == "/v2/journal-eval/sessions");
	let cell_submits = || count_path(|p| p.ends_with("/query"));
	let acks = || count_path(|p| p.ends_with("/ack"));
	let stops = || count_path(|p| p.ends_with("/stop"));

	let context_a = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(c.f.clone(), run_a.clone()),
		store: c.f.store.clone(),
		run: run_a.clone(),
		scope: TEST_FIXTURE,
	};
	let context_b = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(c.f.clone(), run_b.clone()),
		store: c.f.store.clone(),
		run: run_b.clone(),
		scope: TEST_FIXTURE,
	};
	let input = json!({"code": "journal()"});

	// 1) Allowed query sends one cell and persists its session/receipt.
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run_a,
			worker,
			"jq-allowed",
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	let allowed_out =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context_a, input.clone(), "jq-allowed")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(allowed_out["contract"], "aidash.journal.query/1");
	assert!(
		allowed_out["stdout"]
			.as_str()
			.unwrap()
			.contains("case-1 entry"),
		"{allowed_out}"
	);
	assert_eq!(session_creates(), 1);
	assert_eq!(cell_submits(), 1);
	let (state, data) = session_row(&driver, run_a.id)
		.await
		.expect("session row persisted");
	assert_eq!(state, "ready");
	assert_eq!(data["pending"], false);
	assert_eq!(data["receipt_pending"], true);
	assert_eq!(data["result_digest"], "proof");
	assert_eq!(data["key"], "jq-allowed");
	assert_eq!(data["epoch"], 1);
	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run_a, worker, "jq-allowed", &allowed_out)
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		c.f.store.acknowledge_journal_query(outside, &run_a).await
	}))
	.await
	.unwrap();
	assert_eq!(acks(), 1);
	assert_eq!(
		session_row(&driver, run_a.id).await.unwrap().1["receipt_pending"],
		false
	);

	// 2) Deny only `tool.invoke` before first access: zero new sessions or cells.
	publish_policy(&c.app, &driver, &admin, denied_policy.clone()).await;
	let denied_first =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context_b, input.clone(), "jq-denied-first")
				.await
		}))
		.await
		.expect_err("first authority check must refuse withdrawn tool.invoke");
	assert!(
		matches!(&denied_first, aidash_server::Error::AuthorityRefused(refusal)
			if refusal.action.as_deref() == Some("tool.invoke")),
		"{denied_first:?}"
	);
	assert_eq!(session_creates(), 1, "no new Runner session may open");
	assert_eq!(cell_submits(), 1, "no cell may be submitted");
	assert!(
		session_row(&driver, run_b.id).await.is_none(),
		"refused first transaction must not persist a journal_session row"
	);

	// 3) Revoke at a barrier after Runner session open and before the second
	//    authority transaction: zero cell submissions and no ready session persisted.
	publish_policy(&c.app, &driver, &admin, allowed_policy.clone()).await;
	let (open_entered_tx, open_entered_rx) = tokio::sync::oneshot::channel();
	let (open_release_tx, open_release_rx) = tokio::sync::oneshot::channel();
	*session_open_barrier.lock().unwrap() = Some((open_entered_tx, open_release_rx));
	let call_b =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context_b, input.clone(), "jq-revoked-second")
				.await
		}));
	let revoke_after_open = async {
		tokio::time::timeout(std::time::Duration::from_secs(15), open_entered_rx)
			.await
			.expect("Runner must receive session-open request")
			.unwrap();
		assert_eq!(cell_submits(), 1);
		let (before_state, before_data) = session_row(&driver, run_b.id)
			.await
			.expect("initial session row created in first transaction");
		assert_eq!(before_state, "initial");
		assert!(before_data["session_id"].is_null());
		publish_policy(&c.app, &driver, &admin, denied_policy.clone()).await;
		let _ = open_release_tx.send(());
	};
	let (denied_second, ()) = tokio::join!(call_b, revoke_after_open);
	let denied_second = denied_second.expect_err("second authority check must refuse tool.invoke");
	assert!(
		matches!(&denied_second, aidash_server::Error::AuthorityRefused(refusal)
			if refusal.action.as_deref() == Some("tool.invoke")),
		"{denied_second:?}"
	);
	assert_eq!(
		session_creates(),
		2,
		"session open occurred before revocation barrier"
	);
	assert_eq!(
		cell_submits(),
		1,
		"zero cell submissions after second-transaction revocation"
	);
	let (after_state, after_data) = session_row(&driver, run_b.id).await.unwrap();
	assert_eq!(after_state, "initial");
	assert!(after_data["session_id"].is_null());
	assert_ne!(after_data["pending"], true);

	// 4) A cell already sent to the Runner still settles, acknowledges its
	//    receipt, and reclaims its session on Run completion after withdrawal.
	//    `run_b` still has `state = "initial"`, so it opens a fresh session at
	//    the restored policy revision and submits its cell immediately.
	publish_policy(&c.app, &driver, &admin, allowed_policy).await;
	run_b.context.push(ContextEvent::ModelMediaObservation {
		text: "case-4 in-flight entry".into(),
		through_seq: None,
		truncated: false,
	});
	executor.journal_context(&run_b, worker).await.unwrap();
	c.f.store
		.invocation_start(
			&TEST_FIXTURE,
			&run_b,
			worker,
			"jq-in-flight",
			"journal_query",
			&input,
			true,
		)
		.await
		.unwrap();
	let (submit_entered_tx, submit_entered_rx) = tokio::sync::oneshot::channel();
	let (submit_release_tx, submit_release_rx) = tokio::sync::oneshot::channel();
	*cell_submit_barrier.lock().unwrap() = Some((submit_entered_tx, submit_release_rx));
	let call_in_flight =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			tool.invoke(outside, &context_b, input.clone(), "jq-in-flight")
				.await
		}));
	let revoke_in_flight = async {
		tokio::time::timeout(std::time::Duration::from_secs(15), submit_entered_rx)
			.await
			.expect("Runner must receive cell submission")
			.unwrap();
		assert_eq!(session_creates(), 3);
		assert_eq!(cell_submits(), 2);
		let (_, inflight_data) = session_row(&driver, run_b.id).await.unwrap();
		assert_eq!(inflight_data["pending"], true);
		assert_eq!(inflight_data["key"], "jq-in-flight");
		publish_policy(&c.app, &driver, &admin, denied_policy).await;
		let _ = submit_release_tx.send(());
	};
	let (settled, ()) = tokio::join!(call_in_flight, revoke_in_flight);
	let settled = settled.expect("in-flight cell must settle after tool.invoke withdrawal");
	assert_eq!(settled["contract"], "aidash.journal.query/1");
	assert!(
		settled["stdout"]
			.as_str()
			.unwrap()
			.contains("case-4 in-flight entry"),
		"{settled}"
	);
	assert_eq!(cell_submits(), 2);
	let (settled_state, settled_data) = session_row(&driver, run_b.id).await.unwrap();
	assert_eq!(settled_state, "ready");
	assert_eq!(settled_data["pending"], false);
	assert_eq!(settled_data["receipt_pending"], true);
	assert_eq!(settled_data["result_digest"], "proof");
	assert_eq!(settled_data["key"], "jq-in-flight");
	assert_eq!(settled_data["epoch"], 1);

	c.f.store
		.invocation_finish(&TEST_FIXTURE, &run_b, worker, "jq-in-flight", &settled)
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		c.f.store.acknowledge_journal_query(outside, &run_b).await
	}))
	.await
	.expect("receipt acknowledgement must succeed after tool.invoke withdrawal");
	assert_eq!(acks(), 2);
	assert_eq!(
		session_row(&driver, run_b.id).await.unwrap().1["receipt_pending"],
		false
	);

	// Terminal cleanup stops the session and removes the durable record even
	// while `tool.invoke` remains withdrawn.
	let mut tx = c.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_b.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(run_b.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let (stop, stopping) = tokio::sync::watch::channel(false);
	let cleanup = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		stopping,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
	while session_row(&driver, run_b.id).await.is_some() {
		assert!(
			tokio::time::Instant::now() < deadline,
			"terminal Run's journal session was not reclaimed after tool.invoke withdrawal"
		);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	stop.send(true).unwrap();
	cleanup.await.unwrap().unwrap();
	assert!(stops() >= 1, "Runner must receive session stop on cleanup");
	assert!(session_row(&driver, run_b.id).await.is_none());

	c.close().await;
	drop(runner);
}
