//! #1823: Legacy Offload Extraction of a working Run through the Run's own Plan
//! Connection. The incident's job held the Run, Thread and Journal rows
//! while its Plan call recorded the disclosure on the same Run row.
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::RunPhase;
use aidash_server::capabilities::{Profile, Runtime};
use std::time::Duration;

const MODEL_ID: &str = "gpt-offload-extraction";
const EXTRACTION: &str = "Extract independent durable world facts";
const FACT: &str = "The Kestrel bench threshold is 37 millivolts.";

/// The Plan runtime with file storage, so the Run can read a Reference.
#[rstest::fixture]
fn file_plan_runtime(
	#[default(Parts::default())] _parts: Parts,
	#[from(plan_runtime)]
	#[with(_parts.clone())]
	runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut runtime = runtime.await;
		let storage = tempfile::Builder::new()
			.prefix("aidash-plan-offload-")
			.tempdir()
			.unwrap()
			.keep();
		runtime.federation.store.capabilities = Runtime::new(Profile {
			admission: true,
			storage,
			..Profile::default()
		})
		.unwrap();
		runtime
	}
	.boxed()
	.shared()
}

#[rstest::fixture]
fn file_plan_application(
	#[default(Parts::default())] _parts: Parts,
	#[from(file_plan_runtime)]
	#[with(_parts.clone())]
	_runtime: common::RuntimeFuture,
	#[from(plan_application)]
	#[with(_parts.clone(), _runtime.clone())]
	application: common::ApplicationFuture,
) -> common::ApplicationFuture {
	application
}

/// Holds the first extraction answer until the test releases it.
#[derive(Default)]
struct Gate {
	entered: tokio::sync::Notify,
	release: tokio::sync::Notify,
}

fn completed(output: Value) -> String {
	let completed = json!({"type":"response.completed","response":{"status":"completed",
		"output":output,"usage":{"input_tokens":10,"output_tokens":3}}});
	format!("data: {completed}\n\n")
}

fn text(text: &str) -> Value {
	json!([{"type":"message","content":[{"type":"output_text","text":text}]}])
}

/// The Plan provider: the Run reads its file once and then answers; the first
/// extraction waits on the gate and returns the fact, later parts return none.
fn plan_router(
	file: Value,
	gate: Arc<Gate>,
	seen: Arc<Mutex<Vec<(String, bool)>>>,
) -> reinhardt::ServerRouter {
	reinhardt::test::stub::StubRouter::new()
		.route(
			"/responses",
			http::Method::POST,
			common::upstream_fixtures::reply(move |request: reinhardt::Request| {
				let body = request.json::<Value>().unwrap().to_string();
				let bearer = request.headers[http::header::AUTHORIZATION]
					.to_str()
					.unwrap()
					.to_owned();
				let extraction = body.contains(EXTRACTION);
				let (main_calls, first_extraction) = {
					let mut seen = seen.lock().unwrap();
					seen.push((bearer, extraction));
					(
						seen.iter().filter(|(_, extraction)| !extraction).count(),
						extraction
							&& seen.iter().filter(|(_, extraction)| *extraction).count() == 1,
					)
				};
				let file = file.clone();
				let gate = gate.clone();
				async move {
					let output = if extraction {
						let facts = if first_extraction {
							gate.entered.notify_one();
							gate.release.notified().await;
							json!([{"text":FACT,"kind":"world","learning":"fact","occurred":null,
								"entities":[],"evidence":[0]}])
						} else {
							json!([])
						};
						text(&json!({"facts":facts,"causal":[]}).to_string())
					} else if main_calls == 1 {
						let arguments = json!({"file_id":file["file_id"],"representation":"text",
							"max_bytes":7000})
						.to_string();
						json!([{"type":"function_call","namespace":"aidash","call_id":"offload-read",
							"name":"file_read","arguments":arguments}])
					} else {
						text("The file is read.")
					};
					reinhardt::Response::ok()
						.with_header("content-type", "text/event-stream")
						.with_body(completed(output))
				}
			}),
		)
		.into_server_router()
}

/// Restore the first part of a pre-versioned OffloadedRange job. The live
/// worker has already bound this Run's bank and delegation chain at startup.
async fn seed_legacy_offload(f: &Federation, run: &aidash_domain::Run, from: i64, through: i64) {
	use aidash_domain::registry::bindings::memory_defaults;
	let grant = Query::select()
		.columns(["credential_id", "tenant", "root_subject", "subject_chain"])
		.from("authorization_execution")
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
		.to_string(PostgresQueryBuilder);
	let (credential, tenant, subject, subjects): (Uuid, String, String, Vec<String>) =
		sqlx::query_as(&grant)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let authority = json!({
		"credential": credential, "tenant": tenant, "subject": subject, "subjects": subjects
	});
	let input = json!({"kind": "offloaded_range", "run": run.id, "from": from, "through": through});
	let now = chrono::Utc::now();
	let job = Query::select()
		.expr(Expr::value(Uuid::now_v7()))
		.column(("memory_banks", "id"))
		.column(("memory_banks", "tenant"))
		.column(("memory_run_bindings", "provider_id"))
		.column(("memory_run_bindings", "provider_version"))
		.expr(Expr::value("learn"))
		.expr(Expr::value(input))
		.expr(Expr::value(authority))
		.expr(Expr::value("pending"))
		.expr(Expr::value(0_i32))
		.expr(Expr::value(now))
		.expr(Expr::value(now))
		.expr(Expr::value(now))
		.from("memory_run_bindings")
		.inner_join(
			"memory_banks",
			Expr::col(("memory_banks", "participant_id"))
				.equals(("memory_run_bindings", "participant_id")),
		)
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
		.and_where(Expr::col(("memory_banks", "tenant")).eq(tenant.as_str()))
		.and_where(Expr::col("provider_id").eq(memory_defaults::MEMORY_ID))
		.and_where(Expr::col("provider_version").eq(memory_defaults::VERSION))
		.to_owned();
	let insert = Query::insert()
		.into_table("memory_engine_jobs")
		.columns([
			"id",
			"bank_id",
			"tenant",
			"provider_id",
			"provider_version",
			"kind",
			"input",
			"authority",
			"state",
			"attempts",
			"next_attempt",
			"created_at",
			"updated_at",
		])
		.from_subquery(job)
		.to_string(PostgresQueryBuilder);
	let written = sqlx::query(&insert)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		written.rows_affected(),
		1,
		"the Run has one built-in memory bank"
	);
}

/// The offloaded parts queued for `run`'s range at `from`, as (state, part).
async fn offloaded_jobs(pool: &sqlx::PgPool, run: Uuid, from: i64) -> Vec<(String, i64)> {
	sqlx::query_as(
		"SELECT state, COALESCE((input->>'part')::bigint, 0) FROM memory_engine_jobs \
		 WHERE input->>'kind' = 'offloaded_range' AND input->>'run' = $1 \
		 AND (input->>'from')::bigint = $2 ORDER BY 2",
	)
	.bind(run.to_string())
	.bind(from)
	.fetch_all(pool)
	.await
	.unwrap()
}

/// While Offload Extraction waits on the Plan provider for a Run that is
/// still working, the Run, its Thread and the offloaded Journal rows stay
/// free and the Run takes its next step. The Plan disclosure is recorded
/// once, and the released answer is published to the Run's bank.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offload_extraction_waits_on_the_plan_without_holding_the_run(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(file_plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (status, dashboard_context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	connect(&fixture, "browser-a", &dashboard_context).await;
	let pool = fixture.f.store.pool.fixture_driver().clone();
	let tenant = aidash_domain::tenancy::TenantName::new("alpha").unwrap();
	let authorization = Policies {
		pool: fixture.f.store.pool.clone(),
	};
	let snapshot = authorization.snapshot("alpha").await.unwrap();
	let mut policy = serde_json::to_value(&snapshot.bundle).unwrap();
	policy["policies"] = json!([{"id":"offload-work","effect":"allow","subjects":{"any":true},
		"actions":["*"],"resources":{"kinds":["*"]}}]);
	let (status, body) = common::request(
		&fixture.app,
		&common::administrator_token(&fixture.f.store.pool).await,
		"POST",
		"/api/authorization/alpha",
		json!({"expected_revision":snapshot.revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let credential = common::issued_credential(&fixture.f.store, "alpha", "alice").await;
	let token = credential["token"].as_str().unwrap();

	// A file whose escaped text exceeds a quarter of the model window, so the
	// Run offloads the read to the Journal.
	let content = format!("{FACT} {}", "\u{0001}".repeat(7000));
	let (status, added) = common::tus_reference(
		&fixture.app,
		token,
		"bench.txt",
		"text/plain",
		content.as_bytes(),
	)
	.await;
	assert_eq!(status, 200, "{added}");
	let reference = added["reference"]["reference_id"].as_str().unwrap();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
	loop {
		let (_, ready) =
			common::get(&fixture.app, token, &format!("/api/references/{reference}")).await;
		if ready["state"] == "ready" && ready["extraction_state"] == "ready" {
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{ready}");
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	let file = added["reference"]["original"].clone();
	let gate = Arc::new(Gate::default());
	let seen = Arc::new(Mutex::new(Vec::new()));
	let upstream = common::upstream_fixtures::upstream(Arc::new(plan_router(
		file,
		gate.clone(),
		seen.clone(),
	)))
	.await;
	aidash_integrations::inference::responses::plan_endpoint_for_test::redirect(
		MODEL_ID,
		&upstream.url,
	);

	let source: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"offload-files","version":"1.0.0","kind":"source","name":{"en":"Offload files"},
		"description":{"en":"Immutable inputs"},"schema":{},
		"config":{"schema_version":1,"source":{"adapter":"reference_attachments",
			"references":[added["attachment"]]}}
	}))
	.unwrap();
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"offload-model","version":"1.0.0","kind":"model",
		"name":{"en":"Plan model"},"description":{"en":"Offload Extraction"},
		"config":{"provider":"chatgpt","model_id":MODEL_ID,"endpoint":"https://api.openai.com/v1",
			"plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":1024,
			"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"offload-agent","version":"1.0.0","kind":"agent",
		"name":{"en":"Plan reader"},"description":{"en":"Offload Extraction"},
		"config":{"model":{"id":"offload-model","version":"1.0.0"},
			"projection_version":"native","instructions":"Read the file","remove_default":[],
			"bindings":[{"kind":"source","target":{"registry_deployment":fixture.f.config.deployment,
				"id":"offload-files","version":"1.0.0"},"narrow":{}}]}
	}))
	.unwrap();
	// The Reference owner registers the source of its own attachments.
	let (status, body) =
		common::request(&fixture.app, token, "POST", "/api/registry", json!(source)).await;
	assert_eq!(status, 200, "{body}");
	for entry in [model, agent.clone()] {
		fixture.f.registry.register(&tenant, entry).await.unwrap();
	}
	common::approve_agent(&fixture.f, "alpha", &agent).await;
	common::start_agent_on_node(
		&fixture.app,
		token,
		"alpha",
		"Offload",
		"Read the bench file",
		None,
		"offload-agent",
	)
	.await;
	let worker = aidash_server::harness::Harness {
		federation: fixture.f.for_workers().await.unwrap(),
	};
	let run = fixture.f.store.runs(&TEST_FIXTURE).await.unwrap().remove(0);

	// The Run reads the file. New offloads no longer enqueue extraction (ADR 0242).
	for _ in 0..10 {
		tokio::time::timeout(Duration::from_secs(60), worker.worker_once())
			.await
			.expect("a Run step finishes")
			.unwrap();
		let read: Option<i64> = sqlx::query_scalar(
			"SELECT seq FROM run_context_events WHERE run_id = $1 \
			 AND event->'call'->>'id' = 'offload-read'",
		)
		.bind(run.id)
		.fetch_optional(&pool)
		.await
		.unwrap();
		if read.is_some() {
			break;
		}
	}
	let current = fixture.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_ne!(
		current.phase(),
		RunPhase::Completed,
		"the Run is still working"
	);
	let marker = current
		.context
		.events()
		.find_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.id == "offload-read" =>
			{
				Some(aidash_domain::agent_result::payload(result))
			}
			_ => None,
		})
		.expect("the file read is in the working context");
	assert!(
		aidash_domain::context::offload::is_marker(marker),
		"{marker}"
	);
	let from = marker["journal"]["from_seq"].as_i64().unwrap();
	let through = marker["journal"]["through_seq"].as_i64().unwrap();
	assert!(
		offloaded_jobs(&pool, run.id, from).await.is_empty(),
		"offloading must not start extraction before Run completion"
	);
	seed_legacy_offload(&fixture.f, &current, from, through).await;

	let store = fixture.f.store.clone();
	let sweep = tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await });
	tokio::time::timeout(Duration::from_secs(60), gate.entered.notified())
		.await
		.expect("Offload Extraction calls the Plan provider");

	// While the Plan provider answers, the Run's writers take its rows at once.
	let mut step = fixture.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	{
		use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
		aidash_server::database::lock_order::scalar_one::<i32>(
			step.as_mut(),
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				run.thread_id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			Some(aidash_server::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("threads"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.thread_id)))
				.to_owned(),
		)
		.await
		.expect("the Thread row is free during the Plan call");
		aidash_server::database::lock_order::scalar_one::<i32>(
			step.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::Update,
			Some(aidash_server::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)))
				.to_owned(),
		)
		.await
		.expect("the Run row is free during the Plan call");
		aidash_server::database::lock_order::scalar_all::<i32>(
			step.as_mut(),
			aidash_server::database::lock_order::LockResource::RunContextEvents,
			vec![aidash_server::database::lock_order::LockKey::Range(
				run.id, from, through,
			)],
			aidash_server::database::lock_order::LockMode::Update,
			Some(aidash_server::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("run_context_events"))
				.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
				.and_where(Expr::col(Alias::new("seq")).between(from, through))
				.to_owned(),
		)
		.await
		.expect("the offloaded Journal rows are free during the Plan call");
	}
	step.rollback().await.unwrap();
	// A transaction held across the call would be idle for longer than the
	// check's 500 ms threshold by now.
	tokio::time::sleep(Duration::from_millis(700)).await;
	let idle: Vec<Option<String>> = sqlx::query_scalar(
		"SELECT application_name FROM pg_stat_activity WHERE datname = $1 \
		 AND state = 'idle in transaction' AND state_change < now() - interval '500 milliseconds'",
	)
	.bind(&fixture.schema)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert!(
		idle.is_empty(),
		"no transaction waits on the Plan: {idle:?}"
	);
	// The Run's next step saves while the extraction still waits.
	tokio::time::timeout(Duration::from_secs(60), async {
		loop {
			worker.worker_once().await.unwrap();
			let current = fixture.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
			if current.phase() == RunPhase::Completed {
				break;
			}
		}
	})
	.await
	.expect("the Run completes while Offload Extraction waits");

	gate.release.notify_one();
	sweep.await.unwrap().unwrap();
	// A retry after the Run moved on settles on a later pass.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
	loop {
		let jobs = offloaded_jobs(&pool, run.id, from).await;
		assert_eq!(jobs.len(), 1, "only the legacy job may run: {jobs:?}");
		assert_eq!(jobs[0].1, 0);
		if jobs[0].0 == "complete" {
			break;
		}
		assert!(
			jobs.iter()
				.all(|(state, _)| state == "complete" || state == "pending"),
			"{jobs:?}"
		);
		assert!(tokio::time::Instant::now() < deadline, "{jobs:?}");
		sqlx::query(
			"UPDATE memory_engine_jobs SET next_attempt = now() \
			 WHERE input->>'kind' = 'offloaded_range' AND input->>'run' = $1 AND state = 'pending'",
		)
		.bind(run.id.to_string())
		.execute(&pool)
		.await
		.unwrap();
		aidash_server::semantic::worker::sweep(&fixture.f.store)
			.await
			.unwrap();
	}

	let seen = seen.lock().unwrap().clone();
	let extractions: Vec<_> = seen.iter().filter(|(_, extraction)| *extraction).collect();
	assert!(!extractions.is_empty(), "{seen:?}");
	assert!(
		seen.iter()
			.all(|(bearer, _)| bearer == "Bearer plan-access-1"),
		"every call carries the Run's Plan bearer: {seen:?}"
	);
	let disclosures: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM events WHERE kind = 'execution.plan_connection_used' \
		 AND data->>'run_id' = $1",
	)
	.bind(run.id.to_string())
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(disclosures, 1, "one disclosure record per Run");
	// The released answer is published once, to the Run's Thread bank, cited
	// at the offloaded Journal range.
	let learned: Vec<Value> = sqlx::query_scalar(
		"SELECT u.evidence FROM memory_units u JOIN memory_banks b ON b.id = u.bank_id \
		 WHERE b.thread_id = $1 AND u.text = $2 AND NOT u.deleted",
	)
	.bind(run.thread_id)
	.bind(FACT)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(learned.len(), 1, "{learned:?}");
	assert_eq!(
		learned[0][0],
		json!({"kind":"journal_range","run_id":run.id,"from_seq":from,"through_seq":through}),
		"{learned:?}"
	);
	fixture.cleanup().await;
}
